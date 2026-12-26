use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::app::App;
use crate::catalog::ignore::is_excluded as excluded_by_rules;
use crate::fsroot::{FsError, MediaRoot, OpenFile, normalize_rel};
use crate::media::subs::{self, SubsCtx, SubsReply};
use crate::serve::command::{Command, WireError};
use crate::serve::range::{RangeCtx, serve_file};
use crate::types::Kind;

pub mod command;
pub mod permits;
pub mod range;
pub mod ratelimit;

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
    let normalized = normalize_rel(path).ok_or(WireError::NotAllowed)?;
    if app.index.load().get(kind, &normalized).is_none() {
        return Err(WireError::NotAllowed);
    }
    let root = app.roots.get(kind).ok_or(WireError::NotFound)?;
    let resolved = resolve_path(&root, &normalized)?;
    if path_excluded(app, &normalized) || path_excluded(app, &resolved) {
        return Err(WireError::NotAllowed);
    }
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
    let prepared = match prepare(app, kind, path) {
        Ok(prepared) => prepared,
        Err(error) => return write_app_error(app, out, error),
    };
    let range = match range {
        Ok(range) => range,
        Err(error) => return write_app_error(app, out, error),
    };
    if inactive(app) {
        return Ok(());
    }
    let start = range.0;
    let mut access = AccessLog::new(app, kind, path, start);
    let Some(_permit) = app.transfers.acquire(app.cfg.transfer_semaphore_timeout) else {
        access.result = "busy".to_owned();
        return write_app_error(app, out, WireError::Busy);
    };
    if inactive(app) {
        access.result = "stopped".to_owned();
        return Ok(());
    }
    let written = Cell::new(0_u64);
    match plan_range(range, prepared.opened.size) {
        RangePlan::Error(error) => {
            access.result = error.as_str().to_owned();
            let line = error_line(error);
            write_counted_reply(app, out, line.as_bytes(), &mut access)
        }
        RangePlan::Serve { range, header } => {
            if inactive(app) {
                access.result = "stopped".to_owned();
                return Ok(());
            }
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
    }
}

enum RangePlan {
    Serve { range: (u64, u64), header: String },
    Error(WireError),
}

fn plan_range(range: (u64, u64), size: u64) -> RangePlan {
    let (start, end) = range;
    if end < start {
        return RangePlan::Error(WireError::InvalidRange);
    }
    if size == 0 {
        return RangePlan::Error(WireError::EmptyFile);
    }
    if start >= size {
        return RangePlan::Error(WireError::RangeOutOfBounds);
    }
    let end = end.min(size - 1);
    let Some(length) = end
        .checked_sub(start)
        .and_then(|value| value.checked_add(1))
    else {
        return RangePlan::Error(WireError::InvalidRange);
    };
    let header = format!("{{\"ok\": true, \"length\": {length}, \"total\": {size}}}\n");
    RangePlan::Serve {
        range: (start, end),
        header,
    }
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

struct CurrentSubs;
struct AppSubs;

trait CallSubs<C, R> {
    fn call(self, app: &App, root: &MediaRoot, rel: &str, max_bytes: usize) -> R;
}

impl<F, R> CallSubs<CurrentSubs, R> for F
where
    F: for<'a, 'b, 'c, 'd> Fn(&'a SubsCtx<'b>, &'c MediaRoot, &'d str, usize) -> R,
{
    fn call(self, app: &App, root: &MediaRoot, rel: &str, max_bytes: usize) -> R {
        let rules = &app.events.rules;
        let is_excluded = |rel: &str, is_dir: bool| {
            let parts = rel.split('/').collect::<Vec<_>>();
            excluded_by_rules(&parts, rules, is_dir, None)
        };
        let ctx = SubsCtx {
            config: &app.cfg,
            stop: &app.stop,
            failures: &app.events.failures,
            is_excluded: &is_excluded,
        };
        (self)(&ctx, root, rel, max_bytes)
    }
}

impl<F, R> CallSubs<AppSubs, R> for F
where
    F: for<'a, 'b, 'c> Fn(&'a App, &'b MediaRoot, &'c str, usize) -> R,
{
    fn call(self, app: &App, root: &MediaRoot, rel: &str, max_bytes: usize) -> R {
        (self)(app, root, rel, max_bytes)
    }
}

fn call_subs<F, C, R>(extract: F, app: &App, root: &MediaRoot, rel: &str, max_bytes: usize) -> R
where
    F: CallSubs<C, R>,
{
    extract.call(app, root, rel, max_bytes)
}

