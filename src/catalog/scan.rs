use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::fs::{MetadataExt, OpenOptions, OpenOptionsExt};
use log::warn;

use crate::catalog::ignore::{KinoIgnore, Rule, is_excluded, parse_env, parse_kinoignore};
use crate::catalog::index::{Entry, Index, SharedIndex};
use crate::catalog::state::{Journal, Record, StateDir};
use crate::config::Config;
use crate::fsroot::{MediaRoot, Roots};
use crate::shutdown::Stop;
use crate::types::{Kind, ProbeOutcome, ProviderIds};

const MIN_FILE_SIZE: u64 = 1_048_576;
const MAX_IGNORE_BYTES: u64 = 256 * 1024;
const MAX_WALK_DEPTH: usize = 64;
const VIDEO_EXTENSIONS: [&str; 7] = ["mkv", "mp4", "m4v", "avi", "ts", "webm", "mov"];
const MISSING_RETRY_SEC: u64 = 60;
const WRITE_RETRY_BASE_SEC: u64 = 60;
const MIN_ACTION_WAIT: Duration = Duration::from_secs(1);
const YIELD_MAX_SEC: u64 = 30;
const YIELD_POLL_MS: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkedFile {
    pub rel: String,
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedDir {
    pub kind: Kind,
    pub rel: String,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkCounts {
    pub entries: usize,
    pub files: usize,
    pub dirs: usize,
    pub excluded_dirs: usize,
    pub excluded_files: usize,
    pub unreadable_dirs: usize,
    pub non_utf8: usize,
    pub too_small: usize,
    pub symlink_skipped: usize,
    pub scan_errors: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walk {
    pub files: Vec<WalkedFile>,
    pub dirs: Vec<ScannedDir>,
    pub unreadable_dirs: Vec<String>,
    pub counts: WalkCounts,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSummary {
    pub found: usize,
    pub items: usize,
    pub probed: usize,
    pub reused: usize,
    pub reused_from_journal: usize,
    pub preserved: usize,
    pub probe_failures: usize,
    pub scan_errors: usize,
    pub dirs: usize,
    pub roots_failed: Vec<Kind>,
    pub published: bool,
    pub aborted: bool,
}

pub type ProviderIdsFn = Box<dyn Fn(&MediaRoot, &str, u64) -> ProviderIds + Send + Sync>;

pub struct ScanCtx {
    pub config: Arc<Config>,
    pub roots: Roots,
    pub index: SharedIndex,
    pub state: StateDir,
    pub stop: Stop,
    pub probe: Box<dyn Fn(File) -> ProbeOutcome + Send + Sync>,
    pub begin_pass: Box<dyn Fn() + Send + Sync>,
    pub provider_ids: ProviderIdsFn,
    pub transfers_in_use: Box<dyn Fn() -> usize + Send + Sync>,
    pub on_published: Box<dyn Fn() + Send + Sync>,
}

#[derive(Clone, Copy, Debug)]
enum FailedAt {
    Unix(u64),
    Monotonic(Instant),
}

type FailedKey = (Kind, String);
type FailedMap = HashMap<FailedKey, FailedAt>;
type FailedSet = HashSet<FailedKey>;

#[derive(Debug, Default)]
struct ScannerState {
    saved_dirs: HashMap<String, i64>,
    failed: FailedMap,
    first_missing: HashMap<Kind, Instant>,
    unreadable_since: HashMap<(Kind, String), Instant>,
    pending_retry: Option<PendingRetry>,
}

pub struct Scanner {
    ctx: ScanCtx,
    state: Mutex<ScannerState>,
    write_failed: AtomicBool,
}

pub(crate) struct IgnoreLoad {
    pub(crate) ignore: KinoIgnore,
    pub(crate) unreadable: bool,
}

struct WalkState<'a> {
    env_rules: &'a [Rule],
    files: Vec<WalkedFile>,
    dirs: Vec<ScannedDir>,
    unreadable_dirs: Vec<String>,
    counts: WalkCounts,
    ignore_cache: HashMap<String, IgnoreLoad>,
    depth_warned: bool,
}

enum ProbeAttempt {
    Aborted,
    OpenError,
    Probed(ProbeOutcome, u64, i64),
}

#[derive(Debug, Default)]
struct CatalogPlan {
    records: Vec<Record>,
    changed: bool,
}

impl CatalogPlan {
    fn push(&mut self, record: Record, previous: Option<&Record>) {
        let unchanged = match previous {
            Some(old) => records_equal(old, &record),
            None => false,
        };
        if !unchanged {
            self.changed = true;
        }
        self.records.push(record);
    }

    fn push_unchanged(&mut self, record: Record) {
        self.records.push(record);
    }

    fn retain(&mut self, mut keep: impl FnMut(&Record) -> bool) {
        let old_len = self.records.len();
        self.records.retain(|record| keep(record));
        if self.records.len() != old_len {
            self.changed = true;
        }
    }

    fn finish(
        &self,
        state: &StateDir,
        previous_len: usize,
        had_catalog: bool,
    ) -> std::io::Result<Option<Index>> {
        if !self.changed && self.records.len() == previous_len && had_catalog {
            return Ok(None);
        }
        let mut writer = state.writer()?;
        for record in &self.records {
            writer.push(record)?;
        }
        let (index, _) = writer.finish()?;
        Ok(Some(index))
    }
}

#[derive(Debug)]
struct PendingRetry {
    plan: CatalogPlan,
    failed: FailedMap,
    previous_len: usize,
    had_catalog: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanAction {
    FullPass,
    MtimeCheck,
    RetryFailed,
}

#[derive(Clone, Copy, Debug)]
struct Schedule {
    full_pass: Instant,
    mtime_check: Instant,
    failed_probes: Option<Instant>,
    write_retry: Option<(ScanAction, Instant)>,
    write_delay: Option<Duration>,
}

impl Schedule {
    fn write_failed(&mut self, action: ScanAction, at: Instant, maximum: Duration) {
        let delay = match self.write_delay {
            Some(current) => current.saturating_mul(2),
            None => Duration::from_secs(WRITE_RETRY_BASE_SEC),
        }
        .min(maximum);
        self.write_delay = Some(delay);
        self.write_retry = Some((action, at + delay));
    }

    fn write_succeeded(&mut self) {
        self.write_retry = None;
        self.write_delay = None;
    }
}

fn records_equal(left: &Record, right: &Record) -> bool {
    if left.kind != right.kind
        || left.path != right.path
        || left.size != right.size
        || left.mtime_ns != right.mtime_ns
        || left.ids != right.ids
    {
        return false;
    }
    match (&left.probe, &right.probe) {
        (ProbeOutcome::Ok(left), ProbeOutcome::Ok(right)) => left == right,
        (ProbeOutcome::Failed { .. }, ProbeOutcome::Failed { .. }) => true,
        _ => false,
    }
}

fn action_rank(action: ScanAction) -> u8 {
    match action {
        ScanAction::RetryFailed => 0,
        ScanAction::MtimeCheck => 1,
        ScanAction::FullPass => 2,
    }
}

fn earlier_action(
    current: Option<(ScanAction, Instant)>,
    candidate: (ScanAction, Instant),
) -> Option<(ScanAction, Instant)> {
    match current {
        None => Some(candidate),
        Some(current) => {
            let replace = candidate.1 < current.1
                || (candidate.1 == current.1 && action_rank(candidate.0) < action_rank(current.0));
            if replace {
                Some(candidate)
            } else {
                Some(current)
            }
        }
    }
}

fn next_action(schedule: &Schedule, now: Instant) -> (ScanAction, Instant) {
    let mut earliest = if let Some((action, at)) = schedule.write_retry {
        Some((action, at))
    } else {
        let full = Some((ScanAction::FullPass, schedule.full_pass));
        match schedule.failed_probes {
            Some(at) => earlier_action(full, (ScanAction::RetryFailed, at)),
            None => full,
        }
    };
    earliest = earlier_action(earliest, (ScanAction::MtimeCheck, schedule.mtime_check));
    match earliest {
        Some(action) => action,
        None => (ScanAction::FullPass, now),
    }
}

fn action_wait(schedule: &Schedule, now: Instant) -> (ScanAction, Duration) {
    let (action, at) = next_action(schedule, now);
    (
        action,
        at.saturating_duration_since(now).max(MIN_ACTION_WAIT),
    )
}

impl Scanner {
    pub fn new(ctx: ScanCtx) -> Self {
        let mut state = ScannerState {
            saved_dirs: ctx.state.load_dirs(),
            ..ScannerState::default()
        };
        if !ctx.index.is_ready() {
            if let Some(index) = ctx.state.load_index() {
                for ((kind, rel), entry) in index.iter() {
                    if entry.probe_failed {
                        if let Ok(record) = ctx.state.read_record(entry.offset) {
                            if let ProbeOutcome::Failed { at_unix } = record.probe {
                                let key = (*kind, rel.to_string());
                                state.failed.insert(key, FailedAt::Unix(at_unix));
                            }
                        }
                    }
                }
                ctx.index.store(index);
            }
        }
        Self {
            ctx,
            state: Mutex::new(state),
            write_failed: AtomicBool::new(false),
        }
    }

    pub fn scan_once(&self) -> ScanSummary {
        self.write_failed.store(false, Ordering::Release);
        let mut summary = ScanSummary::default();
        let had_catalog = self.ctx.index.is_ready();
        if self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        (self.ctx.begin_pass)();
        if !self.ctx.index.is_ready() {
            if let Some(index) = self.ctx.state.load_index() {
                let mut guard = lock(&self.state);
                for ((kind, rel), entry) in index.iter() {
                    if entry.probe_failed && !guard.failed.contains_key(&(*kind, rel.to_string())) {
                        if let Ok(record) = self.ctx.state.read_record(entry.offset) {
                            if let ProbeOutcome::Failed { at_unix } = &record.probe {
                                guard
                                    .failed
                                    .insert((*kind, rel.to_string()), FailedAt::Unix(*at_unix));
                            }
                        }
                    }
                }
                drop(guard);
                self.ctx.index.store(index);
            }
        }
        let previous_index = self.ctx.index.load();
        let journal_map = self.ctx.state.load_journal();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let mut journal = if journal_map.is_empty() {
            None
        } else {
            match self
                .ctx
                .state
                .journal(self.ctx.config.probe_cache_flush_every)
            {
                Ok(handle) => Some(handle),
                Err(_) => {
                    summary.scan_errors += 1;
                    self.write_failed.store(true, Ordering::Release);
                    None
                }
            }
        };
        let (saved_snapshot, first_missing_snapshot, unreadable_snapshot, failed_snapshot) = {
            let guard = lock(&self.state);
            (
                guard.saved_dirs.clone(),
                guard.first_missing.clone(),
                guard.unreadable_since.clone(),
                guard.failed.clone(),
            )
        };
        let mut saved_dirs = saved_snapshot.clone();
        let mut first_missing = first_missing_snapshot;
        let mut unreadable_since = unreadable_snapshot;
        let mut new_failed = failed_snapshot;
        let mut plan = CatalogPlan::default();
        let mut aborted = false;
        let mut active_unreadable = HashSet::new();

        'kinds: for kind in Kind::ALL {
            if self.ctx.stop.is_set() {
                aborted = true;
                break;
            }
            let Some(root) = self.ctx.roots.get(kind) else {
                let prefix = format!("{}\u{0}", kind.as_str());
                saved_dirs.retain(|key, _| !key.starts_with(prefix.as_str()));
                let new_missing = !first_missing.contains_key(&kind);
                let kept = self.preserve_missing_root(
                    &mut plan,
                    &previous_index,
                    kind,
                    &mut first_missing,
                    &mut summary,
                );
                if kept {
                    if new_missing {
                        plan.changed = true;
                    }
                    summary.roots_failed.push(kind);
                }
                continue;
            };
            let unavailable = match root.dir().metadata(".") {
                Ok(_) => false,
                Err(_) => {
                    summary.scan_errors += 1;
                    true
                }
            };
            if unavailable {
                let prefix = format!("{}\u{0}", kind.as_str());
                saved_dirs.retain(|key, _| !key.starts_with(prefix.as_str()));
                let new_missing = !first_missing.contains_key(&kind);
                let kept = self.preserve_missing_root(
                    &mut plan,
                    &previous_index,
                    kind,
                    &mut first_missing,
                    &mut summary,
                );
                if kept {
                    if new_missing {
                        plan.changed = true;
                    }
                    summary.roots_failed.push(kind);
                }
                continue;
            }
            first_missing.remove(&kind);
            let mut walk_result = walk(root.as_ref(), &env_rules);
            walk_result
                .files
                .sort_by(|left, right| left.rel.cmp(&right.rel));
            summary.scan_errors += walk_result.counts.scan_errors;
            summary.dirs += walk_result.dirs.len();
            let prefix = format!("{}\u{0}", kind.as_str());
            saved_dirs.retain(|key, _| !key.starts_with(prefix.as_str()));
            for dir in walk_result.dirs.iter() {
                saved_dirs.insert(encode_dir_key(kind, &dir.rel), dir.mtime_ns);
            }
            let mut exclusion_state = new_walk_state(&env_rules);
            let mut kept = false;
            let mut grace_dirs: Vec<String> = Vec::new();
            for ((entry_kind, rel), entry) in previous_index.iter() {
                if *entry_kind != kind {
                    continue;
                }
                let rel: &str = rel.as_ref();
                if walk_result
                    .files
                    .binary_search_by(|file| file.rel.as_str().cmp(rel))
                    .is_ok()
                {
                    continue;
                }
                let Some(grace_rel) = previous_grace_key(
                    root.as_ref(),
                    &env_rules,
                    &walk_result,
                    rel,
                    entry.size,
                    &mut exclusion_state,
                ) else {
                    continue;
                };
                let new_grace = !unreadable_since.contains_key(&(kind, grace_rel.clone()));
                if !grace_allows(
                    &mut unreadable_since,
                    &mut active_unreadable,
                    kind,
                    &grace_rel,
                    self.ctx.config.root_missing_grace,
                ) {
                    continue;
                }
                if let Some(record) = self.previous_record(*entry) {
                    if new_grace {
                        plan.changed = true;
                    }
                    plan.push_unchanged(record);
                    summary.preserved += 1;
                    kept = true;
                    grace_dirs.push(grace_rel);
                }
            }
            if kept {
                summary.roots_failed.push(kind);
            }
            for (key, expected) in &saved_snapshot {
                let Some((entry_kind, rel)) = decode_dir_key(key) else {
                    continue;
                };
                if entry_kind != kind {
                    continue;
                }
                if !grace_dirs.iter().any(|grace| is_under_path(&rel, grace)) {
                    continue;
                }
                if !saved_dirs.contains_key(key) {
                    saved_dirs.insert(key.clone(), *expected);
                }
            }
            for walked_file in walk_result.files.iter() {
                if self.ctx.stop.is_set() {
                    aborted = true;
                    break 'kinds;
                }
                summary.found += 1;
                let old_record = previous_index
                    .get(kind, &walked_file.rel)
                    .and_then(|entry| self.previous_record(entry));
                if let Some(probe) = journal_map.get(&(
                    kind,
                    walked_file.rel.clone(),
                    walked_file.size,
                    walked_file.mtime_ns,
                )) {
                    let ids =
                        (self.ctx.provider_ids)(root.as_ref(), &walked_file.rel, walked_file.size);
                    let record = Record {
                        kind,
                        path: walked_file.rel.clone(),
                        size: walked_file.size,
                        mtime_ns: walked_file.mtime_ns,
                        probe: probe.clone(),
                        ids,
                    };
                    plan.push(record, old_record.as_ref());
                    summary.reused_from_journal += 1;
                    continue;
                }
                let mut reused = false;
                if let (Some(entry), Some(old)) = (
                    previous_index.get(kind, &walked_file.rel),
                    old_record.as_ref(),
                ) {
                    if entry.size == walked_file.size && entry.mtime_ns == walked_file.mtime_ns {
                        let ids = (self.ctx.provider_ids)(
                            root.as_ref(),
                            &walked_file.rel,
                            walked_file.size,
                        );
                        let record = Record {
                            kind,
                            path: walked_file.rel.clone(),
                            size: walked_file.size,
                            mtime_ns: walked_file.mtime_ns,
                            probe: old.probe.clone(),
                            ids,
                        };
                        plan.push(record, old_record.as_ref());
                        summary.reused += 1;
                        reused = true;
                    }
                }
                if reused {
                    continue;
                }
                match self.probe_file(root.as_ref(), &walked_file.rel) {
                    ProbeAttempt::Aborted => {
                        aborted = true;
                        break 'kinds;
                    }
                    ProbeAttempt::OpenError => {
                        summary.scan_errors += 1;
                    }
                    ProbeAttempt::Probed(probe, size, mtime_ns) => {
                        summary.probed += 1;
                        let ids = (self.ctx.provider_ids)(root.as_ref(), &walked_file.rel, size);
                        let record = Record {
                            kind,
                            path: walked_file.rel.clone(),
                            size,
                            mtime_ns,
                            probe,
                            ids,
                        };
                        note_probe_failure(&mut summary, &mut new_failed, &record);
                        let unchanged = old_record
                            .as_ref()
                            .is_some_and(|old| records_equal(old, &record));
                        if !unchanged {
                            if let Some(journal_handle) =
                                self.journal_for_append(&mut journal, &mut summary)
                            {
                                if journal_handle.append(&record).is_err() {
                                    warn!("failed to journal probe result");
                                }
                            }
                        }
                        plan.push(record, old_record.as_ref());
                    }
                }
            }
        }
        if aborted || self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        unreadable_since.retain(|key, _| active_unreadable.contains(key));
        reconcile_failed(&mut new_failed, &plan);
        if saved_dirs != saved_snapshot && self.ctx.state.save_dirs(&saved_dirs).is_err() {
            summary.scan_errors += 1;
            self.write_failed.store(true, Ordering::Release);
            return summary;
        }
        match plan.finish(&self.ctx.state, previous_index.len(), had_catalog) {
            Ok(None) => {
                summary.items = previous_index.len();
                {
                    let mut guard = lock(&self.state);
                    guard.saved_dirs = saved_dirs;
                    guard.failed = new_failed;
                    guard.first_missing = first_missing;
                    guard.unreadable_since = unreadable_since;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                summary
            }
            Ok(Some(finished_index)) => {
                summary.items = finished_index.len();
                summary.published = true;
                self.ctx.index.store(finished_index);
                {
                    let mut guard = lock(&self.state);
                    guard.saved_dirs = saved_dirs;
                    guard.failed = new_failed;
                    guard.first_missing = first_missing;
                    guard.unreadable_since = unreadable_since;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                (self.ctx.on_published)();
                summary
            }
            Err(_) => {
                summary.scan_errors += 1;
                self.write_failed.store(true, Ordering::Release);
                summary
            }
        }
    }

    pub fn retry_failed_probes(&self) -> ScanSummary {
        self.write_failed.store(false, Ordering::Release);
        let mut summary = ScanSummary::default();
        if self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        let pending = {
            let mut guard = lock(&self.state);
            guard.pending_retry.take()
        };
        if let Some(pending) = pending {
            return self.finish_pending_retry(pending);
        }
        let previous_index = self.ctx.index.load();
        let had_catalog = self.ctx.index.is_ready();
        if previous_index.is_empty() {
            lock(&self.state).failed.clear();
            return summary;
        }
        let (failed_snapshot, due): (FailedMap, FailedSet) = {
            let guard = lock(&self.state);
            let due = guard
                .failed
                .iter()
                .filter(|(_, at)| {
                    failed_due(**at, self.ctx.config.probe_fail_retry) <= Instant::now()
                })
                .map(|(key, _)| (key.0, key.1.clone()))
                .collect();
            (guard.failed.clone(), due)
        };
        if due.is_empty() {
            return summary;
        }
        (self.ctx.begin_pass)();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let mut journal = None;
        let mut plan = CatalogPlan::default();
        let mut new_failed = failed_snapshot;
        let mut aborted = false;
        for ((kind, rel), entry) in sorted_entries(&previous_index) {
            if self.ctx.stop.is_set() {
                aborted = true;
                break;
            }
            let key = (kind, rel.to_string());
            if !due.contains(&key) {
                if let Some(record) = self.previous_record(entry) {
                    plan.push_unchanged(record);
                    summary.reused += 1;
                } else {
                    summary.scan_errors += 1;
                }
                continue;
            }
            summary.found += 1;
            let Some(root) = self.ctx.roots.get(kind) else {
                if let Some(record) = self.previous_record(entry) {
                    plan.push_unchanged(record);
                    summary.preserved += 1;
                    note_attempt(&mut new_failed, &key);
                } else {
                    summary.scan_errors += 1;
                }
                continue;
            };
            if self.retry_path_excluded(root.as_ref(), &env_rules, rel.as_ref(), entry.size) {
                continue;
            }
            let old_record = self.previous_record(entry);
            match self.probe_file(root.as_ref(), rel.as_ref()) {
                ProbeAttempt::Aborted => {
                    aborted = true;
                    break;
                }
                ProbeAttempt::OpenError => {
                    if let Some(record) = old_record {
                        plan.push_unchanged(record);
                        summary.preserved += 1;
                        note_attempt(&mut new_failed, &key);
                    } else {
                        summary.scan_errors += 1;
                    }
                }
                ProbeAttempt::Probed(probe, size, mtime_ns) => {
                    summary.probed += 1;
                    let ids = (self.ctx.provider_ids)(root.as_ref(), rel.as_ref(), size);
                    let record = Record {
                        kind,
                        path: rel.to_string(),
                        size,
                        mtime_ns,
                        probe,
                        ids,
                    };
                    note_probe_failure(&mut summary, &mut new_failed, &record);
                    let unchanged = old_record
                        .as_ref()
                        .is_some_and(|old| records_equal(old, &record));
                    if !unchanged {
                        if let Some(journal_handle) =
                            self.journal_for_append(&mut journal, &mut summary)
                        {
                            if journal_handle.append(&record).is_err() {
                                warn!("failed to journal probe result");
                            }
                        }
                    }
                    plan.push(record, old_record.as_ref());
                }
            }
        }
        if aborted || self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        reconcile_failed(&mut new_failed, &plan);
        match plan.finish(&self.ctx.state, previous_index.len(), had_catalog) {
            Ok(None) => {
                summary.items = previous_index.len();
                {
                    let mut guard = lock(&self.state);
                    guard.failed = new_failed;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                summary
            }
            Ok(Some(finished_index)) => {
                summary.items = finished_index.len();
                summary.published = true;
                self.ctx.index.store(finished_index);
                {
                    let mut guard = lock(&self.state);
                    guard.failed = new_failed;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                (self.ctx.on_published)();
                summary
            }
            Err(_) => {
                summary.scan_errors += 1;
                self.write_failed.store(true, Ordering::Release);
                self.restore_pending_retry(PendingRetry {
                    plan,
                    failed: new_failed,
                    previous_len: previous_index.len(),
                    had_catalog,
                });
                summary
            }
        }
    }

    fn finish_pending_retry(&self, mut pending: PendingRetry) -> ScanSummary {
        let mut summary = ScanSummary::default();
        if self.ctx.stop.is_set() {
            self.restore_pending_retry(pending);
            summary.aborted = true;
            return summary;
        }
        (self.ctx.begin_pass)();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        pending.plan.retain(|record| {
            let Some(root) = self.ctx.roots.get(record.kind) else {
                return !env_path_excluded(&env_rules, &record.path, record.size);
            };
            !self.retry_path_excluded(root.as_ref(), &env_rules, &record.path, record.size)
        });
        reconcile_failed(&mut pending.failed, &pending.plan);
        let previous_len = pending.previous_len;
        let had_catalog = pending.had_catalog;
        let journal = self
            .ctx
            .state
            .journal(self.ctx.config.probe_cache_flush_every)
            .ok();
        match pending
            .plan
            .finish(&self.ctx.state, previous_len, had_catalog)
        {
            Ok(None) => {
                summary.items = previous_len;
                let failed = pending.failed.clone();
                {
                    let mut guard = lock(&self.state);
                    guard.failed = failed;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                summary
            }
            Ok(Some(finished_index)) => {
                summary.items = finished_index.len();
                summary.published = true;
                self.ctx.index.store(finished_index);
                let failed = pending.failed.clone();
                {
                    let mut guard = lock(&self.state);
                    guard.failed = failed;
                    guard.pending_retry = None;
                }
                if let Some(journal_handle) = journal.as_ref() {
                    let _ = journal_handle.clear();
                }
                (self.ctx.on_published)();
                summary
            }
            Err(_) => {
                summary.scan_errors += 1;
                self.write_failed.store(true, Ordering::Release);
                self.restore_pending_retry(pending);
                summary
            }
        }
    }

    fn restore_pending_retry(&self, pending: PendingRetry) {
        let mut guard = lock(&self.state);
        guard.failed = pending.failed.clone();
        guard.pending_retry = Some(pending);
    }

    fn journal_for_append<'a>(
        &self,
        slot: &'a mut Option<Journal>,
        summary: &mut ScanSummary,
    ) -> Option<&'a Journal> {
        if slot.is_none() {
            match self
                .ctx
                .state
                .journal(self.ctx.config.probe_cache_flush_every)
            {
                Ok(handle) => *slot = Some(handle),
                Err(_) => {
                    summary.scan_errors += 1;
                    return None;
                }
            }
        }
        slot.as_ref()
    }

    fn retry_path_excluded(
        &self,
        root: &MediaRoot,
        env_rules: &[Rule],
        rel: &str,
        size: u64,
    ) -> bool {
        if env_path_excluded(env_rules, rel, size) {
            return true;
        }
        let mut state = new_walk_state(env_rules);
        if let Some(resolved) = canonical_relative(root, Path::new(rel)) {
            if let Some(parts) = path_part_refs(&resolved) {
                if target_is_excluded(root, &mut state, &resolved, &parts, size) {
                    return true;
                }
            }
        }
        let walk_result = Walk::default();
        previous_excluded(root, env_rules, &walk_result, rel, size, &mut state)
    }

    pub fn mtime_changed(&self) -> bool {
        let saved_dirs = lock(&self.state).saved_dirs.clone();
        if saved_dirs.is_empty() {
            return false;
        }
        for (key, expected) in saved_dirs.iter() {
            let Some((kind, rel)) = decode_dir_key(key) else {
                return true;
            };
            let Some(root) = self.ctx.roots.get(kind) else {
                return true;
            };
            let path = if rel.is_empty() { "." } else { rel.as_str() };
            match root.dir().metadata(path) {
                Ok(metadata) if mtime_from(&metadata) == *expected => {}
                Ok(_) => return true,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(_) => return true,
            }
        }
        false
    }

    pub fn run(&self) {
        if self.ctx.stop.is_set() {
            return;
        }
        let first = self.scan_once();
        if self.ctx.stop.is_set() || first.aborted {
            return;
        }
        let finished = Instant::now();
        let mut schedule = Schedule {
            full_pass: finished,
            mtime_check: finished + self.ctx.config.mtime_check_interval,
            failed_probes: self.failed_due_instant(),
            write_retry: None,
            write_delay: None,
        };
        self.after_full(&mut schedule, &first, finished);
        loop {
            if self.ctx.stop.is_set() {
                return;
            }
            let (action, wait) = action_wait(&schedule, Instant::now());
            if self.ctx.stop.wait(wait) {
                return;
            }
            if self.ctx.stop.is_set() {
                return;
            }
            match action {
                ScanAction::FullPass => {
                    let summary = self.scan_once();
                    if self.ctx.stop.is_set() || summary.aborted {
                        return;
                    }
                    self.after_full(&mut schedule, &summary, Instant::now());
                }
                ScanAction::MtimeCheck => {
                    let changed = self.mtime_changed();
                    let finished = Instant::now();
                    schedule.mtime_check = finished + self.ctx.config.mtime_check_interval;
                    if changed {
                        schedule.full_pass = finished;
                    }
                }
                ScanAction::RetryFailed => {
                    let summary = self.retry_failed_probes();
                    if self.ctx.stop.is_set() || summary.aborted {
                        return;
                    }
                    self.after_retry(&mut schedule, Instant::now());
                }
            }
        }
    }

    fn after_full(&self, schedule: &mut Schedule, summary: &ScanSummary, finished: Instant) {
        schedule.failed_probes = self.failed_due_instant();
        if self.write_failed.load(Ordering::Acquire) {
            schedule.full_pass = finished;
            schedule.write_failed(
                ScanAction::FullPass,
                finished,
                self.ctx.config.mtime_check_interval,
            );
        } else {
            schedule.write_succeeded();
            schedule.full_pass = finished
                + if summary.roots_failed.is_empty() {
                    self.ctx.config.rescan_interval
                } else {
                    Duration::from_secs(MISSING_RETRY_SEC)
                };
        }
    }

    fn after_retry(&self, schedule: &mut Schedule, finished: Instant) {
        schedule.failed_probes = self.failed_due_instant();
        if self.write_failed.load(Ordering::Acquire) {
            schedule.write_failed(
                ScanAction::RetryFailed,
                finished,
                self.ctx.config.mtime_check_interval,
            );
        } else {
            schedule.write_succeeded();
        }
    }

    fn probe_file(&self, root: &MediaRoot, rel: &str) -> ProbeAttempt {
        if !self.wait_for_probe_slot() {
            return ProbeAttempt::Aborted;
        }
        let opened = match root.open_file(rel) {
            Ok(opened) => opened,
            Err(_) => return ProbeAttempt::OpenError,
        };
        let outcome = (self.ctx.probe)(opened.file);
        ProbeAttempt::Probed(outcome, opened.size, opened.mtime_ns)
    }

    fn preserve_missing_root(
        &self,
        plan: &mut CatalogPlan,
        previous_index: &Index,
        kind: Kind,
        first_missing: &mut HashMap<Kind, Instant>,
        summary: &mut ScanSummary,
    ) -> bool {
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let grace = self.ctx.config.root_missing_grace;
        if grace.is_zero() {
            first_missing.remove(&kind);
            return false;
        }
        let has_eligible = previous_index.iter().any(|((entry_kind, rel), entry)| {
            if *entry_kind != kind {
                return false;
            }
            let rel: &str = rel.as_ref();
            !env_path_excluded(&env_rules, rel, entry.size)
        });
        if !has_eligible {
            first_missing.remove(&kind);
            return false;
        }
        if !missing_within_grace(first_missing, kind, grace) {
            return false;
        }
        let mut kept = false;
        for ((entry_kind, rel), entry) in previous_index.iter() {
            if *entry_kind != kind {
                continue;
            }
            let rel: &str = rel.as_ref();
            if env_path_excluded(&env_rules, rel, entry.size) {
                continue;
            }
            if let Some(record) = self.previous_record(*entry) {
                plan.push_unchanged(record);
                summary.preserved += 1;
                kept = true;
            }
        }
        kept
    }

    fn previous_record(&self, entry: Entry) -> Option<Record> {
        let record = self.ctx.state.read_record(entry.offset).ok()?;
        if record.size != entry.size || record.mtime_ns != entry.mtime_ns {
            return None;
        }
        Some(record)
    }

    fn wait_for_probe_slot(&self) -> bool {
        if !self.ctx.config.scan_yield_to_streams {
            return true;
        }
        let deadline = Instant::now() + Duration::from_secs(YIELD_MAX_SEC);
        loop {
            if (self.ctx.transfers_in_use)() == 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self
                .ctx
                .stop
                .wait(remaining.min(Duration::from_millis(YIELD_POLL_MS)))
            {
                return false;
            }
        }
    }

    fn failed_due_instant(&self) -> Option<Instant> {
        let guard = lock(&self.state);
        let mut earliest: Option<Instant> = None;
        for (_, at) in guard.failed.iter() {
            let instant = failed_due(*at, self.ctx.config.probe_fail_retry);
            earliest = Some(match earliest {
                Some(current) if current <= instant => current,
                _ => instant,
            });
        }
        earliest
    }
}

pub fn walk(root: &MediaRoot, env_rules: &[Rule]) -> Walk {
    let mut state = new_walk_state(env_rules);
    let mut path = PathBuf::new();
    let mut rules = env_rules.to_vec();
    visit_dir(root, &mut state, &mut path, &mut rules, 0);
    state.counts.files = state.files.len();
    state.counts.dirs = state.dirs.len();
    state.counts.unreadable_dirs = state.unreadable_dirs.len();
    Walk {
        files: state.files,
        dirs: state.dirs,
        unreadable_dirs: state.unreadable_dirs,
        counts: state.counts,
    }
}

fn visit_dir(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    path: &mut PathBuf,
    rules: &mut Vec<Rule>,
    depth: usize,
) {
    if depth > MAX_WALK_DEPTH {
        exclude_deep_dir(state, path);
        return;
    }
    let rel = path.to_string_lossy().into_owned();
    let dir_path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path.as_path()
    };
    let metadata = match root.dir().metadata(dir_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            state.counts.scan_errors += 1;
            if error.kind() != std::io::ErrorKind::NotFound {
                note_unreadable(state, &rel);
            }
            return;
        }
    };
    let read_dir = match root.dir().read_dir(dir_path) {
        Ok(read_dir) => read_dir,
        Err(error) => {
            state.counts.scan_errors += 1;
            if error.kind() != std::io::ErrorKind::NotFound {
                note_unreadable(state, &rel);
            }
            return;
        }
    };
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(entry) => {
                state.counts.entries += 1;
                names.push(entry.file_name());
            }
            Err(error) => {
                state.counts.scan_errors += 1;
                if error.kind() != std::io::ErrorKind::NotFound {
                    note_unreadable(state, &rel);
                }
            }
        }
    }
    state.dirs.push(ScannedDir {
        kind: root.kind(),
        rel,
        mtime_ns: mtime_from(&metadata),
    });
    let mut loaded = load_ignore(root, state, path);
    if loaded.unreadable {
        state.counts.excluded_dirs += 1;
        return;
    }
    if loaded.ignore.skip_all && !path.as_os_str().is_empty() {
        state.counts.excluded_dirs += 1;
        return;
    }
    let rules_len = rules.len();
    rules.append(&mut loaded.ignore.rules);
    names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for name_os in names {
        let Ok(name) = name_os.into_string() else {
            state.counts.non_utf8 += 1;
            continue;
        };
        path.push(name.as_str());
        visit_entry(root, state, path, rules, &name, depth);
        path.pop();
    }
    rules.truncate(rules_len);
}

fn visit_entry(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    path: &mut PathBuf,
    rules: &mut Vec<Rule>,
    name: &str,
    depth: usize,
) {
    let metadata = match root.dir().symlink_metadata(path.as_path()) {
        Ok(metadata) => metadata,
        Err(error) => {
            state.counts.scan_errors += 1;
            if error.kind() != std::io::ErrorKind::NotFound {
                let rel = path.to_string_lossy().into_owned();
                note_unreadable(state, &rel);
            }
            return;
        }
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        handle_symlink(root, state, path.as_path(), rules.as_slice(), name);
    } else if file_type.is_dir() {
        let excluded = {
            let Some(parts) = path_part_refs(path.as_path()) else {
                state.counts.non_utf8 += 1;
                return;
            };
            is_excluded(&parts, rules.as_slice(), true, None)
        };
        if excluded {
            state.counts.excluded_dirs += 1;
        } else {
            visit_dir(root, state, path, rules, depth + 1);
        }
    } else if file_type.is_file() {
        if !is_video_name(name) {
            return;
        }
        let size = metadata.len();
        if size < MIN_FILE_SIZE {
            state.counts.too_small += 1;
            return;
        }
        let Some(parts) = path_part_refs(path.as_path()) else {
            state.counts.non_utf8 += 1;
            return;
        };
        if is_excluded(&parts, rules.as_slice(), false, Some(size)) {
            state.counts.excluded_files += 1;
            return;
        }
        state.files.push(WalkedFile {
            rel: path.to_string_lossy().into_owned(),
            size,
            mtime_ns: mtime_from(&metadata),
        });
    }
}

fn exclude_deep_dir(state: &mut WalkState<'_>, path: &Path) {
    state.counts.excluded_dirs += 1;
    if !state.depth_warned {
        warn!(
            "media walk exceeded maximum depth of {MAX_WALK_DEPTH} at {}",
            path.display()
        );
        state.depth_warned = true;
    }
}

fn handle_symlink(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    child_path: &Path,
    active_rules: &[Rule],
    name: &str,
) {
    let Some(resolved_rel) = canonical_relative(root, child_path) else {
        state.counts.symlink_skipped += 1;
        return;
    };
    let Some(resolved_parts) = path_part_refs(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        return;
    };
    let Ok(target_metadata) = root.dir().metadata(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        return;
    };
    if target_metadata.file_type().is_dir() {
        state.counts.symlink_skipped += 1;
        return;
    }
    if !is_video_name(name) || !target_metadata.file_type().is_file() {
        return;
    }
    let size = target_metadata.len();
    if size < MIN_FILE_SIZE {
        state.counts.too_small += 1;
        return;
    }
    let Some(child_parts) = path_part_refs(child_path) else {
        state.counts.non_utf8 += 1;
        return;
    };
    if is_excluded(&child_parts, active_rules, false, Some(size)) {
        state.counts.excluded_files += 1;
        return;
    }
    if target_is_excluded(root, state, &resolved_rel, &resolved_parts, size) {
        state.counts.excluded_files += 1;
        return;
    }
    state.files.push(WalkedFile {
        rel: child_path.to_string_lossy().into_owned(),
        size,
        mtime_ns: mtime_from(&target_metadata),
    });
}

fn canonical_relative(root: &MediaRoot, rel: &Path) -> Option<PathBuf> {
    let resolved = root.dir().canonicalize(rel).ok()?;
    if resolved.is_absolute() {
        let root_path = root.dir().canonicalize(".").ok()?;
        resolved.strip_prefix(root_path).ok().map(Path::to_path_buf)
    } else {
        Some(resolved)
    }
}

fn path_part_refs(path: &Path) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts)
}

