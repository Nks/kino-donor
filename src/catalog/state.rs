use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalog::index::{Entry, Index};
use crate::types::{Kind, ProbeMeta, ProbeOutcome, ProviderIds};

pub const CATALOG_FILE: &str = "catalog.v1.jsonl";
pub const PUBLISH_FILE: &str = "publish.v1.json";
pub const PUBLISH_META_FILE: &str = "publish.v1.meta";
pub const DIRS_FILE: &str = "dirs.v1.jsonl";
pub const JOURNAL_FILE: &str = "journal.v1.jsonl";

const MAX_LINE: usize = 64 * 1024;
const MAX_META: u64 = 4 * 1024;
const PUBLISH_REBUILD_RETRY: Duration = Duration::from_secs(60);
const OFFSET_MASK: u64 = (1_u64 << 48) - 1;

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
    shared: Arc<Mutex<Shared>>,
}

impl fmt::Debug for StateDir {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StateDir")
            .field("path", &self.path)
            .finish()
    }
}

struct Shared {
    catalog: Option<File>,
    publish: Option<Publish>,
    rebuild_after: Option<Instant>,
    generation: u16,
    current_generation: u16,
}

impl Shared {
    fn reserve_generation(&mut self) -> u16 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn set_catalog(&mut self, catalog: Option<File>, generation: u16) {
        self.catalog = catalog;
        if self.catalog.is_some() {
            self.current_generation = generation;
        }
    }
}

impl StateDir {
    pub fn open(path: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(path)?;
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
        let state = Self {
            path: path.to_path_buf(),
            dir: Arc::new(dir),
            shared: Arc::new(Mutex::new(Shared {
                catalog: None,
                publish: None,
                rebuild_after: None,
                generation: 0,
                current_generation: 0,
            })),
        };
        remove_temp_leftovers(&state)?;
        let (probe_name, probe_file) = create_temp(&state, "write-test")?;
        drop(probe_file);
        state.dir.remove_file(&probe_name)?;
        state.sync_dir()?;
        {
            let mut shared = lock(&state.shared);
            shared.set_catalog(open_read(&state, CATALOG_FILE).ok(), 0);
        }
        Ok(state)
    }

    pub fn dir(&self) -> &Dir {
        self.dir.as_ref()
    }

    pub fn writer(&self) -> io::Result<CatalogWriter> {
        CatalogWriter::new(self)
    }

    pub fn journal(&self, flush_every: usize) -> io::Result<Journal> {
        Journal::new(self, flush_every)
    }

    pub fn save_dirs<I>(&self, entries: I) -> io::Result<()>
    where
        I: IntoIterator,
        I::Item: IntoDirEntry,
    {
        let mut output = AtomicWriter::create(self, DIRS_FILE)?;
        for entry in entries {
            let (path, mtime_ns) = entry.into_dir_entry();
            let line = DirEntry { path, mtime_ns };
            let mut bytes = serde_json::to_vec(&line).map_err(json_error)?;
            bytes.push(b'\n');
            output.write_all(&bytes)?;
        }
        output.finish()
    }

    pub fn load_dirs(&self) -> HashMap<String, i64> {
        read_dirs(self).unwrap_or_else(|error| {
            log::warn!("cannot read the saved folders: {error}");
            HashMap::new()
        })
    }

    pub fn load_journal(&self) -> JournalMap {
        read_journal(self).unwrap_or_else(|error| {
            log::warn!("cannot read the saved probe results: {error}");
            HashMap::new()
        })
    }

    pub fn load_index(&self) -> Option<Index> {
        let mut shared = lock(&self.shared);
        let generation = shared.reserve_generation();
        let (index, catalog) = match self.scan_catalog(generation) {
            Ok(Some(value)) => value,
            Ok(None) => {
                shared.set_catalog(None, generation);
                shared.publish = None;
                shared.rebuild_after = None;
                return None;
            }
            Err(error) => {
                log::warn!("cannot read the saved film list: {error}");
                return None;
            }
        };
        shared.set_catalog(open_read(self, CATALOG_FILE).ok(), generation);
        if let Some(publish) = self.valid_publish(&catalog, index.len()) {
            shared.publish = Some(publish);
            shared.rebuild_after = None;
        } else {
            self.try_rebuild(&mut shared, generation, Instant::now());
        }
        Some(index)
    }

    pub(crate) fn has_list(&self) -> bool {
        lock(&self.shared).publish.is_some()
    }

    pub fn publish(&self) -> Option<Publish> {
        self.publish_at(Instant::now())
    }

