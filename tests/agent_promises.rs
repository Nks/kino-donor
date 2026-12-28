//! What the owner is promised, asked of the running program over the wire.
#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

#[path = "common/landlock.rs"]
mod landlock;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;

const FILM_BYTES: usize = 1_048_576;
const PATIENCE: Duration = Duration::from_secs(60);

struct Hub {
    port: u16,
    beats: Receiver<(Instant, Value)>,
    tunnels: Receiver<TcpStream>,
}

impl Hub {
    fn start(heartbeat_status: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (beat, beats) = channel();
        let (tunnel, tunnels) = channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (beat, tunnel) = (beat.clone(), tunnel.clone());
                thread::spawn(move || {
                    answer(stream.unwrap(), heartbeat_status, &beat, &tunnel);
                });
            }
        });
        Self {
            port,
            beats,
            tunnels,
        }
    }

    fn list(&self) -> Vec<Value> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (_, beat) = self.beats.recv_timeout(left).unwrap();
            if let Some(items) = beat["items"].as_array() {
                return items.clone();
            }
        }
    }

    fn tunnel(&self) -> TcpStream {
        self.tunnels.recv_timeout(PATIENCE).unwrap()
    }

    fn ask(&self, command: &Value) -> (Value, u64, Duration) {
        ask_through(self.tunnel(), command)
    }
}

fn ask_through(mut tunnel: TcpStream, command: &Value) -> (Value, u64, Duration) {
    tunnel.set_read_timeout(Some(PATIENCE)).unwrap();
    let started = Instant::now();
    tunnel.write_all(format!("{command}\n").as_bytes()).unwrap();
    let mut reader = BufReader::new(tunnel);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    let length = reply["length"].as_u64().unwrap_or(0);
    let film = std::io::copy(&mut reader.take(length), &mut std::io::sink()).unwrap();
    assert_eq!(film, length);
    (reply, line.len() as u64 + film, started.elapsed())
}

fn answer(
    mut stream: TcpStream,
    heartbeat_status: u16,
    beat: &Sender<(Instant, Value)>,
    tunnel: &Sender<TcpStream>,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
        request.push_str(&line);
    }
    let mut status = 200;
    if request.starts_with("GET /bridge/tunnel ") {
        let upgrade = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n";
        if stream.write_all(upgrade).is_ok() {
            let _ = tunnel.send(stream);
        }
        return;
    }
    if request.starts_with("POST /bridge/api/heartbeat ") {
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let _ = beat.send((Instant::now(), serde_json::from_slice(&body).unwrap()));
        status = heartbeat_status;
    }
    let reply =
        format!("HTTP/1.1 {status} Test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}");
    let _ = stream.write_all(reply.as_bytes());
}

struct Agent {
    process: Child,
    folder: TempDir,
}

impl Agent {
    fn start(hub: &Hub, folder: TempDir, settings: &[(&str, &str)]) -> Self {
        let path = |name: &str| folder.path().join(name);
        for name in ["movies", "tv", "state", "tmp"] {
            fs::create_dir_all(path(name)).unwrap();
        }
        let process = Command::new(env!("CARGO_BIN_EXE_kino-donor"))
            .arg("run")
            .env_clear()
            .env("DONOR_TOKEN", "promised-token")
            .env("HUB_URL", format!("http://127.0.0.1:{}", hub.port))
            .env("ALLOW_INSECURE_HTTP", "1")
            // No proxy may see the token. An agent that used this one would never reach the hub.
            .env("ALL_PROXY", "http://127.0.0.1:9")
            .env("MOVIES_DIR", path("movies"))
            .env("TV_DIR", path("tv"))
            .env("STATE_DIR", path("state"))
            .env("TMPDIR", path("tmp"))
            .env("HEARTBEAT_INTERVAL_SEC", "10")
            .env("FFMPEG_PATH", "/bin/false")
            .env("FFPROBE_PATH", "/bin/false")
            .env("LOG_LEVEL", "off")
            .envs(settings.iter().copied())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self { process, folder }
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn library(films: &[&str]) -> TempDir {
    let folder = tempfile::tempdir().unwrap();
    for film in films {
        let path = folder.path().join("movies").join(film);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; FILM_BYTES]).unwrap();
    }
    folder
}