fn target_is_excluded(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    resolved: &Path,
    resolved_parts: &[&str],
    size: u64,
) -> bool {
    let mut rules: Vec<Rule> = state.env_rules.to_vec();
    let mut root_load = load_ignore(root, state, Path::new(""));
    if root_load.unreadable {
        return true;
    }
    rules.append(&mut root_load.ignore.rules);
    if is_excluded(resolved_parts, &rules, false, Some(size)) {
        return true;
    }
    let Some(parent) = resolved.parent() else {
        return false;
    };
    let mut ancestor = PathBuf::new();
    for component in parent.components() {
        match component {
            Component::Normal(part) => ancestor.push(part),
            Component::CurDir => {}
            _ => return true,
        }
        let mut loaded = load_ignore(root, state, &ancestor);
        if loaded.unreadable || loaded.ignore.skip_all {
            return true;
        }
        rules.append(&mut loaded.ignore.rules);
        if is_excluded(resolved_parts, &rules, false, Some(size)) {
            return true;
        }
    }
    false
}

fn load_ignore(root: &MediaRoot, state: &mut WalkState<'_>, path: &Path) -> IgnoreLoad {
    let rel = path.to_string_lossy().into_owned();
    if let Some(cached) = state.ignore_cache.get(&rel) {
        return IgnoreLoad {
            ignore: cached.ignore.clone(),
            unreadable: cached.unreadable,
        };
    }
    let (loaded, scanned) = read_ignore(root, path);
    if let Some(scanned) = scanned {
        state.dirs.push(scanned);
    }
    cache_load(state, &rel, loaded)
}

