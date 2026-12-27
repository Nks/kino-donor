use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_std::fs::{MetadataExt, OpenOptions, OpenOptionsExt};
use log::{info, warn};

use crate::catalog::ids::merge::merge;
use crate::catalog::ids::watch::DatabaseWatch;
use crate::catalog::ignore::{
    KinoIgnore, PathCheck, Rule, UnmatchedRules, is_excluded, parse_env, parse_kinoignore,
};
use crate::catalog::index::{Entry, Index, SharedIndex};
use crate::catalog::state::{CatalogWriter, Journal, JournalMap, Record, StateDir};
use crate::config::Config;
use crate::fsroot::{FsError, MediaRoot, Roots};
use crate::shutdown::Stop;
use crate::types::{Kind, ProbeOutcome, ProviderIds, VIDEO_EXTENSIONS};

const MIN_FILE_SIZE: u64 = 1_048_576;
const MAX_IGNORE_BYTES: u64 = 256 * 1024;
const MAX_WALK_DEPTH: usize = 64;
const WRITE_RETRY_BASE_SEC: u64 = 60;
const WRITE_RETRY_MAX_SEC: u64 = 120;
const MIN_ACTION_WAIT: Duration = Duration::from_secs(1);
pub const TRIGGER_DISTANCE: Duration = Duration::from_secs(300);
pub const RETRY_PASS: Duration = Duration::from_secs(60);
const PROBE_RETRY_MAX: Duration = Duration::from_secs(86_400);
const COPY_WATCH: Duration = Duration::from_secs(3_600);
const MAX_RECENT: usize = 1_000;
const LOOKS_PER_TRIGGER: u32 = 10;
const YIELD_MAX_SEC: u64 = 30;
const YIELD_POLL_MS: u64 = 100;
const UNREADABLE_MTIME: i64 = i64::MIN;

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
    pub unreadable_dirs: HashSet<String>,
    pub vanished: HashSet<String>,
    pub recent: Vec<(String, i64)>,
    pub counts: WalkCounts,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PassEnd {
    #[default]
    NothingToDo,
    Aborted,
    NoLibrary,
    NotSaved,
    Done {
        published: bool,
        changed_meanwhile: bool,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanSummary {
    pub end: PassEnd,
    pub found: usize,
    pub items: usize,
    pub probed: usize,
    pub reused: usize,
    pub reused_from_journal: usize,
    pub preserved: usize,
    pub probe_failures: usize,
    pub scan_errors: usize,
    pub dirs: usize,
    pub excluded_dirs: usize,
    pub ids_matched: usize,
    pub roots_failed: Vec<Kind>,
    pub unread_databases: Vec<&'static str>,
}

impl ScanSummary {
    pub fn completed(&self) -> bool {
        matches!(self.end, PassEnd::Done { .. })
    }

    pub fn published(&self) -> bool {
        matches!(self.end, PassEnd::Done { published, .. } if published)
    }

    pub fn aborted(&self) -> bool {
        self.end == PassEnd::Aborted
    }

    pub fn changed_meanwhile(&self) -> bool {
        matches!(self.end, PassEnd::Done { changed_meanwhile, .. } if changed_meanwhile)
    }

    fn ended(mut self, end: PassEnd) -> Self {
        self.end = end;
        self
    }
}

#[derive(Debug, Default)]
pub struct FilmNumbers {
    pub ids: ProviderIds,
    pub unread_databases: Vec<&'static str>,
}

pub type ProviderIdsFn = Box<dyn Fn(&MediaRoot, &str, u64) -> FilmNumbers + Send + Sync>;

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
    pub end_pass: Box<dyn Fn(bool) + Send + Sync>,
    pub trigger_distance: Duration,
    pub retry_pass: Duration,
}

type FailedMap = HashMap<(Kind, String), FailedFilm>;

#[derive(Debug, Clone, Copy)]
struct FailedFilm {
    at: Instant,
    wait: Duration,
}

impl FailedFilm {
    fn due(&self) -> Instant {
        self.at + self.wait
    }
}

#[derive(Debug)]
struct RecentFilm {
    scanned: i64,
    seen: i64,
}

#[derive(Debug, Default)]
struct ScannerState {
    saved_dirs: HashMap<String, i64>,
    recent: HashMap<(Kind, String), RecentFilm>,
    failed: FailedMap,
    first_missing: HashMap<Kind, Instant>,
    read_kinds: HashSet<Kind>,
    completed: bool,
}

pub struct Scanner {
    ctx: ScanCtx,
    state: Mutex<ScannerState>,
    databases: Mutex<DatabaseWatch>,
    look_wanted: AtomicBool,
}

#[derive(Clone)]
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
    unreadable_dirs: HashSet<String>,
    vanished: HashSet<String>,
    recent: Vec<(String, i64)>,
    unreadable_parents: HashSet<String>,
    counts: WalkCounts,
    ignore_cache: HashMap<String, IgnoreLoad>,
    depth_warned: bool,
}

#[derive(Default)]
struct Pass {
    journal_map: JournalMap,
    journal: Option<Journal>,
    journal_warned: bool,
    set_aside: JournalMap,
    set_aside_grew: bool,
    failed: FailedMap,
    failed_now: Vec<((Kind, String), Duration)>,
    failed_before: Vec<(Kind, String)>,
    last_failed_before: Option<Instant>,
    unopened: Vec<(Kind, String, Entry)>,
    losing: HashSet<Kind>,
    summary: ScanSummary,
}

impl Pass {
    fn set_aside_journaled(&mut self, kind: Kind) {
        self.set_aside
            .extend(self.journal_map.extract_if(|(journaled, _, _, _), probe| {
                *journaled == kind && matches!(probe, ProbeOutcome::Ok(_))
            }));
    }

    fn journal_failed(&mut self, error: &std::io::Error) {
        if !self.journal_warned {
            warn!("cannot save probe results: {error}");
            self.journal_warned = true;
        }
    }

    fn take_failed(&mut self, first_wait: Duration) -> FailedMap {
        let now = Instant::now();
        let before = FailedFilm {
            at: self.last_failed_before.unwrap_or(now),
            wait: first_wait,
        };
        let mut failed = std::mem::take(&mut self.failed);
        failed.extend(self.failed_before.drain(..).map(|key| (key, before)));
        let failed_now = self.failed_now.drain(..);
        failed.extend(failed_now.map(|(key, wait)| (key, FailedFilm { at: now, wait })));
        failed
    }
}

enum Retried {
    LeaveOut,
    Put(Record),
}

enum Checked {
    Aborted,
    Unopened(String),
    Record(Record),
}

enum LateState {
    Unchanged,
    Present,
    Hidden,
    Gone,
    Refused,
    Failed,
}

struct LateCheck<'a> {
    root: Option<Arc<MediaRoot>>,
    walk: WalkState<'a>,
    listed_dirs: HashSet<PathBuf>,
    unreadable_dirs: HashSet<String>,
}

impl<'a> LateCheck<'a> {
    fn new(root: Option<Arc<MediaRoot>>, env_rules: &'a [Rule]) -> Self {
        Self {
            root,
            walk: new_walk_state(env_rules),
            listed_dirs: HashSet::new(),
            unreadable_dirs: HashSet::new(),
        }
    }

    fn film(&mut self, rel: &str, size: u64) -> LateState {
        if self.hides(rel, size) {
            return LateState::Hidden;
        }
        let Some(root) = self.root.as_ref() else {
            return LateState::Failed;
        };
        let path = Path::new(rel);
        match canonical_relative(root, path) {
            Some(resolved) => {
                if resolved != path
                    && resolved
                        .to_str()
                        .is_some_and(|resolved| self.hides(resolved, size))
                {
                    return LateState::Hidden;
                }
                LateState::Present
            }
            None => match root.dir().metadata(path).map_err(|error| error.kind()) {
                Err(std::io::ErrorKind::NotFound) => LateState::Gone,
                Ok(_) | Err(std::io::ErrorKind::PermissionDenied) => LateState::Refused,
                Err(_) => LateState::Failed,
            },
        }
    }

