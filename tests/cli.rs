#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
            .env("LANDLOCK", "off")
            .envs(extra.iter().copied());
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

    fn write_status(&self, written_at: u64, blocked: Option<&str>) {
        let status = serde_json::json!({
            "written_at": written_at,
            "started_at": written_at,
            "active_since": written_at,
            "last_heartbeat_ok": written_at,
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
        .to_zoned(jiff::tz::TimeZone::UTC)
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
            "would not start: hub TLS",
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
fn check_config_exits_one_for_an_invalid_value() {
    let output = Fixture::new().output(&["check-config"], &[("ALLOW_INSECURE_HTTP", "maybe")]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("ALLOW_INSECURE_HTTP"));
}

#[test]
fn missing_state_and_temporary_folders_are_created_under_landlock() {
    for command in ["check-config", "run"] {
        for legacy in [false, true] {
            let mut fixture = Fixture::new();
            fixture.state = fixture.state.join("new/state");
            fixture.tmp = fixture.tmp.join("new/tmp");
            let cache = fixture.state.join("probe.json");
            let mut extra = vec![("DONOR_TOKEN", "check-token"), ("LANDLOCK", "require")];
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
    let extra = [("DONOR_TOKEN", "check-token"), ("LANDLOCK", "require")];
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
    assert_eq!(fixture.state_line("resume", &extra), "state: serving");
    assert_eq!(fixture.state_line("stats", &extra), "state: serving");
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
fn resume_names_what_still_blocks() {
    let fixture = Fixture::new();
    fs::write(fixture.state.join("usage.json"), used_today(2_000_000_000)).unwrap();
    let closed = closed_hours();
    for (extra, agent_reason, expected) in [
        (vec![], None, "state: serving"),
        (
            vec![("DAILY_LIMIT_GB", "2")],
            None,
            "state: offline, reason: daily_quota",
        ),
        (
            vec![("MONTHLY_LIMIT_GB", "2")],
            None,
            "state: offline, reason: monthly_quota",
        ),
        (vec![("DAILY_LIMIT_GB", "2.1")], None, "state: serving"),
        (
            vec![("ACTIVE_HOURS", closed.as_str())],
            None,
            "state: offline, reason: outside_hours",
        ),
        (
            vec![("DAILY_LIMIT_GB", "3")],
            Some("state_unwritable"),
            "state: offline, reason: state_unwritable",
        ),
        (vec![], Some("owner"), "state: serving"),
    ] {
        fixture.write_status(unix_now(), agent_reason);
        assert_eq!(
            fixture.state_line("pause", &extra),
            "state: offline, reason: owner"
        );
        assert_eq!(fixture.state_line("resume", &extra), expected);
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
            fixture.write_status(unix_now() - 121, None);
        }
        let stats = fixture.stats(&[("DAILY_LIMIT_GB", "1.5")]);
        assert_eq!(
            stats,
            serde_json::json!({
                "state": "not_running",
                "reason": null,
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
    fixture.write_status(unix_now(), None);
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
    assert_eq!(stats["state"], "serving");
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
    assert_eq!(fixture.state_line("resume", &[]), "state: serving");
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