pub(crate) fn read_ignore(
    root: &MediaRoot,
    path: &Path,
) -> (IgnoreLoad, Option<ScannedDir>) {
    let ignore_path = path.join(".kinoignore");
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    let file = match root.dir().open_with(&ignore_path, &options) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let loaded = IgnoreLoad {
                ignore: KinoIgnore::default(),
                unreadable: false,
            };
            return (loaded, None);
        }
        Err(_) => return (unreadable_ignore(&ignore_path), None),
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => return (unreadable_ignore(&ignore_path), None),
    };
    if !metadata.file_type().is_file() {
        return (unreadable_ignore(&ignore_path), None);
    }
    let scanned = ScannedDir {
        kind: root.kind(),
        rel: ignore_path.to_string_lossy().into_owned(),
        mtime_ns: mtime_from(&metadata),
    };
    if metadata.len() > MAX_IGNORE_BYTES {
        return (unreadable_ignore(&ignore_path), Some(scanned));
    }
    let owned = match std::os::fd::AsFd::as_fd(&file).try_clone_to_owned() {
        Ok(owned) => owned,
        Err(_) => return (unreadable_ignore(&ignore_path), Some(scanned)),
    };
    let std_file = File::from(owned);
    let mut bytes: Vec<u8> = Vec::new();
    if std_file
        .take(MAX_IGNORE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return (unreadable_ignore(&ignore_path), Some(scanned));
    }
    let Some(scope) = path_scope(path) else {
        return (unreadable_ignore(&ignore_path), Some(scanned));
    };
    let loaded = IgnoreLoad {
        ignore: parse_kinoignore(&bytes, &scope),
        unreadable: false,
    };
    (loaded, Some(scanned))
}