    fn missed_film(&mut self, rel: &str, entry: &Entry) -> LateState {
        let state = self.film(rel, entry.size);
        let (LateState::Present, Some(root)) = (&state, self.root.as_deref()) else {
            return state;
        };
        let folder = Path::new(rel).parent().unwrap_or(Path::new(""));
        let unlisted = folder
            .ancestors()
            .filter(|dir| {
                dir.to_str()
                    .is_some_and(|dir| self.unreadable_dirs.contains(dir))
            })
            .find_map(|dir| list_error(root, dir));
        match unlisted {
            Some(std::io::ErrorKind::PermissionDenied) => return LateState::Refused,
            Some(_) => return LateState::Failed,
            None => {}
        }
        let in_place = folder.as_os_str().is_empty()
            || canonical_relative(root, folder).is_some_and(|resolved| resolved == folder);
        match root.open_file(rel) {
            Ok(opened)
                if in_place && (opened.size, opened.mtime_ns) == (entry.size, entry.mtime_ns) =>
            {
                LateState::Unchanged
            }
            Ok(_) | Err(FsError::NotFound | FsError::NotAllowed) => LateState::Present,
            Err(_) => LateState::Failed,
        }
    }

    fn hides(&mut self, rel: &str, size: u64) -> bool {
        for dir in Path::new(rel).ancestors().skip(1) {
            if self.listed_dirs.contains(dir) {
                break;
            }
            self.listed_dirs.insert(dir.to_owned());
            if !self.root.as_ref().is_some_and(|root| can_list(root, dir)) {
                self.unreadable_dirs
                    .insert(dir.to_string_lossy().into_owned());
            }
        }
        let readable = self
            .root
            .as_deref()
            .filter(|_| !self.unreadable_dirs.contains(""));
        kept_path_excluded(readable, &mut self.walk, &self.unreadable_dirs, rel, size)
    }
}

struct CatalogPlan<'a> {
    state: &'a StateDir,
    unwritten: Vec<u64>,
    writer: std::io::Result<CatalogWriter>,
    changed: bool,
    items: usize,
}

impl<'a> CatalogPlan<'a> {
    fn new(state: &'a StateDir) -> Self {
        Self {
            state,
            unwritten: Vec::new(),
            writer: Err(std::io::Error::other("nothing written")),
            changed: false,
            items: 0,
        }
    }

    fn keep(&mut self, offset: u64) {
        self.items = self.items.saturating_add(1);
        if self.changed {
            self.copy(offset);
        } else {
            self.unwritten.push(offset);
        }
    }

    fn put(&mut self, record: &Record) {
        self.items = self.items.saturating_add(1);
        self.start_writing();
        self.write(record);
    }

    fn start_writing(&mut self) {
        if self.changed {
            return;
        }
        self.changed = true;
        self.writer = self.state.writer();
        for offset in std::mem::take(&mut self.unwritten) {
            self.copy(offset);
        }
    }

    fn copy(&mut self, offset: u64) {
        match self.state.read_record(offset) {
            Ok(record) => self.write(&record),
            Err(error) => warn!("leaving out a saved record that cannot be read: {error}"),
        }
    }

    fn write(&mut self, record: &Record) {
        if let Ok(writer) = self.writer.as_mut()
            && let Err(error) = writer.push(record)
        {
            self.writer = Err(error);
        }
    }

    fn visit(&self, previous: &Index, mut visit: impl FnMut(Kind, &str, u64)) {
        if self.changed {
            if let Ok(writer) = self.writer.as_ref() {
                for ((kind, rel), entry) in writer.index().iter() {
                    visit(*kind, rel, entry.size);
                }
            }
            return;
        }
        let planned: HashSet<u64> = self.unwritten.iter().copied().collect();
        for ((kind, rel), entry) in previous.iter() {
            if planned.contains(&entry.offset) {
                visit(*kind, rel, entry.size);
            }
        }
    }

    fn leave_out(&mut self, previous: &Index, films: &HashSet<(Kind, String)>) {
        if self.changed {
            let nothing = Err(std::io::Error::other("nothing written"));
            self.writer = std::mem::replace(&mut self.writer, nothing)
                .and_then(|writer| writer.without(films));
            self.items = self.items.saturating_sub(films.len());
        } else {
            let offsets: HashSet<u64> = films
                .iter()
                .filter_map(|(kind, rel)| previous.get(*kind, rel))
                .map(|entry| entry.offset)
                .collect();
            self.unwritten.retain(|offset| !offsets.contains(offset));
            self.items = self.unwritten.len();
        }
    }

