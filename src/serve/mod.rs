use std::cell::Cell;
use std::io::{self, Write};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use cap_std::fs::Metadata;

use crate::app::App;
use crate::catalog::ignore::PathCheck;
use crate::catalog::scan::read_ignore;
use crate::fsroot::{FileId, FsError, MediaRoot, OpenFile, normalize_rel};
use crate::media::subs::{self, SubsCtx, SubsError, SubsReply};
use crate::serve::command::{Command, WireError};
use crate::serve::range::{RangeCtx, RangeOutcome, serve_file};
use crate::types::{Kind, VIDEO_EXTENSIONS, Verdict};

pub mod command;
pub mod permits;
pub mod range;
pub mod ratelimit;

const REPLY_BUFFER_BYTES: usize = 16 * 1024;
const SUBTITLE_EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];

pub fn handle_line(
    app: &App,
    out: &mut dyn Write,
    line: &[u8],
    judge: &dyn Fn(Verdict),
) -> io::Result<()> {
    let parsed = command::parse(line);
    if inactive(app) {
        return Ok(());
    }
    let command = match parsed {
        Ok(command) => command,
        Err(error) => return write_app_error(app, out, error, judge),
    };
    match command {
        Command::Ping => {
            if inactive(app) {
                return Ok(());
            }
            judge(Verdict::Accepted);
            out.write_all(b"{\"ok\": true, \"pong\": true}\n")?;
            out.flush()
        }
        Command::Range { kind, path, range } => handle_range(app, out, kind, &path, range, judge),
        Command::ExtractSubs {
            kind,
            path,
            max_bytes,
        } => handle_subs(app, out, kind, &path, max_bytes, judge),
    }
}

fn inactive(app: &App) -> bool {
    app.stop.is_set() || app.usage.blocked().is_some()
}

fn write_app_error(
    app: &App,
    out: &mut dyn Write,
    error: WireError,
    judge: &dyn Fn(Verdict),
) -> io::Result<()> {
    if inactive(app) {
        return Ok(());
    }
    judge(error.verdict());
    write_error(out, error)
}

fn error_line(error: WireError) -> String {
    format!("{{\"ok\": false, \"error\": \"{}\"}}\n", error.as_str())
}

fn write_error(out: &mut dyn Write, error: WireError) -> io::Result<()> {
    let line = error_line(error);
    out.write_all(line.as_bytes())?;
    out.flush()
}

struct Prepared {
    root: Arc<MediaRoot>,
    path: String,
    opened: OpenFile,
}

fn prepare(app: &App, kind: Kind, path: &str) -> Result<Prepared, WireError> {
    let root = app.roots.get(kind).ok_or(WireError::NotFound)?;
    let checked = authorize_path(app, root.as_ref(), kind, path, PathMode::Video, false, true)?;
    let opened = root
        .open_checked(&checked.path, checked.id)
        .map_err(fs_error)?;
    Ok(Prepared {
        root,
        path: checked.path,
        opened,
    })
}

struct Checked {
    path: String,
    id: FileId,
    size: u64,
}

fn fs_error(error: FsError) -> WireError {
    match error {
        FsError::NotFound => WireError::NotFound,
        FsError::NotAllowed | FsError::Io => WireError::NotAllowed,
    }
}