fn unreadable_ignore(ignore_path: &Path) -> IgnoreLoad {
    warn!(
        "ignoring unusable .kinoignore at {}; hiding its folder",
        ignore_path.display()
    );
    IgnoreLoad {
        ignore: KinoIgnore::unreadable(),
        unreadable: true,
    }
}

fn path_scope(path: &Path) -> Option<Vec<String>> {
    let parts = path_part_refs(path)?;
    Some(parts.iter().map(|part| part.to_lowercase()).collect())
}

fn cache_load(state: &mut WalkState<'_>, rel: &str, loaded: IgnoreLoad) -> IgnoreLoad {
    state.ignore_cache.insert(
        rel.to_owned(),
        IgnoreLoad {
            ignore: loaded.ignore.clone(),
            unreadable: loaded.unreadable,
        },
    );
    loaded
}

fn is_video_name(name: &str) -> bool {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(extension))
}

fn mtime_from(metadata: &cap_std::fs::Metadata) -> i64 {
    metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec())
}

fn sorted_entries(index: &Index) -> Vec<((Kind, Box<str>), Entry)> {
    let mut entries: Vec<((Kind, Box<str>), Entry)> = index
        .iter()
        .map(|(key, entry)| (key.clone(), *entry))
        .collect();
    entries.sort_by(|left, right| {
        kind_rank(left.0.0)
            .cmp(&kind_rank(right.0.0))
            .then_with(|| left.0.1.as_ref().cmp(right.0.1.as_ref()))
    });
    entries
}