    fn finish(mut self, previous_len: usize, had_catalog: bool) -> std::io::Result<Option<Index>> {
        if !self.changed && self.items == previous_len && had_catalog && self.state.has_list() {
            return Ok(None);
        }
        self.start_writing();
        let (index, _) = self.writer?.finish()?;
        Ok(Some(index))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanAction {
    FullPass,
    MtimeCheck,
    LibraryCheck,
    DatabaseCheck,
    CopyCheck,
    Look,
    RetryFailed,
}

#[derive(Clone, Copy, Debug)]
struct Schedule {
    full_pass: Instant,
    mtime_check: Instant,
    library_check: Option<Instant>,
    database_check: Option<Instant>,
    look: Option<Instant>,
    look_from: Instant,
    copy_check: Option<Instant>,
    numbers_wait: Option<Duration>,
    quiet_until: Instant,
    failed_probes: Option<Instant>,
    write_retry: Option<(ScanAction, Instant)>,
    write_delay: Option<Duration>,
    write_base: Duration,
}

impl Schedule {
    fn write_failed(&mut self, action: ScanAction, at: Instant, maximum: Duration) {
        let delay = match self.write_delay {
            Some(current) => current.saturating_mul(2),
            None => self.write_base,
        }
        .min(maximum);
        self.write_delay = Some(delay);
        self.write_retry = Some((action, at + delay));
    }

    fn write_succeeded(&mut self) {
        self.write_retry = None;
        self.write_delay = None;
    }

    fn library_missing(&mut self, now: Instant, grace_end: Option<Instant>) {
        self.library_check = Some(now + self.write_base);
        self.full_pass = grace_end.map_or(self.full_pass, |end| self.full_pass.min(end));
    }

    fn trigger(&mut self, found: &str, now: Instant) {
        let at = self.quiet_until.max(now);
        if at < self.full_pass {
            info!("{found}; scanning in {} s", (at - now).as_secs());
            self.full_pass = at;
        }
    }
}

fn is_unchanged(old: Option<&Record>, new: &Record) -> bool {
    let Some(old) = old else {
        return false;
    };
    let same_probe = match (&old.probe, &new.probe) {
        (ProbeOutcome::Ok(old), ProbeOutcome::Ok(new)) => old == new,
        (ProbeOutcome::Failed { .. }, ProbeOutcome::Failed { .. }) => true,
        _ => false,
    };
    same_probe
        && old.kind == new.kind
        && old.path == new.path
        && old.size == new.size
        && old.mtime_ns == new.mtime_ns
        && old.ids == new.ids
}

fn log_early_rescan() {
    info!("Detected directory mtime change; scheduling early catalog rescan");
}

fn action_rank(action: ScanAction) -> u8 {
    match action {
        ScanAction::RetryFailed => 0,
        ScanAction::MtimeCheck => 1,
        ScanAction::LibraryCheck => 2,
        ScanAction::DatabaseCheck => 3,
        ScanAction::CopyCheck => 4,
        ScanAction::Look => 5,
        ScanAction::FullPass => 6,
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
        if at <= schedule.mtime_check {
            return (action, at);
        }
        Some((action, at))
    } else {
        let full = Some((ScanAction::FullPass, schedule.full_pass));
        match schedule.failed_probes {
            Some(at) => earlier_action(full, (ScanAction::RetryFailed, at)),
            None => full,
        }
    };
    earliest = earlier_action(earliest, (ScanAction::MtimeCheck, schedule.mtime_check));
    if let Some(at) = schedule.library_check {
        earliest = earlier_action(earliest, (ScanAction::LibraryCheck, at));
    }
    if let Some(at) = schedule.database_check {
        earliest = earlier_action(earliest, (ScanAction::DatabaseCheck, at));
    }
    if let Some(at) = schedule.copy_check {
        earliest = earlier_action(earliest, (ScanAction::CopyCheck, at));
    }
    if let Some(at) = schedule.look {
        earliest = earlier_action(earliest, (ScanAction::Look, at));
    }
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
        let state = ScannerState {
            saved_dirs: ctx.state.load_dirs(),
            ..ScannerState::default()
        };
        if !ctx.index.is_ready()
            && let Some(index) = ctx.state.load_index()
        {
            ctx.index.store(index);
        }
        Self {
            databases: Mutex::new(DatabaseWatch::new(&ctx.config)),
            ctx,
            state: Mutex::new(state),
            look_wanted: AtomicBool::new(false),
        }
    }

    pub fn look_soon(&self) {
        if !self.look_wanted.swap(true, Ordering::SeqCst) {
            self.ctx.stop.wake();
        }
    }

    pub fn scan_once(&self) -> ScanSummary {
        if self.ctx.stop.is_set() {
            return ScanSummary::default().ended(PassEnd::Aborted);
        }
        let started = Instant::now();
        lock(&self.databases).begin_pass();
        let summary = self.run_pass(|pass| self.scan_library(pass));
        if summary.completed() {
            if summary.excluded_dirs > 0 {
                info!(
                    "Skipped {} excluded/hidden subfolder(s) locally",
                    summary.excluded_dirs
                );
            }
            if summary.ids_matched > 0 {
                info!(
                    "Matched canonical IMDb/TMDB/TVDB IDs for {}/{} files from local NFO/Jellyfin/Plex",
                    summary.ids_matched, summary.items
                );
            }
            let mut line = format!(
                "Catalog scan finished: {} media files in {:.1}s",
                summary.items,
                started.elapsed().as_secs_f64()
            );
            let not_opened = summary.scan_errors;
            let not_probed = lock(&self.state).failed.len();
            if not_opened > 0 {
                line += &format!(
                    "; files and folders that could not be opened: {not_opened} \
                     (the command scan lists them)"
                );
            }
            if not_probed > 0 {
                line += &format!(
                    "; films that ffprobe could not read: {not_probed} \
                     (they are published without details; LOG_LEVEL=DEBUG names them)"
                );
            }
            if not_opened + not_probed > 0 {
                warn!("{line}");
            } else {
                info!("{line}");
            }
        }
        summary
    }

    fn run_pass(&self, work: impl FnOnce(Pass) -> ScanSummary) -> ScanSummary {
        (self.ctx.begin_pass)();
        let summary = work(Pass {
            journal_map: self.ctx.state.load_journal(),
            ..Pass::default()
        });
        (self.ctx.end_pass)(summary.completed());
        summary
    }

    fn scan_library(&self, mut pass: Pass) -> ScanSummary {
        let had_catalog = self.ctx.index.is_ready();
        let previous_index = self.ctx.index.load();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let (mut first_missing, mut read_kinds, completed) = {
            let guard = lock(&self.state);
            (
                guard.first_missing.clone(),
                guard.read_kinds.clone(),
                guard.completed,
            )
        };
        let mut dirs: HashMap<String, i64> = HashMap::new();
        let mut recent = HashMap::new();
        let mut plan = CatalogPlan::new(&self.ctx.state);
        let mut any_root = false;
        let mut walked_kinds = Vec::new();
        let mut missed = Vec::new();
        let mut unmatched =
            (!completed).then(|| UnmatchedRules::new(&self.ctx.config.exclude_dirs));

        for kind in Kind::ALL {
            let root = self.ctx.roots.get(kind);
            let mut walked = Walk::default();
            if let Some(root) = root.as_deref() {
                any_root = true;
                walked = match unmatched.as_mut() {
                    Some(rules) => walk_explained(root, &env_rules, &mut |path, _| rules.saw(path)),
                    None => walk(root, &env_rules),
                };
                pass.summary.scan_errors += walked.counts.scan_errors;
                pass.summary.dirs += walked.dirs.len();
                pass.summary.excluded_dirs += walked.counts.excluded_dirs;
                for (rel, mtime_ns) in walked.recent {
                    let film = RecentFilm {
                        scanned: mtime_ns,
                        seen: mtime_ns,
                    };
                    recent.insert((kind, rel), film);
                }
                for dir in walked.dirs {
                    dirs.insert(encode_dir_key(kind, &dir.rel), dir.mtime_ns);
                }
                for rel in walked.unreadable_dirs.iter() {
                    dirs.insert(encode_dir_key(kind, rel), UNREADABLE_MTIME);
                }
                for rel in walked.vanished.iter() {
                    if root.dir().symlink_metadata(rel).is_ok() {
                        dirs.insert(encode_dir_key(kind, rel), UNREADABLE_MTIME);
                    }
                }
            }
            let mut files = walked.files;
            let Some(root) = root.as_deref().filter(|_| !files.is_empty()) else {
                if !read_kinds.contains(&kind) {
                    self.set_aside(&mut pass, &previous_index, kind, &mut first_missing);
                    continue;
                }
                let new_missing = !first_missing.contains_key(&kind);
                let kept = self.missing_root_entries(
                    &previous_index,
                    kind,
                    root.as_deref(),
                    &walked.unreadable_dirs,
                    &mut first_missing,
                );
                let Some(kept) = kept else {
                    walked_kinds.push(kind);
                    let missed = films_except(&previous_index, kind, &[]);
                    pass.unopened.extend(self.not_gone(&env_rules, missed));
                    continue;
                };
                if kept.is_empty() {
                    continue;
                }
                if new_missing {
                    plan.start_writing();
                }
                pass.summary.preserved += kept.len();
                pass.summary.roots_failed.push(kind);
                for entry in kept {
                    if entry.probe_failed
                        && let Some(record) = self.previous_record(entry)
                    {
                        self.carry_failed(&mut pass, &record);
                    }
                    plan.keep(entry.offset);
                }
                continue;
            };
            walked_kinds.push(kind);
            read_kinds.insert(kind);
            files.sort_unstable_by(|left, right| left.rel.cmp(&right.rel));
            missed.extend(films_except(&previous_index, kind, &files));
            for file in files {
                if self.ctx.stop.is_set() {
                    return pass.summary.ended(PassEnd::Aborted);
                }
                pass.summary.found += 1;
                let entry = previous_index.get(kind, &file.rel);
                let old = entry.and_then(|entry| self.previous_record(entry));
                let key = (kind, file.rel, file.size, file.mtime_ns);
                let checked = match old.as_ref() {
                    Some(old)
                        if old.size == file.size
                            && old.mtime_ns == file.mtime_ns
                            && !pass.journal_map.contains_key(&key) =>
                    {
                        if read_refused(root, &key.1) && open_refused(root, &key.1) {
                            Checked::Unopened(key.1)
                        } else {
                            pass.summary.reused += 1;
                            let record = Record {
                                ids: self.numbers(&mut pass, root, &key.1, file.size, Some(old)),
                                ..old.clone()
                            };
                            self.carry_failed(&mut pass, &record);
                            Checked::Record(record)
                        }
                    }
                    _ => self.check_file(&mut pass, root, kind, key.1, old.as_ref()),
                };
                let record = match checked {
                    Checked::Aborted => {
                        return pass.summary.ended(PassEnd::Aborted);
                    }
                    Checked::Unopened(rel) => {
                        pass.summary.scan_errors += 1;
                        dirs.insert(encode_dir_key(kind, &rel), UNREADABLE_MTIME);
                        if let Some(entry) = entry {
                            pass.unopened.push((kind, rel, entry));
                        }
                        continue;
                    }
                    Checked::Record(record) => record,
                };
                if record.ids != ProviderIds::default() {
                    pass.summary.ids_matched += 1;
                }
                match entry.filter(|_| is_unchanged(old.as_ref(), &record)) {
                    Some(entry) => plan.keep(entry.offset),
                    None => plan.put(&record),
                }
            }
        }
        if self.ctx.stop.is_set() {
            return pass.summary.ended(PassEnd::Aborted);
        }
        if !any_root && !completed {
            warn!("no media root is mounted yet; publishing nothing and trying again shortly");
            lock(&self.state).first_missing = first_missing;
            pass.summary.roots_failed = Kind::ALL.to_vec();
            return pass.summary.ended(PassEnd::NoLibrary);
        }
        let changed = self.dirs_changed(&dirs);
        pass.unopened.extend(if changed {
            missed
        } else {
            self.not_gone(&env_rules, missed)
        });
        if changed || !pass.unopened.is_empty() {
            self.settle_plan(
                &mut pass,
                &mut plan,
                &previous_index,
                &env_rules,
                &mut first_missing,
            );
            if self.ctx.stop.is_set() {
                return pass.summary.ended(PassEnd::Aborted);
            }
        }
        for kind in walked_kinds {
            if !pass.losing.contains(&kind) {
                first_missing.remove(&kind);
            }
        }
        let unsaved = {
            let mut guard = lock(&self.state);
            guard.first_missing = first_missing;
            guard.saved_dirs != dirs
        };
        if unsaved && let Err(error) = self.ctx.state.save_dirs(&dirs) {
            warn!("cannot save the scanned folders: {error}");
            return pass.summary.ended(PassEnd::NotSaved);
        }
        let changed_meanwhile = !completed && changed;
        let had = (previous_index.len(), had_catalog);
        let summary = self.finish_pass(pass, plan, had, changed_meanwhile, |state| {
            state.saved_dirs = dirs;
            state.recent = recent;
            state.read_kinds = read_kinds;
            state.completed = true;
        });
        if summary.completed()
            && let Some(warning) = unmatched.and_then(|rules| rules.warning())
        {
            warn!("{warning}");
        }
        summary
    }

    pub fn retry_failed_probes(&self) -> ScanSummary {
        if self.ctx.stop.is_set() {
            return ScanSummary::default().ended(PassEnd::Aborted);
        }
        let started = Instant::now();
        if self.failed_due_instant().is_none_or(|due| due > started) {
            return ScanSummary::default();
        }
        self.run_pass(|pass| self.retry_files(pass, started))
    }

    fn retry_files(&self, mut pass: Pass, started: Instant) -> ScanSummary {
        let had_catalog = self.ctx.index.is_ready();
        let previous_index = self.ctx.index.load();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let mut locked_dirs = Vec::new();
        let mut plan = CatalogPlan::new(&self.ctx.state);
        for kind in Kind::ALL {
            if !lock(&self.state).read_kinds.contains(&kind) {
                pass.set_aside_journaled(kind);
            }
        }
        let films = catalog_order(&previous_index);
        let mut due = Vec::new();
        for (kind, rel, entry) in &films {
            if !entry.probe_failed {
                pass.summary.reused += 1;
                continue;
            }
            let key = (*kind, (*rel).to_owned());
            let known = lock(&self.state).failed.get(&key).copied();
            let film = known.unwrap_or(FailedFilm {
                at: started,
                wait: Duration::ZERO,
            });
            if film.due() > started {
                pass.summary.reused += 1;
                pass.failed.insert(key, film);
            } else {
                due.push((film, key, *entry));
            }
        }
        due.sort_by_key(|(film, _, _)| film.due());
        let mut retried = HashMap::new();
        for (film, key, entry) in due {
            if self.ctx.stop.is_set() {
                return pass.summary.ended(PassEnd::Aborted);
            }
            if pass.summary.found > 0 && started.elapsed() >= self.ctx.retry_pass {
                pass.summary.reused += 1;
                pass.failed.insert(key, film);
                continue;
            }
            pass.summary.found += 1;
            let (kind, rel) = &key;
            let wait = film.wait.max(self.ctx.config.probe_fail_retry);
            let root = self.ctx.roots.get(*kind);
            let Some(root) = root.filter(|root| root.dir().read_dir(".").is_ok()) else {
                pass.summary.preserved += 1;
                pass.failed_now.push((key, wait));
                continue;
            };
            if path_excluded(&root, &mut new_walk_state(&env_rules), rel, entry.size) {
                if let Some(parent) = Path::new(rel).parent().and_then(Path::to_str)
                    && !parent.is_empty()
                    && root.dir().read_dir(parent).is_err()
                {
                    locked_dirs.push(encode_dir_key(*kind, parent));
                    pass.unopened.push((*kind, rel.clone(), entry));
                }
                retried.insert(entry.offset, Retried::LeaveOut);
                continue;
            }
            let old = self.previous_record(entry);
            match self.check_file(&mut pass, &root, *kind, rel.clone(), old.as_ref()) {
                Checked::Aborted => {
                    return pass.summary.ended(PassEnd::Aborted);
                }
                Checked::Unopened(_) => {
                    pass.summary.preserved += 1;
                    pass.failed_now.push((key, wait));
                }
                Checked::Record(record) if is_unchanged(old.as_ref(), &record) => {}
                Checked::Record(record) => {
                    retried.insert(entry.offset, Retried::Put(record));
                }
            }
        }
        for (_, _, entry) in films {
            match retried.remove(&entry.offset) {
                None => plan.keep(entry.offset),
                Some(Retried::LeaveOut) => {}
                Some(Retried::Put(record)) => plan.put(&record),
            }
        }
        if self.mtime_changed() || !pass.unopened.is_empty() {
            let mut first_missing = lock(&self.state).first_missing.clone();
            self.settle_plan(
                &mut pass,
                &mut plan,
                &previous_index,
                &env_rules,
                &mut first_missing,
            );
            if self.ctx.stop.is_set() {
                return pass.summary.ended(PassEnd::Aborted);
            }
        }
        let had = (previous_index.len(), had_catalog);
        self.finish_pass(pass, plan, had, false, |state| {
            for key in locked_dirs {
                state.saved_dirs.insert(key, UNREADABLE_MTIME);
            }
        })
    }

    fn finish_pass(
        &self,
        mut pass: Pass,
        plan: CatalogPlan<'_>,
        (previous_len, had_catalog): (usize, bool),
        changed_meanwhile: bool,
        update: impl FnOnce(&mut ScannerState),
    ) -> ScanSummary {
        let finished = match plan.finish(previous_len, had_catalog) {
            Ok(finished) => finished,
            Err(error) => {
                warn!("cannot save the catalog: {error}");
                return pass.summary.ended(PassEnd::NotSaved);
            }
        };
        pass.summary.items = finished.as_ref().map_or(previous_len, Index::len);
        let published = finished.is_some();
        if let Some(index) = finished {
            self.ctx.index.store(index);
        }
        {
            let mut guard = lock(&self.state);
            guard.failed = pass.take_failed(self.ctx.config.probe_fail_retry);
            update(&mut guard);
        }
        if (pass.journal.is_some() || !pass.journal_map.is_empty() || pass.set_aside_grew)
            && let Some(journal) = self.open_journal(&mut pass)
        {
            if let Err(error) = journal.clear() {
                warn!("cannot remove the saved probe results: {error}");
            }
            self.journal_set_aside(&pass.set_aside);
        }
        if published {
            (self.ctx.on_published)();
        }
        pass.summary.ended(PassEnd::Done {
            published,
            changed_meanwhile,
        })
    }

    fn check_file(
        &self,
        pass: &mut Pass,
        root: &MediaRoot,
        kind: Kind,
        rel: String,
        old: Option<&Record>,
    ) -> Checked {
        let Ok(opened) = root.open_file(&rel) else {
            return Checked::Unopened(rel);
        };
        let key = (kind, rel, opened.size, opened.mtime_ns);
        let journaled = pass.journal_map.get(&key).cloned();
        let fresh = journaled.is_none();
        let probe = match journaled {
            Some(probe) => {
                pass.summary.reused_from_journal += 1;
                probe
            }
            None => {
                if !self.wait_for_probe_slot() {
                    return Checked::Aborted;
                }
                pass.summary.probed += 1;
                (self.ctx.probe)(opened.file)
            }
        };
        if fresh && matches!(probe, ProbeOutcome::Failed { .. }) && self.ctx.stop.is_set() {
            return Checked::Aborted;
        }
        let (kind, path, size, mtime_ns) = key;
        let ids = self.numbers(pass, root, &path, size, old);
        let record = Record {
            kind,
            path,
            size,
            mtime_ns,
            probe,
            ids,
        };
        if matches!(&record.probe, ProbeOutcome::Failed { .. }) {
            pass.summary.probe_failures += 1;
            let film = (record.kind, record.path.clone());
            let first = self.ctx.config.probe_fail_retry;
            let same_file = |old: &Record| (old.size, old.mtime_ns) == (size, mtime_ns);
            let wait = if fresh && old.is_some_and(same_file) {
                longer_wait(self.last_wait(&film), first)
            } else {
                first
            };
            pass.failed_now.push((film, wait));
        }
        if fresh
            && !is_unchanged(old, &record)
            && let Some(journal) = self.open_journal(pass)
            && let Err(error) = journal.append(&record)
        {
            pass.journal_failed(&error);
        }
        Checked::Record(record)
    }

    fn numbers(
        &self,
        pass: &mut Pass,
        root: &MediaRoot,
        path: &str,
        size: u64,
        old: Option<&Record>,
    ) -> ProviderIds {
        let found = (self.ctx.provider_ids)(root, path, size);
        if found.unread_databases.is_empty() {
            return found.ids;
        }
        pass.summary.unread_databases = found.unread_databases;
        let old = old
            .filter(|old| old.size == size)
            .map(|old| old.ids.clone())
            .unwrap_or_default();
        merge(&[found.ids, old])
    }

    fn open_journal<'p>(&self, pass: &'p mut Pass) -> Option<&'p Journal> {
        if pass.journal.is_none() {
            let flush_every = self.ctx.config.probe_cache_flush_every;
            match self.ctx.state.journal(flush_every) {
                Ok(journal) => pass.journal = Some(journal),
                Err(error) => pass.journal_failed(&error),
            }
        }
        pass.journal.as_ref()
    }

    pub fn mtime_changed(&self) -> bool {
        self.dirs_changed(&lock(&self.state).saved_dirs)
    }

    fn dirs_changed(&self, dirs: &HashMap<String, i64>) -> bool {
        Kind::ALL
            .into_iter()
            .any(|kind| self.library_changed(kind, dirs))
    }

    fn library_changed(&self, kind: Kind, dirs: &HashMap<String, i64>) -> bool {
        let prefix = encode_dir_key(kind, "");
        let root = self.ctx.roots.get(kind);
        if root.is_some() != dirs.contains_key(&prefix) {
            return true;
        }
        root.is_some_and(|root| {
            dirs.iter().any(|(key, saved)| {
                key.strip_prefix(prefix.as_str())
                    .is_some_and(|rel| path_changed(&root, rel, *saved))
            })
        })
    }

    pub fn run(&self) {
        if self.ctx.stop.is_set() {
            return;
        }
        let first = self.scan_once();
        if self.ctx.stop.is_set() || first.aborted() {
            return;
        }
        let finished = Instant::now();
        let mut missing = first.roots_failed.clone();
        let mut schedule = Schedule {
            full_pass: finished,
            mtime_check: finished + self.ctx.config.mtime_check_interval,
            library_check: None,
            database_check: self.next_database_check(finished),
            look: None,
            look_from: finished,
            copy_check: None,
            numbers_wait: None,
            quiet_until: finished,
            failed_probes: self.failed_due_instant(),
            write_retry: None,
            write_delay: None,
            write_base: self
                .ctx
                .config
                .mtime_check_interval
                .min(Duration::from_secs(WRITE_RETRY_BASE_SEC)),
        };
        self.after_full(&mut schedule, &first, finished);
        loop {
            if self.ctx.stop.is_set() {
                return;
            }
            let (action, wait) = action_wait(&schedule, Instant::now());
            let wanted = || schedule.look.is_none() && self.look_wanted.load(Ordering::SeqCst);
            if self.ctx.stop.wait_or(wait, wanted) {
                return;
            }
            if self.ctx.stop.is_set() {
                return;
            }
            if wanted() {
                schedule.look = Some(schedule.look_from);
                continue;
            }
            match action {
                ScanAction::FullPass => {
                    let summary = self.scan_once();
                    if self.ctx.stop.is_set() || summary.aborted() {
                        return;
                    }
                    let finished = Instant::now();
                    schedule.quiet_until = finished + self.ctx.trigger_distance;
                    self.after_full(&mut schedule, &summary, finished);
                    missing = summary.roots_failed;
                }
                ScanAction::MtimeCheck => {
                    let changed = self.mtime_changed();
                    let finished = Instant::now();
                    schedule.mtime_check = finished + self.ctx.config.mtime_check_interval;
                    if changed {
                        log_early_rescan();
                        schedule.full_pass = finished;
                    }
                }
                ScanAction::LibraryCheck => {
                    let changed = {
                        let state = lock(&self.state);
                        let mut missing = missing.iter();
                        missing.any(|kind| self.library_changed(*kind, &state.saved_dirs))
                    };
                    let finished = Instant::now();
                    schedule.library_check = Some(finished + schedule.write_base);
                    if changed {
                        schedule.trigger("A missing media folder has changed", finished);
                    }
                }
                ScanAction::DatabaseCheck => {
                    let changed = lock(&self.databases).changed();
                    let finished = Instant::now();
                    schedule.database_check = self.next_database_check(finished);
                    if changed {
                        schedule.trigger("The media server database has changed", finished);
                    }
                }
                ScanAction::CopyCheck => {
                    let ended = self.copy_ended();
                    let finished = Instant::now();
                    schedule.copy_check = self.next_copy_check(finished);
                    if ended {
                        schedule.trigger("The copy of a film has ended", finished);
                    }
                }
                ScanAction::Look => {
                    self.look_wanted.store(false, Ordering::SeqCst);
                    let changed = self.mtime_changed() || lock(&self.databases).changed();
                    let finished = Instant::now();
                    schedule.look = None;
                    schedule.look_from = finished + self.ctx.trigger_distance / LOOKS_PER_TRIGGER;
                    if changed {
                        schedule.trigger("Change found after a webhook call", finished);
                    }
                }
                ScanAction::RetryFailed => {
                    let summary = self.retry_failed_probes();
                    if self.ctx.stop.is_set() || summary.aborted() {
                        return;
                    }
                    let finished = Instant::now();
                    self.after_pass(
                        &mut schedule,
                        ScanAction::RetryFailed,
                        summary.end,
                        finished,
                    );
                }
            }
        }
    }

    fn next_database_check(&self, now: Instant) -> Option<Instant> {
        let interval = self.ctx.config.media_db_check_interval;
        let watched = !interval.is_zero() && !lock(&self.databases).is_empty();
        watched.then(|| now + interval)
    }

    fn next_copy_check(&self, now: Instant) -> Option<Instant> {
        let copying = !lock(&self.state).recent.is_empty();
        copying.then(|| now + self.ctx.trigger_distance)
    }

    fn copy_ended(&self) -> bool {
        let mut ended = false;
        lock(&self.state).recent.retain(|(kind, rel), film| {
            let root = self.ctx.roots.get(*kind);
            let Some(metadata) = root.and_then(|root| root.dir().metadata(rel).ok()) else {
                return written_lately(film.seen);
            };
            let mtime_ns = mtime_from(&metadata);
            let still = mtime_ns == film.seen;
            ended |= still && mtime_ns != film.scanned;
            film.seen = mtime_ns;
            !still || written_lately(mtime_ns)
        });
        ended
    }

    fn after_full(&self, schedule: &mut Schedule, summary: &ScanSummary, finished: Instant) {
        schedule.full_pass = finished
            + if summary.changed_meanwhile() {
                log_early_rescan();
                Duration::ZERO
            } else if summary.roots_failed.is_empty() || summary.completed() {
                self.ctx.config.rescan_interval
            } else {
                schedule.write_base
            };
        schedule.library_check = None;
        if summary.completed() && !summary.roots_failed.is_empty() {
            let since = lock(&self.state).first_missing.values().min().copied();
            let grace_end = since.and_then(|at| at.checked_add(self.ctx.config.root_missing_grace));
            schedule.library_missing(finished, grace_end);
        }
        schedule.copy_check = self.next_copy_check(finished);
        let lost = lock(&self.databases).lost(&summary.unread_databases);
        schedule.numbers_wait = lost.map(|database| {
            let wait = match schedule.numbers_wait {
                Some(wait) => (wait * 2).min(self.ctx.config.rescan_interval),
                None => {
                    warn!(
                        "{database} could not be read during the scan; films keep their last numbers, and the agent scans again soon"
                    );
                    self.ctx.trigger_distance
                }
            };
            schedule.full_pass = schedule.full_pass.min(finished + wait);
            wait
        });
        self.after_pass(schedule, ScanAction::FullPass, summary.end, finished);
    }

    fn after_pass(
        &self,
        schedule: &mut Schedule,
        action: ScanAction,
        end: PassEnd,
        finished: Instant,
    ) {
        schedule.failed_probes = self.failed_due_instant().map(|due| {
            if action == ScanAction::RetryFailed && due <= finished {
                finished + self.ctx.retry_pass
            } else {
                due
            }
        });
        if end == PassEnd::NotSaved {
            let maximum = Duration::from_secs(WRITE_RETRY_MAX_SEC);
            schedule.write_failed(
                action,
                finished,
                self.ctx.config.mtime_check_interval.max(maximum),
            );
        } else {
            schedule.write_succeeded();
        }
    }

    fn set_aside(
        &self,
        pass: &mut Pass,
        previous_index: &Index,
        kind: Kind,
        first_missing: &mut HashMap<Kind, Instant>,
    ) {
        let since = *first_missing.entry(kind).or_insert_with(Instant::now);
        let in_grace = since.elapsed() < self.ctx.config.root_missing_grace;
        if in_grace {
            pass.set_aside_journaled(kind);
        }
        let mut left_out = 0_usize;
        for (_, _, entry) in catalog_order(previous_index)
            .into_iter()
            .filter(|(entry_kind, _, _)| *entry_kind == kind)
        {
            left_out += 1;
            if in_grace
                && !entry.probe_failed
                && let Some(record) = self.previous_record(entry)
            {
                pass.set_aside_grew = true;
                pass.set_aside.insert(
                    (kind, record.path, record.size, record.mtime_ns),
                    record.probe,
                );
            }
        }
        if left_out > 0 {
            warn!(
                "no video found in media root {} since the start; leaving out its {left_out} saved files",
                kind.as_str()
            );
        }
    }

    fn journal_set_aside(&self, set_aside: &JournalMap) {
        if set_aside.is_empty() {
            return;
        }
        let saved = self.ctx.state.journal(usize::MAX).and_then(|journal| {
            set_aside
                .iter()
                .try_for_each(|((kind, path, size, mtime_ns), probe)| {
                    journal.append(&Record {
                        kind: *kind,
                        path: path.clone(),
                        size: *size,
                        mtime_ns: *mtime_ns,
                        probe: probe.clone(),
                        ids: ProviderIds::default(),
                    })
                })
        });
        if let Err(error) = saved {
            warn!("cannot keep the probe results of a missing media root: {error}");
        }
    }

    fn missing_root_entries(
        &self,
        previous_index: &Index,
        kind: Kind,
        root: Option<&MediaRoot>,
        unreadable_dirs: &HashSet<String>,
        first_missing: &mut HashMap<Kind, Instant>,
    ) -> Option<Vec<Entry>> {
        let grace = self.ctx.config.root_missing_grace;
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let mut state = new_walk_state(&env_rules);
        let readable = root.filter(|_| !unreadable_dirs.contains(""));
        let kept: Vec<Entry> = catalog_order(previous_index)
            .into_iter()
            .filter(|(entry_kind, rel, entry)| {
                *entry_kind == kind
                    && !kept_path_excluded(readable, &mut state, unreadable_dirs, rel, entry.size)
            })
            .map(|(_, _, entry)| entry)
            .collect();
        if kept.is_empty()
            || grace.is_zero()
            || readable.is_some_and(|root| holds_video(root, &mut PathBuf::new(), 0))
        {
            return None;
        }
        let since = *first_missing.entry(kind).or_insert_with(|| {
            warn!(
                "media root {} missing or empty; preserving previous catalog for {:?}",
                kind.as_str(),
                grace
            );
            Instant::now()
        });
        Some(if since.elapsed() < grace {
            kept
        } else {
            Vec::new()
        })
    }

    fn not_gone(
        &self,
        env_rules: &[Rule],
        mut films: Vec<(Kind, String, Entry)>,
    ) -> Vec<(Kind, String, Entry)> {
        for kind in Kind::ALL {
            if films.iter().any(|(of, _, _)| *of == kind) {
                let mut check = LateCheck::new(self.ctx.roots.get(kind), env_rules);
                films.retain(|(of, rel, entry)| {
                    *of != kind
                        || matches!(
                            check.missed_film(rel, entry),
                            LateState::Unchanged | LateState::Failed
                        )
                });
            }
        }
        films
    }

    fn settle_plan(
        &self,
        pass: &mut Pass,
        plan: &mut CatalogPlan<'_>,
        previous: &Index,
        env_rules: &[Rule],
        first_missing: &mut HashMap<Kind, Instant>,
    ) {
        let unopened = std::mem::take(&mut pass.unopened);
        let mut left_out = HashSet::new();
        for kind in Kind::ALL {
            let mut check = LateCheck::new(self.ctx.roots.get(kind), env_rules);
            let mut gone = Vec::new();
            let mut present = false;
            plan.visit(previous, |film_kind, rel, size| {
                if film_kind != kind || self.ctx.stop.is_set() {
                    return;
                }
                match check.film(rel, size) {
                    LateState::Unchanged | LateState::Present => present = true,
                    LateState::Hidden => {
                        left_out.insert((kind, rel.to_owned()));
                    }
                    LateState::Gone => gone.push((kind, rel.to_owned())),
                    LateState::Refused | LateState::Failed => {}
                }
            });
            let mut kept = Vec::new();
            let mut lost = Vec::new();
            for (_, rel, entry) in unopened.iter().filter(|(of, _, _)| *of == kind) {
                match check.missed_film(rel, entry) {
                    LateState::Unchanged => {
                        present = true;
                        kept.push((rel, entry));
                    }
                    LateState::Present => present = true,
                    LateState::Hidden => {}
                    LateState::Failed => lost.push((true, rel, entry)),
                    LateState::Gone | LateState::Refused => lost.push((false, rel, entry)),
                }
            }
            if present {
                left_out.extend(gone);
                lost.retain(|(failed, _, _)| *failed);
            }
            let grace = self.ctx.config.root_missing_grace;
            if !lost.is_empty() && !grace.is_zero() {
                pass.losing.insert(kind);
                let since = *first_missing.entry(kind).or_insert_with(|| {
                    warn!(
                        "media root {} failed during the scan; keeping {} saved files for {grace:?}",
                        kind.as_str(),
                        lost.len()
                    );
                    Instant::now()
                });
                if since.elapsed() < grace {
                    kept.extend(lost.into_iter().map(|(_, rel, entry)| (rel, entry)));
                }
            }
            if !kept.is_empty() && !pass.summary.roots_failed.contains(&kind) {
                pass.summary.roots_failed.push(kind);
            }
            for (rel, entry) in kept {
                pass.summary.preserved += 1;
                if entry.probe_failed {
                    let film = (kind, rel.clone());
                    let wait = self.last_wait(&film);
                    pass.failed_now.push((film, wait));
                }
                plan.keep(entry.offset);
            }
        }
        if !left_out.is_empty() {
            info!(
                "Leaving out {} file(s) hidden or removed during the scan",
                left_out.len()
            );
            plan.leave_out(previous, &left_out);
        }
    }

    fn carry_failed(&self, pass: &mut Pass, record: &Record) {
        if let ProbeOutcome::Failed { at_unix } = &record.probe {
            let key = (record.kind, record.path.clone());
            let known = lock(&self.state).failed.get(&key).copied();
            match known {
                Some(at) => {
                    pass.failed.insert(key, at);
                }
                None => {
                    let at = saved_attempt(*at_unix, self.ctx.config.probe_fail_retry);
                    pass.last_failed_before = pass.last_failed_before.max(Some(at));
                    pass.failed_before.push(key);
                }
            }
        }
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

    fn last_wait(&self, film: &(Kind, String)) -> Duration {
        let last = lock(&self.state).failed.get(film).map(|film| film.wait);
        last.unwrap_or(self.ctx.config.probe_fail_retry)
    }

    fn failed_due_instant(&self) -> Option<Instant> {
        let guard = lock(&self.state);
        guard.failed.values().map(FailedFilm::due).min()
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
    let newest_first = |(_, mtime_ns): &(String, i64)| Reverse(*mtime_ns);
    state.recent.sort_unstable_by_key(newest_first);
    state.recent.truncate(MAX_RECENT);
    state.counts.files = state.files.len();
    state.counts.dirs = state.dirs.len();
    state.counts.unreadable_dirs = state.unreadable_dirs.len();
    Walk {
        files: state.files,
        dirs: state.dirs,
        unreadable_dirs: state.unreadable_dirs,
        vanished: state.vanished,
        recent: state.recent,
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
            note_dir_error(state, path, &rel, &error, "cannot be read");
            return;
        }
    };
    let read_dir = match root.dir().read_dir(dir_path) {
        Ok(read_dir) => read_dir,
        Err(error) => {
            note_dir_error(state, path, &rel, &error, "cannot be read");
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
                note_dir_error(state, path, &rel, &error, "cannot be read completely");
            }
        }
    }
    let mut loaded = load_ignore(root, state, path, false);
    if path.as_os_str().is_empty() || !(loaded.unreadable || loaded.ignore.skip_all) {
        state.dirs.push(ScannedDir {
            kind: root.kind(),
            rel,
            mtime_ns: watched_mtime(&metadata),
        });
    }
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
        if name.contains('\\') {
            state.exclude(&path.join(name), "name contains a backslash");
            continue;
        }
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
            if error.kind() == std::io::ErrorKind::NotFound {
                state.vanished.insert(path.to_string_lossy().into_owned());
            } else {
                note_unreadable_entry(state, path);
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
            state.watch_if_recent(path, &metadata);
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
        state.watch_if_recent(path, &metadata);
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
        if target_unreadable(root, child_path) {
            state.counts.scan_errors += 1;
            state.exclude(child_path, "cannot be read");
        } else {
            state.exclude(child_path, "link is broken, absolute or leaves the library");
        }
        return;
    };
    let Some(resolved_parts) = path_part_refs(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        state.exclude(child_path, "link to a name that is not UTF-8");
        return;
    };
    let Ok(target_metadata) = root.dir().metadata(&resolved_rel) else {
        state.counts.symlink_skipped += 1;
        state.counts.scan_errors += 1;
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
        state.watch_if_recent(child_path, &target_metadata);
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
    state.watch_if_recent(child_path, &target_metadata);
    state.files.push(WalkedFile {
        rel: child_path.to_string_lossy().into_owned(),
        size,
        mtime_ns: mtime_from(&target_metadata),
    });
}

