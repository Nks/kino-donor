use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::fs::{MetadataExt, OpenOptions, OpenOptionsExt};
use log::warn;

use crate::catalog::ignore::{KinoIgnore, Rule, is_excluded, parse_env, parse_kinoignore};
use crate::catalog::index::{Entry, Index, SharedIndex};
use crate::catalog::state::{CatalogWriter, Record, StateDir};
use crate::config::Config;
use crate::fsroot::{MediaRoot, Roots};
use crate::shutdown::Stop;
use crate::types::{Kind, ProbeOutcome, ProviderIds};

const MIN_FILE_SIZE: u64 = 1_048_576;
const MAX_IGNORE_BYTES: u64 = 256 * 1024;
const MAX_WALK_DEPTH: usize = 64;
const VIDEO_EXTENSIONS: [&str; 7] = ["mkv", "mp4", "m4v", "avi", "ts", "webm", "mov"];
const MISSING_RETRY_SEC: u64 = 60;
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

#[derive(Debug, Default)]
struct ScannerState {
    saved_dirs: HashMap<String, i64>,
    failed: HashMap<(Kind, String), u64>,
    first_missing: HashMap<Kind, Instant>,
    unreadable_since: HashMap<(Kind, String), Instant>,
}

pub struct Scanner {
    ctx: ScanCtx,
    state: Mutex<ScannerState>,
}

pub(crate) struct IgnoreLoad {
    pub(crate) ignore: KinoIgnore,
    pub(crate) unreadable: bool,
}

pub type OnExcluded<'a> = dyn FnMut(&Path, &'static str) + 'a;