fn kind_rank(kind: Kind) -> u8 {
    match kind {
        Kind::Movies => 0,
        Kind::Tv => 1,
    }
}

fn encode_dir_key(kind: Kind, rel: &str) -> String {
    format!("{}\u{0}{rel}", kind.as_str())
}

fn decode_dir_key(key: &str) -> Option<(Kind, String)> {
    let (kind_text, rel) = key.split_once('\u{0}')?;
    Some((Kind::parse(kind_text)?, rel.to_owned()))
}

fn is_under_path(rel: &str, dir_rel: &str) -> bool {
    if dir_rel.is_empty() {
        return true;
    }
    rel == dir_rel || rel.starts_with(&format!("{dir_rel}/"))
}

fn note_unreadable(state: &mut WalkState<'_>, rel: &str) {
    if !state
        .unreadable_dirs
        .iter()
        .any(|candidate| candidate == rel)
    {
        state.unreadable_dirs.push(rel.to_owned());
    }
}

fn new_walk_state(env_rules: &[Rule]) -> WalkState<'_> {
    WalkState {
        env_rules,
        files: Vec::new(),
        dirs: Vec::new(),
        unreadable_dirs: Vec::new(),
        counts: WalkCounts::default(),
        ignore_cache: HashMap::new(),
        depth_warned: false,
    }
}