fn handle_range(
    app: &App,
    out: &mut dyn Write,
    kind: Kind,
    path: &str,
    range: Result<(u64, u64), WireError>,
    judge: &dyn Fn(Verdict),
) -> io::Result<()> {
    if inactive(app) {
        return Ok(());
    }
    let prepared = match prepare(app, kind, path) {
        Ok(prepared) => prepared,
        Err(error) => {
            let start = match range.as_ref() {
                Ok(range) => range.0,
                Err(_) => 0,
            };
            let mut access = AccessLog::new(app, kind, path, start);
            judge(error.verdict());
            return write_runtime_error(app, out, &mut access, error);
        }
    };
    let range = match range {
        Ok(range) => range,
        Err(error) => return write_app_error(app, out, error, judge),
    };
    if inactive(app) {
        return Ok(());
    }
    let mut access = AccessLog::new(app, kind, path, range.0);
    let (range, header) = match plan_range(range, prepared.opened.size) {
        Ok(plan) => plan,
        Err(error) => {
            judge(error.verdict());
            return write_runtime_error(app, out, &mut access, error);
        }
    };
    judge(Verdict::Accepted);
    let Some(_permit) = app.transfers.acquire(app.cfg.transfer_semaphore_timeout) else {
        return write_runtime_error(app, out, &mut access, WireError::Busy);
    };
    if inactive(app) {
        access.result = AccessResult::Stopped;
        return Ok(());
    }
    let written = Cell::new(0_u64);
    let refused = Cell::new(false);
    let send_failed = Cell::new(false);
    let _ = app.limiter.consume(header.len(), &app.stop);
    if inactive(app) {
        access.result = AccessResult::Stopped;
        return Ok(());
    }
    let is_blocked = || app.usage.is_blocked();
    let on_bytes = |_| {};
    let ctx = RangeCtx {
        limiter: &app.limiter,
        throughput: &app.throughput,
        stop: &app.stop,
        is_blocked: &is_blocked,
        on_bytes: &on_bytes,
    };
    let mut writer = RangeWriter {
        app,
        out,
        written: &written,
        refused: &refused,
        send_failed: &send_failed,
    };
    let result = serve_file(
        &prepared.opened.file,
        prepared.opened.size,
        range,
        &mut writer,
        &ctx,
    );
    access.bytes = written.get();
    finish_range(&mut access, refused.get(), send_failed.get(), result)
}

fn finish_range(
    access: &mut AccessLog<'_>,
    refused: bool,
    send_failed: bool,
    result: io::Result<RangeOutcome>,
) -> io::Result<()> {
    if refused {
        access.result = AccessResult::Stopped;
        return Ok(());
    }
    match result {
        Ok(outcome) => {
            access.result = if outcome.complete {
                AccessResult::Ok
            } else if inactive(access.app) {
                AccessResult::Stopped
            } else {
                AccessResult::Incomplete
            };
            Ok(())
        }
        Err(error) => {
            access.result = if send_failed {
                AccessResult::of_failed_send(access.app, &error)
            } else {
                AccessResult::ReadError
            };
            Err(error)
        }
    }
}

fn plan_range(range: (u64, u64), size: u64) -> Result<((u64, u64), String), WireError> {
    let (start, end) = range;
    if end < start {
        return Err(WireError::InvalidRange);
    }
    if size == 0 {
        return Err(WireError::EmptyFile);
    }
    if start >= size {
        return Err(WireError::RangeOutOfBounds);
    }
    let end = end.min(size - 1);
    let Some(length) = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
    else {
        return Err(WireError::InvalidRange);
    };
    let header = format!("{{\"ok\": true, \"length\": {length}, \"total\": {size}}}\n");
    Ok(((start, end), header))
}

struct RangeWriter<'a, 'b, 'c> {
    app: &'a App,
    out: &'b mut dyn Write,
    written: &'c Cell<u64>,
    refused: &'c Cell<bool>,
    send_failed: &'c Cell<bool>,
}

impl Write for RangeWriter<'_, '_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if inactive(self.app) {
            self.refused.set(true);
            return Err(io::Error::other("the agent is stopped or paused"));
        }
        let count = u64::try_from(buf.len()).map_err(io::Error::other)?;
        self.app.usage.add(count);
        self.written.set(self.written.get().saturating_add(count));
        self.out
            .write_all(buf)
            .inspect_err(|_| self.send_failed.set(true))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush().inspect_err(|_| self.send_failed.set(true))
    }
}

