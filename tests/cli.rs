#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

#[path = "common/landlock.rs"]
mod landlock;

use std::fs;
use std::io::{BufRead, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kino_donor::config::Config;
use kino_donor::landlock::{LandlockMode, Policy, enforce};
use kino_donor::usage::{PauseReason, Usage};
use serde_json::Value;
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
    movies: PathBuf,
    state: PathBuf,
    tmp: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for name in ["movies", "tv", "state", "tmp"] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        Self {
            movies: temp.path().join("movies"),
            state: temp.path().join("state"),
            tmp: temp.path().join("tmp"),
            temp,
        }
    }

    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kino-donor"));
        command
            .args(args)
            .env_clear()
            .env("MOVIES_DIR", &self.movies)
            .env("TV_DIR", self.temp.path().join("tv"))
            .env("STATE_DIR", &self.state)
            .env("TMPDIR", &self.tmp)
            .env("FFMPEG_PATH", "/bin/false")
            .env("FFPROBE_PATH", "/bin/false")
            .env("HUB_URL", "http://127.0.0.1:9")
            .env("ALLOW_INSECURE_HTTP", "1")
            .env("ALLOW_ROOT", "1")
            .envs(extra.iter().copied());
        if !extra.iter().any(|(name, _)| *name == "LANDLOCK") {
            command.env("LANDLOCK", landlock::mode());
        }
        command
    }

    fn output(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        self.command(args, extra).output().unwrap()
    }

    fn state_line(&self, command: &str, extra: &[(&str, &str)]) -> String {
        let output = self.output(&[command], extra);
        assert!(output.status.success(), "{output:?}");
        text(&output.stdout).lines().next().unwrap().to_owned()
    }

    fn stats(&self, extra: &[(&str, &str)]) -> Value {
        let output = self.output(&["stats", "--json"], extra);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn run(&self, extra: &[(&str, &str)]) -> Option<Agent> {
        let mut agent = Agent(
            self.command(&["run"], extra)
                .env("DONOR_TOKEN", "running-agent-token")
                .envs(extra.iter().copied())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.tmp.join("status.json").exists() {
                return Some(agent);
            }
            if agent.0.try_wait().unwrap().is_some() {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("the agent neither started nor stopped");
    }

    fn write_status(&self, written_at: u64, blocked: &[&str]) {
        let status = serde_json::json!({
            "written_at": written_at,
            "started_at": written_at,
            "active_since": written_at,
            "last_heartbeat_ok": unix_now(),
            "interval_sec": 60,
            "blocked": blocked,
            "active_streams": 2,
            "observed_mbps": 12.5,
            "movies": 4,
            "tv": 1,
            "version": "3.0.0-rust"
        });
        fs::write(self.tmp.join("status.json"), status.to_string()).unwrap();
    }
}

struct Agent(Child);

impl Agent {
    fn stop(mut self) {
        let pid = rustix::process::Pid::from_raw(i32::try_from(self.0.id()).unwrap()).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn used_today(bytes: u64) -> String {
    let date = jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date();
    format!("{{\"{date}\":{bytes}}}")
}

fn closed_hours() -> String {
    let hour = unix_now() / 3600 % 24;
    format!("{:02}:00-{:02}:00", (hour + 2) % 24, (hour + 3) % 24)
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn unknown_commands_and_options_print_usage_and_exit_two() {
    let fixture = Fixture::new();
    for args in [
        &["unknown"][..],
        &["--help"],
        &["run", "extra"],
        &["pause", "extra"],
        &["stats", "--unknown"],
        &["stats", "--json", "extra"],
        &["check-config", "extra"],
    ] {
        let output = fixture.output(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(text(&output.stderr).starts_with("usage: "), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn check_config_shows_everything_but_the_token_and_leaves_nothing_behind() {
    let fixture = Fixture::new();
    let token = "do-not-print-this-token";
    let output = fixture.output(&["check-config"], &[("DONOR_TOKEN", token)]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = text(&output.stdout);
    assert!(!stdout.contains(token) && !text(&output.stderr).contains(token));
    let state = fixture.state.display();
    for line in [
        "DONOR_TOKEN=[redacted]".to_owned(),
        format!("MOVIES_DIR {}: readable", fixture.movies.display()),
        format!("STATE_DIR {state}: writable"),
        "FFMPEG_PATH /bin/false: found".to_owned(),
        "FFPROBE_PATH /bin/false: found".to_owned(),
        "run would start".to_owned(),
    ] {
        assert!(
            stdout.lines().any(|shown| shown == line),
            "{line}: {stdout}"
        );
    }
    assert!(stdout.contains("\nlandlock: "), "{stdout}");
    assert_eq!(fs::read_dir(&fixture.state).unwrap().count(), 0);
}

#[test]
fn only_run_opens_the_webhook_port() {
    let fixture = Fixture::new();
    let taken = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let extra = [
        ("DONOR_TOKEN", "check-token"),
        ("WEBHOOK_PORT", port.as_str()),
        ("WEBHOOK_TOKEN", "webhook-token-0123"),
    ];
    let run = fixture.output(&["run"], &extra);
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(text(&run.stderr).contains("WEBHOOK_PORT"), "{run:?}");
    for command in ["check-config", "scan", "pause", "resume", "stats"] {
        let output = fixture.output(&[command], &extra);
        assert_eq!(output.status.code(), Some(0), "{command}: {output:?}");
        let shown = text(&output.stdout) + &text(&output.stderr);
        assert!(!shown.contains("webhook-token-0123"), "{command}");
        if command == "check-config" {
            assert!(shown.contains(&format!("WEBHOOK_PORT={port}\nWEBHOOK_TOKEN=[redacted]\n")));
        }
    }
    let short = [("DONOR_TOKEN", "check-token"), ("WEBHOOK_PORT", "8099")];
    let refused = fixture.output(&["run"], &short);
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(text(&refused.stderr).contains("WEBHOOK_TOKEN"));
}

#[test]
fn a_bad_webhook_password_stops_only_run_and_check_config() {
    let fixture = Fixture::new();
    let file = fixture.temp.path().join("webhook-token");
    let extra = [
        ("DONOR_TOKEN", "check-token"),
        ("WEBHOOK_PORT", "8099"),
        ("WEBHOOK_TOKEN_FILE", file.to_str().unwrap()),
    ];
    for contents in [None, Some(""), Some("short")] {
        if let Some(contents) = contents {
            fs::write(&file, contents).unwrap();
        }
        for (command, code) in [
            ("pause", 0),
            ("resume", 0),
            ("stats", 0),
            ("scan", 0),
            ("check-config", 1),
            ("run", 2),
        ] {
            let output = fixture.output(&[command], &extra);
            assert_eq!(output.status.code(), Some(code), "{command}: {output:?}");
            let named = text(&output.stderr).contains("WEBHOOK_TOKEN");
            assert_eq!(named, code != 0, "{command}: {output:?}");
        }
    }
}

#[test]
fn check_config_agrees_with_run_about_starting() {
    let missing = "/nonexistent/path";
    let limit = ("DAILY_LIMIT_GB", "1");
    for (name, extra, starts, shown) in [
        ("defaults", vec![], true, "run would start"),
        ("landlock", vec![("LANDLOCK", "auto")], true, "landlock: "),
        (
            "missing root",
            vec![("MOVIES_DIR", missing)],
            true,
            "MOVIES_DIR /nonexistent/path: not readable: No such file",
        ),
        (
            "closed root",
            vec![],
            true,
            "movies: not readable: Permission denied",
        ),
        (
            "missing tools",
            vec![("FFMPEG_PATH", missing)],
            true,
            "FFMPEG_PATH /nonexistent/path: not found: No such file",
        ),
        (
            "no token",
            vec![("DONOR_TOKEN", "")],
            false,
            "would not start: DONOR_TOKEN",
        ),
        (
            "token file",
            vec![("DONOR_TOKEN_FILE", missing)],
            false,
            "would not start: DONOR_TOKEN_FILE",
        ),
        (
            "CA file",
            vec![("HUB_CA_FILE", missing)],
            false,
            "would not start: hub TLS: HUB_CA_FILE /nonexistent/path: No such file",
        ),
        (
            "read-only state",
            vec![],
            false,
            "would not start: STATE_DIR",
        ),
        (
            "state is a file",
            vec![],
            false,
            "would not start: STATE_DIR",
        ),
        (
            "closed counters",
            vec![limit],
            false,
            "would not start: STATE_DIR",
        ),
        ("closed counters, no limit", vec![], true, "run would start"),
        ("damaged counters", vec![limit], true, "run would start"),
    ] {
        let fixture = Fixture::new();
        let counters = fixture.state.join("usage.json");
        match name {
            "closed root" => set_mode(&fixture.movies, 0o000),
            "read-only state" => set_mode(&fixture.state, 0o500),
            "state is a file" => {
                fs::remove_dir(&fixture.state).unwrap();
                fs::write(&fixture.state, "").unwrap();
            }
            "closed counters" | "closed counters, no limit" => {
                fs::write(&counters, "{}").unwrap();
                set_mode(&counters, 0o000);
            }
            "damaged counters" => fs::write(&counters, "{broken").unwrap(),
            _ => {}
        }
        let mut with_token = vec![("DONOR_TOKEN", "check-token")];
        with_token.extend(extra);
        let output = fixture.output(&["check-config"], &with_token);
        let stdout = text(&output.stdout);
        assert!(stdout.contains(shown), "{name}: {output:?}");
        assert_eq!(
            output.status.code(),
            Some(i32::from(!starts)),
            "{name}: {stdout}"
        );
        assert_eq!(fixture.run(&with_token).is_some(), starts, "{name}");
        for path in [&fixture.movies, &fixture.state] {
            set_mode(path, 0o700);
        }
    }
}

#[test]
fn run_names_a_ca_file_that_it_cannot_use() {
    let fixture = Fixture::new();
    let empty = fixture.tmp.join("empty.pem");
    fs::write(&empty, "").unwrap();
    let empty = empty.to_str().unwrap();
    let damaged = fixture.tmp.join("damaged.pem");
    let marks = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    fs::write(&damaged, marks).unwrap();
    let damaged = damaged.to_str().unwrap();
    for (path, reason) in [
        ("/nonexistent/path", "No such file"),
        (empty, "no certificate"),
        (damaged, "invalid peer certificate"),
    ] {
        let extra = [("DONOR_TOKEN", "check-token"), ("HUB_CA_FILE", path)];
        let run = fixture.output(&["run"], &extra);
        assert_eq!(run.status.code(), Some(1), "{run:?}");
        let expected = format!("could not initialize hub TLS: HUB_CA_FILE {path}: {reason}");
        assert!(text(&run.stderr).contains(&expected), "{run:?}");
    }
}

#[test]
fn check_config_exits_one_for_an_invalid_value() {
    let output = Fixture::new().output(&["check-config"], &[("ALLOW_INSECURE_HTTP", "maybe")]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("ALLOW_INSECURE_HTTP"));
}

#[test]
fn missing_state_and_temporary_folders_are_created_under_landlock() {
    if landlock::skip_requested() {
        return;
    }
    for command in ["check-config", "run"] {
        for legacy in [false, true] {
            let mut fixture = Fixture::new();
            fixture.state = fixture.state.join("new/state");
            fixture.tmp = fixture.tmp.join("new/tmp");
            let cache = fixture.state.join("probe.json");
            let mut extra = vec![("DONOR_TOKEN", "check-token")];
            if legacy {
                extra.push(("STATE_DIR", ""));
                extra.push(("PROBE_CACHE", cache.to_str().unwrap()));
            }
            if command == "run" {
                fixture.run(&extra).expect("the agent did not start").stop();
            } else {
                let output = fixture.output(&[command], &extra);
                assert!(output.status.success(), "{output:?}");
                assert!(text(&output.stdout).contains("run would start"));
            }
            assert!(fixture.state.is_dir() && fixture.tmp.is_dir(), "{command}");
        }
    }
}

#[test]
fn a_state_folder_that_cannot_be_created_is_named_under_landlock() {
    let mut fixture = Fixture::new();
    let parent = fixture.state.clone();
    set_mode(&parent, 0o500);
    fixture.state = parent.join("new");
    let extra = [("DONOR_TOKEN", "check-token")];
    let check = fixture.output(&["check-config"], &extra);
    let run = fixture.output(&["run"], &extra);
    set_mode(&parent, 0o700);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    assert!(
        text(&check.stdout).contains("run would not start: STATE_DIR "),
        "{check:?}"
    );
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    assert!(
        text(&run.stderr).contains("could not open application state: Permission denied"),
        "{run:?}"
    );
}

#[test]
fn healthcheck_reads_a_blank_tmpdir_as_the_settings_do() {
    let fixture = Fixture::new();
    fixture.write_status(unix_now(), Default::default());
    let healthy = fixture.output(&["healthcheck"], &[]);
    assert!(healthy.status.success(), "{healthy:?}");
    for blank in ["", " "] {
        let output = fixture
            .command(&["healthcheck"], &[("TMPDIR", blank)])
            .current_dir(&fixture.tmp)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(text(&output.stdout), "healthcheck: unavailable\n");
    }
}

#[test]
fn run_and_check_config_refuse_the_root_folder() {
    let fixture = Fixture::new();
    let link = fixture.temp.path().join("link");
    std::os::unix::fs::symlink("/", &link).unwrap();
    for name in [
        "MOVIES_DIR",
        "TV_DIR",
        "STATE_DIR",
        "TMPDIR",
        "PLEX_DB",
        "JELLYFIN_DB",
        "PROBE_CACHE",
        "HUB_CA_FILE",
        "FFMPEG_PATH",
        "FFPROBE_PATH",
    ] {
        for value in ["/", link.to_str().unwrap()] {
            for (command, code) in [("check-config", 1), ("run", 2)] {
                let extra = [("DONOR_TOKEN", "check-token"), (name, value)];
                let output = fixture.output(&[command], &extra);
                assert_eq!(output.status.code(), Some(code), "{command}: {output:?}");
                assert!(
                    text(&output.stderr)
                        .contains(&format!("{name}: must not be the root folder /")),
                    "{command}: {output:?}"
                );
            }
        }
    }
}

#[test]
fn every_command_reads_active_hours_as_run_does() {
    for hours in ["10:00-10:00", "24:00-00:00"] {
        let fixture = Fixture::new();
        let extra = [("DONOR_TOKEN", "check-token"), ("ACTIVE_HOURS", hours)];
        assert!(fixture.run(&extra).is_none(), "{hours}");
        for (command, code) in [("check-config", 1), ("resume", 2), ("stats", 2)] {
            let output = fixture.output(&[command], &extra);
            assert_eq!(output.status.code(), Some(code), "{command} {hours}");
            let stderr = text(&output.stderr);
            assert!(stderr.contains("ACTIVE_HOURS"), "{command}: {stderr}");
            assert!(output.stdout.is_empty(), "{command} {hours}");
        }
    }
    let fixture = Fixture::new();
    let extra = [
        ("DONOR_TOKEN", "check-token"),
        ("ACTIVE_HOURS", "00:00-24:00"),
    ];
    let checked = fixture.output(&["check-config"], &extra);
    assert_eq!(checked.status.code(), Some(0), "{checked:?}");
    let _agent = fixture.run(&extra).unwrap();
    assert_eq!(fixture.state_line("resume", &extra), "state: starting");
    assert_eq!(fixture.state_line("stats", &extra), "state: starting");
}

#[test]
fn pause_and_resume_can_be_repeated_and_say_that_no_agent_runs() {
    let fixture = Fixture::new();
    fs::remove_dir(&fixture.state).unwrap();
    for _ in 0..2 {
        let line = fixture.state_line("pause", &[]);
        assert_eq!(line, "state: not_running, reason: owner");
        assert!(fixture.state.join("paused").is_file());
    }
    for _ in 0..2 {
        assert_eq!(fixture.state_line("resume", &[]), "state: not_running");
        assert!(!fixture.state.join("paused").exists());
    }
}

#[test]
fn resume_names_everything_that_still_blocks() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), used_today(2_000_000_000)).unwrap();
    let closed = closed_hours();
    for (extra, agent_reasons, expected) in [
        (vec![], &[][..], "state: serving"),
        (
            vec![("DAILY_LIMIT_GB", "2")],
            &[],
            "state: offline, reason: daily_quota",
        ),
        (
            vec![("MONTHLY_LIMIT_GB", "2")],
            &[],
            "state: offline, reason: monthly_quota",
        ),
        (vec![("DAILY_LIMIT_GB", "2.1")], &[], "state: serving"),
        (
            vec![("ACTIVE_HOURS", closed.as_str())],
            &[],
            "state: offline, reason: outside_hours",
        ),
        (
            vec![("DAILY_LIMIT_GB", "3")],
            &["returning"],
            "state: offline, reason: returning",
        ),
        (
            vec![("DAILY_LIMIT_GB", "3")],
            &["state_unwritable"],
            "state: offline, reason: state_unwritable",
        ),
        (
            vec![("MONTHLY_LIMIT_GB", "2")],
            &["state_unwritable", "daily_quota"],
            "state: offline, reasons: state_unwritable, daily_quota, monthly_quota",
        ),
    ] {
        fixture.write_status(unix_now() + 5, agent_reasons);
        let paused = fixture.state_line("pause", &extra);
        assert!(paused.starts_with("state: offline, reason"), "{paused}");
        assert!(paused.contains(": owner"), "{paused}");
        assert_eq!(fixture.state_line("resume", &extra), expected);
    }
}

#[test]
fn resume_waits_for_the_agent_and_never_guesses() {
    let fixture = Fixture::new();
    for (written_at, reasons, expected) in [
        (
            unix_now(),
            &["owner", "state_unwritable"][..],
            "state: not_confirmed, reason: state_unwritable",
        ),
        (unix_now() - 60, &[], "state: not_confirmed"),
    ] {
        fixture.write_status(written_at, reasons);
        fs::write(fixture.state.join("paused"), "").unwrap();
        let output = fixture.output(&["resume"], &[]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = text(&output.stdout);
        assert_eq!(stdout.lines().next().unwrap(), expected);
        assert!(stdout.contains("the agent has not confirmed"), "{stdout}");
    }

    fixture.write_status(unix_now(), &["owner"]);
    fs::write(fixture.state.join("paused"), "").unwrap();
    thread::scope(|scope| {
        scope.spawn(|| {
            while fixture.state.join("paused").exists() {
                thread::sleep(Duration::from_millis(10));
            }
            thread::sleep(Duration::from_millis(1_000));
            fixture.write_status(unix_now(), &["daily_quota"]);
        });
        assert_eq!(
            fixture.state_line("resume", &[]),
            "state: offline, reason: daily_quota"
        );
    });
}

#[test]
fn a_paused_agent_reports_the_quota_behind_the_pause() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), used_today(2_000_000_000)).unwrap();
    fs::write(fixture.state.join("paused"), "").unwrap();
    let limit = [("DAILY_LIMIT_GB", "2")];
    let _agent = fixture.run(&limit).unwrap();
    let status = fs::read(fixture.tmp.join("status.json")).unwrap();
    let status: Value = serde_json::from_slice(&status).unwrap();
    assert_eq!(
        status["blocked"],
        serde_json::json!(["owner", "daily_quota"])
    );
    assert_eq!(
        fixture.stats(&limit)["reasons"],
        serde_json::json!(["owner", "daily_quota"])
    );
    assert_eq!(
        fixture.state_line("resume", &limit),
        "state: offline, reason: daily_quota"
    );
}

#[test]
fn an_unwritable_state_folder_is_reported_next_to_the_pause() {
    let fixture = Fixture::new();
    let state = fixture.state.clone().into_os_string();
    let (config, _) = Config::from_lookup(&|name| match name {
        "DONOR_TOKEN" => Some("state-token".into()),
        "STATE_DIR" => Some(state.clone()),
        "DAILY_LIMIT_GB" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let usage = Usage::open(&config).unwrap();
    fs::write(fixture.state.join("paused"), "").unwrap();
    set_mode(&fixture.state, 0o500);
    let flushed = usage.flush();
    set_mode(&fixture.state, 0o700);
    assert!(flushed.is_err());
    assert_eq!(
        usage.reasons(),
        [PauseReason::Owner, PauseReason::StateUnwritable]
    );
}

#[test]
fn stats_say_for_how_long_the_hub_has_not_heard_the_agent() {
    let fixture = Fixture::new();
    for (last_heartbeat_ok, least) in [(Some(unix_now() - 400), 400), (None, 1_000)] {
        fixture.write_status(unix_now(), &[]);
        let path = fixture.tmp.join("status.json");
        let mut status: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        status["active_since"] = (unix_now() - 1_000).into();
        status["last_heartbeat_ok"] = last_heartbeat_ok.into();
        fs::write(&path, status.to_string()).unwrap();
        let line = fixture.state_line("stats", &[]);
        let seconds = line
            .strip_prefix("state: not_connected, for ")
            .and_then(|rest| rest.strip_suffix(" s"))
            .unwrap_or_else(|| panic!("{line}"))
            .parse::<u64>()
            .unwrap();
        assert!((least..least + 30).contains(&seconds), "{line}");
        let stats = fixture.stats(&[]);
        assert_eq!(stats["state"], "not_connected");
        assert!(stats["reason"].is_null());
    }
}

#[test]
fn pause_and_resume_fail_when_the_state_folder_is_read_only() {
    let fixture = Fixture::new();
    set_mode(&fixture.state, 0o500);
    let refused = fixture.output(&["pause"], &[]);
    let nothing_to_do = fixture.output(&["resume"], &[]);
    set_mode(&fixture.state, 0o700);
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    assert!(text(&refused.stderr).contains("Permission denied"));
    assert_eq!(nothing_to_do.status.code(), Some(0));

    fs::write(fixture.state.join("paused"), "").unwrap();
    set_mode(&fixture.state, 0o500);
    let kept = fixture.output(&["resume"], &[]);
    set_mode(&fixture.state, 0o700);
    assert_eq!(kept.status.code(), Some(1));
    assert!(kept.stdout.is_empty());
}

#[test]
fn stats_without_an_agent_show_the_counters_only() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), used_today(123)).unwrap();
    for stale in [false, true] {
        if stale {
            fixture.write_status(unix_now() - 121, &[]);
        }
        let stats = fixture.stats(&[("DAILY_LIMIT_GB", "1.5")]);
        assert_eq!(
            stats,
            serde_json::json!({
                "state": "not_running",
                "reason": null,
                "reasons": [],
                "usage": {
                    "day_bytes": 123,
                    "day_limit_bytes": 1_500_000_000u64,
                    "month_bytes": 123,
                    "month_limit_bytes": 0,
                },
            })
        );
    }
}

#[test]
fn stats_show_the_status_file_as_text_and_json() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), used_today(1_250_000_000)).unwrap();
    fixture.write_status(unix_now(), &[]);
    let limit = [("DAILY_LIMIT_GB", "50")];
    let output = text(&fixture.output(&["stats"], &limit).stdout);
    let (fixed, heartbeat) = output.split_once("last heartbeat: ").unwrap();
    assert_eq!(
        fixed,
        "state: serving\ntoday: 1.25 GB of 50 GB\nthis month: 1.25 GB, no limit\n\
         active streams: 2\nobserved speed: 12.5 Mbps\nfiles: 4 movies, 1 tv\n"
    );
    assert!(heartbeat.ends_with(" s ago\n"), "{heartbeat}");
    let stats = fixture.stats(&limit);
    assert_eq!(stats["state"], "serving");
    assert_eq!(stats["active_streams"], 2);
    assert_eq!(stats["observed_mbps"], 12.5);
    assert_eq!(stats["movies"], 4);
    assert!(stats["last_heartbeat_ok"].is_u64());
}

#[test]
fn stats_leave_damaged_counters_in_place_and_say_so() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), "{broken").unwrap();
    let output = fixture.output(&["stats"], &[("DAILY_LIMIT_GB", "1")]);
    assert_eq!(output.status.code(), Some(0));
    assert!(text(&output.stderr).contains("invalid usage file"));
    let names = fs::read_dir(&fixture.state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(names, ["usage.json"]);
}