fn env_path_excluded(env_rules: &[Rule], rel: &str, size: u64) -> bool {
    let Some(parts) = path_part_refs(Path::new(rel)) else {
        return false;
    };
    let mut directories: Vec<&str> = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index + 1 == parts.len() {
            break;
        }
        directories.push(*part);
        if is_excluded(&directories, env_rules, true, None) {
            return true;
        }
    }
    is_excluded(&parts, env_rules, false, Some(size))
}

fn previous_excluded(
    root: &MediaRoot,
    env_rules: &[Rule],
    walk_result: &Walk,
    rel: &str,
    size: u64,
    state: &mut WalkState<'_>,
) -> bool {
    if walk_result
        .unreadable_dirs
        .iter()
        .any(|candidate| candidate.is_empty())
    {
        return env_path_excluded(env_rules, rel, size);
    }
    let Some(parts) = path_part_refs(Path::new(rel)) else {
        return false;
    };
    let mut rules = env_rules.to_vec();
    let mut loaded = load_ignore(root, state, Path::new(""));
    if loaded.unreadable {
        return true;
    }
    rules.append(&mut loaded.ignore.rules);
    let mut directories: Vec<&str> = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index + 1 == parts.len() {
            break;
        }
        directories.push(*part);
        if is_excluded(&directories, &rules, true, None) {
            return true;
        }
        let ancestor = directories.join("/");
        if walk_result
            .unreadable_dirs
            .iter()
            .any(|candidate| candidate == &ancestor)
        {
            return is_excluded(&parts, &rules, false, Some(size));
        }
        let mut loaded = load_ignore(root, state, Path::new(&ancestor));
        if loaded.unreadable || loaded.ignore.skip_all {
            return true;
        }
        rules.append(&mut loaded.ignore.rules);
    }
    is_excluded(&parts, &rules, false, Some(size))
}