fn handle_subs(
    app: &App,
    out: &mut dyn Write,
    kind: Kind,
    path: &str,
    max_bytes: Result<usize, WireError>,
    judge: &dyn Fn(Verdict),
) -> io::Result<()> {
    if inactive(app) {
        return Ok(());
    }
    let prepared = match prepare(app, kind, path) {
        Ok(prepared) => prepared,
        Err(error) => {
            let mut access = AccessLog::new(app, kind, path, 0);
            judge(error.verdict());
            return write_runtime_error(app, out, &mut access, error);
        }
    };
    let max_bytes = match max_bytes {
        Ok(max_bytes) => max_bytes,
        Err(error) => return write_app_error(app, out, error, judge),
    };
    if inactive(app) {
        return Ok(());
    }
    let mut access = AccessLog::new(app, kind, path, 0);
    judge(Verdict::Accepted);
    let Some(_permit) = app.subs.acquire(app.cfg.transfer_semaphore_timeout) else {
        return write_runtime_error(app, out, &mut access, WireError::Busy);
    };
    if inactive(app) {
        access.result = AccessResult::Stopped;
        return Ok(());
    }
    let Prepared { root, path, opened } = prepared;
    drop(opened);
    let is_excluded = |rel: &str, is_dir: bool| {
        let mode = if is_dir {
            PathMode::Any
        } else if has_extension(rel, PathMode::Subtitle) {
            PathMode::Subtitle
        } else if has_extension(rel, PathMode::Video) {
            PathMode::Video
        } else {
            PathMode::Any
        };
        authorize_path(app, root.as_ref(), kind, rel, mode, is_dir, false).is_err()
    };
    let ctx = SubsCtx {
        config: &app.cfg,
        is_stopped: &|| inactive(app),
        failures: &app.failures,
        is_excluded: &is_excluded,
    };
    match subs::extract(&ctx, root.as_ref(), &path, max_bytes) {
        Err(SubsError::Stopped) => {
            access.result = AccessResult::Stopped;
            Ok(())
        }
        Ok(reply) => {
            access.result = match reply.error {
                Some(error) => AccessResult::Subtitles(error),
                None => AccessResult::Ok,
            };
            write_subs_reply(app, out, &mut access, &reply)
        }
    }
}

fn write_subs_reply(
    app: &App,
    out: &mut dyn Write,
    access: &mut AccessLog<'_>,
    reply: &SubsReply,
) -> io::Result<()> {
    let written = Cell::new(0_u64);
    let complete = Cell::new(true);
    let result = {
        let mut writer = CountedWriter {
            app,
            out,
            written: &written,
            complete: &complete,
        };
        let mut buffered = io::BufWriter::with_capacity(REPLY_BUFFER_BYTES, &mut writer);
        let result = reply.write_json(&mut buffered);
        let result = match result {
            Ok(()) => buffered.flush(),
            Err(error) => Err(error),
        };
        if result.is_err() {
            let _ = buffered.into_parts();
        }
        result
    };
    access.bytes = written.get();
    finish_counted(access, complete.get(), result)
}

struct CountedWriter<'a, 'b, 'c> {
    app: &'a App,
    out: &'b mut dyn Write,
    written: &'c Cell<u64>,
    complete: &'c Cell<bool>,
}