fn target_unreadable(root: &MediaRoot, link: &Path) -> bool {
    let Err(error) = root.dir().canonicalize(link) else {
        return false;
    };
    error.raw_os_error().is_some_and(|raw| {
        !matches!(
            rustix::io::Errno::from_raw_os_error(raw),
            rustix::io::Errno::NOENT
                | rustix::io::Errno::NOTDIR
                | rustix::io::Errno::LOOP
                | rustix::io::Errno::XDEV
        )
    })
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
    let mut check = PathCheck::default();
    let mut excluded = |rules: &[Rule]| check.excludes(resolved_parts, rules, false, Some(size));
    let root_load = load_ignore(root, state, Path::new(""), true);
    if root_load.unreadable || excluded(state.env_rules) || excluded(&root_load.ignore.rules) {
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
        let loaded = load_ignore(root, state, &ancestor, true);
        if loaded.unreadable || loaded.ignore.skip_all || excluded(&loaded.ignore.rules) {
            return true;
        }
    }
    false
}

fn load_ignore(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    path: &Path,
    remember_missing: bool,
) -> IgnoreLoad {
    let rel = path.to_string_lossy().into_owned();
    if let Some(cached) = state.ignore_cache.get(&rel) {
        return cached.clone();
    }
    let (loaded, scanned) = read_ignore(root, path);
    if loaded.unreadable {
        state.counts.scan_errors += 1;
    }
    if scanned.is_some() || remember_missing {
        state.ignore_cache.insert(rel, loaded.clone());
    }
    state.dirs.extend(scanned);
    loaded
}