fn dir_path(rel: &str) -> &Path {
    if rel.is_empty() {
        Path::new(".")
    } else {
        Path::new(rel)
    }
}

fn parent_path(rel: &str) -> Option<String> {
    Path::new(rel)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
}

fn previous_grace_key(
    root: &MediaRoot,
    env_rules: &[Rule],
    walk_result: &Walk,
    rel: &str,
    size: u64,
    state: &mut WalkState<'_>,
) -> Option<String> {
    if previous_excluded(root, env_rules, walk_result, rel, size, state) {
        return None;
    }
    let mut unreadable: Option<&str> = None;
    for candidate in walk_result.unreadable_dirs.iter() {
        if !is_under_path(rel, candidate) {
            continue;
        }
        let replace = match unreadable {
            Some(current) => candidate.len() > current.len(),
            None => true,
        };
        if replace {
            unreadable = Some(candidate);
        }
    }
    if let Some(candidate) = unreadable {
        return Some(candidate.to_owned());
    }
    let mut current = parent_path(rel);
    loop {
        let current_rel = current?;
        match root.dir().metadata(dir_path(&current_rel)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if current_rel.is_empty() {
                    return None;
                }
                current = parent_path(&current_rel);
                continue;
            }
            Err(_) => return Some(current_rel),
            Ok(metadata) => {
                if !metadata.file_type().is_dir() {
                    return None;
                }
                let visible = walk_result.dirs.iter().any(|dir| dir.rel == current_rel);
                if !visible {
                    return None;
                }
                match root.dir().read_dir(dir_path(&current_rel)) {
                    Ok(mut entries) => match entries.next() {
                        None => return Some(current_rel),
                        Some(Ok(_)) => return None,
                        Some(Err(error)) if error.kind() != std::io::ErrorKind::NotFound => {
                            return Some(current_rel);
                        }
                        Some(Err(_)) => return None,
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if current_rel.is_empty() {
                            return None;
                        }
                        current = parent_path(&current_rel);
                        continue;
                    }
                    Err(_) => return Some(current_rel),
                }
            }
        }
    }
}