impl Write for CountedWriter<'_, '_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let chunk_size = self.app.limiter.chunk_size().max(1);
        for chunk in buf.chunks(chunk_size) {
            if inactive(self.app) {
                self.complete.set(false);
                return Ok(());
            }
            let _ = self.app.limiter.consume(chunk.len(), &self.app.stop);
            if inactive(self.app) {
                self.complete.set(false);
                return Ok(());
            }
            let mut offset = 0usize;
            while offset < chunk.len() {
                let Some(remaining) = chunk.get(offset..) else {
                    return Err(io::Error::other("invalid write progress"));
                };
                match self.out.write(remaining) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write whole buffer",
                        ));
                    }
                    Ok(written) => {
                        offset = offset.saturating_add(written);
                        let count = u64::try_from(written).map_err(io::Error::other)?;
                        self.app.usage.add(count);
                        self.written.set(self.written.get().saturating_add(count));
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn write_runtime_error(
    app: &App,
    out: &mut dyn Write,
    access: &mut AccessLog<'_>,
    error: WireError,
) -> io::Result<()> {
    access.result = AccessResult::Refused(error);
    let line = error_line(error);
    write_counted_reply(app, out, line.as_bytes(), access)
}

fn write_counted_reply(
    app: &App,
    out: &mut dyn Write,
    bytes: &[u8],
    access: &mut AccessLog<'_>,
) -> io::Result<()> {
    let written = Cell::new(0_u64);
    let complete = Cell::new(true);
    let result = {
        let mut writer = CountedWriter {
            app,
            out,
            written: &written,
            complete: &complete,
        };
        writer.write_all(bytes).and_then(|_| writer.flush())
    };
    access.bytes = written.get();
    finish_counted(access, complete.get(), result)
}

fn finish_counted(
    access: &mut AccessLog<'_>,
    complete: bool,
    result: io::Result<()>,
) -> io::Result<()> {
    if !complete {
        access.result = AccessResult::Stopped;
        return Ok(());
    }
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            access.result = AccessResult::of_failed_send(access.app, &error);
            Err(error)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessResult {
    Ok,
    Stopped,
    Incomplete,
    ClosedByHub,
    ReadError,
    SendError,
    Refused(WireError),
    Subtitles(&'static str),
}

impl AccessResult {
    fn of_failed_send(app: &App, error: &io::Error) -> Self {
        if inactive(app) {
            return Self::Stopped;
        }
        match error.kind() {
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::WriteZero => Self::ClosedByHub,
            _ => Self::SendError,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Stopped => "stopped",
            Self::Incomplete => "incomplete",
            Self::ClosedByHub => "closed_by_hub",
            Self::ReadError => "read_error",
            Self::SendError => "send_error",
            Self::Refused(error) => error.as_str(),
            Self::Subtitles(error) => error,
        }
    }
}

struct AccessLog<'a> {
    app: &'a App,
    kind: Kind,
    path: String,
    start: u64,
    bytes: u64,
    started: Instant,
    result: AccessResult,
}

impl<'a> AccessLog<'a> {
    fn new(app: &'a App, kind: Kind, path: &str, start: u64) -> Self {
        Self {
            app,
            kind,
            path: json_string(path),
            start,
            bytes: 0,
            started: Instant::now(),
            result: AccessResult::Ok,
        }
    }
}

impl Drop for AccessLog<'_> {
    fn drop(&mut self) {
        if !self.app.cfg.access_log {
            return;
        }
        let duration = self.started.elapsed();
        let seconds = duration.as_secs_f64();
        let speed = if seconds > 0.0 {
            self.bytes as f64 / seconds
        } else {
            0.0
        };
        log::info!(
            "access kind={} path={} start={} bytes={} duration={:.3}ms speed={:.3}B/s result={}",
            self.kind.as_str(),
            self.path,
            self.start,
            self.bytes,
            seconds * 1000.0,
            speed,
            self.result.as_str(),
        );
    }
}

fn json_string(value: &str) -> String {
    match serde_json::to_string(value) {
        Ok(encoded) => encoded,
        Err(_) => "\"\"".to_owned(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathMode {
    Video,
    Subtitle,
    Any,
}

fn authorize_path(
    app: &App,
    root: &MediaRoot,
    kind: Kind,
    requested: &str,
    mode: PathMode,
    is_dir: bool,
    require_index: bool,
) -> Result<Checked, WireError> {
    let normalized = if requested.is_empty() || requested == "." {
        if is_dir && mode == PathMode::Any {
            String::new()
        } else {
            return Err(WireError::NotAllowed);
        }
    } else {
        normalize_rel(requested).ok_or(WireError::NotAllowed)?
    };
    let index = app.index.load();
    if require_index && index.get(kind, &normalized).is_none() {
        return Err(WireError::NotAllowed);
    }
    let resolved = canonical_relative(root, &normalized)?;
    if resolved.contains('\\') {
        return Err(WireError::NotAllowed);
    }
    if require_index && index.get(kind, &resolved).is_none() {
        return Err(WireError::NotAllowed);
    }
    if !is_dir && (!has_extension(&normalized, mode) || !has_extension(&resolved, mode)) {
        return Err(WireError::NotAllowed);
    }
    let requested_metadata = root
        .dir()
        .metadata(path_or_root(&normalized))
        .map_err(resolve_error)?;
    require_type(&requested_metadata, is_dir)?;
    let checked = check_resolved(root, resolved, is_dir)?;
    if path_excluded(app, root, &checked.path, is_dir, checked.size)
        || (checked.path != normalized
            && path_excluded(app, root, &normalized, is_dir, checked.size))
    {
        return Err(WireError::NotAllowed);
    }
    Ok(checked)
}

fn check_resolved(root: &MediaRoot, path: String, is_dir: bool) -> Result<Checked, WireError> {
    let metadata = root
        .dir()
        .symlink_metadata(path_or_root(&path))
        .map_err(resolve_error)?;
    require_type(&metadata, is_dir)?;
    Ok(Checked {
        path,
        id: FileId::of(&metadata),
        size: metadata.len(),
    })
}

fn require_type(metadata: &Metadata, is_dir: bool) -> Result<(), WireError> {
    let file_type = metadata.file_type();
    if (is_dir && file_type.is_dir()) || (!is_dir && file_type.is_file()) {
        Ok(())
    } else {
        Err(WireError::NotFound)
    }
}

fn canonical_relative(root: &MediaRoot, rel: &str) -> Result<String, WireError> {
    let resolved = root
        .dir()
        .canonicalize(path_or_root(rel))
        .map_err(resolve_error)?;
    let root_path = root
        .dir()
        .canonicalize(Path::new("."))
        .map_err(resolve_error)?;
    let relative = if resolved.is_absolute() {
        resolved
            .strip_prefix(&root_path)
            .map_err(|_| WireError::NotAllowed)?
    } else {
        resolved.as_path()
    };
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let part = part.to_str().ok_or(WireError::NotAllowed)?;
                if part.contains('\\') {
                    return Err(WireError::NotAllowed);
                }
                parts.push(part);
            }
            Component::CurDir => {}
            _ => return Err(WireError::NotAllowed),
        }
    }
    Ok(parts.join("/"))
}

fn path_or_root(path: &str) -> &Path {
    if path.is_empty() {
        Path::new(".")
    } else {
        Path::new(path)
    }
}

fn path_parts(path: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            _ if part.contains('\\') || part.contains('\0') => return None,
            _ => parts.push(part),
        }
    }
    Some(parts)
}