pub(crate) fn read_ignore(root: &MediaRoot, path: &Path) -> (IgnoreLoad, Option<ScannedDir>) {
    let ignore_path = path.join(".kinoignore");
    let scanned = |mtime_ns| {
        Some(ScannedDir {
            kind: root.kind(),
            rel: ignore_path.to_string_lossy().into_owned(),
            mtime_ns,
        })
    };
    let opened = open_nonblocking(root, &ignore_path).and_then(|file| {
        let metadata = file.metadata()?;
        Ok((file, metadata))
    });
    let (file, metadata) = match opened {
        Ok(opened) => opened,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && root.dir().symlink_metadata(&ignore_path).is_err() =>
        {
            let loaded = IgnoreLoad {
                ignore: KinoIgnore::default(),
                unreadable: false,
            };
            return (loaded, None);
        }
        Err(_) => return (unreadable_ignore(&ignore_path), scanned(UNREADABLE_MTIME)),
    };
    let scanned = scanned(watched_mtime(&metadata));
    if !metadata.file_type().is_file() {
        return (unreadable_ignore(&ignore_path), scanned);
    }
    if metadata.len() > MAX_IGNORE_BYTES {
        return (unreadable_ignore(&ignore_path), scanned);
    }
    let owned = match std::os::fd::AsFd::as_fd(&file).try_clone_to_owned() {
        Ok(owned) => owned,
        Err(_) => return (unreadable_ignore(&ignore_path), scanned),
    };
    let std_file = File::from(owned);
    let mut bytes: Vec<u8> = Vec::new();
    if std_file
        .take(MAX_IGNORE_BYTES)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return (unreadable_ignore(&ignore_path), scanned);
    }
    let Some(scope) = path_scope(path) else {
        return (unreadable_ignore(&ignore_path), scanned);
    };
    let ignore = parse_kinoignore(&bytes, &scope);
    let loaded = IgnoreLoad {
        unreadable: ignore.unusable,
        ignore,
    };
    (loaded, scanned)
}

