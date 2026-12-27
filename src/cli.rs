use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::catalog::ignore::{UnmatchedRules, parse_env};
use crate::catalog::scan::walk_explained;
use crate::config::{Config, LandlockMode};
use crate::fsroot::MediaRoot;
use crate::health::{self, Connection, Status};
use crate::hub::tunnel::TlsSetup;
use crate::isolation::{Container, Isolation, Level, Line, failed};
use crate::landlock::{self, Policy};
use crate::logging::escape_text;
use crate::run;
use crate::types::Kind;
use crate::usage::{BYTES_PER_GB, PAUSE_FILE, PauseReason, Usage};

const USAGE: &str = "usage: kino-donor [run|check-config|check-isolation|healthcheck [relay]|scan|pause|resume|stats [--json]|relay|version]";
const OLD_FILES_HELP: &str = "Did another user run the agent before? Remove the old files with `docker compose down --volumes`. This also resets the traffic counters and a pause";
const RESUME_WAIT: Duration = Duration::from_secs(5);
const RESUME_POLL: Duration = Duration::from_millis(100);

pub fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

pub fn check_config() -> ExitCode {
    let mut blockers = Vec::new();
    let loaded = match Config::from_env() {
        Err(error) if error.variable.starts_with("DONOR_TOKEN") => {
            blockers.push(error.to_string());
            Config::from_lookup(&without_token)
        }
        loaded => loaded,
    };
    let (config, warnings) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("configuration error: {error}");
            return ExitCode::from(1);
        }
    };
    let mut lines = vec![config.render(), String::new()];
    lines.extend(warnings.iter().map(|warning| format!("warning: {warning}")));
    if run::refuses_root() {
        blockers.push(run::ROOT_REFUSED.to_owned());
    }
    if let Err(error) = TlsSetup::new(&config) {
        blockers.push(format!("hub TLS: {error}"));
    }
    let container = config.paranoid_mode.then(Container::read);
    let confined = config.landlock != LandlockMode::Off;
    let mut limits = None;
    if confined {
        match run::enforce(&config) {
            Ok(enforced) => {
                lines.push(enforced.to_string());
                limits = Some(enforced);
            }
            Err(error) => blockers.push(format!("landlock: {error}")),
        }
    }
    if let Some(container) = container {
        let mut found = container.check(&config, limits.as_ref());
        found.extend(Isolation::new(&config).check(true));
        for line in found {
            if line.level == Level::Fail {
                blockers.push(line.text);
            } else {
                lines.push(line.to_string());
            }
        }
    }
    for (name, kind, path) in [
        ("MOVIES_DIR", Kind::Movies, &config.movies_dir),
        ("TV_DIR", Kind::Tv, &config.tv_dir),
    ] {
        lines.push(verdict(name, path, "readable", &readable(kind, path)));
    }
    let state = writable(&config.state_dir).and_then(|()| match Usage::peek(&config) {
        (usage, Some(error)) if usage.blocked() == Some(PauseReason::StateUnwritable) => Err(error),
        _ => Ok(()),
    });
    let state_line = verdict("STATE_DIR", &config.state_dir, "writable", &state);
    if state.is_err() {
        blockers.push(state_line.clone());
    }
    lines.push(state_line);
    let old_files = usable_files(&config.state_dir);
    if let Err(error) = &old_files {
        lines.push(format!("warning: STATE_DIR: {error}. {OLD_FILES_HELP}"));
    }
    for (name, path) in [
        ("FFMPEG_PATH", &config.ffmpeg_path),
        ("FFPROBE_PATH", &config.ffprobe_path),
    ] {
        lines.push(verdict(name, path, "found", &executable(path)));
    }
    if !confined {
        lines.push(
            match landlock::enforce(&Policy::default(), LandlockMode::Auto) {
                Ok(enforced) => format!("{enforced}, not used: LANDLOCK=off"),
                Err(error) => format!("landlock: {error}"),
            },
        );
    }
    if blockers.is_empty() {
        lines.push(match old_files {
            Ok(()) => "run would start".to_owned(),
            Err(_) => "run would start, but cannot use its old files: see STATE_DIR".to_owned(),
        });
    }
    lines.extend(
        blockers
            .iter()
            .map(|blocker| format!("run would not start: {blocker}")),
    );
    let written = print(&lines);
    ExitCode::from(u8::from(!blockers.is_empty() || !written))
}