fn ignore_folders(path: &str, is_dir: bool) -> Vec<String> {
    let mut folders = vec![String::new()];
    let mut current = String::new();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        if !is_dir && parts.peek().is_none() {
            break;
        }
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(part);
        folders.push(current.clone());
    }
    folders
}

fn path_excluded(app: &App, root: &MediaRoot, path: &str, is_dir: bool, size: u64) -> bool {
    let Some(parts) = path_parts(path) else {
        return true;
    };
    let mut check = PathCheck::default();
    if check.excludes(&parts, &app.rules, is_dir, Some(size)) {
        return true;
    }
    ignore_folders(path, is_dir).iter().any(|folder| {
        let (loaded, _) = read_ignore(root, Path::new(folder));
        loaded.unreadable
            || (!folder.is_empty() && loaded.ignore.skip_all)
            || check.excludes(&parts, &loaded.ignore.rules, is_dir, Some(size))
    })
}

fn has_extension(path: &str, mode: PathMode) -> bool {
    let extensions: &[&str] = match mode {
        PathMode::Video => &VIDEO_EXTENSIONS,
        PathMode::Subtitle => &SUBTITLE_EXTENSIONS,
        PathMode::Any => return true,
    };
    let Some(extension) = Path::new(path).extension().and_then(|value| value.to_str()) else {
        return false;
    };
    extensions
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(extension))
}