fn open_nonblocking(root: &MediaRoot, path: &Path) -> std::io::Result<cap_std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    root.dir().open_with(path, &options)
}

fn read_refused(root: &MediaRoot, rel: &str) -> bool {
    use rustix::fs::{Access, AtFlags, accessat};
    use rustix::io::Errno;

    matches!(
        accessat(root.dir(), rel, Access::READ_OK, AtFlags::EACCESS),
        Err(Errno::ACCESS | Errno::PERM | Errno::NOENT | Errno::NOTDIR)
    )
}

fn open_refused(root: &MediaRoot, rel: &str) -> bool {
    matches!(
        root.open_file(rel),
        Err(FsError::NotFound | FsError::NotAllowed)
    )
}

fn path_changed(root: &MediaRoot, rel: &str, saved: i64) -> bool {
    let path = Path::new(if rel.is_empty() { "." } else { rel });
    if saved == UNREADABLE_MTIME {
        return match open_nonblocking(root, path) {
            Ok(file) => {
                !file.metadata().is_ok_and(|metadata| metadata.is_dir()) || can_list(root, path)
            }
            Err(error) => {
                error.kind() == std::io::ErrorKind::NotFound
                    && root.dir().symlink_metadata(path).is_err()
            }
        };
    }
    match root.dir().metadata(path) {
        Ok(metadata) => watched_mtime(&metadata) != saved,
        Err(_) => true,
    }
}

