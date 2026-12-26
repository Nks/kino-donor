use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use rustix::fs::OFlags;
use serde::de::{DeserializeOwned, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::index::{Entry, Index};
use crate::types::{Kind, ProbeMeta, ProbeOutcome, ProviderIds};

pub const CATALOG_FILE: &str = "catalog.v1.jsonl";
pub const PUBLISH_FILE: &str = "publish.v1.json";
pub const PUBLISH_META_FILE: &str = "publish.v1.meta";
pub const DIRS_FILE: &str = "dirs.v1.jsonl";
pub const JOURNAL_FILE: &str = "journal.v1.jsonl";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub kind: Kind,
    pub path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub probe: ProbeOutcome,
    pub ids: ProviderIds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Publish {
    pub path: PathBuf,
    pub len: u64,
    pub sha256: String,
    pub items: usize,
}

#[derive(Clone)]
pub struct StateDir {
    pub path: PathBuf,
    dir: Arc<Dir>,
    catalog_validated: Arc<AtomicBool>,
}

impl fmt::Debug for StateDir {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StateDir")
            .field("path", &self.path)
            .finish()
    }
}

impl From<&StateDir> for StateDir {
    fn from(value: &StateDir) -> Self {
        value.clone()
    }
}

impl StateDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(path)?;
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        let state = Self {
            path: path.to_path_buf(),
            dir: Arc::new(dir),
            catalog_validated: Arc::new(AtomicBool::new(false)),
        };
        let (probe_name, probe_file) = create_temp(&state, "write-test")?;
        drop(probe_file);
        state.dir.remove_file(&probe_name)?;
        state.sync_dir()?;
        Ok(state)
    }

    pub fn dir(&self) -> &Dir {
        self.dir.as_ref()
    }

    pub fn writer(&self) -> io::Result<CatalogWriter> {
        CatalogWriter::new(self)
    }

    pub fn catalog_writer(&self) -> io::Result<CatalogWriter> {
        self.writer()
    }

    pub fn journal(&self, flush_every: usize) -> io::Result<Journal> {
        Journal::new(self, flush_every)
    }

    pub fn dirs(&self) -> Dirs {
        Dirs::new(self)
    }

    pub fn save_dirs<I>(&self, entries: I) -> io::Result<()>
    where
        I: IntoIterator,
        I::Item: IntoDirEntry,
    {
        self.dirs().save(entries)
    }

    pub fn load_dirs(&self) -> HashMap<String, i64> {
        self.dirs().load()
    }

    pub fn load_journal(&self) -> JournalMap {
        read_journal(self).unwrap_or_default()
    }

    pub fn load_index(&self) -> Option<Index> {
        let (index, exists) = match self.scan_catalog() {
            Ok(value) => value,
            Err(_) => return None,
        };
        if !exists {
            return None;
        }
        self.set_catalog_validated(false);
        if self.rebuild_publish().is_err() {
            return None;
        }
        Some(index)
    }

    pub fn publish(&self) -> Option<Publish> {
        if !self.catalog_validated() && self.catalog_exists() {
            return self.rebuild_publish().ok();
        }
        match self.valid_publish() {
            Ok(Some(publish)) => Some(publish),
            _ => self.rebuild_publish().ok(),
        }
    }

    pub fn read_record(&self, offset: u64) -> io::Result<Record> {
        let mut file = open_read(self, CATALOG_FILE)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let count = reader.read_until(b'\n', &mut line)?;
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, "record not found"));
        }
        serde_json::from_slice(&line).map_err(json_error)
    }

    fn scan_catalog(&self) -> io::Result<(Index, bool)> {
        let file = match open_read(self, CATALOG_FILE) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((Index::new(), false));
            }
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file);
        let mut index = Index::new();
        let mut offset = 0_u64;
        loop {
            let mut line = Vec::new();
            let count = reader.read_until(b'\n', &mut line)?;
            if count == 0 {
                break;
            }
            let record_offset = offset;
            let line_len = u64::try_from(count)
                .map_err(|_| io::Error::other("catalog line length overflow"))?;
            offset = offset
                .checked_add(line_len)
                .ok_or_else(|| io::Error::other("catalog offset overflow"))?;
            if let Ok(record) = serde_json::from_slice::<Record>(&line) {
                let entry = Entry {
                    size: record.size,
                    mtime_ns: record.mtime_ns,
                    offset: record_offset,
                    probe_failed: matches!(&record.probe, ProbeOutcome::Failed { .. }),
                };
                index.insert(record.kind, record.path.clone().into_boxed_str(), entry);
            }
        }
        Ok((index, true))
    }

    fn valid_publish(&self) -> io::Result<Option<Publish>> {
        let meta: PublishMeta = read_json_file(self, PUBLISH_META_FILE)?;
        let file = open_read(self, PUBLISH_FILE)?;
        let metadata = file.metadata()?;
        if metadata.len() != meta.len {
            return Ok(None);
        }
        let (items, sha256, len) = inspect_publish(file)?;
        if len != meta.len || sha256.as_str() != meta.sha256.as_str() || items != meta.items {
            return Ok(None);
        }
        Ok(Some(Publish {
            path: self.path.join(PUBLISH_FILE),
            len: meta.len,
            sha256: meta.sha256,
            items: meta.items,
        }))
    }

    fn rebuild_publish(&self) -> io::Result<Publish> {
        self.set_catalog_validated(false);
        let file = open_read(self, CATALOG_FILE)?;
        let mut reader = BufReader::new(file);
        let mut output = PublishOutput::create(self)?;
        loop {
            let mut line = Vec::new();
            let count = reader.read_until(b'\n', &mut line)?;
            if count == 0 {
                break;
            }
            if let Ok(record) = serde_json::from_slice::<Record>(&line) {
                output.push(&record)?;
            }
        }
        let (writer, publish) = output.finish()?;
        writer.finish()?;
        let meta = PublishMeta {
            len: publish.len,
            sha256: publish.sha256.clone(),
            items: publish.items,
        };
        let bytes = serde_json::to_vec(&meta).map_err(json_error)?;
        write_atomic(self, PUBLISH_META_FILE, &bytes)?;
        self.set_catalog_validated(true);
        Ok(publish)
    }

    fn catalog_exists(&self) -> bool {
        match open_read(self, CATALOG_FILE) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(_) => true,
        }
    }

    fn catalog_validated(&self) -> bool {
        self.catalog_validated.load(Ordering::Acquire)
    }

    fn set_catalog_validated(&self, value: bool) {
        self.catalog_validated.store(value, Ordering::Release);
    }

    fn sync_dir(&self) -> io::Result<()> {
        let owned = self.dir.as_fd().try_clone_to_owned()?;
        File::from(owned).sync_all()
    }
}

