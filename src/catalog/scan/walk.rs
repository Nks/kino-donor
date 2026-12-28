use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_std::fs::{MetadataExt, OpenOptions, OpenOptionsExt};
use log::warn;

use crate::catalog::ignore::{KinoIgnore, PathCheck, Rule, is_excluded, parse_kinoignore};
use crate::fsroot::{FsError, MediaRoot, canonical_relative, path_or_root};
use crate::types::{Kind, is_video_name};

const MIN_FILE_SIZE: u64 = 1_048_576;
const MAX_IGNORE_BYTES: u64 = 256 * 1024;
const MAX_WALK_DEPTH: usize = 64;
const COPY_WATCH: Duration = Duration::from_secs(3_600);
const MAX_RECENT: usize = 1_000;
pub(super) const UNREADABLE_MTIME: i64 = i64::MIN;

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

#[derive(Debug, Clone, Default)]
pub struct Walk {
    pub files: Vec<WalkedFile>,
    pub dirs: Vec<ScannedDir>,
    pub unreadable_dirs: HashSet<String>,
    pub vanished: HashSet<String>,
    pub recent: Vec<(String, i64)>,
    pub counts: WalkCounts,
    pub(super) rules: HashMap<String, IgnoreLoad>,
    pub(super) hidden_links: HashSet<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct IgnoreLoad {
    pub(crate) ignore: KinoIgnore,
    pub(crate) unreadable: bool,
}

impl IgnoreLoad {
    pub(crate) fn hides(
        &self,
        folder: &Path,
        check: &mut PathCheck,
        parts: &[&str],
        is_dir: bool,
        size: u64,
    ) -> bool {
        self.unreadable
            || (self.ignore.skip_all && !folder.as_os_str().is_empty())
            || check.excludes(parts, &self.ignore.rules, is_dir, Some(size))
    }
}

pub type OnExcluded<'a> = dyn FnMut(&Path, &'static str) + 'a;

pub(super) struct WalkState<'a> {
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
    hidden_links: HashSet<String>,
    depth_warned: bool,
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
        rules: state.ignore_cache,
        hidden_links: state.hidden_links,
    }
}