fn holds_video(root: &MediaRoot, path: &mut PathBuf, depth: usize) -> bool {
    let dir_path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path.as_path()
    };
    let Ok(entries) = root.dir().read_dir(dir_path) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        path.push(&name);
        let is_dir = root
            .dir()
            .symlink_metadata(path.as_path())
            .is_ok_and(|metadata| metadata.is_dir());
        let found = if is_dir {
            depth < MAX_WALK_DEPTH && holds_video(root, path, depth + 1)
        } else {
            name.to_str().is_some_and(is_video_name)
                && root
                    .dir()
                    .metadata(path.as_path())
                    .is_ok_and(|metadata| metadata.is_file())
        };
        path.pop();
        if found {
            return true;
        }
    }
    false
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

fn is_video_name(name: &str) -> bool {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(extension))
}

fn watched_mtime(metadata: &cap_std::fs::Metadata) -> i64 {
    mtime_from(metadata).max(UNREADABLE_MTIME + 1)
}

fn mtime_from(metadata: &cap_std::fs::Metadata) -> i64 {
    metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec())
}

fn catalog_order(index: &Index) -> Vec<(Kind, &str, Entry)> {
    let mut entries: Vec<(Kind, &str, Entry)> = index
        .iter()
        .map(|((kind, rel), entry)| (*kind, rel.as_ref(), *entry))
        .collect();
    entries.sort_unstable_by_key(|(_, _, entry)| entry.offset);
    entries
}

fn films_except(previous: &Index, kind: Kind, found: &[WalkedFile]) -> Vec<(Kind, String, Entry)> {
    let mut films: Vec<(Kind, String, Entry)> = previous
        .iter()
        .filter(|((of, rel), _)| {
            *of == kind
                && found
                    .binary_search_by(|file| file.rel.as_str().cmp(rel))
                    .is_err()
        })
        .map(|((_, rel), entry)| (kind, rel.to_string(), *entry))
        .collect();
    films.sort_unstable_by_key(|(_, _, entry)| entry.offset);
    films
}