    pub fn publish_at(&self, now: Instant) -> Option<Publish> {
        let mut shared = lock(&self.shared);
        shared.catalog.as_ref()?;
        if shared.rebuild_after.is_some_and(|after| now >= after) {
            let generation = shared.current_generation;
            self.try_rebuild(&mut shared, generation, now);
        }
        shared.publish.clone()
    }

    fn try_rebuild(&self, shared: &mut Shared, generation: u16, now: Instant) {
        match self.rebuild_publish(shared, generation) {
            Ok(()) => shared.rebuild_after = None,
            Err(error) => {
                log::warn!("could not rebuild the film list, trying again later: {error}");
                shared.publish = None;
                shared.rebuild_after = now.checked_add(PUBLISH_REBUILD_RETRY);
            }
        }
    }

    pub fn read_record(&self, offset: u64) -> io::Result<Record> {
        let mut shared = lock(&self.shared);
        if (offset >> 48) as u16 != shared.current_generation {
            return Err(io::Error::new(io::ErrorKind::NotFound, "record not found"));
        }
        let file = match shared.catalog.as_mut() {
            Some(file) => file,
            None => {
                return Err(io::Error::new(io::ErrorKind::NotFound, "record not found"));
            }
        };
        file.seek(SeekFrom::Start(offset & OFFSET_MASK))?;
        let mut reader = BufReader::new(&mut *file);
        match read_capped_line(&mut reader, MAX_LINE)? {
            CappedLine::End => Err(io::Error::new(io::ErrorKind::NotFound, "record not found")),
            CappedLine::Oversized(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "record line too long",
            )),
            CappedLine::Line(line) => serde_json::from_slice(&line).map_err(json_error),
        }
    }

    fn scan_catalog(&self, generation: u16) -> io::Result<Option<(Index, FileSum)>> {
        let file = match open_read(self, CATALOG_FILE) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(SummedFile::new(file));
        let mut index = Index::new();
        let mut offset = 0_u64;
        loop {
            let line = match read_capped_line(&mut reader, MAX_LINE)? {
                CappedLine::End => break,
                CappedLine::Oversized(consumed) => {
                    offset = offset
                        .checked_add(consumed)
                        .ok_or_else(|| io::Error::other("catalog offset overflow"))?;
                    continue;
                }
                CappedLine::Line(line) => line,
            };
            let record_offset = encode_offset(generation, offset)?;
            let line_len = u64::try_from(line.len())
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
        Ok(Some((index, reader.into_inner().sum())))
    }

    fn valid_publish(&self, catalog: &FileSum, items: usize) -> Option<Publish> {
        let meta = read_publish_meta_from(open_read(self, PUBLISH_META_FILE).ok()?).ok()?;
        if meta.catalog != *catalog || meta.items != items {
            return None;
        }
        let mut publish_file = SummedFile::new(open_read(self, PUBLISH_FILE).ok()?);
        io::copy(&mut publish_file, &mut io::sink()).ok()?;
        let publish = publish_file.sum();
        if publish.len != meta.len || publish.sha256 != meta.sha256 {
            return None;
        }
        Some(Publish {
            path: self.path.join(PUBLISH_FILE),
            len: meta.len,
            sha256: meta.sha256,
            items: meta.items,
        })
    }

    fn rebuild_publish(&self, shared: &mut Shared, generation: u16) -> io::Result<()> {
        let file = open_read(self, CATALOG_FILE)?;
        let mut reader = BufReader::new(SummedFile::new(file));
        let mut output = PublishOutput::create(self)?;
        loop {
            match read_capped_line(&mut reader, MAX_LINE)? {
                CappedLine::End => break,
                CappedLine::Oversized(_) => {}
                CappedLine::Line(line) => {
                    if let Ok(record) = serde_json::from_slice::<Record>(&line) {
                        output.push(&record)?;
                    }
                }
            }
        }
        let (writer, publish) = output.finish()?;
        writer.finish()?;
        write_publish_meta(self, &publish, reader.into_inner().sum())?;
        let catalog_file = open_read(self, CATALOG_FILE)?;
        shared.set_catalog(Some(catalog_file), generation);
        shared.publish = Some(publish);
        Ok(())
    }

    fn sync_dir(&self) -> io::Result<()> {
        // cap-std opens a folder with O_PATH, and fsync refuses such a handle.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let folder = rustix::fs::openat(self.dir.as_ref(), ".", flags, Mode::empty())?;
        Ok(rustix::fs::fsync(folder)?)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FileSum {
    len: u64,
    sha256: String,
}

struct SummedFile {
    file: File,
    hash: Sha256,
    len: u64,
}

impl SummedFile {
    fn new(file: File) -> Self {
        Self {
            file,
            hash: Sha256::new(),
            len: 0,
        }
    }

    fn sum(self) -> FileSum {
        FileSum {
            len: self.len,
            sha256: hex_digest(&self.hash.finalize()),
        }
    }
}

impl Read for SummedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(buffer)?;
        self.hash.update(buffer.get(..count).unwrap_or_default());
        self.len = self.len.saturating_add(count as u64);
        Ok(count)
    }
}