struct WalkState<'a> {
    env_rules: &'a [Rule],
    on_excluded: Option<&'a mut OnExcluded<'a>>,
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
                                state.failed.insert((*kind, rel.to_string()), at_unix);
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
        }
    }

    pub fn scan_once(&self) -> ScanSummary {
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
                            if let ProbeOutcome::Failed { at_unix } = record.probe {
                                guard.failed.insert((*kind, rel.to_string()), at_unix);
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
        let mut writer = match self.ctx.state.writer() {
            Ok(writer) => writer,
            Err(_) => {
                summary.scan_errors += 1;
                return summary;
            }
        };
        let journal = self
            .ctx
            .state
            .journal(self.ctx.config.probe_cache_flush_every)
            .ok();
        let (saved_snapshot, first_missing_snapshot, unreadable_snapshot) = {
            let guard = lock(&self.state);
            (
                guard.saved_dirs.clone(),
                guard.first_missing.clone(),
                guard.unreadable_since.clone(),
            )
        };
        let mut saved_dirs = saved_snapshot.clone();
        let mut first_missing = first_missing_snapshot;
        let mut unreadable_since = unreadable_snapshot;
        let mut new_failed: HashMap<(Kind, String), u64> = HashMap::new();
        let mut aborted = false;
        let mut catalog_changed = false;
        let mut active_unreadable = HashSet::new();

        'kinds: for kind in Kind::ALL {
            if self.ctx.stop.is_set() {
                aborted = true;
                break;
            }
            let Some(root) = self.ctx.roots.get(kind) else {
                let prefix = format!("{}\u{0}", kind.as_str());
                saved_dirs.retain(|key, _| !key.starts_with(prefix.as_str()));
                if previous_index
                    .iter()
                    .any(|((entry_kind, _), _)| *entry_kind == kind)
                {
                    catalog_changed = true;
                }
                let kept = self.preserve_missing_root(
                    &mut writer,
                    &previous_index,
                    kind,
                    &mut first_missing,
                    &mut summary,
                    &mut new_failed,
                );
                if kept {
                    summary.roots_failed.push(kind);
                }
                continue;
            };
            match root.dir().metadata(".") {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    summary.scan_errors += 1;
                    let prefix = format!("{}\u{0}", kind.as_str());
                    saved_dirs.retain(|key, _| !key.starts_with(prefix.as_str()));
                    if previous_index
                        .iter()
                        .any(|((entry_kind, _), _)| *entry_kind == kind)
                    {
                        catalog_changed = true;
                    }
                    let kept = self.preserve_missing_root(
                        &mut writer,
                        &previous_index,
                        kind,
                        &mut first_missing,
                        &mut summary,
                        &mut new_failed,
                    );
                    if kept {
                        summary.roots_failed.push(kind);
                    }
                    continue;
                }
                Err(_) => {}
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
            for unreadable_rel in walk_result.unreadable_dirs.iter() {
                if let Some(old) = saved_snapshot.get(&encode_dir_key(kind, unreadable_rel)) {
                    saved_dirs.insert(encode_dir_key(kind, unreadable_rel), *old);
                }
            }
            let mut exclusion_state = new_walk_state(&env_rules);
            let mut kept = false;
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
                catalog_changed = true;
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
                if !grace_allows(
                    &mut unreadable_since,
                    &mut active_unreadable,
                    kind,
                    &grace_rel,
                    self.ctx.config.root_missing_grace,
                ) {
                    continue;
                }
                if let Some(record) = self.push_previous(&mut writer, *entry) {
                    summary.preserved += 1;
                    note_failed(&mut new_failed, &record);
                    kept = true;
                }
            }
            if kept {
                summary.roots_failed.push(kind);
            }
            for walked_file in walk_result.files.iter() {
                if self.ctx.stop.is_set() {
                    aborted = true;
                    break 'kinds;
                }
                summary.found += 1;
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
                    let unchanged = previous_index
                        .get(kind, &walked_file.rel)
                        .and_then(|entry| self.ctx.state.read_record(entry.offset).ok())
                        .is_some_and(|old| old.eq(&record));
                    if writer.push(&record).is_ok() {
                        summary.reused_from_journal += 1;
                        if !unchanged {
                            catalog_changed = true;
                        }
                        note_failure(&mut summary, &mut new_failed, &record);
                    } else {
                        catalog_changed = true;
                        summary.scan_errors += 1;
                    }
                    continue;
                }
                let mut reused = false;
                if let Some(entry) = previous_index.get(kind, &walked_file.rel) {
                    if entry.size == walked_file.size && entry.mtime_ns == walked_file.mtime_ns {
                        if let Ok(old) = self.ctx.state.read_record(entry.offset) {
                            if old.size == walked_file.size && old.mtime_ns == walked_file.mtime_ns
                            {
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
                                let unchanged = old.eq(&record);
                                if writer.push(&record).is_ok() {
                                    summary.reused += 1;
                                    if !unchanged {
                                        catalog_changed = true;
                                    }
                                    note_failure(&mut summary, &mut new_failed, &record);
                                    reused = true;
                                } else {
                                    catalog_changed = true;
                                }
                            }
                        }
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
                        if previous_index.get(kind, &walked_file.rel).is_some() {
                            catalog_changed = true;
                        }
                        summary.scan_errors += 1;
                    }
                    ProbeAttempt::Probed(probe, size, mtime_ns) => {
                        catalog_changed = true;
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
                        if let Some(journal_handle) = journal.as_ref() {
                            if journal_handle.append(&record).is_err() {
                                warn!("failed to journal probe result");
                            }
                        }
                        if writer.push(&record).is_ok() {
                            note_failure(&mut summary, &mut new_failed, &record);
                        } else {
                            summary.scan_errors += 1;
                        }
                    }
                }
            }
        }
        if aborted || self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        unreadable_since.retain(|key, _| active_unreadable.contains(key));
        if !catalog_changed && had_catalog {
            summary.items = previous_index.len();
            if saved_dirs != saved_snapshot {
                let _ = self.ctx.state.save_dirs(&saved_dirs);
            }
            {
                let mut guard = lock(&self.state);
                guard.saved_dirs = saved_dirs;
                guard.failed = new_failed;
                guard.first_missing = first_missing;
                guard.unreadable_since = unreadable_since;
            }
            if let Some(journal_handle) = journal.as_ref() {
                let _ = journal_handle.clear();
            }
            return summary;
        }
        let (finished_index, _publish) = match writer.finish() {
            Ok(finished) => finished,
            Err(_) => {
                summary.scan_errors += 1;
                return summary;
            }
        };
        summary.items = finished_index.len();
        summary.published = true;
        self.ctx.index.store(finished_index);
        if saved_dirs != saved_snapshot {
            let _ = self.ctx.state.save_dirs(&saved_dirs);
        }
        {
            let mut guard = lock(&self.state);
            guard.saved_dirs = saved_dirs;
            guard.failed = new_failed;
            guard.first_missing = first_missing;
            guard.unreadable_since = unreadable_since;
        }
        if let Some(journal_handle) = journal.as_ref() {
            let _ = journal_handle.clear();
        }
        (self.ctx.on_published)();
        summary
    }

    pub fn retry_failed_probes(&self) -> ScanSummary {
        let mut summary = ScanSummary::default();
        if self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        let previous_index = self.ctx.index.load();
        if previous_index.is_empty() {
            return summary;
        }
        let due: HashSet<(Kind, String)> = {
            let guard = lock(&self.state);
            guard
                .failed
                .iter()
                .filter(|(_, at_unix)| {
                    let due_at = match UNIX_EPOCH
                        .checked_add(Duration::from_secs(**at_unix))
                        .and_then(|base| base.checked_add(self.ctx.config.probe_fail_retry))
                    {
                        Some(value) => value,
                        None => return true,
                    };
                    due_at <= SystemTime::now()
                })
                .map(|(key, _)| (key.0, key.1.clone()))
                .collect()
        };
        if due.is_empty() {
            return summary;
        }
        (self.ctx.begin_pass)();
        let mut writer = match self.ctx.state.writer() {
            Ok(writer) => writer,
            Err(_) => {
                summary.scan_errors += 1;
                return summary;
            }
        };
        let journal = self
            .ctx
            .state
            .journal(self.ctx.config.probe_cache_flush_every)
            .ok();
        let mut new_failed: HashMap<(Kind, String), u64> = HashMap::new();
        let mut aborted = false;
        for ((kind, rel), entry) in sorted_entries(&previous_index) {
            if self.ctx.stop.is_set() {
                aborted = true;
                break;
            }
            if !due.contains(&(kind, rel.to_string())) {
                if let Some(record) = self.push_previous(&mut writer, entry) {
                    summary.reused += 1;
                    note_failed(&mut new_failed, &record);
                } else {
                    summary.scan_errors += 1;
                }
                continue;
            }
            summary.found += 1;
            let Some(root) = self.ctx.roots.get(kind) else {
                if let Some(record) = self.push_previous(&mut writer, entry) {
                    summary.preserved += 1;
                    note_failed(&mut new_failed, &record);
                } else {
                    summary.scan_errors += 1;
                }
                continue;
            };
            match self.probe_file(root.as_ref(), rel.as_ref()) {
                ProbeAttempt::Aborted => {
                    aborted = true;
                    break;
                }
                ProbeAttempt::OpenError => {
                    if let Some(record) = self.push_previous(&mut writer, entry) {
                        summary.preserved += 1;
                        note_failed(&mut new_failed, &record);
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
                    if let Some(journal_handle) = journal.as_ref() {
                        if journal_handle.append(&record).is_err() {
                            warn!("failed to journal probe result");
                        }
                    }
                    if writer.push(&record).is_ok() {
                        note_failure(&mut summary, &mut new_failed, &record);
                    } else {
                        summary.scan_errors += 1;
                    }
                }
            }
        }
        if aborted || self.ctx.stop.is_set() {
            summary.aborted = true;
            return summary;
        }
        let (finished_index, _publish) = match writer.finish() {
            Ok(finished) => finished,
            Err(_) => {
                summary.scan_errors += 1;
                return summary;
            }
        };
        summary.items = finished_index.len();
        summary.published = true;
        self.ctx.index.store(finished_index);
        {
            let mut guard = lock(&self.state);
            guard.failed = new_failed;
        }
        if let Some(journal_handle) = journal {
            let _ = journal_handle.clear();
        }
        (self.ctx.on_published)();
        summary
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
                _ => return true,
            }
        }
        false
    }

    pub fn run(&self) {
        loop {
            if self.ctx.stop.is_set() {
                return;
            }
            let summary = self.scan_once();
            if self.ctx.stop.is_set() || summary.aborted {
                return;
            }
            let next_full = Instant::now()
                + if !summary.roots_failed.is_empty() {
                    Duration::from_secs(MISSING_RETRY_SEC).min(self.ctx.config.mtime_check_interval)
                } else if summary.probe_failures > 0 {
                    self.ctx
                        .config
                        .rescan_interval
                        .min(self.ctx.config.probe_fail_retry + Duration::from_secs(5))
                } else {
                    self.ctx.config.rescan_interval
                };
            let mut next_mtime = Instant::now() + self.ctx.config.mtime_check_interval;
            loop {
                if self.ctx.stop.is_set() {
                    return;
                }
                let mut earliest = next_full.min(next_mtime);
                if let Some(due) = self.failed_due_instant() {
                    if due < earliest {
                        earliest = due;
                    }
                }
                let wait_duration = earliest.saturating_duration_since(Instant::now());
                if self.ctx.stop.wait(wait_duration) {
                    return;
                }
                if Instant::now() >= next_mtime {
                    if self.mtime_changed() {
                        break;
                    }
                    next_mtime = Instant::now() + self.ctx.config.mtime_check_interval;
                }
                if let Some(due) = self.failed_due_instant() {
                    if Instant::now() >= due {
                        let retry = self.retry_failed_probes();
                        if self.ctx.stop.is_set() || retry.aborted {
                            return;
                        }
                        if !retry.published && retry.scan_errors > 0 {
                            break;
                        }
                        if retry.published {
                            next_mtime = Instant::now() + self.ctx.config.mtime_check_interval;
                        }
                        continue;
                    }
                }
                if Instant::now() >= next_full {
                    break;
                }
            }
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
        writer: &mut CatalogWriter,
        previous_index: &Index,
        kind: Kind,
        first_missing: &mut HashMap<Kind, Instant>,
        summary: &mut ScanSummary,
        new_failed: &mut HashMap<(Kind, String), u64>,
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
            if let Some(record) = self.push_previous(writer, *entry) {
                summary.preserved += 1;
                note_failed(new_failed, &record);
                kept = true;
            }
        }
        kept
    }

    fn push_previous(&self, writer: &mut CatalogWriter, entry: Entry) -> Option<Record> {
        let record = self.ctx.state.read_record(entry.offset).ok()?;
        if record.size != entry.size || record.mtime_ns != entry.mtime_ns {
            return None;
        }
        writer.push(&record).ok()?;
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
        for (_, at_unix) in guard.failed.iter() {
            let due_at = UNIX_EPOCH
                .checked_add(Duration::from_secs(*at_unix))
                .and_then(|base| base.checked_add(self.ctx.config.probe_fail_retry))?;
            match due_at.duration_since(SystemTime::now()) {
                Ok(remaining) => {
                    let instant = Instant::now() + remaining;
                    earliest = Some(match earliest {
                        Some(current) if current <= instant => current,
                        _ => instant,
                    });
                }
                Err(_) => return Some(Instant::now()),
            }
        }
        earliest
    }
}

