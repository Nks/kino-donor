use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::config::Config;
use crate::progress::Progress;
use crate::sync::lock;
use crate::types::Kind;

pub fn normalize_rel(rel: &str) -> Option<String> {
    if rel.as_bytes().contains(&0) {
        return None;
    }
    let replaced = rel.replace('\\', "/");
    let mut parts = Vec::new();
    for part in replaced.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

pub(crate) fn path_or_root(rel: &str) -> &Path {
    Path::new(if rel.is_empty() { "." } else { rel })
}

pub(crate) fn canonical_relative(root: &MediaRoot, rel: &str) -> Result<String, FsError> {
    let resolved = root
        .dir()
        .canonicalize(path_or_root(rel))
        .map_err(resolve_error)?;
    let mut parts = Vec::new();
    for component in resolved.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().ok_or(FsError::NotAllowed)?;
                if part.contains('\\') {
                    return Err(FsError::NotAllowed);
                }
                parts.push(part);
            }
            Component::CurDir => {}
            _ => return Err(FsError::NotAllowed),
        }
    }
    Ok(parts.join("/"))
}

pub struct MediaRoot {
    kind: Kind,
    path: PathBuf,
    dir: Dir,
    device: u64,
    inode: u64,
    progress: Progress,
}

impl MediaRoot {
    pub fn open(kind: Kind, path: &Path) -> io::Result<MediaRoot> {
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        let metadata = dir.metadata(".")?;
        Ok(Self {
            kind,
            path: path.to_path_buf(),
            dir,
            device: metadata.dev(),
            inode: metadata.ino(),
            progress: Progress::default(),
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn dir(&self) -> &Dir {
        self.progress.step();
        &self.dir
    }

    // A film of a folder counts even if its link leaves the library, where `dir` cannot look.
    // Nothing is opened here.
    pub(crate) fn leads_to_file(&self, rel: &str) -> bool {
        std::fs::metadata(self.path.join(rel)).is_ok_and(|metadata| metadata.is_file())
    }

    pub fn open_file(&self, rel: &str) -> Result<OpenFile, FsError> {
        let normalized = normalize_rel(rel).ok_or(FsError::NotAllowed)?;
        let mut options = OpenOptions::new();
        options.read(true);
        options.custom_flags(OFlags::NONBLOCK.bits().cast_signed());
        let file = self
            .dir()
            .open_with(&normalized, &options)
            .map_err(map_open_error)?;
        opened_file(file)
    }

    pub fn open_checked(&self, rel: &str, id: FileId) -> Result<OpenFile, FsError> {
        let normalized = normalize_rel(rel).ok_or(FsError::NotAllowed)?;
        let (folders, name) = normalized
            .rsplit_once('/')
            .map_or((None, normalized.as_str()), |(folders, name)| {
                (Some(folders), name)
            });
        let mut folder = None;
        for part in folders.into_iter().flat_map(|folders| folders.split('/')) {
            let parent = folder.as_ref().map_or(self.dir.as_fd(), OwnedFd::as_fd);
            folder = Some(open_no_link(
                parent,
                part,
                OFlags::PATH | OFlags::DIRECTORY,
            )?);
        }
        let parent = folder.as_ref().map_or(self.dir.as_fd(), OwnedFd::as_fd);
        let file = open_no_link(parent, name, OFlags::RDONLY | OFlags::NONBLOCK)?;
        let opened = opened_file(cap_std::fs::File::from_std(File::from(file)))?;
        if opened.id != id {
            return Err(FsError::NotAllowed);
        }
        Ok(opened)
    }
}

fn open_no_link(parent: BorrowedFd<'_>, name: &str, flags: OFlags) -> Result<OwnedFd, FsError> {
    let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::openat(parent, name, flags, Mode::empty())
        .map_err(|error| resolve_error(error.into()))
}

fn opened_file(file: cap_std::fs::File) -> Result<OpenFile, FsError> {
    let metadata = file.metadata().map_err(map_open_error)?;
    if !metadata.file_type().is_file() {
        return Err(FsError::NotAllowed);
    }
    let mtime_ns = metadata
        .mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(metadata.mtime_nsec());
    Ok(OpenFile {
        file: file.into_std(),
        size: metadata.len(),
        mtime_ns,
        id: FileId::of(&metadata),
    })
}

pub struct OpenFile {
    pub file: File,
    pub size: u64,
    pub mtime_ns: i64,
    pub id: FileId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    pub fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    NotAllowed,
    Io(Errno),
}

impl fmt::Display for FsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FsError::NotFound => formatter.write_str("not found"),
            FsError::NotAllowed => formatter.write_str("not allowed"),
            FsError::Io(errno) => write!(formatter, "{errno}"),
        }
    }
}

