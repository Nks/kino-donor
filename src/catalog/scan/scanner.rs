use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use log::{info, warn};

use super::schedule::{
    ScanAction, Schedule, WRITE_RETRY_BASE_SEC, WRITE_RETRY_MAX_SEC, action_wait, longer_wait,
};
use super::walk::{
    UNREADABLE_MTIME, Walk, WalkState, WalkedFile, hidden_by, holds_video, kept_path_excluded,
    list_error, mtime_from, new_walk_state, open_refused, path_changed, path_excluded,
    read_refused, walk, walk_explained, written_lately,
};
use crate::catalog::ids::merge::merge;
use crate::catalog::ids::watch::{DatabaseWatch, UnreadDatabase};
use crate::catalog::ignore::{Rule, UnmatchedRules, parse_env};
use crate::catalog::index::{Entry, Index, SharedIndex};
use crate::catalog::state::{CatalogWriter, Journal, JournalMap, Record, StateDir};
use crate::config::Config;
use crate::fsroot::{FsError, MediaRoot, Roots, canonical_relative};
use crate::progress::Progress;
use crate::shutdown::Stop;
use crate::time::unix_now;
use crate::types::{Kind, ProbeOutcome, ProviderIds, is_video_name};

pub const TRIGGER_DISTANCE: Duration = Duration::from_secs(300);
pub const RETRY_PASS: Duration = Duration::from_secs(60);
const LOOKS_PER_TRIGGER: u32 = 10;
const YIELD_MAX_SEC: u64 = 30;
const YIELD_POLL_MS: u64 = 100;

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
    pub asked_for_numbers: bool,
    pub unread_databases: Vec<UnreadDatabase>,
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
    pub unread_databases: Vec<UnreadDatabase>,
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

type Film<'i> = (Kind, Cow<'i, str>, Entry);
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

    fn try_at_once(&mut self) {
        self.wait = Duration::ZERO;
    }

    fn is_tried_at_once(&self) -> bool {
        self.wait.is_zero()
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
    lost: HashMap<(Kind, String), Instant>,
    first_scan: Option<Instant>,
    read_kinds: HashSet<Kind>,
    completed: bool,
    rules_checked: bool,
}

pub struct Scanner {
    ctx: ScanCtx,
    state: ScannerState,
    databases: DatabaseWatch,
    trigger: ScanTrigger,
}

#[derive(Clone)]
pub struct ScanTrigger {
    look_wanted: Arc<AtomicBool>,
    stop: Stop,
}

impl ScanTrigger {
    pub fn look_soon(&self) {
        if !self.look_wanted.swap(true, Ordering::SeqCst) {
            self.stop.wake();
        }
    }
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
    lost: HashMap<(Kind, String), Instant>,
    loss_seen: Option<Instant>,
    unread_rules: Vec<String>,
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
    listed_dirs: HashMap<PathBuf, Option<std::io::ErrorKind>>,
    unreadable_dirs: HashSet<String>,
}

impl<'a> LateCheck<'a> {
    fn new(root: Option<Arc<MediaRoot>>, env_rules: &'a [Rule]) -> Self {
        Self {
            root,
            walk: new_walk_state(env_rules),
            listed_dirs: HashMap::new(),
            unreadable_dirs: HashSet::new(),
        }
    }