enum CappedLine {
    End,
    Line(Vec<u8>),
    Oversized(u64),
}

fn encode_offset(generation: u16, offset: u64) -> io::Result<u64> {
    if offset > OFFSET_MASK {
        return Err(io::Error::other("catalog offset overflow"));
    }
    Ok((u64::from(generation) << 48) | offset)
}

fn read_capped_line<R: BufRead>(reader: &mut R, limit: usize) -> io::Result<CappedLine> {
    let mut line = Vec::new();
    let mut oversized = false;
    let mut consumed = 0_u64;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if oversized {
                return Ok(CappedLine::Oversized(consumed));
            }
            if line.is_empty() {
                return Ok(CappedLine::End);
            }
            return Ok(CappedLine::Line(line));
        }
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let take_len = match newline {
            Some(position) => position + 1,
            None => buf.len(),
        };
        let chunk = match buf.get(..take_len) {
            Some(chunk) => chunk,
            None => return Err(io::Error::other("invalid buffered length")),
        };
        consumed = consumed
            .checked_add(
                u64::try_from(chunk.len())
                    .map_err(|_| io::Error::other("capped line length overflow"))?,
            )
            .ok_or_else(|| io::Error::other("capped line length overflow"))?;
        if !oversized {
            if line.len() + chunk.len() > limit {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(chunk);
            }
        }
        reader.consume(take_len);
        if newline.is_some() {
            if oversized {
                return Ok(CappedLine::Oversized(consumed));
            }
            return Ok(CappedLine::Line(line));
        }
    }
}

struct AtomicWriter {
    state: StateDir,
    final_name: &'static str,
    temp_name: String,
    file: BufWriter<File>,
    committed: bool,
}

impl Drop for AtomicWriter {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.state.dir.remove_file(&self.temp_name);
        }
    }
}

