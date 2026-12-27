use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde::Deserializer;
use serde::de::{MapAccess, Visitor};
use serde_json::Value;

use super::sandbox::{self, ChildError, ChildSpec, Limits, SlotError};
use super::subs::cap_stderr;
use crate::config::Config;
use crate::shutdown::Stop;
use crate::types::{ProbeMeta, ProbeOutcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeError;

static SANDBOX_WARNING: Mutex<Option<Instant>> = Mutex::new(None);
const SANDBOX_WARNING_INTERVAL: Duration = Duration::from_secs(60);

pub(crate) fn warn_sandbox(stderr: &str) {
    let message = match last_line(stderr) {
        "" => "unknown sandbox error",
        line => line,
    };
    let mut last = match SANDBOX_WARNING.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let now = Instant::now();
    if last
        .as_ref()
        .is_some_and(|previous| now.duration_since(*previous) < SANDBOX_WARNING_INTERVAL)
    {
        return;
    }
    *last = Some(now);
    log::warn!("media sandbox setup failed: {message}");
}

struct FailureLog {
    since: Option<Instant>,
    failures: u32,
}

static FAILURE_LOG: Mutex<FailureLog> = Mutex::new(FailureLog {
    since: None,
    failures: 0,
});
const FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(3600);
const FAILURE_LOG_LINES: u32 = 20;

fn warn_film(film: &str, reason: &str) {
    let mut log = match FAILURE_LOG.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if log
        .since
        .is_none_or(|since| since.elapsed() >= FAILURE_LOG_INTERVAL)
    {
        *log = FailureLog {
            since: Some(Instant::now()),
            failures: 0,
        };
    }
    log.failures = log.failures.saturating_add(1);
    if log.failures <= FAILURE_LOG_LINES {
        log::warn!("ffprobe failed for {film}: {reason}");
    }
    if log.failures == FAILURE_LOG_LINES {
        log::warn!("more films on which ffprobe fails are not logged for an hour");
    }
}

fn path_of(file: &File) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

fn name_in_library(cfg: &Config, path: Option<&Path>) -> String {
    let Some(path) = path else {
        return "a film".to_owned();
    };
    [&cfg.movies_dir, &cfg.tv_dir]
        .into_iter()
        .filter_map(|root| root.canonicalize().ok())
        .find_map(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

pub fn probe(cfg: &Config, stop: &Stop, input: File) -> ProbeOutcome {
    let path = path_of(&input);
    let slot = match sandbox::media_slot(&|| stop.is_set(), None) {
        Ok(slot) => slot,
        Err(SlotError::Stopped) => return ProbeOutcome::Failed { at_unix: 0 },
        Err(SlotError::Busy) => {
            return ProbeOutcome::Failed {
                at_unix: now_unix(),
            };
        }
    };
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "fd",
        "-fd",
        "0",
        "-i",
        "fd:",
        "-show_entries",
        "format=bit_rate,duration:format_tags:stream=codec_type,width,height:stream_tags",
        "-of",
        "json",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let spec = ChildSpec {
        program: &cfg.ffprobe_path,
        args,
        input,
        out_dir: None,
        timeout: cfg.probe_timeout,
        max_stdout: 1_048_576,
        limits: Limits {
            memory_mb: cfg.child_memory_limit_mb,
            ..Default::default()
        },
    };
    let reason = match sandbox::run(&slot, spec, cfg.landlock, &|| false) {
        Ok(output) if output.status_ok => match parse(&output.stdout) {
            Ok(meta) => return ProbeOutcome::Ok(meta),
            Err(ProbeError) => Some("its answer cannot be read".to_owned()),
        },
        Ok(output) if output.set_up_failed => {
            warn_sandbox(&output.stderr_tail);
            None
        }
        Ok(output) => Some(last_line(&output.why_it_failed()).to_owned()),
        Err(ChildError::Spawn(cause)) => {
            warn_sandbox(&format!("could not start: {cause}"));
            None
        }
        Err(ChildError::Timeout) => Some(format!(
            "it did not end within {} s",
            cfg.probe_timeout.as_secs()
        )),
        Err(ChildError::OutputTooLarge) => Some("its answer is too long".to_owned()),
        Err(ChildError::Stopped) => None,
    };
    if let Some(reason) = reason {
        warn_film(&name_in_library(cfg, path.as_deref()), &reason);
    }
    ProbeOutcome::Failed {
        at_unix: now_unix(),
    }
}

fn last_line(text: &str) -> &str {
    let line = text.lines().rev().find(|line| !line.trim().is_empty());
    cap_stderr(line.unwrap_or_default())
}

pub fn parse(raw: &[u8]) -> Result<ProbeMeta, ProbeError> {
    let root: Value = serde_json::from_slice(raw).map_err(|_| ProbeError)?;
    let Some(object) = root.as_object() else {
        return Err(ProbeError);
    };
    if !is_truthy(object.get("format")) && !is_truthy(object.get("streams")) {
        return Err(ProbeError);
    }
    let raw_probe: RawProbe = serde_json::from_slice(raw).map_err(|_| ProbeError)?;
    let mut meta = ProbeMeta::default();
    if let Some(fmt) = raw_probe.format.as_ref() {
        let bit_rate = as_number(&fmt.bit_rate)?;
        if bit_rate > 0.0 {
            meta.br = round_places(bit_rate / 1_000_000.0, 2);
        }
        meta.dur = round_places(as_number(&fmt.duration)?, 1);
    }
    let mut tag_parts: Vec<String> = Vec::new();
    if let Some(fmt) = raw_probe.format.as_ref()
        && let Some(tags) = &fmt.tags
    {
        collect_tags(tags, &mut tag_parts);
    }
    let streams: &[RawStream] = raw_probe.streams.as_deref().unwrap_or(&[]);
    for stream in streams {
        if let Some(tags) = &stream.tags {
            collect_tags(tags, &mut tag_parts);
        }
        if matches!(&stream.codec_type, Some(Value::String(kind)) if kind == "video")
            && meta.h == 0
            && let Some(height) = &stream.height
            && is_truthy(Some(height))
        {
            let h = to_int(height)?;
            let w = width_int(&stream.width)?;
            meta.w = u32::try_from(w).map_err(|_| ProbeError)?;
            meta.h = u32::try_from(h).map_err(|_| ProbeError)?;
            meta.res = res_for(meta.w, meta.h);
        }
    }
    meta.tags = truncate_chars(&tag_parts.join(" | "), 1000);
    Ok(meta)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None => false,
        Some(Value::Null) => false,
        Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

fn as_number(value: &Option<Value>) -> Result<f64, ProbeError> {
    match value {
        None => Ok(0.0),
        Some(Value::Null) => Ok(0.0),
        Some(Value::Bool(false)) => Ok(0.0),
        Some(Value::Bool(true)) => Ok(1.0),
        Some(Value::Number(number)) => number.as_f64().map(finite_or_zero).ok_or(ProbeError),
        Some(Value::String(text)) if text.is_empty() => Ok(0.0),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .map(finite_or_zero)
            .map_err(|_| ProbeError),
        Some(_) => Err(ProbeError),
    }
}

fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

fn to_int(value: &Value) -> Result<i64, ProbeError> {
    match value {
        Value::Bool(true) => Ok(1),
        Value::Bool(false) => Ok(0),
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                Ok(value)
            } else if let Some(value) = number.as_u64() {
                i64::try_from(value).map_err(|_| ProbeError)
            } else if let Some(value) = number.as_f64() {
                Ok(value as i64)
            } else {
                Err(ProbeError)
            }
        }
        Value::String(text) => text.parse::<i64>().map_err(|_| ProbeError),
        _ => Err(ProbeError),
    }
}

fn width_int(value: &Option<Value>) -> Result<i64, ProbeError> {
    match value {
        None => Ok(0),
        Some(Value::Null) => Ok(0),
        Some(Value::Bool(false)) => Ok(0),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => Ok(0),
        Some(Value::String(text)) if text.is_empty() => Ok(0),
        Some(value) => to_int(value),
    }
}

fn round_places(value: f64, places: u32) -> f64 {
    format!("{:.*}", places as usize, value)
        .parse::<f64>()
        .unwrap_or(value)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn res_for(w: u32, h: u32) -> String {
    if h >= 2000 || w >= 3600 {
        "2160p".to_owned()
    } else if h >= 900 || w >= 1700 {
        "1080p".to_owned()
    } else if h >= 650 || w >= 1200 {
        "720p".to_owned()
    } else if h >= 400 {
        "480p".to_owned()
    } else {
        format!("{h}p")
    }
}

const SAFE_TAGS: [&str; 18] = [
    "title",
    "date",
    "year",
    "language",
    "encoder",
    "comment",
    "handler_name",
    "description",
    "copyright",
    "genre",
    "album",
    "artist",
    "show",
    "season_number",
    "episode_id",
    "episode_sort",
    "purl",
    "url",
];

fn collect_tags(tags: &OrderedTags, parts: &mut Vec<String>) {
    for (key, value) in &tags.0 {
        if is_truthy(Some(value)) && SAFE_TAGS.contains(&key.to_lowercase().as_str()) {
            parts.push(format!("{key}={}", render_value(value)));
        }
    }
}

fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

#[derive(Debug, Deserialize)]
struct RawProbe {
    #[serde(default)]
    format: Option<RawFormat>,
    #[serde(default)]
    streams: Option<Vec<RawStream>>,
}

#[derive(Debug, Deserialize)]
struct RawFormat {
    #[serde(default)]
    bit_rate: Option<Value>,
    #[serde(default)]
    duration: Option<Value>,
    #[serde(default)]
    tags: Option<OrderedTags>,
}

#[derive(Debug, Deserialize)]
struct RawStream {
    #[serde(default)]
    codec_type: Option<Value>,
    #[serde(default)]
    width: Option<Value>,
    #[serde(default)]
    height: Option<Value>,
    #[serde(default)]
    tags: Option<OrderedTags>,
}

#[derive(Debug)]
struct OrderedTags(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for OrderedTags {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(OrderedTagsVisitor)
    }
}

struct OrderedTagsVisitor;

impl<'de> Visitor<'de> for OrderedTagsVisitor {
    type Value = OrderedTags;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut entries = Vec::new();
        let mut positions = HashMap::new();
        while let Some((key, value)) = access.next_entry::<String, Value>()? {
            if let Some(position) = positions.get(&key).copied() {
                if let Some((_, existing_value)) = entries.get_mut(position) {
                    *existing_value = value;
                }
            } else {
                positions.insert(key.clone(), entries.len());
                entries.push((key, value));
            }
        }
        Ok(OrderedTags(entries))
    }
}