pub fn walk(root: &MediaRoot, env_rules: &[Rule]) -> Walk {
    walk_state(root, new_walk_state(env_rules))
}

pub fn walk_explained<'a>(
    root: &MediaRoot,
    env_rules: &'a [Rule],
    on_excluded: &'a mut OnExcluded<'a>,
) -> Walk {
    let mut state = new_walk_state(env_rules);
    state.on_excluded = Some(on_excluded);
    walk_state(root, state)
}

fn walk_state(root: &MediaRoot, mut state: WalkState<'_>) -> Walk {
    let mut path = PathBuf::new();
    let mut rules = state.env_rules.to_vec();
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
            state.exclude_dir(path, "cannot be read");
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
            state.exclude_dir(path, "cannot be read");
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
                state.exclude_dir(path, "cannot be read completely");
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
        state.exclude_dir(path, "unusable .kinoignore");
        return;
    }
    if loaded.ignore.skip_all && !path.as_os_str().is_empty() {
        state.counts.excluded_dirs += 1;
        state.exclude_dir(path, ".kinoignore");
        return;
    }
    let rules_len = rules.len();
    rules.append(&mut loaded.ignore.rules);
    names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for name_os in names {
        let name = match name_os.into_string() {
            Ok(name) => name,
            Err(name) => {
                state.counts.non_utf8 += 1;
                state.exclude(&path.join(name), "name is not UTF-8");
                continue;
            }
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
            state.exclude(path, "cannot be read");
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
            state.exclude_by_rule(path, true, None);
        } else {
            visit_dir(root, state, path, rules, depth + 1);
        }
    } else if file_type.is_file() {
        if !is_video_name(name) {
            state.exclude(path, "not a video file");
            return;
        }
        let size = metadata.len();
        if size < MIN_FILE_SIZE {
            state.counts.too_small += 1;
            state.exclude(path, "smaller than 1 MiB");
            return;
        }
        let Some(parts) = path_part_refs(path.as_path()) else {
            state.counts.non_utf8 += 1;
            return;
        };
        if is_excluded(&parts, rules.as_slice(), false, Some(size)) {
            state.counts.excluded_files += 1;
            state.exclude_by_rule(path, false, Some(size));
            return;
        }
        state.files.push(WalkedFile {
            rel: path.to_string_lossy().into_owned(),
            size,
            mtime_ns: mtime_from(&metadata),
        });
    } else {
        state.exclude(path, "not a regular file");
    }
}