impl AtomicWriter {
    fn create(state: &StateDir, final_name: &'static str) -> io::Result<Self> {
        let (temp_name, file) = create_temp(state, final_name)?;
        Ok(Self {
            state: state.clone(),
            final_name,
            temp_name,
            file: BufWriter::new(file),
            committed: false,
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)
    }

    fn rename(&mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        let dir = self.state.dir.as_ref();
        dir.rename(&self.temp_name, dir, self.final_name)?;
        self.committed = true;
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        self.rename()?;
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
    hash: Sha256,
    offset: u64,
    generation: u16,
    failed: bool,
}

impl CatalogWriter {
    pub fn new(state: &StateDir) -> io::Result<Self> {
        let generation = {
            let mut shared = lock(&state.shared);
            shared.reserve_generation()
        };
        let catalog = AtomicWriter::create(state, CATALOG_FILE)?;
        let publish = PublishOutput::create(state)?;
        Ok(Self {
            state: state.clone(),
            catalog,
            publish,
            index: Index::new(),
            hash: Sha256::new(),
            offset: 0,
            generation,
            failed: false,
        })
    }

    pub(crate) fn index(&self) -> &Index {
        &self.index
    }

    pub(crate) fn without(mut self, films: &HashSet<(Kind, String)>) -> io::Result<Self> {
        if self.failed {
            return Err(io::Error::other("catalog writer is in a failed state"));
        }
        self.catalog.file.flush()?;
        let written = open_read(&self.state, &self.catalog.temp_name)?;
        let mut reader = BufReader::new(written);
        let mut remaining = Self::new(&self.state)?;
        loop {
            match read_capped_line(&mut reader, MAX_LINE)? {
                CappedLine::End => return Ok(remaining),
                CappedLine::Oversized(_) => {}
                CappedLine::Line(line) => {
                    let record: Record = serde_json::from_slice(&line).map_err(json_error)?;
                    let film = (record.kind, record.path);
                    if !films.contains(&film) {
                        remaining.push(&Record {
                            path: film.1,
                            ..record
                        })?;
                    }
                }
            }
        }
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
        let byte_offset = self.offset;
        let offset = encode_offset(self.generation, byte_offset)?;
        let mut catalog_bytes = serde_json::to_vec(record).map_err(json_error)?;
        catalog_bytes.push(b'\n');
        let line_len = u64::try_from(catalog_bytes.len())
            .map_err(|_| io::Error::other("catalog line length overflow"))?;
        let next_offset = byte_offset
            .checked_add(line_len)
            .ok_or_else(|| io::Error::other("catalog offset overflow"))?;
        self.catalog.write_all(&catalog_bytes)?;
        self.hash.update(&catalog_bytes);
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
            mut catalog,
            publish,
            index,
            hash,
            offset,
            generation,
            failed: _,
        } = self;
        let (publish_writer, publish) = publish.finish()?;
        let mut shared = lock(&state.shared);
        catalog.rename()?;
        shared.publish = None;
        shared.rebuild_after = None;
        state.sync_dir()?;
        publish_writer.finish()?;
        let catalog_sum = FileSum {
            len: offset,
            sha256: hex_digest(&hash.finalize()),
        };
        write_publish_meta(&state, &publish, catalog_sum)?;
        let catalog_file = open_read(&state, CATALOG_FILE)?;
        shared.set_catalog(Some(catalog_file), generation);
        shared.publish = Some(publish.clone());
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
    pub fn new(state: &StateDir, flush_every: usize) -> io::Result<Self> {
        let file = open_append(state, JOURNAL_FILE)?;
        state.sync_dir()?;
        Ok(Self {
            state: state.clone(),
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
            ensure_newline(file)?;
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
        let _inner = lock(&self.inner);
        read_journal(&self.state).unwrap_or_default()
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

#[derive(Debug, Serialize, Deserialize)]
struct PublishMeta {
    len: u64,
    sha256: String,
    items: usize,
    catalog: FileSum,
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
    options.read(true).append(true).create(true);
    options.mode(0o600);
    options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    let mut file = into_std_file(state.dir.open_with(name, &options)?)?;
    set_private(&file)?;
    ensure_newline(&mut file)?;
    Ok(file)
}

fn ensure_newline(file: &mut File) -> io::Result<()> {
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::Start(len - 1))?;
    let mut byte = [0_u8; 1];
    file.read_exact(&mut byte)?;
    if byte.first() != Some(&b'\n') {
        file.write_all(b"\n")?;
    }
    Ok(())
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

fn write_publish_meta(state: &StateDir, publish: &Publish, catalog: FileSum) -> io::Result<()> {
    let meta = PublishMeta {
        len: publish.len,
        sha256: publish.sha256.clone(),
        items: publish.items,
        catalog,
    };
    let bytes = serde_json::to_vec(&meta).map_err(json_error)?;
    write_atomic(state, PUBLISH_META_FILE, &bytes)
}

fn read_publish_meta_from(file: File) -> io::Result<PublishMeta> {
    let mut bytes = Vec::new();
    file.take(MAX_META).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(json_error)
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
        match read_capped_line(&mut reader, MAX_LINE)? {
            CappedLine::End => break,
            CappedLine::Oversized(_) => {}
            CappedLine::Line(line) => {
                if let Ok(record) = serde_json::from_slice::<Record>(&line) {
                    result.insert(
                        (record.kind, record.path, record.size, record.mtime_ns),
                        record.probe,
                    );
                }
            }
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
        match read_capped_line(&mut reader, MAX_LINE)? {
            CappedLine::End => break,
            CappedLine::Oversized(_) => {}
            CappedLine::Line(line) => {
                if let Ok(entry) = serde_json::from_slice::<DirEntry>(&line) {
                    result.insert(entry.path, entry.mtime_ns);
                }
            }
        }
    }
    Ok(result)
}

fn remove_temp_leftovers(state: &StateDir) -> io::Result<()> {
    let names: Vec<String> = std::fs::read_dir(&state.path)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    for name in names {
        if is_temp_name(&name) {
            let _ = state.dir.remove_file(&name);
        }
    }
    Ok(())
}

fn is_temp_name(name: &str) -> bool {
    const FINALS: [&str; 5] = [
        CATALOG_FILE,
        PUBLISH_FILE,
        PUBLISH_META_FILE,
        DIRS_FILE,
        "write-test",
    ];
    FINALS.iter().any(|final_name| {
        let prefix = format!(".{final_name}.");
        name.starts_with(&prefix) && name.ends_with(".tmp")
    })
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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn folder_is_synced_also_through_a_handle_that_only_names_it() {
        let temp = tempfile::tempdir().unwrap();
        let mut state = StateDir::open(temp.path()).unwrap();
        let path_only = rustix::fs::openat(
            rustix::fs::CWD,
            temp.path(),
            OFlags::PATH | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .unwrap();
        state.dir = Arc::new(Dir::from_std_file(File::from(path_only)));
        state.sync_dir().unwrap();
    }
}