fn range(film: &str, end: usize) -> Value {
    json!({"op": "range", "kind": "movies", "path": film, "start": 0, "end": end})
}

fn subtitles(film: &str) -> Value {
    json!({"op": "extract_subs", "kind": "movies", "path": film})
}

#[test]
fn films_and_subtitles_keep_to_the_pledged_speed() {
    const BYTES_PER_SEC: f64 = 500_000.0;
    const BURST_BYTES: f64 = 262_144.0;
    let folder = library(&["film.mkv"]);
    fs::write(folder.path().join("movies/film.srt"), vec![b'x'; 750_000]).unwrap();
    let hub = Hub::start(200);
    let _agent = Agent::start(&hub, folder, &[("PLEDGED_MBPS", "4")]);
    hub.list();
    let kept = |bytes: u64, took: Duration, what: &str| {
        assert!(bytes > 1_000_000, "{what}: {bytes} bytes");
        let fastest = (bytes as f64 - BURST_BYTES) / BYTES_PER_SEC;
        assert!(
            took.as_secs_f64() > fastest * 0.95,
            "{what}: {bytes} bytes in {took:?}, allowed are {fastest:.1} s"
        );
    };
    let film = || range("film.mkv", FILM_BYTES - 1);
    for command in [film(), subtitles("film.mkv")] {
        let (_, bytes, took) = hub.ask(&command);
        kept(bytes, took, &command.to_string());
    }
    let commands = [film(), film(), subtitles("film.mkv")].map(|command| (hub.tunnel(), command));
    let started = Instant::now();
    let streams =
        commands.map(|(tunnel, command)| thread::spawn(move || ask_through(tunnel, &command).1));
    let bytes = streams.map(|stream| stream.join().unwrap()).iter().sum();
    kept(bytes, started.elapsed(), "all at the same time");
}

#[test]
fn a_kinoignore_that_cannot_be_used_closes_its_folder_at_once() {
    let hub = Hub::start(200);
    let folder = library(&["film.mkv", "Shelf/film.mkv"]);
    let agent = Agent::start(&hub, folder, &[]);
    assert_eq!(hub.list().len(), 2);
    let movies = agent.folder.path().join("movies");
    let too_many_rules = "a\n".repeat(1_001);
    let too_large = "#".repeat(256 * 1024 + 1);
    let too_long = "a".repeat(1_025);
    for (rules, film) in [
        (movies.join(".kinoignore"), "film.mkv"),
        (movies.join(".kinoignore"), "Shelf/film.mkv"),
        (movies.join("Shelf/.kinoignore"), "Shelf/film.mkv"),
    ] {
        for (fault, text, mode) in [
            ("closed", "", 0o000),
            ("UTF-16", "\u{0}a\u{0}", 0o600),
            ("too many rules", &too_many_rules, 0o600),
            ("too large", &too_large, 0o600),
            ("too long", &too_long, 0o600),
        ] {
            assert_eq!(hub.ask(&range(film, 0)).0["length"], 1, "{film}");
            let bytes = if fault == "UTF-16" {
                [b"\xff\xfe", text.as_bytes()].concat()
            } else {
                text.as_bytes().to_vec()
            };
            fs::write(&rules, bytes).unwrap();
            fs::set_permissions(&rules, fs::Permissions::from_mode(mode)).unwrap();
            for command in [range(film, 0), subtitles(film)] {
                let (reply, _, _) = hub.ask(&command);
                let refused = json!({"ok": false, "error": "not_allowed"});
                assert_eq!(reply, refused, "{fault}: {}: {command}", rules.display());
            }
            fs::remove_file(&rules).unwrap();
        }
    }
}