pub fn check_isolation() -> ExitCode {
    let config = match owner_config() {
        Ok(config) => config,
        Err(code) => return code,
    };
    let container = Container::read();
    let limits = run::enforce(&config).ok();
    let mut found = container.check(&config, limits.as_ref());
    found.extend(Isolation::new(&config).check(true));
    let written = print(&found.iter().map(Line::to_string).collect::<Vec<_>>());
    ExitCode::from(u8::from(failed(&found) || !written))
}

pub fn scan() -> ExitCode {
    let config = match owner_config() {
        Ok(config) => config,
        Err(code) => return code,
    };
    let rules = parse_env(&config.exclude_dirs);
    let mut unmatched = UnmatchedRules::new(&config.exclude_dirs);
    let mut output = Output::new();
    let mut published = 0usize;
    let mut bytes = 0u64;
    let mut reasons = BTreeMap::new();
    let mut errors = 0usize;
    for (kind, path) in [
        (Kind::Movies, &config.movies_dir),
        (Kind::Tv, &config.tv_dir),
    ] {
        let mut exclude = |rel: &Path, reason: &'static str| {
            unmatched.saw(rel);
            print_excluded(&mut output, &mut reasons, kind, rel, reason);
        };
        let root = match MediaRoot::open(kind, path) {
            Ok(root) => root,
            Err(error) => {
                errors = errors.saturating_add(1);
                eprintln!("scan: {}: {error}", shown(path));
                exclude(Path::new(""), "cannot be opened");
                continue;
            }
        };
        let walked = walk_explained(&root, &rules, &mut exclude);
        errors = errors.saturating_add(walked.counts.scan_errors);
        for file in walked.files {
            match root.open_file(&file.rel) {
                Ok(opened) => {
                    published = published.saturating_add(1);
                    bytes = bytes.saturating_add(opened.size);
                    output.line(&format!(
                        "publish\t{}\t{}\t{}",
                        kind.as_str(),
                        opened.size,
                        escape_text(&file.rel)
                    ));
                }
                Err(_) => {
                    errors = errors.saturating_add(1);
                    let rel = Path::new(&file.rel);
                    print_excluded(&mut output, &mut reasons, kind, rel, "cannot be opened");
                }
            }
        }
    }
    output.line(&format!("total\tpublish\t{published}\t{bytes} bytes"));
    for (reason, count) in &reasons {
        output.line(&format!("total\texclude\t{count}\t{reason}"));
    }
    if let Some(warning) = unmatched.warning() {
        output.line(&format!("warning: {}", escape_text(&warning)));
    }
    let written = output.finish();
    ExitCode::from(u8::from(errors > 0 || !written))
}

fn print_excluded(
    output: &mut Output,
    reasons: &mut BTreeMap<&'static str, usize>,
    kind: Kind,
    rel: &Path,
    reason: &'static str,
) {
    let count = reasons.entry(reason).or_insert(0);
    *count = count.saturating_add(1);
    output.line(&format!(
        "exclude\t{}\t{reason}\t{}",
        kind.as_str(),
        shown(rel)
    ));
}

pub fn pause() -> ExitCode {
    with_state("pause", |config| {
        fs::create_dir_all(&config.state_dir)?;
        let path = config.state_dir.join(PAUSE_FILE);
        match File::create_new(&path) {
            Err(error) if !path.exists() => return Err(error),
            _ => {}
        }
        Ok(vec![Stats::read(config).state_line()])
    })
}

pub fn resume() -> ExitCode {
    with_state("resume", |config| {
        let path = config.state_dir.join(PAUSE_FILE);
        let mut resumed_at = unix_now();
        if let Err(error) = fs::remove_file(&path) {
            let gone = fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
            if !gone {
                return Err(error);
            }
            resumed_at = 0;
        }
        let confirmed = agent_confirms_resume(config, resumed_at);
        let mut stats = Stats::read(config);
        if confirmed {
            return Ok(vec![stats.state_line()]);
        }
        stats.state = "not_confirmed";
        stats.lost_for = None;
        stats.reasons.retain(|reason| *reason != PauseReason::Owner);
        Ok(vec![
            stats.state_line(),
            "the agent has not confirmed yet that it goes on; ask stats in a moment".to_owned(),
        ])
    })
}