/// Asks only the rules that the walk could read, so that an error of the disk hides nothing.
pub(super) fn hidden_by(rules: &HashMap<String, IgnoreLoad>, rel: &str, size: u64) -> bool {
    let Some(parts) = path_part_refs(Path::new(rel)) else {
        return true;
    };
    let mut check = PathCheck::default();
    rule_folders(Path::new(rel), false)
        .into_iter()
        .filter_map(|folder| Some((folder, rules.get(folder.to_str()?)?)))
        .filter(|(_, loaded)| !loaded.unreadable || !loaded.ignore.rules.is_empty())
        .any(|(folder, loaded)| loaded.hides(folder, &mut check, &parts, false, size))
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
    let Ok(resolved) = canonical_relative(root, &child_path.to_string_lossy()) else {
        state.counts.symlink_skipped += 1;
        if target_unreadable(root, child_path) {
            state.counts.scan_errors += 1;
            state.exclude(child_path, "cannot be read");
        } else {
            state.exclude(
                child_path,
                "link is broken, absolute, leaves the library or leads to an unusable name",
            );
        }
        return;
    };
    let resolved_rel = Path::new(&resolved);
    let resolved_parts = path_part_refs(resolved_rel).unwrap_or_default();
    let Ok(target_metadata) = root.dir().metadata(path_or_root(&resolved)) else {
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
    if !is_video_name(name) || !is_video_name(&resolved) || !target_metadata.file_type().is_file() {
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
    if target_is_excluded(root, state, resolved_rel, &resolved_parts, size) {
        state.counts.excluded_files += 1;
        if is_excluded(&resolved_parts, state.env_rules, false, Some(size))
            || hidden_by(&state.ignore_cache, &resolved, size)
        {
            let link = child_path.to_string_lossy().into_owned();
            state.hidden_links.insert(link);
        }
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
    check.excludes(resolved_parts, state.env_rules, false, Some(size))
        || rule_folders(resolved, false).into_iter().any(|folder| {
            load_ignore(root, state, folder, true).hides(
                folder,
                &mut check,
                resolved_parts,
                false,
                size,
            )
        })
}

/// The folders whose .kinoignore counts for a path, from the library down.
pub(crate) fn rule_folders(path: &Path, is_dir: bool) -> Vec<&Path> {
    let mut folders: Vec<&Path> = path.ancestors().skip(usize::from(!is_dir)).collect();
    folders.reverse();
    folders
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
    options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    root.dir().open_with(path, &options)
}

pub(super) fn read_refused(root: &MediaRoot, rel: &str) -> bool {
    use rustix::fs::{Access, AtFlags, accessat};
    use rustix::io::Errno;

    matches!(
        accessat(root.dir(), rel, Access::READ_OK, AtFlags::EACCESS),
        Err(Errno::ACCESS | Errno::PERM | Errno::NOENT | Errno::NOTDIR)
    )
}

pub(super) fn open_refused(root: &MediaRoot, rel: &str) -> bool {
    matches!(
        root.open_file(rel),
        Err(FsError::NotFound | FsError::NotAllowed)
    )
}

pub(super) fn path_changed(root: &MediaRoot, rel: &str, saved: i64) -> bool {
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

pub(super) fn holds_video(root: &MediaRoot, path: &mut PathBuf, depth: usize) -> bool {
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

fn watched_mtime(metadata: &cap_std::fs::Metadata) -> i64 {
    mtime_from(metadata).max(UNREADABLE_MTIME + 1)
}

pub(super) fn mtime_from(metadata: &cap_std::fs::Metadata) -> i64 {
    metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec())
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

pub(super) fn written_lately(mtime_ns: i64) -> bool {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    now.abs_diff(u128::try_from(mtime_ns).unwrap_or(0)) < COPY_WATCH.as_nanos()
}

impl WalkState<'_> {
    pub(super) fn scan_errors(&self) -> usize {
        self.counts.scan_errors
    }

    pub(super) fn unread_rules(&self) -> Vec<String> {
        self.dirs
            .iter()
            .filter(|dir| dir.mtime_ns == UNREADABLE_MTIME)
            .map(|dir| dir.rel.clone())
            .collect()
    }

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

pub(super) fn new_walk_state(env_rules: &[Rule]) -> WalkState<'_> {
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
        hidden_links: HashSet::new(),
        depth_warned: false,
    }
}

pub(super) fn can_list(root: &MediaRoot, dir: &Path) -> bool {
    list_error(root, dir).is_none()
}

pub(super) fn list_error(root: &MediaRoot, dir: &Path) -> Option<std::io::ErrorKind> {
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

pub(super) fn kept_path_excluded(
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

pub(super) fn path_excluded(
    root: &MediaRoot,
    state: &mut WalkState<'_>,
    rel: &str,
    size: u64,
) -> bool {
    let mut excluded = |path: &str| {
        let path = Path::new(path);
        path_part_refs(path)
            .is_some_and(|parts| target_is_excluded(root, state, path, &parts, size))
    };
    excluded(rel)
        || canonical_relative(root, rel)
            .is_ok_and(|resolved| resolved != rel && excluded(&resolved))
}

#[cfg(test)]
mod exclusion_tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Instant;

    use super::*;
    use crate::catalog::ignore::parse_env;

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

    #[test]
    fn an_empty_kinoignore_hides_every_folder_but_the_library_and_an_unusable_one_all() {
        let hides = |ignore: KinoIgnore, folder: &str| {
            let unreadable = ignore.unusable;
            let film = Path::new(folder).join("film.mkv");
            let parts = path_part_refs(&film).unwrap();
            let mut check = PathCheck::default();
            let loaded = IgnoreLoad { ignore, unreadable };
            loaded.hides(Path::new(folder), &mut check, &parts, false, MIN_FILE_SIZE)
        };
        assert!(!hides(parse_kinoignore(b"", &[]), ""));
        assert!(hides(parse_kinoignore(b"", &["a".to_owned()]), "a"));
        assert!(hides(KinoIgnore::unreadable(), ""));
        assert!(hides(KinoIgnore::unreadable(), "a"));
    }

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
}