fn tool(folder: &TempDir, name: &str, script: &str) -> PathBuf {
    let path = folder.path().join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn start_with_tools(hub: &Hub, folder: TempDir, ffprobe: &Path, ffmpeg: &Path) -> Agent {
    let settings = [
        ("FFPROBE_PATH", ffprobe.to_str().unwrap()),
        ("FFMPEG_PATH", ffmpeg.to_str().unwrap()),
        ("CHILD_MEMORY_LIMIT_MB", "100"),
        // The policy lets the scripts run, but not their interpreter.
        ("LANDLOCK", "off"),
        ("TRANSFER_SEMAPHORE_TIMEOUT_SEC", "60"),
    ];
    Agent::start(hub, folder, &settings)
}

#[test]
fn media_programs_get_the_memory_limit_of_the_owner_and_no_way_to_the_token() {
    const LIMIT_KIB: u64 = 100 * 1024;
    const TOKEN_IS_OPEN: &str = "true < /proc/$PPID/environ";
    let folder = library(&["film.mkv"]);
    let ffprobe = tool(
        &folder,
        "ffprobe",
        &format!(
            r#"if {TOKEN_IS_OPEN}; then echo '{{"format":{{"duration":1}},"streams":[]}}'; exit; fi
printf '{{"format":{{"duration":'
ulimit -v
printf '}},"streams":[{{"codec_name":"subrip","index":'
ulimit -v
echo '}}]}}'
"#
        ),
    );
    let ffmpeg = tool(
        &folder,
        "ffmpeg",
        &format!(
            r#"for output; do :; done
{{ if {TOKEN_IS_OPEN}; then echo token; fi; ulimit -v; echo "$*"; }} > "$output"
"#
        ),
    );
    let hub = Hub::start(200);
    let _agent = start_with_tools(&hub, folder, &ffprobe, &ffmpeg);
    assert_eq!(hub.list()[0]["duration"], LIMIT_KIB as f64);
    let (reply, _, _) = hub.ask(&subtitles("film.mkv"));
    let data = reply["tracks"][0]["data_b64"].as_str().unwrap();
    let written = String::from_utf8(STANDARD.decode(data).unwrap()).unwrap();
    assert!(written.starts_with(&format!("{LIMIT_KIB}\n")), "{written}");
    assert!(
        written.contains(&format!("-map 0:{LIMIT_KIB} ")),
        "{written}"
    );
}

/// Without shared libraries, because Landlock lets the agent start only the program itself.
fn compiled(folder: &TempDir, name: &str, source: &str) -> PathBuf {
    let path = folder.path().join(name);
    let code = path.with_extension("c");
    fs::write(&code, source).unwrap();
    let built = Command::new("gcc")
        .arg("-static")
        .arg("-o")
        .args([&path, &code])
        .status()
        .unwrap();
    assert!(built.success());
    path
}

#[test]
fn landlock_keeps_media_programs_from_opening_files_of_the_library() {
    let mode = landlock::mode();
    if mode == "off" {
        return;
    }
    for (mode, opened) in [(mode, 0), ("off", 1)] {
        let folder = library(&["film.mkv"]);
        let film = folder.path().join("movies/film.mkv");
        let source = format!(
            r#"#include <stdio.h>
int main(int count, char **args) {{
    int opened = fopen("{}", "r") != NULL;
    FILE *output = fopen(args[count - 1], "w");
    fprintf(output ? output : stdout,
            "{{\"format\":{{\"duration\":%d}},\"streams\":[{{\"codec_name\":\"subrip\","
            "\"index\":2,\"tags\":{{\"title\":\"opened %d\"}}}}]}}", opened + 1, opened);
}}
"#,
            film.display()
        );
        let program = compiled(&folder, "ffmpeg-and-ffprobe", &source);
        let program = program.to_str().unwrap().to_owned();
        let settings = [
            ("FFPROBE_PATH", program.as_str()),
            ("FFMPEG_PATH", program.as_str()),
            ("LANDLOCK", mode),
        ];
        let hub = Hub::start(200);
        let _agent = Agent::start(&hub, folder, &settings);
        assert_eq!(hub.list()[0]["duration"], f64::from(opened + 1), "{mode}");
        let (reply, _, _) = hub.ask(&subtitles("film.mkv"));
        let track = &reply["tracks"][0];
        let opened = format!("opened {opened}");
        assert_eq!(track["title"], opened, "{mode}: {reply}");
        let written = STANDARD.decode(track["data_b64"].as_str().unwrap());
        let written = String::from_utf8(written.unwrap()).unwrap();
        assert!(written.contains(&opened), "{mode}: {written}");
    }
}

#[test]
fn a_media_program_that_never_stops_talking_is_not_heard_out() {
    for (kib, is_read) in [(1_000, true), (1_024, false)] {
        let folder = library(&["film.mkv"]);
        let ffprobe = tool(
            &folder,
            "ffprobe",
            &format!(
                "echo '{{\"format\":{{\"duration\":7}},\"streams\":[]}}'\n\
                 i=0; while [ $i -lt {kib} ]; do printf '%1024s' ''; i=$((i+1)); done\n"
            ),
        );
        let hub = Hub::start(200);
        let _agent = start_with_tools(&hub, folder, &ffprobe, Path::new("/bin/false"));
        let duration = if is_read { 7.0 } else { 0.0 };
        assert_eq!(hub.list()[0]["duration"], duration, "{kib} KiB");
        let (reply, _, _) = hub.ask(&subtitles("film.mkv"));
        assert_eq!(reply["ok"], is_read, "{kib} KiB: {reply}");
    }
}

#[test]
fn a_media_program_that_hangs_is_stopped_after_the_time_of_the_owner() {
    let folder = library(&["film.mkv"]);
    let ffprobe = tool(&folder, "ffprobe", "exec sleep 1000\n");
    let hub = Hub::start(200);
    let settings = [
        ("FFPROBE_PATH", ffprobe.to_str().unwrap()),
        ("PROBE_TIMEOUT_SEC", "1"),
        ("LANDLOCK", "off"),
    ];
    let _agent = Agent::start(&hub, folder, &settings);
    assert_eq!(hub.list()[0]["duration"], 0.0);
    let (reply, _, _) = hub.ask(&subtitles("film.mkv"));
    assert_eq!(reply["ok"], false, "{reply}");
}

#[test]
fn a_subtitle_program_that_never_stops_talking_is_not_heard_out() {
    for (kib, is_read) in [(63, true), (65, false)] {
        let folder = library(&["film.mkv"]);
        let ffprobe = tool(
            &folder,
            "ffprobe",
            r#"echo '{"format":{"duration":1},"streams":[{"codec_name":"subrip","index":2}]}'
"#,
        );
        let ffmpeg = tool(
            &folder,
            "ffmpeg",
            &format!(
                "for output; do :; done\necho a few words > \"$output\"\n\
                 i=0; while [ $i -lt {kib} ]; do printf '%1024s' ''; i=$((i+1)); done\n"
            ),
        );
        let hub = Hub::start(200);
        let _agent = start_with_tools(&hub, folder, &ffprobe, &ffmpeg);
        hub.list();
        let (reply, _, _) = hub.ask(&subtitles("film.mkv"));
        let is_sent = reply["tracks"][0]["data_b64"].is_string();
        assert_eq!(is_sent, is_read, "{kib} KiB: {reply}");
    }
}

#[test]
fn agents_come_back_to_a_failing_hub_at_different_times() {
    let agents = (0..10)
        .map(|_| {
            let hub = Hub::start(502);
            let agent = Agent::start(&hub, library(&[]), &[]);
            (hub, agent)
        })
        .collect::<Vec<_>>();
    let mut waits = agents
        .iter()
        .map(|(hub, _)| {
            let mut last = hub.beats.recv_timeout(PATIENCE).unwrap().0;
            loop {
                let next = hub.beats.recv_timeout(PATIENCE).unwrap().0;
                let wait = next.duration_since(last);
                if wait > Duration::from_secs(9) {
                    return wait;
                }
                last = next;
            }
        })
        .collect::<Vec<_>>();
    waits.sort();
    let spread = waits[waits.len() - 1].saturating_sub(waits[0]);
    assert!(spread > Duration::from_millis(300), "{waits:?}");
}