#[test]
fn commands_follow_a_running_agent() {
    let fixture = Fixture::new();
    let agent = fixture.run(&[]).unwrap();
    let stats = fixture.stats(&[]);
    assert_eq!(stats["state"], "starting");
    assert!(stats["reason"].is_null());
    assert!(stats["observed_mbps"].is_number());
    assert_eq!(
        fixture.state_line("pause", &[]),
        "state: offline, reason: owner"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = fixture.tmp.join("status.json");
    while !fs::read_to_string(&status).is_ok_and(|status| status.contains("\"owner\"")) {
        assert!(
            Instant::now() < deadline,
            "the agent did not notice the pause"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fixture.state_line("resume", &[]), "state: starting");
    agent.stop();
    assert_eq!(fixture.state_line("stats", &[]), "state: not_running");
}

#[test]
fn scan_survives_a_closed_pipe_and_reports_a_missing_folder() {
    let fixture = Fixture::new();
    for index in 0..2_000 {
        fs::write(fixture.movies.join(format!("{index}.txt")), "").unwrap();
    }
    let mut child = fixture
        .command(&["scan"], &[])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    let output = fixture.output(&["scan"], &[("TV_DIR", "/nonexistent/tv")]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("exclude\ttv\tcannot be opened\t./\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("total\texclude\t2000\tnot a video file\n"),
        "{stdout}"
    );
}

#[test]
fn an_agent_removes_only_its_own_status_file() {
    let fixture = Fixture::new();
    let agent = fixture.run(&[]).unwrap();
    fixture.write_status(unix_now() + 60, &[]);
    agent.stop();
    assert!(fixture.tmp.join("status.json").exists());
}

#[test]
fn output_that_cannot_be_written_ends_with_exit_one() {
    let fixture = Fixture::new();
    for args in [
        &["scan"][..],
        &["stats"],
        &["stats", "--json"],
        &["pause"],
        &["resume"],
        &["check-config"],
    ] {
        let full = fs::File::options().write(true).open("/dev/full").unwrap();
        let output = fixture
            .command(args, &[("DONOR_TOKEN", "check-token")])
            .stdout(full)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(
            text(&output.stderr).contains("cannot write the output"),
            "{args:?}: {output:?}"
        );
    }
}

#[test]
fn scan_reports_ignore_files_over_a_limit_as_errors() {
    for (rules, reason, code) in [
        ("*\n".to_owned(), ".kinoignore", 0),
        ("a\n".repeat(1_001), "unusable .kinoignore", 1),
        ("a".repeat(1_025), "unusable .kinoignore", 1),
    ] {
        let fixture = Fixture::new();
        let folder = fixture.movies.join("Film");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(".kinoignore"), rules).unwrap();
        let output = fixture.output(&["scan"], &[]);
        assert_eq!(output.status.code(), Some(code), "{reason}: {output:?}");
        let line = format!("exclude\tmovies\t{reason}\tFilm/");
        let stdout = text(&output.stdout);
        assert!(stdout.lines().any(|shown| shown == line), "{stdout}");
    }
}

#[test]
fn scan_shows_invisible_characters_in_names() {
    let fixture = Fixture::new();
    fs::write(fixture.movies.join("a\u{202e}b\u{2069}c\u{200b}.txt"), "").unwrap();
    fs::File::create(fixture.movies.join("a\u{202e}b.mkv"))
        .unwrap()
        .set_len(1_048_576)
        .unwrap();
    let stdout = text(&fixture.output(&["scan"], &[]).stdout);
    assert!(
        stdout.contains("exclude\tmovies\tnot a video file\ta\\u202eb\\u2069c\\u200b.txt\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("publish\tmovies\t1048576\ta\\u202eb.mkv\n"),
        "{stdout}"
    );
}

#[test]
fn scan_prints_while_it_walks() {
    let fixture = Fixture::new();
    let long = "x".repeat(200);
    for index in 0..2_000 {
        fs::write(fixture.movies.join(format!("{index}{long}.txt")), "").unwrap();
    }
    fs::File::create(fixture.movies.join("film.mkv"))
        .unwrap()
        .set_len(1_048_576)
        .unwrap();
    let mut child = fixture
        .command(&["scan"], &[])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut printed = vec![0];
    stdout.read_exact(&mut printed).unwrap();
    fs::write(fixture.temp.path().join("tv/late.txt"), "").unwrap();
    stdout.read_to_end(&mut printed).unwrap();
    assert!(child.wait().unwrap().success());
    let printed = text(&printed);
    let last = printed.lines().skip(2_000).collect::<Vec<_>>();
    assert_eq!(
        last,
        [
            "publish\tmovies\t1048576\tfilm.mkv",
            "exclude\ttv\tnot a video file\tlate.txt",
            "total\tpublish\t1\t1048576 bytes",
            "total\texclude\t2001\tnot a video file",
        ]
    );
}

#[test]
fn relay_answers_its_health_check_and_stops_on_sigterm() {
    let fixture = Fixture::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let hub = format!("https://localhost:{port}");
    let hub = [("HUB_URL", hub.as_str())];
    let health = || {
        fixture
            .output(&["healthcheck", "relay"], &hub)
            .status
            .code()
    };
    assert_eq!(health(), Some(1));
    let mut relay = Agent(
        fixture
            .command(&["relay"], &hub)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while health() != Some(0) {
        assert!(Instant::now() < deadline, "the relay does not answer");
        thread::sleep(Duration::from_millis(20));
    }
    let mut held = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut output = relay.0.stdout.take().unwrap();
    let started = Instant::now();
    relay.stop();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(held.read(&mut [0]).is_ok_and(|count| count == 0));
    let mut log = String::new();
    output.read_to_string(&mut log).unwrap();
    assert!(
        log.contains(&format!("on port {port} to localhost")),
        "{log}"
    );
    assert!(log.trim_end().ends_with("Relay stopped cleanly"), "{log}");
    assert_eq!(log.lines().count(), 3, "{log}");
}

#[test]
fn check_isolation_has_one_line_per_check_and_needs_no_token() {
    let fixture = Fixture::new();
    let output = fixture.output(&["check-isolation"], &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = text(&output.stdout);
    for line in stdout.lines() {
        assert!(
            ["OK ", "WARNING ", "FAIL "]
                .iter()
                .any(|level| line.starts_with(level)),
            "{line}"
        );
    }
    let failed = |about: &str| {
        stdout
            .lines()
            .any(|line| line.starts_with("FAIL") && line.contains(about))
    };
    assert!(failed("root file system is writable"), "{stdout}");
    assert!(failed(fixture.movies.to_str().unwrap()), "{stdout}");
    assert!(failed("not a VPN"), "{stdout}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!stdout.contains("WEBHOOK_PORT"), "{stdout}");
    let wrong = fixture.output(&["check-isolation"], &[("HUB_RELAY", "relay")]);
    assert_eq!(wrong.status.code(), Some(2), "{wrong:?}");
}

#[test]
fn an_open_webhook_port_is_a_warning_also_with_a_bad_password() {
    let fixture = Fixture::new();
    let warning = "WARNING network: WEBHOOK_PORT opens a port";
    for password in ["webhook-token-0123", "short"] {
        let extra = [
            ("DONOR_TOKEN", "check-token"),
            ("PARANOID_MODE", "true"),
            ("WEBHOOK_PORT", "8099"),
            ("WEBHOOK_TOKEN", password),
        ];
        let check = text(&fixture.output(&["check-isolation"], &extra).stdout);
        assert_eq!(check.matches(warning).count(), 1, "{password}: {check}");
        let config = fixture.output(&["check-config"], &extra);
        let shown = text(&config.stdout) + &text(&config.stderr);
        let is_read = password != "short";
        assert_eq!(shown.contains(warning), is_read, "{password}: {shown}");
        assert_eq!(shown.contains("WEBHOOK_TOKEN: "), !is_read, "{shown}");
    }
}

#[test]
fn paranoid_mode_ends_before_the_hub_hears_anything() {
    let fixture = Fixture::new();
    let hub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    hub.set_nonblocking(true).unwrap();
    let url = format!("http://{}", hub.local_addr().unwrap());
    let extra = [
        ("HUB_URL", url.as_str()),
        ("DONOR_TOKEN", "hidden-token"),
        ("PARANOID_MODE", "true"),
    ];
    let started = Instant::now();
    let output = fixture.output(&["run"], &extra);
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let log = text(&output.stdout);
    assert!(log.contains("isolation: FAIL"), "{log}");
    assert!(log.contains("Isolation check failed"), "{log}");
    assert!(!log.contains("hidden-token"), "{log}");
    assert_eq!(
        hub.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let check = fixture.output(&["check-config"], &extra);
    assert_eq!(check.status.code(), Some(1), "{check:?}");
    let shown = text(&check.stdout);
    assert!(
        shown.contains("files: the root file system is writable"),
        "{shown}"
    );
}

#[test]
fn scan_names_the_rules_that_matched_nothing() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.movies.join("[Private]")).unwrap();
    fs::create_dir(fixture.movies.join("Family")).unwrap();
    let rules = "[Private],Family,wrong\u{202e}";
    let output = fixture.output(&["scan"], &[("EXCLUDE_DIRS", rules)]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = text(&output.stdout);
    let last = stdout.lines().last().unwrap();
    assert!(
        last.starts_with("warning: EXCLUDE_DIRS: ")
            && last.contains("\"[Private]\", \"wrong\\u202e\"; ")
            && last.contains("docs/settings.md"),
        "{stdout}"
    );
    let output = fixture.output(&["scan"], &[("EXCLUDE_DIRS", "Family")]);
    assert!(!text(&output.stdout).contains("warning"), "{output:?}");
}

#[test]
fn the_start_says_why_landlock_cannot_be_enforced() {
    if landlock::skip_requested() {
        return;
    }
    let fixture = Fixture::new();
    let mut run = fixture.command(&["run"], &[("DONOR_TOKEN", "test-token")]);
    let output = thread::spawn(move || {
        let everything = vec![PathBuf::from("/")];
        let policy = Policy {
            read: everything.clone(),
            execute: everything.clone(),
            write: everything,
            ..Policy::default()
        };
        // Linux allows only 16 of them on top of each other, and the agent inherits those of this thread.
        while enforce(&policy, LandlockMode::Require).is_ok() {}
        run.output().unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let errors = text(&output.stderr);
    assert!(errors.contains("could not enforce landlock: "), "{errors}");
    assert!(errors.contains("Argument list too long"), "{errors}");
}

#[test]
fn the_log_says_that_damaged_counters_start_again_at_0() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), "{broken").unwrap();
    let log = fixture.temp.path().join("log");
    let _agent = Agent(
        fixture
            .command(&["run"], &[("DONOR_TOKEN", "test-token")])
            .stdout(fs::File::create(&log).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut written = String::new();
    while !written.contains("damaged usage file") && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        written = fs::read_to_string(&log).unwrap();
    }
    assert!(written.contains("counting from 0 again"), "{written}");
}

#[test]
fn relay_locks_itself_in_and_takes_64_connections() {
    let fixture = Fixture::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let hub = format!("https://localhost:{port}");
    let mut relay = Agent(
        fixture
            .command(&["relay"], &[("HUB_URL", &hub)])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut log = std::io::BufReader::new(relay.0.stdout.take().unwrap()).lines();
    let limits = log.next().unwrap().unwrap();
    if !landlock::skip_requested() {
        assert!(limits.contains(" files=true network=true "), "{limits}");
    }
    assert!(log.next().unwrap().unwrap().contains("passes connections"));
    let mut open = (0..70)
        .map(|_| {
            let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_nonblocking(true).unwrap();
            stream
        })
        .collect::<Vec<_>>();
    let mut drop_refused = || {
        open.retain_mut(|stream| {
            stream
                .read(&mut [0])
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
        });
        open.len()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while drop_refused() > 64 {
        assert!(Instant::now() < deadline, "more than 64 connections");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(300));
    assert_eq!(drop_refused(), 64);
}

#[test]
fn check_config_names_state_files_that_the_agent_cannot_use() {
    let mut fixture = Fixture::new();
    let token = [("DONOR_TOKEN", "check-token")];
    let closed = fixture.state.join("usage.json");
    fs::write(&closed, "{}").unwrap();
    let good = text(&fixture.output(&["check-config"], &token).stdout);
    assert!(good.ends_with("\nrun would start\n"), "{good}");
    assert!(!good.contains("down --volumes"), "{good}");
    set_mode(&closed, 0o000);
    let unreadable = text(&fixture.output(&["check-config"], &token).stdout);
    fixture.state = "/kino-old-state".into();
    let of_another_user = text(&fixture.output(&["check-config"], &token).stdout);
    for (shown, file) in [
        (unreadable, closed.to_str().unwrap()),
        (of_another_user, "/kino-old-state/catalog.v1.jsonl"),
    ] {
        assert!(shown.contains(&format!("cannot use {file}: ")), "{shown}");
        assert!(shown.contains("`docker compose down --volumes`"), "{shown}");
        assert!(!shown.ends_with("\nrun would start\n"), "{shown}");
    }
    assert_eq!(fs::read_dir("/kino-old-state").unwrap().count(), 1);
}