pub fn stats(as_json: bool) -> ExitCode {
    with_state("stats", |config| {
        let stats = Stats::read(config);
        if as_json {
            Ok(vec![serde_json::to_string(&stats)?])
        } else {
            Ok(stats.lines(config))
        }
    })
}

fn with_state(name: &str, action: impl FnOnce(&Config) -> io::Result<Vec<String>>) -> ExitCode {
    let config = match owner_config() {
        Ok(config) => config,
        Err(code) => return code,
    };
    match action(&config) {
        Ok(lines) => ExitCode::from(u8::from(!print(&lines))),
        Err(error) => {
            eprintln!("{name}: {}: {error}", shown(&config.state_dir));
            ExitCode::from(1)
        }
    }
}

fn running_status(config: &Config) -> Option<Status> {
    let now = unix_now();
    health::read(&config.tmpdir)
        .ok()
        .filter(|status| status.written_at.abs_diff(now) <= health::STALE_AFTER_SEC)
}

fn agent_confirms_resume(config: &Config, resumed_at: u64) -> bool {
    let deadline = Instant::now() + RESUME_WAIT;
    loop {
        let confirmed = running_status(config).is_none_or(|status| {
            status.written_at >= resumed_at && !status.blocked.contains(&PauseReason::Owner)
        });
        if confirmed || Instant::now() >= deadline {
            return confirmed;
        }
        thread::sleep(RESUME_POLL);
    }
}

#[derive(Serialize)]
struct Stats {
    state: &'static str,
    #[serde(skip)]
    lost_for: Option<u64>,
    reason: Option<PauseReason>,
    reasons: Vec<PauseReason>,
    usage: Traffic,
    #[serde(flatten)]
    status: Option<Status>,
}

#[derive(Serialize)]
struct Traffic {
    day_bytes: u64,
    day_limit_bytes: u64,
    month_bytes: u64,
    month_limit_bytes: u64,
}

impl Stats {
    fn read(config: &Config) -> Self {
        let (usage, problem) = Usage::peek(config);
        if let Some(problem) = problem {
            eprintln!("usage counters: {problem}");
        }
        let mut status = running_status(config);
        let mut reasons = usage.reasons();
        if let Some(status) = status.as_mut() {
            reasons.append(&mut status.blocked);
            reasons.sort();
            reasons.dedup();
            status.blocked.clone_from(&reasons);
        }
        let (state, lost_for) = match &status {
            None => ("not_running", None),
            Some(_) if !reasons.is_empty() => ("offline", None),
            Some(status) => match status.connection(unix_now()) {
                Connection::Connected => ("serving", None),
                Connection::Starting => ("starting", None),
                Connection::Lost { seconds } => ("not_connected", Some(seconds)),
            },
        };
        let snapshot = usage.snapshot();
        Self {
            state,
            lost_for,
            reason: reasons.first().copied(),
            reasons,
            usage: Traffic {
                day_bytes: snapshot.day_bytes,
                day_limit_bytes: (config.daily_limit_gb * BYTES_PER_GB) as u64,
                month_bytes: snapshot.month_bytes,
                month_limit_bytes: (config.monthly_limit_gb * BYTES_PER_GB) as u64,
            },
            status,
        }
    }

    fn state_line(&self) -> String {
        let reasons = self
            .reasons
            .iter()
            .map(|reason| reason.as_str())
            .collect::<Vec<_>>();
        let mut line = format!("state: {}", self.state);
        if let Some(seconds) = self.lost_for {
            line.push_str(&format!(", for {seconds} s"));
        }
        match reasons.len() {
            0 => {}
            1 => line.push_str(", reason: "),
            _ => line.push_str(", reasons: "),
        }
        line.push_str(&reasons.join(", "));
        line
    }

