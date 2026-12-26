use std::cell::Cell;
use std::io::{self, Write};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Instant;

use crate::app::App;
use crate::catalog::ignore::is_excluded as excluded_by_rules;
use crate::catalog::scan::read_ignore;
use crate::fsroot::{FsError, MediaRoot, OpenFile, normalize_rel};
use crate::media::subs::{self, SubsCtx, SubsError, SubsReply};
use crate::serve::command::{Command, WireError};
use crate::serve::range::{RangeCtx, serve_file};
use crate::types::Kind;

pub mod command;
pub mod permits;
pub mod range;
pub mod ratelimit;

const REPLY_BUFFER_BYTES: usize = 16 * 1024;
const VIDEO_EXTENSIONS: [&str; 7] = ["mkv", "mp4", "m4v", "avi", "ts", "webm", "mov"];
const SUBTITLE_EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];

pub fn handle_line(app: &App, out: &mut dyn Write, line: &[u8]) -> io::Result<()> {
    let parsed = command::parse(line);
    if inactive(app) {
        return Ok(());
    }
    let command = match parsed {
        Ok(command) => command,
        Err(error) => return write_app_error(app, out, error),
    };
    match command {
        Command::Ping => {
            if inactive(app) {
                return Ok(());
            }
            out.write_all(b"{\"ok\": true, \"pong\": true}\n")?;
            out.flush()
        }
        Command::Range { kind, path, range } => handle_range(app, out, kind, &path, range),
        Command::ExtractSubs {
            kind,
            path,
            max_bytes,
        } => handle_subs(app, out, kind, &path, max_bytes),
    }
}

fn inactive(app: &App) -> bool {
    app.stop.is_set() || app.usage.blocked().is_some()
}

fn write_app_error(app: &App, out: &mut dyn Write, error: WireError) -> io::Result<()> {
    if inactive(app) {
        return Ok(());
    }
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
    let resolved = authorize_path(app, root.as_ref(), kind, path, PathMode::Video, false, true)?;
    let opened = root.open_file(&resolved).map_err(fs_error)?;
    Ok(Prepared {
        root,
        path: resolved,
        opened,
    })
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
            return write_runtime_error(app, out, &mut access, error);
        }
    };
    let range = match range {
        Ok(range) => range,
        Err(error) => return write_app_error(app, out, error),
    };
    if inactive(app) {
        return Ok(());
    }
    let mut access = AccessLog::new(app, kind, path, range.0);
    let (range, header) = match plan_range(range, prepared.opened.size) {
        Ok(plan) => plan,
        Err(error) => return write_runtime_error(app, out, &mut access, error),
    };
    let Some(_permit) = app.transfers.acquire(app.cfg.transfer_semaphore_timeout) else {
        return write_runtime_error(app, out, &mut access, WireError::Busy);
    };
    if inactive(app) {
        access.result = "stopped".to_owned();
        return Ok(());
    }
    let written = Cell::new(0_u64);
    let _ = app.limiter.consume(header.len(), &app.stop);
    if inactive(app) {
        access.result = "stopped".to_owned();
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
    };
    let result = serve_file(
        &prepared.opened.file,
        prepared.opened.size,
        range,
        &mut writer,
        &ctx,
    );
    access.bytes = written.get();
    match result {
        Ok(outcome) => {
            let result = if outcome.complete {
                "ok"
            } else if inactive(app) {
                "stopped"
            } else {
                "incomplete"
            };
            access.result = result.to_owned();
            Ok(())
        }
        Err(error) => {
            access.result = "io_error".to_owned();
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
}

impl Write for RangeWriter<'_, '_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if inactive(self.app) {
            return Ok(());
        }
        let count = u64::try_from(buf.len()).map_err(io::Error::other)?;
        self.app.usage.add(count);
        self.written.set(self.written.get().saturating_add(count));
        self.out.write_all(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn handle_subs(
    app: &App,
    out: &mut dyn Write,
    kind: Kind,
    path: &str,
    max_bytes: Result<usize, WireError>,
) -> io::Result<()> {
    if inactive(app) {
        return Ok(());
    }
    let prepared = match prepare(app, kind, path) {
        Ok(prepared) => prepared,
        Err(error) => {
            let mut access = AccessLog::new(app, kind, path, 0);
            return write_runtime_error(app, out, &mut access, error);
        }
    };
    let max_bytes = match max_bytes {
        Ok(max_bytes) => max_bytes,
        Err(error) => return write_app_error(app, out, error),
    };
    if inactive(app) {
        return Ok(());
    }
    let mut access = AccessLog::new(app, kind, path, 0);
    let Some(_permit) = app.subs.acquire(app.cfg.transfer_semaphore_timeout) else {
        return write_runtime_error(app, out, &mut access, WireError::Busy);
    };
    if inactive(app) {
        access.result = "stopped".to_owned();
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
        stop: &app.stop,
        failures: &app.failures,
        is_excluded: &is_excluded,
    };
    match subs::extract(&ctx, root.as_ref(), &path, max_bytes) {
        Err(SubsError::Stopped) => {
            access.result = "stopped".to_owned();
            Ok(())
        }
        Ok(reply) => {
            if reply.error == Some("stopped") {
                access.result = "stopped".to_owned();
                return Ok(());
            }
            access.result = match reply.error {
                Some(error) => error.to_owned(),
                None => "ok".to_owned(),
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
    access.result = error.as_str().to_owned();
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
        access.result = "stopped".to_owned();
        return Ok(());
    }
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            access.result = "io_error".to_owned();
            Err(error)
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
    result: String,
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
            result: "ok".to_owned(),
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
            escape_log(&self.result),
        );
    }
}

fn json_string(value: &str) -> String {
    match serde_json::to_string(value) {
        Ok(encoded) => encoded,
        Err(_) => "\"\"".to_owned(),
    }
}

fn escape_log(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04x}", character as u32));
            }
            _ => escaped.push(character),
        }
    }
    escaped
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
) -> Result<String, WireError> {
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
    let resolved_metadata = root
        .dir()
        .metadata(path_or_root(&resolved))
        .map_err(resolve_error)?;
    let requested_type = requested_metadata.file_type();
    let resolved_type = resolved_metadata.file_type();
    if is_dir {
        if !requested_type.is_dir() || !resolved_type.is_dir() {
            return Err(WireError::NotFound);
        }
    } else if !requested_type.is_file() || !resolved_type.is_file() {
        return Err(WireError::NotFound);
    }
    let size = resolved_metadata.len();
    if path_excluded(app, root, &normalized, is_dir, size)
        || path_excluded(app, root, &resolved, is_dir, size)
    {
        return Err(WireError::NotAllowed);
    }
    Ok(resolved)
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
    let mut rules = app.rules.clone();
    for folder in ignore_folders(path, is_dir) {
        let (mut loaded, _) = read_ignore(root, Path::new(&folder));
        if loaded.unreadable {
            return true;
        }
        if !folder.is_empty() && loaded.ignore.skip_all {
            return true;
        }
        rules.append(&mut loaded.ignore.rules);
    }
    excluded_by_rules(&parts, &rules, is_dir, Some(size))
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