fn handle_subs(
    app: &App,
    out: &mut dyn Write,
    kind: Kind,
    path: &str,
    max_bytes: Result<usize, WireError>,
) -> io::Result<()> {
    let prepared = match prepare(app, kind, path) {
        Ok(prepared) => prepared,
        Err(error) => return write_app_error(app, out, error),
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
        access.result = "busy".to_owned();
        return write_app_error(app, out, WireError::Busy);
    };
    if inactive(app) {
        access.result = "stopped".to_owned();
        return Ok(());
    }
    let Prepared { root, path, opened } = prepared;
    drop(opened);
    let outcome = call_subs(subs::extract, app, &root, &path, max_bytes).into_outcome();
    match outcome {
        SubsOutcome::Stopped => {
            access.result = "stopped".to_owned();
            Ok(())
        }
        SubsOutcome::Error(error) => {
            access.result = error.clone();
            let encoded_error = match serde_json::to_string(&error) {
                Ok(encoded) => encoded,
                Err(error) => {
                    access.result = "io_error".to_owned();
                    return Err(io::Error::other(error));
                }
            };
            let line = format!("{{\"ok\": false, \"error\": {encoded_error}}}\n");
            write_counted_reply(app, out, line.as_bytes(), &mut access)
        }
        SubsOutcome::Reply(reply) => {
            access.result = match reply.error {
                Some(error) => error.to_owned(),
                None => "ok".to_owned(),
            };
            let mut encoded = Vec::new();
            if let Err(error) = reply.write_json(&mut encoded) {
                access.result = "io_error".to_owned();
                return Err(error);
            }
            write_counted_reply(app, out, &encoded, &mut access)
        }
    }
}

enum SubsOutcome {
    Reply(SubsReply),
    Stopped,
    Error(String),
}

trait IntoSubsOutcome {
    fn into_outcome(self) -> SubsOutcome;
}

impl IntoSubsOutcome for SubsReply {
    fn into_outcome(self) -> SubsOutcome {
        if self.error == Some("stopped") {
            SubsOutcome::Stopped
        } else {
            SubsOutcome::Reply(self)
        }
    }
}

impl<E> IntoSubsOutcome for Result<SubsReply, E>
where
    E: std::fmt::Display,
{
    fn into_outcome(self) -> SubsOutcome {
        match self {
            Ok(reply) => reply.into_outcome(),
            Err(error) => {
                let error = error.to_string();
                if error == "stopped" {
                    SubsOutcome::Stopped
                } else {
                    SubsOutcome::Error(error)
                }
            }
        }
    }
}

fn write_counted_reply(
    app: &App,
    out: &mut dyn Write,
    bytes: &[u8],
    access: &mut AccessLog<'_>,
) -> io::Result<()> {
    let written = Cell::new(0_u64);
    let result = write_counted(app, out, bytes, &written);
    access.bytes = written.get();
    match result {
        Ok(true) => Ok(()),
        Ok(false) => {
            access.result = "stopped".to_owned();
            Ok(())
        }
        Err(error) => {
            access.result = "io_error".to_owned();
            Err(error)
        }
    }
}

fn write_counted(
    app: &App,
    out: &mut dyn Write,
    bytes: &[u8],
    written: &Cell<u64>,
) -> io::Result<bool> {
    let chunk_size = app.limiter.chunk_size().max(1);
    let mut complete = true;
    for chunk in bytes.chunks(chunk_size) {
        if inactive(app) {
            complete = false;
            break;
        }
        let count = u64::try_from(chunk.len()).map_err(io::Error::other)?;
        let _ = app.limiter.consume(chunk.len(), &app.stop);
        if inactive(app) {
            complete = false;
            break;
        }
        app.usage.add(count);
        written.set(written.get().saturating_add(count));
        out.write_all(chunk)?;
    }
    out.flush()?;
    Ok(complete)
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
            path: escape_log(path),
            start,
            bytes: 0,
            started: Instant::now(),
            result: "ok".to_owned(),
        }
    }
}

impl Drop for AccessLog<'_> {
    fn drop(&mut self) {
        if !self.app.access_log || !self.app.cfg.access_log {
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

fn path_excluded(app: &App, path: &str) -> bool {
    let parts = path.split('/').collect::<Vec<_>>();
    excluded_by_rules(&parts, &app.events.rules, false, None)
}

fn resolve_path(root: &MediaRoot, rel: &str) -> Result<String, WireError> {
    let mut pending = rel.split('/').map(str::to_owned).collect::<VecDeque<_>>();
    let mut parts = Vec::<String>::new();
    let mut links = 0_usize;
    while let Some(component) = pending.pop_front() {
        match component.as_str() {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or(WireError::NotAllowed)?;
            }
            _ => {
                let candidate = join_parts(&parts, &component);
                let metadata = root
                    .dir()
                    .symlink_metadata(Path::new(&candidate))
                    .map_err(resolve_error)?;
                if metadata.file_type().is_symlink() {
                    links += 1;
                    if links > 40 {
                        return Err(WireError::NotAllowed);
                    }
                    let target = root
                        .dir()
                        .read_link(Path::new(&candidate))
                        .map_err(resolve_error)?;
                    if target.is_absolute() {
                        return Err(WireError::NotAllowed);
                    }
                    let target = target
                        .into_os_string()
                        .into_string()
                        .map_err(|_| WireError::NotAllowed)?;
                    let mut replacement = target
                        .split('/')
                        .map(str::to_owned)
                        .collect::<VecDeque<_>>();
                    replacement.append(&mut pending);
                    pending = replacement;
                } else {
                    parts.push(component);
                }
            }
        }
    }
    if parts.is_empty() {
        return Err(WireError::NotFound);
    }
    Ok(parts.join("/"))
}

fn resolve_error(error: io::Error) -> WireError {
    if error.kind() == io::ErrorKind::NotFound {
        WireError::NotFound
    } else {
        WireError::NotAllowed
    }
}

fn join_parts(parts: &[String], name: &str) -> String {
    let mut result = parts.join("/");
    if !result.is_empty() {
        result.push('/');
    }
    result.push_str(name);
    result
}