impl std::error::Error for FsError {}

pub(crate) fn resolve_error(error: io::Error) -> FsError {
    match Errno::from_io_error(&error) {
        Some(Errno::LOOP | Errno::NOTDIR) => FsError::NotAllowed,
        _ => map_open_error(error),
    }
}

fn map_open_error(error: io::Error) -> FsError {
    let errno = Errno::from_io_error(&error).unwrap_or(Errno::IO);
    match error.kind() {
        _ if matches!(errno, Errno::LOOP | Errno::NOTDIR) => FsError::NotFound,
        io::ErrorKind::NotFound => FsError::NotFound,
        io::ErrorKind::PermissionDenied => FsError::NotAllowed,
        _ => FsError::Io(errno),
    }
}

pub struct Roots {
    movies_dir: PathBuf,
    tv_dir: PathBuf,
    movies: Mutex<Option<Arc<MediaRoot>>>,
    tv: Mutex<Option<Arc<MediaRoot>>>,
    progress: Progress,
}

impl Roots {
    pub fn open(config: &Config) -> Roots {
        let roots = Self {
            movies_dir: config.movies_dir.clone(),
            tv_dir: config.tv_dir.clone(),
            movies: Mutex::new(None),
            tv: Mutex::new(None),
            progress: Progress::default(),
        };
        let _ = roots.get(Kind::Movies);
        let _ = roots.get(Kind::Tv);
        roots
    }

    /// Each use of a library counts as a step.
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn get(&self, kind: Kind) -> Option<Arc<MediaRoot>> {
        match kind {
            Kind::Movies => self.get_root(kind, &self.movies_dir, &self.movies),
            Kind::Tv => self.get_root(kind, &self.tv_dir, &self.tv),
        }
    }