    fn film(&mut self, rel: &str, size: u64) -> LateState {
        if self.hides(rel, size) {
            return LateState::Hidden;
        }
        match self.list_error_above(rel) {
            Some(std::io::ErrorKind::PermissionDenied) => return LateState::Refused,
            Some(std::io::ErrorKind::NotFound) | None => {}
            Some(_) => return LateState::Failed,
        }
        let Some(root) = self.root.as_ref() else {
            return LateState::Failed;
        };
        let path = Path::new(rel);
        match canonical_relative(root, rel) {
            Ok(resolved) => {
                if resolved != rel && (!is_video_name(&resolved) || self.hides(&resolved, size)) {
                    return LateState::Hidden;
                }
                LateState::Present
            }
            Err(_) => match root.dir().metadata(path).map_err(|error| error.kind()) {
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
        let in_place = folder.as_os_str().is_empty()
            || folder.to_str().is_some_and(|folder| {
                canonical_relative(root, folder).is_ok_and(|resolved| resolved == folder)
            });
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
        self.list_error_above(rel);
        let errors = self.walk.scan_errors();
        let hidden = self.rules_hide(rel, size);
        if !hidden || self.walk.scan_errors() == errors {
            return hidden;
        }
        // The folder may have failed since it was listed, and then its rules are unknown.
        self.listed_dirs
            .retain(|dir, _| !Path::new(rel).starts_with(dir));
        self.list_error_above(rel).is_none() || self.rules_hide(rel, size)
    }

    fn rules_hide(&mut self, rel: &str, size: u64) -> bool {
        let readable = self
            .root
            .as_deref()
            .filter(|_| !self.unreadable_dirs.contains(""));
        kept_path_excluded(readable, &mut self.walk, &self.unreadable_dirs, rel, size)
    }

    /// The `.kinoignore` files that could not be read although their folders can.
    fn unread_rules(&mut self) -> Vec<String> {
        let mut unread = self.walk.unread_rules();
        unread.retain(|rel| self.list_error_above(rel).is_none());
        unread
    }

    /// Lists each folder above a film once, from the library down to the first one that fails.
    fn list_error_above(&mut self, rel: &str) -> Option<std::io::ErrorKind> {
        let root = self.root.as_deref()?;
        let folders: Vec<&Path> = Path::new(rel).ancestors().skip(1).collect();
        folders.into_iter().rev().find_map(|dir| {
            if let Some(known) = self.listed_dirs.get(dir) {
                return *known;
            }
            let error = list_error(root, dir);
            self.listed_dirs.insert(dir.to_owned(), error);
            if error.is_some() {
                self.unreadable_dirs
                    .insert(dir.to_string_lossy().into_owned());
            }
            error
        })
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
            databases: DatabaseWatch::new(&ctx.config),
            trigger: ScanTrigger {
                look_wanted: Arc::default(),
                stop: ctx.stop.clone(),
            },
            ctx,
            state,
        }
    }

    pub fn trigger(&self) -> ScanTrigger {
        self.trigger.clone()
    }

    pub fn progress(&self) -> Progress {
        self.ctx.roots.progress().clone()
    }

    pub fn scan_once(&mut self) -> ScanSummary {
        if self.ctx.stop.is_set() {
            return ScanSummary::default().ended(PassEnd::Aborted);
        }
        let started = Instant::now();
        self.databases.begin_pass();
        let summary = self.run_pass(Self::scan_library);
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
            let not_probed = self.state.failed.len();
            if not_opened > 0 {
                line += &format!(
                    "; files and folders that could not be opened: {not_opened} \
                     (the command scan lists them)"
                );
            }
            if not_probed > 0 {
                line += &format!(
                    "; films that ffprobe could not read: {not_probed} \
                     (they are published without details; the log names them, at most 20 an hour)"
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

    fn run_pass(&mut self, work: impl FnOnce(&mut Self, Pass) -> ScanSummary) -> ScanSummary {
        (self.ctx.begin_pass)();
        let pass = Pass {
            journal_map: self.ctx.state.load_journal(),
            ..Pass::default()
        };
        let summary = work(self, pass);
        (self.ctx.end_pass)(summary.completed());
        summary
    }

    fn scan_library(&mut self, mut pass: Pass) -> ScanSummary {
        let had_catalog = self.ctx.index.is_ready();
        let previous_index = self.ctx.index.load();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        self.state.first_scan.get_or_insert_with(Instant::now);
        let completed = self.state.completed;
        let mut read_kinds = self.state.read_kinds.clone();
        let mut dirs: HashMap<String, i64> = HashMap::new();
        let mut recent = HashMap::new();
        let mut plan = CatalogPlan::new(&self.ctx.state);
        let mut any_root = false;
        let mut missed = Vec::new();
        let mut unopened = Vec::new();
        let mut unmatched =
            (!self.state.rules_checked).then(|| UnmatchedRules::new(&self.ctx.config.exclude_dirs));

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
            let unread = root.is_none() || walked.unreadable_dirs.contains("");
            if unread || (walked.counts.entries == 0 && previous_index.count(kind) > 0) {
                unmatched = None;
            }
            let mut files = walked.files;
            files.sort_unstable_by(|left, right| left.rel.cmp(&right.rel));
            let mut missed_here = films_except(&previous_index, kind, &files);
            missed_here.retain(|(_, rel, entry)| {
                !walked.hidden_links.contains(rel.as_ref())
                    && !hidden_by(&walked.rules, rel, entry.size)
            });
            let Some(root) = root.as_deref().filter(|_| !files.is_empty()) else {
                if !read_kinds.contains(&kind) {
                    self.set_aside(&mut pass, &previous_index, kind);
                    continue;
                }
                let unreadable = &walked.unreadable_dirs;
                let readable = root.as_deref().filter(|_| !unreadable.contains(""));
                let mut state = new_walk_state(&env_rules);
                missed_here.retain(|(_, rel, entry)| {
                    !kept_path_excluded(readable, &mut state, unreadable, rel, entry.size)
                });
                if missed_here.is_empty()
                    || readable.is_some_and(|root| holds_video(root, &mut PathBuf::new(), 0))
                {
                    missed.extend(missed_here);
                    continue;
                }
                let (kept, newly_lost) = self.in_grace(&mut pass, missed_here.iter().collect());
                if kept.is_empty() {
                    continue;
                }
                if newly_lost > 0 {
                    warn!(
                        "media root {} missing or empty; preserving previous catalog for {:?}",
                        kind.as_str(),
                        self.ctx.config.root_missing_grace
                    );
                    plan.start_writing();
                }
                pass.summary.preserved += kept.len();
                pass.summary.roots_failed.push(kind);
                for (_, _, entry) in kept {
                    if entry.probe_failed
                        && let Some(record) = self.previous_record(*entry)
                    {
                        self.carry_failed(&mut pass, &record);
                    }
                    plan.keep(entry.offset);
                }
                continue;
            };
            read_kinds.insert(kind);
            missed.extend(missed_here);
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
                            unopened.push((kind, Cow::Owned(rel), entry));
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
            pass.summary.roots_failed = Kind::ALL.to_vec();
            return pass.summary.ended(PassEnd::NoLibrary);
        }
        let changed = self.dirs_changed(&dirs);
        let look_at_all = changed || !unopened.is_empty();
        missed.extend(unopened);
        if look_at_all || !missed.is_empty() {
            self.settle_plan(
                &mut pass,
                &mut plan,
                &previous_index,
                &env_rules,
                look_at_all,
                &missed,
            );
            if self.ctx.stop.is_set() {
                return pass.summary.ended(PassEnd::Aborted);
            }
            let unread_rules = pass.unread_rules.drain(..);
            dirs.extend(unread_rules.map(|key| (key, UNREADABLE_MTIME)));
        }
        self.state.lost = std::mem::take(&mut pass.lost);
        if self.state.saved_dirs != dirs
            && let Err(error) = self.ctx.state.save_dirs(&dirs)
        {
            warn!("cannot save the scanned folders: {error}");
            return pass.summary.ended(PassEnd::NotSaved);
        }
        let changed_meanwhile = !completed && changed;
        let previous_len = previous_index.len();
        let finished = plan.finish(previous_len, had_catalog);
        let summary = self.finish_pass(pass, finished, previous_len, changed_meanwhile, |state| {
            state.saved_dirs = dirs;
            state.recent = recent;
            state.read_kinds = read_kinds;
            state.completed = true;
        });
        if summary.completed()
            && summary.roots_failed.is_empty()
            && let Some(rules) = unmatched
        {
            self.state.rules_checked = true;
            if let Some(warning) = rules.warning() {
                warn!("{warning}");
            }
        }
        summary
    }

    pub fn retry_failed_probes(&mut self) -> ScanSummary {
        if self.ctx.stop.is_set() {
            return ScanSummary::default().ended(PassEnd::Aborted);
        }
        let started = Instant::now();
        if self.failed_due_instant().is_none_or(|due| due > started) {
            return ScanSummary::default();
        }
        self.run_pass(|scanner, pass| scanner.retry_files(pass, started))
    }

    fn retry_files(&mut self, mut pass: Pass, started: Instant) -> ScanSummary {
        let had_catalog = self.ctx.index.is_ready();
        let previous_index = self.ctx.index.load();
        let env_rules = parse_env(&self.ctx.config.exclude_dirs);
        let mut locked = Vec::new();
        let mut unopened = Vec::new();
        let mut plan = CatalogPlan::new(&self.ctx.state);
        for kind in Kind::ALL {
            if !self.state.read_kinds.contains(&kind) {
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
            let known = self.state.failed.get(&key).copied();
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
        due.sort_by_key(|(film, _, _)| (!film.is_tried_at_once(), film.due()));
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
            let mut walk = new_walk_state(&env_rules);
            if path_excluded(&root, &mut walk, rel, entry.size) {
                let unread_rules = walk.unread_rules().into_iter();
                locked.extend(unread_rules.map(|rel| encode_dir_key(*kind, &rel)));
                if let Some(parent) = Path::new(rel).parent().and_then(Path::to_str)
                    && !parent.is_empty()
                    && root.dir().read_dir(parent).is_err()
                {
                    locked.push(encode_dir_key(*kind, parent));
                    unopened.push((*kind, Cow::Owned(rel.clone()), entry));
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
        if self.mtime_changed() || !unopened.is_empty() {
            self.settle_plan(
                &mut pass,
                &mut plan,
                &previous_index,
                &env_rules,
                true,
                &unopened,
            );
            if self.ctx.stop.is_set() {
                return pass.summary.ended(PassEnd::Aborted);
            }
        }
        locked.append(&mut pass.unread_rules);
        self.state.lost.extend(pass.lost.drain());
        let previous_len = previous_index.len();
        let finished = plan.finish(previous_len, had_catalog);
        self.finish_pass(pass, finished, previous_len, false, |state| {
            for key in locked {
                state.saved_dirs.insert(key, UNREADABLE_MTIME);
            }
        })
    }

    fn finish_pass(
        &mut self,
        mut pass: Pass,
        finished: std::io::Result<Option<Index>>,
        previous_len: usize,
        changed_meanwhile: bool,
        update: impl FnOnce(&mut ScannerState),
    ) -> ScanSummary {
        let finished = match finished {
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
        self.state.failed = pass.take_failed(self.ctx.config.probe_fail_retry);
        update(&mut self.state);
        if pass.journal.is_some() || !pass.journal_map.is_empty() || pass.set_aside_grew {
            if let Err(error) = self.ctx.state.clear_journal() {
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
        pass.summary.asked_for_numbers = true;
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

    fn open_journal<'p>(&self, pass: &'p mut Pass) -> Option<&'p mut Journal> {
        if pass.journal.is_none() {
            let flush_every = self.ctx.config.probe_cache_flush_every;
            match self.ctx.state.journal(flush_every) {
                Ok(journal) => pass.journal = Some(journal),
                Err(error) => pass.journal_failed(&error),
            }
        }
        pass.journal.as_mut()
    }

    fn failed_film_changed(&mut self) -> bool {
        let index = self.ctx.index.load();
        let mut found = false;
        for kind in Kind::ALL {
            let Some(root) = self.ctx.roots.get(kind) else {
                continue;
            };
            for ((_, rel), film) in self
                .state
                .failed
                .iter_mut()
                .filter(|((of, _), _)| *of == kind)
            {
                let (Some(entry), Ok(metadata)) = (index.get(kind, rel), root.dir().metadata(rel))
                else {
                    continue;
                };
                if (entry.size, entry.mtime_ns) != (metadata.len(), mtime_from(&metadata)) {
                    film.try_at_once();
                    found = true;
                }
            }
        }
        found
    }

    pub fn mtime_changed(&self) -> bool {
        self.dirs_changed(&self.state.saved_dirs)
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

    pub fn run(&mut self) {
        if self.ctx.stop.is_set() {
            return;
        }
        let progress = self.progress();
        progress.set_at_work(true);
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
            let wanted =
                || schedule.look.is_none() && self.trigger.look_wanted.load(Ordering::SeqCst);
            progress.set_at_work(false);
            if self.ctx.stop.wait_or(wait, wanted) {
                return;
            }
            progress.set_at_work(true);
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
                    } else if self.failed_film_changed() {
                        schedule.failed_probes = Some(finished);
                    }
                }
                ScanAction::LibraryCheck => {
                    let changed = missing
                        .iter()
                        .any(|kind| self.library_changed(*kind, &self.state.saved_dirs));
                    let finished = Instant::now();
                    schedule.library_check = Some(finished + schedule.write_base);
                    if changed {
                        schedule.trigger("A missing media folder has changed", finished);
                    }
                }
                ScanAction::DatabaseCheck => {
                    let changed = self.databases.changed();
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
                    self.trigger.look_wanted.store(false, Ordering::SeqCst);
                    let changed = self.mtime_changed() || self.databases.changed();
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
        let watched = !interval.is_zero() && !self.databases.is_empty();
        watched.then(|| now + interval)
    }

    fn next_copy_check(&self, now: Instant) -> Option<Instant> {
        let copying = !self.state.recent.is_empty();
        copying.then(|| now + self.ctx.trigger_distance)
    }

    fn copy_ended(&mut self) -> bool {
        let mut ended = false;
        self.state.recent.retain(|(kind, rel), film| {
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

    fn after_full(&mut self, schedule: &mut Schedule, summary: &ScanSummary, finished: Instant) {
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
            let index = self.ctx.index.load();
            let kept = |(kind, rel): &(Kind, String)| index.get(*kind, rel).is_some();
            let lost = self.state.lost.iter().filter(|(film, _)| kept(film));
            let since = lost.map(|(_, at)| *at).min();
            let grace_end = since.and_then(|at| at.checked_add(self.ctx.config.root_missing_grace));
            schedule.library_missing(finished, grace_end);
        }
        schedule.copy_check = self.next_copy_check(finished);
        if summary.asked_for_numbers {
            self.databases.was_read(&summary.unread_databases);
        }
        let lost = self.databases.lost(&summary.unread_databases);
        schedule.numbers_wait = lost.map(|database| {
            let wait = match schedule.numbers_wait {
                Some(wait) => (wait * 2).min(self.ctx.config.rescan_interval),
                None => {
                    warn!(
                        "{database}; films keep their last numbers, and the agent scans again soon"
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

    fn set_aside(&self, pass: &mut Pass, previous_index: &Index, kind: Kind) {
        let first_scan = self.state.first_scan;
        let in_grace =
            first_scan.is_none_or(|at| at.elapsed() < self.ctx.config.root_missing_grace);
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
        let saved = self.ctx.state.journal(usize::MAX).and_then(|mut journal| {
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

    /// Returns the lost films that may stay, and how many of them were not lost before.
    fn in_grace<'f, 'i>(
        &self,
        pass: &mut Pass,
        mut films: Vec<&'f Film<'i>>,
    ) -> (Vec<&'f Film<'i>>, usize) {
        let now = *pass.loss_seen.get_or_insert_with(Instant::now);
        let mut newly_lost = 0;
        films.retain(|(kind, rel, _)| {
            let film = (*kind, rel.to_string());
            let known = self.state.lost.get(&film).copied();
            let since = known.unwrap_or(now);
            let stays = since.elapsed() < self.ctx.config.root_missing_grace;
            newly_lost += usize::from(stays && known.is_none());
            // Its time stays over if the list without it cannot be saved.
            pass.lost.insert(film, since);
            stays
        });
        (films, newly_lost)
    }

    /// Without `look_at_all` nothing has changed since the walk, so a missing film has really left.
    fn settle_plan(
        &self,
        pass: &mut Pass,
        plan: &mut CatalogPlan<'_>,
        previous: &Index,
        env_rules: &[Rule],
        look_at_all: bool,
        unopened: &[Film<'_>],
    ) {
        let mut left_out = HashSet::new();
        for kind in Kind::ALL {
            let mut check = LateCheck::new(self.ctx.roots.get(kind), env_rules);
            let mut gone = Vec::new();
            let mut present = !look_at_all;
            plan.visit(previous, |film_kind, rel, size| {
                if !look_at_all || film_kind != kind || self.ctx.stop.is_set() {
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
            for film in unopened.iter().filter(|(of, _, _)| *of == kind) {
                match check.missed_film(&film.1, &film.2) {
                    LateState::Unchanged => {
                        present = true;
                        kept.push(film);
                    }
                    LateState::Present => present = true,
                    LateState::Hidden => {}
                    LateState::Failed => lost.push((true, film)),
                    LateState::Gone | LateState::Refused => lost.push((false, film)),
                }
            }
            let unread_rules = check.unread_rules().into_iter();
            pass.unread_rules
                .extend(unread_rules.map(|rel| encode_dir_key(kind, &rel)));
            if present {
                left_out.extend(gone);
                lost.retain(|(failed, _)| *failed);
            }
            let lost = lost.into_iter().map(|(_, film)| film).collect();
            let (in_grace, newly_lost) = self.in_grace(pass, lost);
            if newly_lost > 0 {
                warn!(
                    "media root {} failed during the scan; keeping {newly_lost} saved files for {:?}",
                    kind.as_str(),
                    self.ctx.config.root_missing_grace
                );
            }
            kept.extend(in_grace);
            if !kept.is_empty() && !pass.summary.roots_failed.contains(&kind) {
                pass.summary.roots_failed.push(kind);
            }
            for (_, rel, entry) in kept {
                pass.summary.preserved += 1;
                if entry.probe_failed {
                    let film = (kind, rel.to_string());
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
            let known = self.state.failed.get(&key).copied();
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
        let last = self.state.failed.get(film).map(|film| film.wait);
        last.unwrap_or(self.ctx.config.probe_fail_retry)
    }

    fn failed_due_instant(&self) -> Option<Instant> {
        self.state.failed.values().map(FailedFilm::due).min()
    }
}

fn catalog_order(index: &Index) -> Vec<(Kind, &str, Entry)> {
    let mut entries: Vec<(Kind, &str, Entry)> = index
        .iter()
        .map(|((kind, rel), entry)| (*kind, rel.as_ref(), *entry))
        .collect();
    entries.sort_unstable_by_key(|(_, _, entry)| entry.offset);
    entries
}

fn films_except<'i>(previous: &'i Index, kind: Kind, found: &[WalkedFile]) -> Vec<Film<'i>> {
    let mut films: Vec<Film<'_>> = previous
        .iter()
        .filter(|((of, rel), _)| {
            *of == kind
                && found
                    .binary_search_by(|file| file.rel.as_str().cmp(rel))
                    .is_err()
        })
        .map(|((_, rel), entry)| (kind, Cow::Borrowed(rel.as_ref()), *entry))
        .collect();
    films.sort_unstable_by_key(|(_, _, entry)| entry.offset);
    films
}

fn encode_dir_key(kind: Kind, rel: &str) -> String {
    format!("{}\u{0}{rel}", kind.as_str())
}

fn saved_attempt(at_unix: u64, retry: Duration) -> Instant {
    let since = Duration::from_secs(unix_now().saturating_sub(at_unix));
    let now = Instant::now();
    now.checked_sub(since.min(retry)).unwrap_or(now)
}

#[cfg(test)]
mod late_check_tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_folder_that_fails_after_its_listing_hides_no_film() {
        for folder in ["", "a"] {
            let temp = tempfile::tempdir().unwrap();
            let failing = temp.path().join(folder);
            std::fs::create_dir_all(temp.path().join("a/b")).unwrap();
            std::fs::write(failing.join(".kinoignore"), "other\n").unwrap();
            let root = Arc::new(MediaRoot::open(Kind::Movies, temp.path()).unwrap());
            let mut check = LateCheck::new(Some(root), &[]);
            assert_eq!(check.list_error_above("a/b/film.mkv"), None);
            std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o000)).unwrap();
            let states = ["a/b/film.mkv", "a/b/next.mkv"].map(|film| check.film(film, 1));
            std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                states
                    .iter()
                    .all(|state| matches!(state, LateState::Refused)),
                "failing folder: {folder:?}"
            );
        }
    }
}