    fn lines(&self, config: &Config) -> Vec<String> {
        let mut lines = vec![
            self.state_line(),
            format!(
                "today: {}",
                traffic(self.usage.day_bytes, config.daily_limit_gb)
            ),
            format!(
                "this month: {}",
                traffic(self.usage.month_bytes, config.monthly_limit_gb)
            ),
        ];
        if let Some(status) = &self.status {
            lines.push(format!("active streams: {}", status.active_streams));
            lines.push(format!("observed speed: {:.1} Mbps", status.observed_mbps));
            lines.push(format!("files: {} movies, {} tv", status.movies, status.tv));
            lines.push(match status.last_heartbeat_ok {
                Some(at) => format!("last heartbeat: {} s ago", unix_now().saturating_sub(at)),
                None => "last heartbeat: none yet".to_owned(),
            });
        }
        lines
    }
}

fn traffic(bytes: u64, limit_gb: f64) -> String {
    let used = bytes as f64 / BYTES_PER_GB;
    if limit_gb > 0.0 {
        format!("{used:.2} GB of {limit_gb} GB")
    } else {
        format!("{used:.2} GB, no limit")
    }
}

fn without_token(name: &str) -> Option<OsString> {
    match name {
        "DONOR_TOKEN" => Some(OsString::from("unused")),
        "DONOR_TOKEN_FILE" => None,
        _ => std::env::var_os(name),
    }
}

pub(crate) fn owner_config() -> Result<Config, ExitCode> {
    let loaded = Config::from_lookup(&|name| match name {
        "WEBHOOK_PORT" => None,
        _ => without_token(name),
    });
    match loaded {
        Ok((config, _)) => Ok(config),
        Err(error) => {
            eprintln!("configuration error: {error}");
            Err(ExitCode::from(2))
        }
    }
}

fn readable(kind: Kind, path: &Path) -> io::Result<()> {
    MediaRoot::open(kind, path)?.dir().read_dir(".").map(drop)
}

fn writable(path: &Path) -> io::Result<()> {
    let folder = path
        .ancestors()
        .find(|folder| folder.exists())
        .unwrap_or(Path::new("."));
    let probe = folder.join(format!(".kino-donor-check.{}", std::process::id()));
    File::create_new(&probe)?;
    fs::remove_file(&probe)
}

fn usable_files(folder: &Path) -> io::Result<()> {
    if !folder.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file = entry.path();
        match File::open(&file).and_then(|_| replaceable(&file)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                let message = format!("cannot use {}: {error}", shown(&file));
                return Err(io::Error::new(error.kind(), message));
            }
            _ => {}
        }
    }
    Ok(())
}

// The kernel checks the right to remove an entry before it refuses rmdir for a file.
fn replaceable(file: &Path) -> io::Result<()> {
    match fs::remove_dir(file) {
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(()),
        result => result,
    }
}

fn executable(path: &Path) -> io::Result<()> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    Ok(rustix::fs::access(path, rustix::fs::Access::EXEC_OK)?)
}

fn verdict(name: &str, path: &Path, good: &str, result: &io::Result<()>) -> String {
    match result {
        Ok(()) => format!("{name} {}: {good}", shown(path)),
        Err(error) => format!("{name} {}: not {good}: {error}", shown(path)),
    }
}

fn shown(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        "./".to_owned()
    } else {
        escape_text(&path.to_string_lossy())
    }
}

struct Output {
    writer: io::BufWriter<io::StdoutLock<'static>>,
    result: io::Result<()>,
}

impl Output {
    fn new() -> Self {
        Self {
            writer: io::BufWriter::new(io::stdout().lock()),
            result: Ok(()),
        }
    }

    fn line(&mut self, line: &str) {
        if self.result.is_ok() {
            self.result = writeln!(self.writer, "{line}");
        }
    }

    fn finish(mut self) -> bool {
        match self.result.and_then(|()| self.writer.flush()) {
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
                eprintln!("cannot write the output: {error}");
                false
            }
            _ => true,
        }
    }
}

fn print(lines: &[String]) -> bool {
    let mut output = Output::new();
    for line in lines {
        output.line(line);
    }
    output.finish()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