    fn get_root(
        &self,
        kind: Kind,
        path: &Path,
        slot: &Mutex<Option<Arc<MediaRoot>>>,
    ) -> Option<Arc<MediaRoot>> {
        let mut root = lock(slot);
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(_) => {
                *root = None;
                return None;
            }
        };
        let matches = root.as_ref().is_some_and(|cached| {
            cached.device == StdMetadataExt::dev(&metadata)
                && cached.inode == StdMetadataExt::ino(&metadata)
        });
        if !matches {
            let progress = self.progress.clone();
            *root = MediaRoot::open(kind, path)
                .ok()
                .map(|opened| Arc::new(MediaRoot { progress, ..opened }));
        }
        root.clone()
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )]

    use std::time::Duration;

    use super::*;
    use crate::progress::{ProgressWatch, Turn};

    #[test]
    fn normalization_resolves_components() {
        assert_eq!(normalize_rel("/a/./b//c"), Some("a/b/c".to_owned()));
        assert_eq!(normalize_rel("a\\b"), Some("a/b".to_owned()));
        assert_eq!(normalize_rel("a/../b"), Some("b".to_owned()));
        assert_eq!(normalize_rel("../b"), None);
        assert_eq!(normalize_rel("a/../../b"), None);
        assert_eq!(normalize_rel(""), None);
        assert_eq!(normalize_rel("a\0b"), None);
    }

    #[test]
    fn a_link_to_a_name_with_a_backslash_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a\\b.mkv"), b"film").unwrap();
        std::os::unix::fs::symlink("a\\b.mkv", temp.path().join("film.mkv")).unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        assert_eq!(
            canonical_relative(&root, "film.mkv"),
            Err(FsError::NotAllowed)
        );
    }

    #[test]
    fn opens_only_regular_files_inside_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let root_path = temp.path().join("root");
        let outside_path = temp.path().join("outside");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::create_dir(&outside_path).unwrap();
        let outside_file = outside_path.join("secret.mkv");
        std::fs::write(&outside_file, b"secret").unwrap();
        std::fs::write(root_path.join("real.mkv"), b"12345").unwrap();
        std::os::unix::fs::symlink("real.mkv", root_path.join("alias.mkv")).unwrap();
        std::os::unix::fs::symlink(&outside_file, root_path.join("escape.mkv")).unwrap();
        std::os::unix::fs::symlink(
            "../outside/secret.mkv",
            root_path.join("relative-escape.mkv"),
        )
        .unwrap();
        std::os::unix::fs::symlink("../outside", root_path.join("linked-directory")).unwrap();
        std::os::unix::fs::symlink(
            root_path.join("real.mkv"),
            root_path.join("absolute-alias.mkv"),
        )
        .unwrap();
        std::fs::create_dir(root_path.join("directory.mkv")).unwrap();
        let root_handle = std::fs::File::open(&root_path).unwrap();
        rustix::fs::mkfifoat(
            &root_handle,
            "fifo.mkv",
            rustix::fs::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let root = MediaRoot::open(Kind::Movies, &root_path).unwrap();

        assert!(root.open_file("escape.mkv").is_err());
        assert!(root.open_file("relative-escape.mkv").is_err());
        assert!(root.open_file("linked-directory/secret.mkv").is_err());
        assert!(root.open_file("absolute-alias.mkv").is_err());
        assert!(root.open_file("../outside/secret.mkv").is_err());
        assert!(matches!(
            root.open_file(outside_file.to_str().unwrap()),
            Err(FsError::NotFound)
        ));
        assert!(root.open_file("fifo.mkv").is_err());
        assert!(root.open_file("directory.mkv").is_err());

        let mut opened = root.open_file("alias.mkv").unwrap();
        assert_eq!(opened.size, 5);
        std::fs::write(root_path.join("real.mkv"), b"x").unwrap();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut opened.file, &mut contents).unwrap();
        assert_eq!(contents, b"x".to_vec());
    }

    #[test]
    fn a_checked_file_is_opened_without_following_links() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("film.mkv"), b"film").unwrap();
        std::fs::write(temp.path().join("other.mkv"), b"other").unwrap();
        std::os::unix::fs::symlink("film.mkv", temp.path().join("link.mkv")).unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        let id = root.open_file("film.mkv").unwrap().id;
        assert_eq!(root.open_checked("film.mkv", id).unwrap().size, 4);
        for (name, expected) in [
            ("link.mkv", FsError::NotAllowed),
            ("other.mkv", FsError::NotAllowed),
            ("missing.mkv", FsError::NotFound),
        ] {
            assert_eq!(root.open_checked(name, id).err(), Some(expected), "{name}");
        }
    }

    #[test]
    fn each_use_of_a_library_is_a_step() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.mkv"), b"film").unwrap();
        let roots = Roots {
            movies_dir: temp.path().to_path_buf(),
            tv_dir: temp.path().join("tv"),
            movies: std::sync::Mutex::new(None),
            tv: std::sync::Mutex::new(None),
            progress: Progress::default(),
        };
        let root = roots.get(Kind::Movies).unwrap();
        roots.progress().set_at_work(true);
        let mut watch = ProgressWatch::new(roots.progress().clone(), Duration::ZERO);
        let uses: [&dyn Fn() -> bool; 3] = [
            &|| root.dir().exists("a.mkv"),
            &|| root.open_file("a.mkv").is_ok(),
            &|| canonical_relative(&root, "a.mkv").is_ok(),
        ];
        for used in uses {
            while watch.look() != Some(Turn::StandsStill) {}
            assert!(used());
            assert_eq!(watch.look(), Some(Turn::GoesOn));
        }
    }

    #[test]
    fn roots_reopen_a_recreated_root() {
        let temp = tempfile::tempdir().unwrap();
        let root_path = temp.path().join("root");
        let moved_path = temp.path().join("moved");
        let tv_path = temp.path().join("tv");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("real.mkv"), b"old").unwrap();
        let roots = Roots {
            movies_dir: root_path.clone(),
            tv_dir: tv_path,
            movies: std::sync::Mutex::new(None),
            tv: std::sync::Mutex::new(None),
            progress: Progress::default(),
        };
        let first = roots.get(Kind::Movies).unwrap();
        assert_eq!(first.open_file("real.mkv").unwrap().size, 3);

        std::fs::rename(&root_path, &moved_path).unwrap();
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("real.mkv"), b"new").unwrap();
        let second = roots.get(Kind::Movies).unwrap();
        let mut opened = second.open_file("real.mkv").unwrap();
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut opened.file, &mut contents).unwrap();
        assert_eq!(contents, b"new".to_vec());

        let second_moved_path = temp.path().join("second-moved");
        std::fs::rename(&root_path, &second_moved_path).unwrap();
        assert!(roots.get(Kind::Movies).is_none());
    }
}