fn exclude_deep_dir(state: &mut WalkState<'_>, path: &Path) {
    state.counts.excluded_dirs += 1;
    state.exclude_dir(path, "too many nested folders");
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
        state.exclude(child_path, "link is broken, absolute or leaves the library");
        return;
    };
    let Some(resolved_parts) = path_part_refs(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        state.exclude(child_path, "link to a name that is not UTF-8");
        return;
    };
    let Ok(target_metadata) = root.dir().metadata(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        state.exclude(child_path, "cannot be read");
        return;
    };
    if target_metadata.file_type().is_dir() {
        state.counts.symlink_skipped += 1;
        state.exclude(child_path, "link to a folder");
        return;
    }
    if !is_video_name(name) || !target_metadata.file_type().is_file() {
        state.exclude(child_path, "not a video file");
        return;
    }
    let size = target_metadata.len();
    if size < MIN_FILE_SIZE {
        state.counts.too_small += 1;
        state.exclude(child_path, "smaller than 1 MiB");
        return;
    }
    let Some(child_parts) = path_part_refs(child_path) else {
        state.counts.non_utf8 += 1;
        return;
    };
    if is_excluded(&child_parts, active_rules, false, Some(size)) {
        state.counts.excluded_files += 1;
        state.exclude_by_rule(child_path, false, Some(size));
        return;
    }
    if target_is_excluded(root, state, &resolved_rel, &resolved_parts, size) {
        state.counts.excluded_files += 1;
        state.exclude(child_path, "link to an excluded file");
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

impl WalkState<'_> {
    fn exclude(&mut self, path: &Path, reason: &'static str) {
        if let Some(on_excluded) = self.on_excluded.as_mut() {
            on_excluded(path, reason);
        }
    }

    fn exclude_dir(&mut self, path: &Path, reason: &'static str) {
        self.exclude(&path.join(""), reason);
    }

    fn exclude_by_rule(&mut self, path: &Path, is_dir: bool, size: Option<u64>) {
        if self.on_excluded.is_none() {
            return;
        }
        let parts = path_part_refs(path).unwrap_or_default();
        let reason = if is_excluded(&parts, &[], is_dir, size) {
            "hidden, sample, extras or system name"
        } else if is_excluded(&parts, self.env_rules, is_dir, size) {
            "EXCLUDE_DIRS"
        } else {
            ".kinoignore"
        };
        if is_dir {
            self.exclude_dir(path, reason);
        } else {
            self.exclude(path, reason);
        }
    }
}

fn new_walk_state(env_rules: &[Rule]) -> WalkState<'_> {
    WalkState {
        env_rules,
        on_excluded: None,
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

fn note_failed(failed: &mut HashMap<(Kind, String), u64>, record: &Record) {
    if let ProbeOutcome::Failed { at_unix } = record.probe {
        failed.insert((record.kind, record.path.clone()), at_unix);
    }
}

fn note_failure(
    summary: &mut ScanSummary,
    failed: &mut HashMap<(Kind, String), u64>,
    record: &Record,
) {
    if matches!(record.probe, ProbeOutcome::Failed { .. }) {
        summary.probe_failures += 1;
    }
    note_failed(failed, record);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