fn encode_dir_key(kind: Kind, rel: &str) -> String {
    format!("{}\u{0}{rel}", kind.as_str())
}

fn note_dir_error(
    state: &mut WalkState<'_>,
    path: &Path,
    rel: &str,
    error: &std::io::Error,
    reason: &'static str,
) {
    state.counts.scan_errors += 1;
    state.exclude_dir(path, reason);
    if error.kind() == std::io::ErrorKind::NotFound {
        state.vanished.insert(rel.to_owned());
    } else {
        note_unreadable(state, rel);
    }
}

fn note_unreadable(state: &mut WalkState<'_>, rel: &str) {
    if state.unreadable_dirs.insert(rel.to_owned()) {
        warn!("unreadable media path {}; skipping it", rel);
    }
}

fn note_unreadable_entry(state: &mut WalkState<'_>, path: &Path) {
    let folder = path.parent().unwrap_or(Path::new("")).to_string_lossy();
    if state.unreadable_parents.insert(folder.clone().into_owned()) {
        warn!("unreadable media paths in /{folder}; skipping them");
    }
    state
        .unreadable_dirs
        .insert(path.to_string_lossy().into_owned());
}

fn written_lately(mtime_ns: i64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    now.abs_diff(u128::try_from(mtime_ns).unwrap_or(0)) < COPY_WATCH.as_nanos()
}

impl WalkState<'_> {
    fn watch_if_recent(&mut self, path: &Path, metadata: &cap_std::fs::Metadata) {
        let mtime_ns = mtime_from(metadata);
        if written_lately(mtime_ns) {
            let rel = path.to_string_lossy().into_owned();
            self.recent.push((rel, mtime_ns));
        }
    }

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
        unreadable_dirs: HashSet::new(),
        vanished: HashSet::new(),
        recent: Vec::new(),
        unreadable_parents: HashSet::new(),
        counts: WalkCounts::default(),
        ignore_cache: HashMap::new(),
        depth_warned: false,
    }
}

fn can_list(root: &MediaRoot, dir: &Path) -> bool {
    list_error(root, dir).is_none()
}

fn list_error(root: &MediaRoot, dir: &Path) -> Option<std::io::ErrorKind> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    match root.dir().read_dir(dir) {
        Ok(mut entries) => entries.next()?.err(),
        Err(error) => Some(error),
    }
    .map(|error| error.kind())
}

fn kept_path_excluded(
    root: Option<&MediaRoot>,
    state: &mut WalkState<'_>,
    unreadable_dirs: &HashSet<String>,
    rel: &str,
    size: u64,
) -> bool {
    let rel = Path::new(rel);
    let Some(parts) = path_part_refs(rel) else {
        return false;
    };
    let Some(root) = root else {
        return is_excluded(&parts, state.env_rules, false, Some(size));
    };
    let known = rel
        .ancestors()
        .filter(|path| {
            path.to_str()
                .is_some_and(|path| unreadable_dirs.contains(path))
        })
        .last()
        .unwrap_or(rel);
    target_is_excluded(root, state, known, &parts, size)
}

fn path_excluded(root: &MediaRoot, state: &mut WalkState<'_>, rel: &str, size: u64) -> bool {
    let mut excluded = |path: &Path| {
        path_part_refs(path)
            .is_some_and(|parts| target_is_excluded(root, state, path, &parts, size))
    };
    let rel = Path::new(rel);
    excluded(rel)
        || canonical_relative(root, rel)
            .is_some_and(|resolved| resolved != rel && excluded(&resolved))
}

fn longer_wait(last: Duration, first: Duration) -> Duration {
    last.saturating_mul(2).min(PROBE_RETRY_MAX).max(first)
}

fn saved_attempt(at_unix: u64, retry: Duration) -> Instant {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(Duration::from_secs(at_unix));
    let now = Instant::now();
    now.checked_sub(since.min(retry)).unwrap_or(now)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod exclusion_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_costly_rule_is_matched_once_for_a_deep_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        let rules = parse_env(&vec![format!("*{}b", "a".repeat(20)); 40].join(","));
        let folders = vec!["a".repeat(40); MAX_WALK_DEPTH - 1].join("/");
        let path = PathBuf::from(format!("{folders}/film.mkv"));
        let parts = path_part_refs(&path).unwrap();
        let fastest = |check: &dyn Fn() -> bool| {
            (0..3)
                .map(|_| {
                    let started = Instant::now();
                    assert!(!check());
                    started.elapsed()
                })
                .min()
                .unwrap()
        };
        let once = fastest(&|| is_excluded(&parts, &rules, false, Some(MIN_FILE_SIZE)));
        let whole = fastest(&|| {
            let mut state = new_walk_state(&rules);
            target_is_excluded(&root, &mut state, &path, &parts, MIN_FILE_SIZE)
        });
        assert!(whole < once * 10, "{whole:?} against {once:?}");
    }
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    #[allow(clippy::unwrap_used)]
    #[test]
    fn many_unreadable_folders_take_no_quadratic_time() {
        let temp = tempfile::tempdir().unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        let folders: Vec<String> = (0..40_000).map(|n| format!("folder-{n:05}")).collect();
        let mut noted = new_walk_state(&[]);
        let mut state = new_walk_state(&[]);
        let started = Instant::now();
        for folder in &folders {
            note_unreadable(&mut noted, folder);
        }
        for folder in &folders {
            let film = format!("{folder}/film.mkv");
            assert!(!kept_path_excluded(
                Some(&root),
                &mut state,
                &noted.unreadable_dirs,
                &film,
                MIN_FILE_SIZE
            ));
        }
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{took:?}");
    }

    #[allow(clippy::unwrap_used)]
    #[test]
    fn folders_without_a_kinoignore_are_looked_up_once_for_all_films() {
        let temp = tempfile::tempdir().unwrap();
        let root = MediaRoot::open(Kind::Tv, temp.path()).unwrap();
        let mut state = new_walk_state(&[]);
        for film in ["Show/Season 1/a.mkv", "Show/Season 1/b.mkv"] {
            assert!(!path_excluded(&root, &mut state, film, MIN_FILE_SIZE));
        }
        assert_eq!(state.ignore_cache.len(), 3);
    }

    #[test]
    fn unreadable_entries_of_one_folder_are_logged_once() {
        let mut state = new_walk_state(&[]);
        for path in ["Show/a.mkv", "Show/b.mkv", "Other/c.mkv"] {
            note_unreadable_entry(&mut state, Path::new(path));
        }
        assert_eq!(state.unreadable_dirs.len(), 3);
        assert_eq!(state.unreadable_parents.len(), 2);
    }

    fn schedule(now: Instant) -> Schedule {
        Schedule {
            full_pass: now + Duration::from_secs(60),
            mtime_check: now + Duration::from_secs(30),
            library_check: None,
            database_check: None,
            look: None,
            look_from: now,
            copy_check: None,
            numbers_wait: None,
            quiet_until: now,
            failed_probes: Some(now + Duration::from_secs(10)),
            write_retry: None,
            write_delay: None,
            write_base: Duration::from_secs(WRITE_RETRY_BASE_SEC),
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
    fn a_missing_library_is_looked_at_often_and_scanned_when_its_grace_ends() {
        let now = Instant::now();
        let hours = |count: u64| now + Duration::from_secs(count * 3_600);
        let mut schedule = schedule(now);
        schedule.failed_probes = None;
        schedule.mtime_check = hours(1);
        schedule.full_pass = hours(24);
        schedule.library_missing(now, Some(hours(6)));
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::LibraryCheck, now + Duration::from_secs(60))
        );
        assert_eq!(schedule.full_pass, hours(6));
        schedule.full_pass = hours(2);
        schedule.library_missing(now, Some(hours(6)));
        assert_eq!(schedule.full_pass, hours(2));
    }

    #[test]
    fn wait_for_a_broken_film_doubles_up_to_a_day() {
        let minutes = |count: u64| Duration::from_secs(count * 60);
        let waits = std::iter::successors(Some(minutes(10)), |last| {
            Some(longer_wait(*last, minutes(10)))
        });
        let expected = [10, 20, 40, 80, 160, 320, 640, 1_280, 1_440, 1_440];
        assert!(waits.take(10).eq(expected.map(minutes)));
        assert_eq!(longer_wait(minutes(2_000), minutes(2_000)), minutes(2_000));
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