struct AtomicWriter {
    state: StateDir,
    final_name: &'static str,
    temp_name: String,
    file: BufWriter<File>,
}

impl AtomicWriter {
    fn create(state: &StateDir, final_name: &'static str) -> io::Result<Self> {
        let (temp_name, file) = create_temp(state, final_name)?;
        Ok(Self {
            state: state.clone(),
            final_name,
            temp_name,
            file: BufWriter::new(file),
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    fn finish(mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        let dir = self.state.dir.as_ref();
        dir.rename(&self.temp_name, dir, self.final_name)?;
        self.state.sync_dir()
    }
}

struct PublishOutput {
    writer: AtomicWriter,
    hash: Sha256,
    len: u64,
    items: usize,
}

impl PublishOutput {
    fn create(state: &StateDir) -> io::Result<Self> {
        let mut output = Self {
            writer: AtomicWriter::create(state, PUBLISH_FILE)?,
            hash: Sha256::new(),
            len: 0,
            items: 0,
        };
        output.write_bytes(b"[")?;
        Ok(output)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let addition =
            u64::try_from(bytes.len()).map_err(|_| io::Error::other("publish length overflow"))?;
        let next_len = self
            .len
            .checked_add(addition)
            .ok_or_else(|| io::Error::other("publish length overflow"))?;
        self.writer.write_all(bytes)?;
        self.hash.update(bytes);
        self.len = next_len;
        Ok(())
    }

    fn push(&mut self, record: &Record) -> io::Result<()> {
        let next_items = self
            .items
            .checked_add(1)
            .ok_or_else(|| io::Error::other("publish item count overflow"))?;
        let mut bytes = Vec::new();
        if self.items != 0 {
            bytes.push(b',');
        }
        write_publish_item(&mut bytes, record)?;
        self.write_bytes(&bytes)?;
        self.items = next_items;
        Ok(())
    }

    fn finish(mut self) -> io::Result<(AtomicWriter, Publish)> {
        self.write_bytes(b"]")?;
        let len = self.len;
        let items = self.items;
        let digest = std::mem::replace(&mut self.hash, Sha256::new()).finalize();
        let sha256 = hex_digest(&digest);
        let path = self.writer.state.path.join(PUBLISH_FILE);
        Ok((
            self.writer,
            Publish {
                path,
                len,
                sha256,
                items,
            },
        ))
    }
}

pub struct CatalogWriter {
    state: StateDir,
    catalog: AtomicWriter,
    publish: PublishOutput,
    index: Index,
    offset: u64,
    failed: bool,
}

impl CatalogWriter {
    pub fn new<S>(state: S) -> io::Result<Self>
    where
        S: Into<StateDir>,
    {
        let state = state.into();
        let catalog = AtomicWriter::create(&state, CATALOG_FILE)?;
        let publish = PublishOutput::create(&state)?;
        Ok(Self {
            state,
            catalog,
            publish,
            index: Index::new(),
            offset: 0,
            failed: false,
        })
    }

    pub fn push(&mut self, record: &Record) -> io::Result<u64> {
        if self.failed {
            return Err(io::Error::other("catalog writer is in a failed state"));
        }
        match self.push_inner(record) {
            Ok(offset) => Ok(offset),
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    fn push_inner(&mut self, record: &Record) -> io::Result<u64> {
        let offset = self.offset;
        let mut catalog_bytes = serde_json::to_vec(record).map_err(json_error)?;
        catalog_bytes.push(b'\n');
        let line_len = u64::try_from(catalog_bytes.len())
            .map_err(|_| io::Error::other("catalog line length overflow"))?;
        let next_offset = self
            .offset
            .checked_add(line_len)
            .ok_or_else(|| io::Error::other("catalog offset overflow"))?;
        self.catalog.write_all(&catalog_bytes)?;
        self.publish.push(record)?;
        let entry = Entry {
            size: record.size,
            mtime_ns: record.mtime_ns,
            offset,
            probe_failed: matches!(&record.probe, ProbeOutcome::Failed { .. }),
        };
        self.index
            .insert(record.kind, record.path.clone().into_boxed_str(), entry);
        self.offset = next_offset;
        Ok(offset)
    }

    pub fn finish(self) -> io::Result<(Index, Publish)> {
        if self.failed {
            return Err(io::Error::other("catalog writer is in a failed state"));
        }
        let CatalogWriter {
            state,
            catalog,
            publish,
            index,
            offset: _,
            failed: _,
        } = self;
        state.set_catalog_validated(false);
        let (publish_writer, publish) = publish.finish()?;
        catalog.finish()?;
        publish_writer.finish()?;
        let meta = PublishMeta {
            len: publish.len,
            sha256: publish.sha256.clone(),
            items: publish.items,
        };
        let bytes = serde_json::to_vec(&meta).map_err(json_error)?;
        write_atomic(&state, PUBLISH_META_FILE, &bytes)?;
        state.set_catalog_validated(true);
        Ok((index, publish))
    }
}

pub type JournalKey = (Kind, String, u64, i64);
pub type JournalMap = HashMap<JournalKey, ProbeOutcome>;

#[derive(Debug)]
pub struct Journal {
    state: StateDir,
    flush_every: usize,
    inner: Mutex<JournalInner>,
}

#[derive(Debug)]
struct JournalInner {
    file: Option<File>,
    since_flush: usize,
}

impl Journal {
    pub fn new<S>(state: S, flush_every: usize) -> io::Result<Self>
    where
        S: Into<StateDir>,
    {
        let state = state.into();
        let file = open_append(&state, JOURNAL_FILE)?;
        state.sync_dir()?;
        Ok(Self {
            state,
            flush_every: flush_every.max(1),
            inner: Mutex::new(JournalInner {
                file: Some(file),
                since_flush: 0,
            }),
        })
    }

    pub fn append(&self, record: &Record) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(record).map_err(json_error)?;
        bytes.push(b'\n');
        let mut inner = lock(&self.inner);
        if inner.file.is_none() {
            inner.file = Some(open_append(&self.state, JOURNAL_FILE)?);
        }
        let next_since_flush = inner.since_flush.saturating_add(1);
        {
            let file = inner
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("journal is not open"))?;
            file.write_all(&bytes)?;
            if next_since_flush >= self.flush_every {
                file.sync_all()?;
            }
        }
        if next_since_flush >= self.flush_every {
            self.state.sync_dir()?;
        }
        inner.since_flush = if next_since_flush >= self.flush_every {
            0
        } else {
            next_since_flush
        };
        Ok(())
    }

    pub fn load(&self) -> JournalMap {
        self.try_load().unwrap_or_default()
    }

    pub fn try_load(&self) -> io::Result<JournalMap> {
        let _inner = lock(&self.inner);
        read_journal(&self.state)
    }

    pub fn clear(&self) -> io::Result<()> {
        let mut inner = lock(&self.inner);
        drop(inner.file.take());
        inner.since_flush = 0;
        match self.state.dir.remove_file(JOURNAL_FILE) {
            Ok(()) => self.state.sync_dir(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub path: String,
    pub mtime_ns: i64,
}

pub trait IntoDirEntry {
    fn into_dir_entry(self) -> (String, i64);
}

impl IntoDirEntry for DirEntry {
    fn into_dir_entry(self) -> (String, i64) {
        (self.path, self.mtime_ns)
    }
}

impl IntoDirEntry for &DirEntry {
    fn into_dir_entry(self) -> (String, i64) {
        (self.path.clone(), self.mtime_ns)
    }
}

impl<P> IntoDirEntry for (P, i64)
where
    P: AsRef<str>,
{
    fn into_dir_entry(self) -> (String, i64) {
        (self.0.as_ref().to_owned(), self.1)
    }
}

impl<P> IntoDirEntry for (P, &i64)
where
    P: AsRef<str>,
{
    fn into_dir_entry(self) -> (String, i64) {
        (self.0.as_ref().to_owned(), *self.1)
    }
}

impl<P> IntoDirEntry for &(P, i64)
where
    P: AsRef<str>,
{
    fn into_dir_entry(self) -> (String, i64) {
        (self.0.as_ref().to_owned(), self.1)
    }
}

impl<P> IntoDirEntry for &(P, &i64)
where
    P: AsRef<str>,
{
    fn into_dir_entry(self) -> (String, i64) {
        (self.0.as_ref().to_owned(), *self.1)
    }
}

#[derive(Debug, Clone)]
pub struct Dirs {
    state: StateDir,
}

impl Dirs {
    pub fn new<S>(state: S) -> Self
    where
        S: Into<StateDir>,
    {
        Self {
            state: state.into(),
        }
    }

    pub fn save<I>(&self, entries: I) -> io::Result<()>
    where
        I: IntoIterator,
        I::Item: IntoDirEntry,
    {
        let mut output = AtomicWriter::create(&self.state, DIRS_FILE)?;
        for entry in entries {
            let (path, mtime_ns) = entry.into_dir_entry();
            let line = DirLine::Entry(DirEntry { path, mtime_ns });
            let mut bytes = serde_json::to_vec(&line).map_err(json_error)?;
            bytes.push(b'\n');
            output.write_all(&bytes)?;
        }
        output.finish()
    }

    pub fn load(&self) -> HashMap<String, i64> {
        self.try_load().unwrap_or_default()
    }

    pub fn try_load(&self) -> io::Result<HashMap<String, i64>> {
        read_dirs(&self.state)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum DirLine {
    Entry(DirEntry),
    Pair(String, i64),
}

#[derive(Debug, Deserialize)]
struct JournalLine {
    kind: Kind,
    path: String,
    size: u64,
    mtime_ns: i64,
    probe: ProbeOutcome,
}

#[derive(Debug, Serialize, Deserialize)]
struct PublishMeta {
    #[serde(alias = "length")]
    len: u64,
    sha256: String,
    #[serde(alias = "item_count")]
    items: usize,
}

#[derive(Serialize)]
struct PublishItem<'a> {
    kind: Kind,
    rel_path: &'a str,
    size: u64,
    resolution: &'a str,
    width: u32,
    height: u32,
    duration: f64,
    tags_blob: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_failed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bitrate_mbps: Option<f64>,
    #[serde(skip_serializing_if = "ProviderIds::is_empty")]
    provider_ids: &'a ProviderIds,
}

fn write_publish_item(output: &mut Vec<u8>, record: &Record) -> io::Result<()> {
    let default_meta = ProbeMeta::default();
    let meta = match &record.probe {
        ProbeOutcome::Ok(meta) => meta,
        ProbeOutcome::Failed { .. } => &default_meta,
    };
    let (probe_failed, bitrate_mbps) = match &record.probe {
        ProbeOutcome::Ok(meta) => (None, Some(meta.br)),
        ProbeOutcome::Failed { .. } => (Some(true), None),
    };
    let item = PublishItem {
        kind: record.kind,
        rel_path: record.path.as_str(),
        size: record.size,
        resolution: meta.res.as_str(),
        width: meta.w,
        height: meta.h,
        duration: meta.dur,
        tags_blob: meta.tags.as_str(),
        probe_failed,
        bitrate_mbps,
        provider_ids: &record.ids,
    };
    serde_json::to_writer(output, &item).map_err(json_error)
}

fn create_temp(state: &StateDir, final_name: &str) -> io::Result<(String, File)> {
    for _ in 0..128 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_name = format!(".{final_name}.{}.{counter}.tmp", std::process::id());
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        options.mode(0o600);
        options.custom_flags(OFlags::NOFOLLOW.bits() as i32);
        match state.dir.open_with(&temp_name, &options) {
            Ok(file) => {
                let file = into_std_file(file)?;
                set_private(&file)?;
                return Ok((temp_name, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a state temporary file",
    ))
}

fn open_read(state: &StateDir, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let file = into_std_file(state.dir.open_with(name, &options)?)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "state path is not a regular file",
        ));
    }
    Ok(file)
}

fn open_append(state: &StateDir, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    options.mode(0o600);
    options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let file = into_std_file(state.dir.open_with(name, &options)?)?;
    set_private(&file)?;
    Ok(file)
}

fn into_std_file(file: cap_std::fs::File) -> io::Result<File> {
    let owned = file.as_fd().try_clone_to_owned()?;
    Ok(File::from(owned))
}

fn set_private(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn write_atomic(state: &StateDir, final_name: &'static str, bytes: &[u8]) -> io::Result<()> {
    let mut output = AtomicWriter::create(state, final_name)?;
    output.write_all(bytes)?;
    output.finish()
}

fn read_json_file<T>(state: &StateDir, name: &str) -> io::Result<T>
where
    T: DeserializeOwned,
{
    let file = open_read(state, name)?;
    serde_json::from_reader(file).map_err(json_error)
}

fn read_journal(state: &StateDir) -> io::Result<JournalMap> {
    let file = match open_read(state, JOURNAL_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut result = HashMap::new();
    loop {
        let mut line = Vec::new();
        let count = reader.read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if let Ok(record) = serde_json::from_slice::<JournalLine>(&line) {
            result.insert(
                (record.kind, record.path, record.size, record.mtime_ns),
                record.probe,
            );
        }
    }
    Ok(result)
}

fn read_dirs(state: &StateDir) -> io::Result<HashMap<String, i64>> {
    let file = match open_read(state, DIRS_FILE) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut result = HashMap::new();
    loop {
        let mut line = Vec::new();
        let count = reader.read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if let Ok(DirLine::Entry(entry)) = serde_json::from_slice::<DirLine>(&line) {
            result.insert(entry.path, entry.mtime_ns);
        } else if let Ok(DirLine::Pair(path, mtime_ns)) = serde_json::from_slice::<DirLine>(&line) {
            result.insert(path, mtime_ns);
        }
    }
    Ok(result)
}

struct HashState {
    hash: Sha256,
    len: u64,
}

struct HashReader<R> {
    inner: R,
    state: Rc<RefCell<HashState>>,
}

impl<R> Read for HashReader<R>
where
    R: Read,
{
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        if count != 0 {
            let chunk = buffer
                .get(..count)
                .ok_or_else(|| io::Error::other("invalid read length"))?;
            let addition =
                u64::try_from(count).map_err(|_| io::Error::other("read length overflow"))?;
            let mut state = self.state.borrow_mut();
            state.hash.update(chunk);
            state.len = state
                .len
                .checked_add(addition)
                .ok_or_else(|| io::Error::other("publish length overflow"))?;
        }
        Ok(count)
    }
}

struct ItemCounter;

impl<'de> Visitor<'de> for ItemCounter {
    type Value = usize;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array")
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<usize, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut count = 0_usize;
        while sequence.next_element::<IgnoredAny>()?.is_some() {
            count = count.checked_add(1).ok_or_else(|| {
                <A::Error as serde::de::Error>::custom("publish item count overflow")
            })?;
        }
        Ok(count)
    }
}

fn inspect_publish(file: File) -> io::Result<(usize, String, u64)> {
    let state = Rc::new(RefCell::new(HashState {
        hash: Sha256::new(),
        len: 0,
    }));
    let reader = HashReader {
        inner: file,
        state: Rc::clone(&state),
    };
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let items = deserializer
        .deserialize_seq(ItemCounter)
        .map_err(json_error)?;
    deserializer.end().map_err(json_error)?;
    drop(deserializer);
    let mut state = state.borrow_mut();
    let digest = std::mem::replace(&mut state.hash, Sha256::new()).finalize();
    Ok((items, hex_digest(&digest), state.len))
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn json_error(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