fn grace_allows(
    unreadable_since: &mut HashMap<(Kind, String), Instant>,
    active: &mut HashSet<(Kind, String)>,
    kind: Kind,
    rel: &str,
    grace: Duration,
) -> bool {
    if grace.is_zero() {
        return false;
    }
    let key = (kind, rel.to_owned());
    active.insert(key.clone());
    let first = unreadable_since.entry(key).or_insert_with(Instant::now);
    first.elapsed() < grace
}

fn missing_within_grace(
    first_missing: &mut HashMap<Kind, Instant>,
    kind: Kind,
    grace: Duration,
) -> bool {
    if grace.is_zero() {
        return false;
    }
    match first_missing.get(&kind) {
        None => {
            first_missing.insert(kind, Instant::now());
            warn!(
                "media root {} missing or empty; preserving previous catalog for {:?}",
                kind.as_str(),
                grace
            );
            true
        }
        Some(first) => first.elapsed() < grace,
    }
}

fn note_attempt(failed: &mut FailedMap, key: &(Kind, String)) {
    failed.insert(key.clone(), FailedAt::Monotonic(Instant::now()));
}

fn note_probe_failure(summary: &mut ScanSummary, failed: &mut FailedMap, record: &Record) {
    if matches!(&record.probe, ProbeOutcome::Failed { .. }) {
        summary.probe_failures += 1;
        failed.insert(
            (record.kind, record.path.clone()),
            FailedAt::Monotonic(Instant::now()),
        );
    }
}

fn reconcile_failed(failed: &mut FailedMap, plan: &CatalogPlan) {
    let mut active = HashSet::new();
    for record in &plan.records {
        if let ProbeOutcome::Failed { at_unix } = &record.probe {
            let key = (record.kind, record.path.clone());
            active.insert(key.clone());
            failed.entry(key).or_insert(FailedAt::Unix(*at_unix));
        }
    }
    failed.retain(|key, _| active.contains(key));
}

fn failed_due(at: FailedAt, retry: Duration) -> Instant {
    match at {
        FailedAt::Unix(at_unix) => unix_due(at_unix, retry),
        FailedAt::Monotonic(last) => last + retry,
    }
}

fn unix_due(at_unix: u64, retry: Duration) -> Instant {
    let due = UNIX_EPOCH
        .checked_add(Duration::from_secs(at_unix))
        .and_then(|base| base.checked_add(retry));
    match due {
        Some(due) => match due.duration_since(SystemTime::now()) {
            Ok(remaining) => Instant::now() + remaining,
            Err(_) => Instant::now(),
        },
        None => Instant::now(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    fn schedule(now: Instant) -> Schedule {
        Schedule {
            full_pass: now + Duration::from_secs(60),
            mtime_check: now + Duration::from_secs(30),
            failed_probes: Some(now + Duration::from_secs(10)),
            write_retry: None,
            write_delay: None,
        }
    }

    #[test]
    fn next_action_uses_the_earliest_independent_clock() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::RetryFailed, now + Duration::from_secs(10))
        );
        schedule.failed_probes = None;
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::MtimeCheck, now + Duration::from_secs(30))
        );
        schedule.mtime_check = now + Duration::from_secs(90);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::FullPass, now + Duration::from_secs(60))
        );
    }

    #[test]
    fn write_retry_defers_writes_but_not_mtime_checks() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        schedule.full_pass = now;
        schedule.failed_probes = Some(now);
        schedule.write_retry = Some((ScanAction::FullPass, now + Duration::from_secs(60)));
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::MtimeCheck, now + Duration::from_secs(30))
        );
        schedule.mtime_check = now + Duration::from_secs(120);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::FullPass, now + Duration::from_secs(60))
        );
    }

    #[test]
    fn action_wait_has_a_one_second_floor() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        schedule.failed_probes = Some(now);
        assert_eq!(
            action_wait(&schedule, now),
            (ScanAction::RetryFailed, MIN_ACTION_WAIT)
        );
    }

    #[test]
    fn write_backoff_doubles_caps_and_resets() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        let maximum = Duration::from_secs(150);
        schedule.write_failed(ScanAction::FullPass, now, maximum);
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(60)))
        );
        schedule.write_failed(ScanAction::FullPass, now + Duration::from_secs(60), maximum);
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(180)))
        );
        schedule.write_failed(
            ScanAction::FullPass,
            now + Duration::from_secs(180),
            maximum,
        );
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(330)))
        );
        schedule.write_succeeded();
        assert_eq!(schedule.write_retry, None);
        assert_eq!(schedule.write_delay, None);
    }
}