fn resolve_error(error: io::Error) -> WireError {
    if error.kind() == io::ErrorKind::NotFound {
        WireError::NotFound
    } else {
        WireError::NotAllowed
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::ffi::OsString;
    use std::fs::File;

    use crate::config::Config;
    use crate::shutdown::Stop;

    fn app(temp: &Path) -> App {
        let path = |name: &str| temp.join(name).into_os_string();
        let (config, _) = Config::from_lookup(&|name| match name {
            "DONOR_TOKEN" => Some(OsString::from("test-token")),
            "RATE_LIMIT_ENABLED" => Some(OsString::from("0")),
            "STATE_DIR" => Some(path("state")),
            "MOVIES_DIR" => Some(path("movies")),
            "TV_DIR" => Some(path("tv")),
            _ => None,
        })
        .unwrap();
        App::new(config).unwrap()
    }

    #[test]
    fn bytes_refused_by_a_pause_are_not_counted_as_sent() {
        let temp = tempfile::tempdir().unwrap();
        let app = app(temp.path());
        app.stop.request();
        let film = temp.path().join("film.mkv");
        std::fs::write(&film, b"abcdef").unwrap();
        let mut out = Vec::new();
        let written = Cell::new(0_u64);
        let refused = Cell::new(false);
        let send_failed = Cell::new(false);
        let mut writer = RangeWriter {
            app: &app,
            out: &mut out,
            written: &written,
            refused: &refused,
            send_failed: &send_failed,
        };
        let ctx = RangeCtx {
            limiter: &app.limiter,
            throughput: &app.throughput,
            stop: &Stop::new(),
            is_blocked: &|| false,
            on_bytes: &|_| {},
        };
        let result = serve_file(&File::open(&film).unwrap(), 6, (0, 5), &mut writer, &ctx);
        assert!(result.is_err());
        let mut access = AccessLog::new(&app, Kind::Movies, "film.mkv", 0);
        finish_range(&mut access, refused.get(), send_failed.get(), result).unwrap();
        assert_eq!(access.result, AccessResult::Stopped);
        assert_eq!(written.get(), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn a_film_that_cannot_be_read_is_logged_as_a_read_error() {
        let temp = tempfile::tempdir().unwrap();
        let app = app(temp.path());
        let film = temp.path().join("film.mkv");
        std::fs::write(&film, b"abcdef").unwrap();
        let write_only = File::options().write(true).open(&film).unwrap();
        let mut out = Vec::new();
        let written = Cell::new(0_u64);
        let refused = Cell::new(false);
        let send_failed = Cell::new(false);
        let mut writer = RangeWriter {
            app: &app,
            out: &mut out,
            written: &written,
            refused: &refused,
            send_failed: &send_failed,
        };
        let ctx = RangeCtx {
            limiter: &app.limiter,
            throughput: &app.throughput,
            stop: &app.stop,
            is_blocked: &|| false,
            on_bytes: &|_| {},
        };
        let result = serve_file(&write_only, 6, (0, 5), &mut writer, &ctx);
        let mut access = AccessLog::new(&app, Kind::Movies, "film.mkv", 0);
        finish_range(&mut access, refused.get(), send_failed.get(), result).unwrap_err();
        assert_eq!(access.result.as_str(), "read_error");
        assert!(out.ends_with(b"\n"));
    }

    #[test]
    fn a_file_swapped_for_a_link_is_refused_before_and_after_the_check() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("film.mkv"), b"film").unwrap();
        std::fs::write(temp.path().join("hidden.mkv"), b"hidden").unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        let resolved = canonical_relative(&root, "film.mkv").unwrap();
        let checked = check_resolved(&root, resolved.clone(), false).unwrap();
        assert_eq!(
            root.open_checked(&checked.path, checked.id).unwrap().size,
            4
        );
        std::fs::remove_file(temp.path().join("film.mkv")).unwrap();
        std::os::unix::fs::symlink("hidden.mkv", temp.path().join("film.mkv")).unwrap();
        assert_eq!(
            root.open_checked(&checked.path, checked.id).err(),
            Some(FsError::NotAllowed)
        );
        assert_eq!(
            check_resolved(&root, resolved, false).err(),
            Some(WireError::NotFound)
        );
    }

    #[test]
    fn a_folder_swapped_for_a_link_after_the_rules_path_is_known_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let path = |name: &str| temp.path().join(name);
        std::fs::create_dir_all(path("Store/Show")).unwrap();
        std::fs::create_dir(path("Hidden")).unwrap();
        std::fs::write(path("Store/Show/film.mkv"), b"film").unwrap();
        std::fs::write(path("Hidden/film.mkv"), b"hidden").unwrap();
        std::os::unix::fs::symlink("Store/Show", path("Link")).unwrap();
        let root = MediaRoot::open(Kind::Movies, temp.path()).unwrap();
        let resolved = canonical_relative(&root, "Link/film.mkv").unwrap();
        assert_eq!(resolved, "Store/Show/film.mkv");
        let checked = check_resolved(&root, resolved.clone(), false).unwrap();
        assert_eq!(
            root.open_checked(&checked.path, checked.id).unwrap().size,
            4
        );
        for (folder, away, target) in [
            ("Store/Show", "Store/Away", "../Hidden"),
            ("Store", "Away", "Other"),
        ] {
            std::fs::create_dir_all(path("Other")).unwrap();
            std::fs::rename(path(folder), path(away)).unwrap();
            if folder == "Store" {
                std::fs::rename(path("Hidden"), path("Other/Show")).unwrap();
            }
            std::os::unix::fs::symlink(target, path(folder)).unwrap();
            let checked = check_resolved(&root, resolved.clone(), false).unwrap();
            assert_eq!(checked.size, 6);
            assert_eq!(
                root.open_checked(&checked.path, checked.id).err(),
                Some(FsError::NotAllowed),
                "{folder}"
            );
            std::fs::remove_file(path(folder)).unwrap();
            std::fs::rename(path(away), path(folder)).unwrap();
        }
    }
}
