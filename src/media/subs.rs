use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::is_refusal;
use super::sandbox::{self, ChildError, ChildSpec, Limits, MediaSlot, SlotError};
use crate::config::Config;
use crate::fsroot::{FileId, FsError, MediaRoot, OpenFile, normalize_rel};
use crate::types::{Kind, SubTrack, VIDEO_EXTENSIONS};

pub const MAX_SUB_TRACK_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_SUB_TOTAL_BYTES: usize = 15 * 1024 * 1024;

const MIN_MAX_TRACK_BYTES: usize = 65_536;
const MAX_EMBEDDED_TRACKS: usize = 12;
const MAX_TRACKS: usize = 256;
const MAX_FOLDER_ENTRIES: usize = 50_000;
const FFMPEG_OUTPUT_BYTES: u64 = 6 * 1024 * 1024;
const FFMPEG_FILE_SIZE_HEADROOM_BYTES: u64 = 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 300;
const FAILURE_CACHE_MAX: usize = 2_048;
const FAILURE_COST_FACTOR: u32 = 10;
const TEMP_PREFIX: &str = "vkd_sub_";
const SUBTITLE_EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];
const TEXT_SUBTITLE_CODECS: [&str; 9] = [
    "subrip", "srt", "ass", "ssa", "webvtt", "vtt", "mov_text", "text", "utf8",
];

pub struct SubsCtx<'a> {
    pub config: &'a Config,
    pub is_stopped: &'a dyn Fn() -> bool,
    pub failures: &'a FailureMemory,
    pub is_excluded: &'a dyn Fn(&str, bool) -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FailureKey {
    kind: Kind,
    path: String,
    mtime_ns: i64,
    size: u64,
}

#[derive(Debug)]
struct FailureEntry {
    at: Instant,
    cost: Duration,
    error: Option<&'static str>,
}

#[derive(Debug, Default)]
pub struct FailureMemory {
    entries: Mutex<HashMap<FailureKey, FailureEntry>>,
}

impl FailureMemory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        lock(&self.entries).clear();
    }

    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.entries).is_empty()
    }

    fn cached(&self, key: &FailureKey, retry: Duration) -> Option<Option<&'static str>> {
        let mut entries = lock(&self.entries);
        let entry = entries.get(key)?;
        if entry.at.elapsed() < retry.max(entry.cost.saturating_mul(FAILURE_COST_FACTOR)) {
            return Some(entry.error);
        }
        entries.remove(key);
        None
    }

    fn remember(&self, key: FailureKey, error: Option<&'static str>, cost: Duration) {
        let mut entries = lock(&self.entries);
        if entries.len() >= FAILURE_CACHE_MAX {
            entries.clear();
        }
        entries.insert(
            key,
            FailureEntry {
                at: Instant::now(),
                cost,
                error,
            },
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsError {
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubsReply {
    pub ok: bool,
    pub error: Option<&'static str>,
    pub tracks: Vec<SubTrack>,
    #[serde(skip)]
    pub partial: bool,
}

pub fn guess_lang(label: &str, fallback: &str) -> (String, bool) {
    let low = label.to_lowercase();
    let forced = has_forced_marker(&low);
    let fallback = fallback.trim().to_lowercase();
    let mut language = language_from_map(&fallback);
    if language.is_none() {
        let tokens = low
            .split(|character| !is_language_token(character))
            .filter(|token| !token.is_empty());
        for token in tokens.rev() {
            if let Some(mapped) = language_from_map(token) {
                language = Some(mapped);
                break;
            }
        }
    }
    let language = language.unwrap_or("und");
    (language.to_owned(), forced)
}

fn language_from_map(value: &str) -> Option<&'static str> {
    match value {
        "ru" | "rus" | "russian" | "рус" => Some("ru"),
        "en" | "eng" | "english" | "англ" => Some("en"),
        "uk" | "ukr" | "ukrainian" => Some("uk"),
        "de" | "ger" | "deu" => Some("de"),
        "fr" | "fre" | "fra" => Some("fr"),
        "es" | "spa" => Some("es"),
        "it" | "ita" => Some("it"),
        "ja" | "jpn" | "jap" => Some("ja"),
        "ko" | "kor" => Some("ko"),
        "zh" | "chi" | "zho" => Some("zh"),
        _ => None,
    }
}

fn is_language_token(character: char) -> bool {
    character.is_ascii_lowercase() || ('а'..='я').contains(&character) || character == 'ё'
}

fn has_forced_marker(label: &str) -> bool {
    let boundary = |character: Option<char>| {
        character.is_none_or(|character| character == '_' || !character.is_alphanumeric())
    };
    ["forced", "форс", "надписи", "signs"]
        .into_iter()
        .any(|marker| {
            label.match_indices(marker).any(|(start, _)| {
                let end = start + marker.len();
                let before = label.get(..start).and_then(|part| part.chars().next_back());
                let after = label.get(end..).and_then(|part| part.chars().next());
                boundary(before) && boundary(after)
            })
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    File,
    Directory,
    Other,
}

#[derive(Debug, Clone)]
struct ResolvedNode {
    rel: String,
    kind: NodeKind,
    id: FileId,
}

impl ResolvedNode {
    fn open(&self, root: &MediaRoot) -> Result<OpenFile, FsError> {
        root.open_checked(&self.rel, self.id)
    }
}

#[derive(Debug, Clone)]
struct EntryInfo {
    name: String,
    resolved: Option<ResolvedNode>,
    excluded: bool,
}

pub fn extract(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    rel: &str,
    max_bytes: usize,
) -> Result<SubsReply, SubsError> {
    let mut left_out = 0usize;
    let reply = collect(ctx, root, rel, max_bytes, &mut left_out);
    if left_out > 0 {
        log::warn!(
            "{left_out} subtitle tracks left out for {}",
            escape_log(rel)
        );
    }
    reply
}

fn collect(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    rel: &str,
    max_bytes: usize,
    left_out: &mut usize,
) -> Result<SubsReply, SubsError> {
    let mut tracks = Vec::new();
    let mut total_bytes = 0usize;
    if (ctx.is_stopped)() {
        return Err(SubsError::Stopped);
    }
    let Some(normalized) = normalize_rel(rel) else {
        return Ok(error_reply("not_allowed", tracks));
    };
    let Some(target) = resolve_path(root, &normalized) else {
        return Ok(error_reply("not_found", tracks));
    };
    let target_excluded = (ctx.is_excluded)(&normalized, false)
        || (target.rel != normalized && (ctx.is_excluded)(&target.rel, false));
    if target_excluded {
        return Ok(error_reply("not_allowed", tracks));
    }
    let target_name = target.rel.rsplit('/').next().unwrap_or(&target.rel);
    let (target_stem, target_extension) = split_name(target_name);
    if target.kind != NodeKind::File || !is_video_extension(target_extension) {
        return Ok(error_reply("not_allowed", tracks));
    }
    let target_stem = target_stem.to_owned();
    let target_stem_low = target_stem.to_lowercase();
    let parent = match target.rel.rsplit_once('/') {
        Some((parent, _)) => parent.to_owned(),
        None => String::new(),
    };
    let max_track_bytes = if max_bytes == 0 {
        MAX_SUB_TRACK_BYTES
    } else {
        max_bytes.clamp(MIN_MAX_TRACK_BYTES, MAX_SUB_TRACK_BYTES)
    };
    let parent_entries = list_entries(ctx, root, &parent);
    let parent_path = root.path().join(&parent);
    let sibling_videos = parent_entries.as_ref().map_or(1, |entries| {
        entries
            .iter()
            .filter(|entry| {
                is_video_name(&entry.name)
                    && std::fs::metadata(parent_path.join(&entry.name))
                        .is_ok_and(|metadata| metadata.is_file())
            })
            .count()
    });
    let single_video_dir = sibling_videos <= 1;
    let mut candidate_dirs = Vec::new();
    if !(ctx.is_excluded)(&parent, true) {
        if let Some(entries) = &parent_entries {
            for entry in entries {
                let Some(resolved) = &entry.resolved else {
                    continue;
                };
                if resolved.kind == NodeKind::Directory
                    && is_subtitle_directory(&entry.name)
                    && !entry.excluded
                {
                    let alias = if parent.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{parent}/{}", entry.name)
                    };
                    candidate_dirs.push((resolved.rel.clone(), alias, None));
                }
            }
        }
        candidate_dirs.insert(
            0,
            (
                parent.clone(),
                parent.clone(),
                Some(parent_entries.unwrap_or_default()),
            ),
        );
    }
    let mut listed_dirs = HashSet::new();
    candidate_dirs.retain(|(dir, _, _)| listed_dirs.insert(dir.clone()));
    for (dir, alias, cached_entries) in candidate_dirs {
        let mut entries = match cached_entries {
            Some(entries) => entries,
            None => {
                let Some(entries) = list_entries_at(ctx, root, &dir, &alias) else {
                    continue;
                };
                entries
            }
        };
        entries.sort_by_key(|entry| entry.name.to_lowercase());
        for entry in entries {
            if entry.excluded {
                continue;
            }
            let Some(resolved) = entry
                .resolved
                .filter(|resolved| resolved.kind == NodeKind::File)
            else {
                continue;
            };
            let (sidecar_stem, sidecar_extension) = split_name(&entry.name);
            if !is_subtitle_extension(sidecar_extension) {
                continue;
            }
            let sidecar_stem_low = sidecar_stem.to_lowercase();
            if !single_video_dir
                && sidecar_stem_low != target_stem_low
                && !sidecar_stem_low.starts_with(&format!("{target_stem_low}."))
                && !sidecar_stem_low.starts_with(&format!("{target_stem_low}_"))
            {
                continue;
            }
            let suffix_part = if sidecar_stem_low.starts_with(&target_stem_low) {
                sidecar_stem
                    .chars()
                    .skip(target_stem.chars().count())
                    .collect::<String>()
            } else {
                sidecar_stem.to_owned()
            };
            let suffix_part = suffix_part
                .trim_matches(|character| matches!(character, '.' | '_' | '-' | ' '))
                .to_owned();
            if tracks.len() >= MAX_TRACKS {
                *left_out += 1;
                continue;
            }
            let Some(opened) = resolved.open(root).ok() else {
                warn_refused(&resolved.rel);
                *left_out += 1;
                continue;
            };
            if opened.size == 0 {
                continue;
            }
            let Some(raw) = read_capped(opened.file, opened.size, 1, max_track_bytes, total_bytes)
            else {
                *left_out += 1;
                continue;
            };
            let (lang, forced) = guess_lang(&suffix_part, "");
            let title = suffix_part.chars().take(64).collect::<String>();
            let track = SubTrack {
                ext: format!(".{}", sidecar_extension.to_lowercase()),
                lang,
                title,
                forced,
                default: false,
                source: "external",
                data: Vec::new(),
            };
            if !add_track(&mut tracks, &mut total_bytes, track, raw) {
                *left_out += 1;
            }
        }
    }
    let opened = match target.open(root) {
        Ok(opened) => opened,
        Err(error) => {
            let error = match error {
                FsError::NotFound => "not_found",
                FsError::NotAllowed => "not_allowed",
                FsError::Io => {
                    warn_failure("ffprobe", &target.rel, "ffprobe_failed", "");
                    "ffprobe_failed"
                }
            };
            return Ok(error_reply(error, tracks));
        }
    };
    let key = FailureKey {
        kind: root.kind(),
        path: target.rel.clone(),
        mtime_ns: opened.mtime_ns,
        size: opened.size,
    };
    if let Some(result) = ctx.failures.cached(&key, ctx.config.sub_fail_retry) {
        return Ok(remembered_reply(result, tracks));
    }
    if (ctx.is_stopped)() {
        return Err(SubsError::Stopped);
    }
    let slot =
        match sandbox::media_slot(ctx.is_stopped, Some(ctx.config.transfer_semaphore_timeout)) {
            Ok(slot) => slot,
            Err(SlotError::Stopped) => return Err(SubsError::Stopped),
            Err(SlotError::Busy) => return Ok(error_reply("busy", tracks)),
        };
    if let Some(result) = ctx.failures.cached(&key, ctx.config.sub_fail_retry) {
        return Ok(remembered_reply(result, tracks));
    }
    let (wanted, wanted_left_out) = match run_ffprobe(ctx, &slot, opened.file, &target.rel)? {
        Ok(wanted) => wanted,
        Err(error) => return Ok(error_reply(error, tracks)),
    };
    *left_out += wanted_left_out;
    if wanted.is_empty() {
        return Ok(ok_reply(tracks));
    }
    if total_bytes >= MAX_SUB_TOTAL_BYTES || tracks.len() >= MAX_TRACKS {
        *left_out += wanted.len();
        return Ok(ok_reply(tracks));
    }
    if (ctx.is_stopped)() {
        return Err(SubsError::Stopped);
    }
    let temp = match TempDirGuard::create(&ctx.config.tmpdir) {
        Ok(temp) => temp,
        Err(error) => {
            warn_failure("ffmpeg", &target.rel, &error.to_string(), "");
            return Ok(error_reply("ffmpeg_error", tracks));
        }
    };
    let input = match target.open(root) {
        Ok(input) => input.file,
        Err(error) => {
            warn_failure("ffmpeg", &target.rel, &error.to_string(), "");
            return Ok(error_reply("ffmpeg_error", tracks));
        }
    };
    let mut args = [
        "-y",
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-protocol_whitelist",
        "fd",
        "-fd",
        "0",
        "-i",
        "fd:",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let file_size_limit = FFMPEG_OUTPUT_BYTES.saturating_add(FFMPEG_FILE_SIZE_HEADROOM_BYTES);
    let mut output_tracks = Vec::new();
    for (output_index, wanted) in wanted.into_iter().enumerate() {
        let output_path = temp.path().join(format!("s{output_index}{}", wanted.ext));
        args.push(OsString::from("-map"));
        args.push(OsString::from(format!("0:{}", wanted.index)));
        args.push(OsString::from("-c:s"));
        args.push(OsString::from(wanted.codec));
        args.push(OsString::from("-fs"));
        args.push(OsString::from(FFMPEG_OUTPUT_BYTES.to_string()));
        args.push(OsString::from("-protocol_whitelist"));
        args.push(OsString::from("file"));
        args.push(output_path.clone().into_os_string());
        output_tracks.push((output_path, wanted));
    }
    let spec = ChildSpec {
        program: &ctx.config.ffmpeg_path,
        args,
        input,
        out_dir: Some(temp.path()),
        timeout: subtitle_timeout(ctx.config, opened.size),
        max_stdout: 65_536,
        limits: Limits {
            memory_mb: ctx.config.child_memory_limit_mb,
            file_size_bytes: file_size_limit,
            ..Default::default()
        },
    };
    let started = Instant::now();
    let result = sandbox::run(&slot, spec, ctx.config.landlock, ctx.is_stopped);
    let cost = started.elapsed();
    let (error, stderr) = match result {
        Err(ChildError::Stopped) => return Err(SubsError::Stopped),
        Err(ChildError::Spawn) => {
            warn_failure("ffmpeg", &target.rel, "ffmpeg_error", "");
            return Ok(error_reply("ffmpeg_error", tracks));
        }
        Ok(output) if output.set_up_failed => {
            warn_failure("ffmpeg", &target.rel, "ffmpeg_error", &output.stderr_tail);
            return Ok(error_reply("ffmpeg_error", tracks));
        }
        Err(ChildError::Timeout) => (Some("ffmpeg_timeout"), String::new()),
        Err(ChildError::OutputTooLarge) => (Some("ffmpeg_failed"), String::new()),
        Ok(output) if !output.status_ok => (Some("ffmpeg_failed"), output.stderr_tail),
        Ok(_) => (None, String::new()),
    };
    if let Some(error) = error {
        warn_failure("ffmpeg", &target.rel, error, &stderr);
        ctx.failures.remember(key, Some(error), cost);
        return Ok(error_reply(error, tracks));
    }
    if (ctx.is_stopped)() {
        return Err(SubsError::Stopped);
    }
    let mut delivered = false;
    for (path, wanted) in output_tracks {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            *left_out += 1;
            continue;
        };
        if !metadata.file_type().is_file() {
            *left_out += 1;
            continue;
        }
        if metadata.len() == 0 {
            continue;
        }
        if metadata.len() <= 8 {
            *left_out += 1;
            continue;
        }
        let Ok(file) = File::open(&path) else {
            *left_out += 1;
            continue;
        };
        let fits = usize::try_from(metadata.len()).is_ok_and(|size| {
            size <= max_track_bytes && total_bytes.saturating_add(size) <= MAX_SUB_TOTAL_BYTES
        });
        if !fits {
            delivered = true;
            *left_out += 1;
            continue;
        }
        let Some(raw) = read_capped(file, metadata.len(), 9, max_track_bytes, total_bytes) else {
            *left_out += 1;
            continue;
        };
        delivered = true;
        let track = SubTrack {
            ext: wanted.ext,
            lang: wanted.lang,
            title: wanted.title,
            forced: wanted.forced,
            default: wanted.default,
            source: "embedded",
            data: Vec::new(),
        };
        if !add_track(&mut tracks, &mut total_bytes, track, raw) {
            *left_out += 1;
        }
    }
    if !delivered {
        ctx.failures.remember(key, None, cost);
    }
    Ok(ok_reply(tracks))
}

fn add_track(
    tracks: &mut Vec<SubTrack>,
    total_bytes: &mut usize,
    mut track: SubTrack,
    raw: Vec<u8>,
) -> bool {
    if tracks.len() >= MAX_TRACKS {
        return false;
    }
    let Some(next_total) = (*total_bytes).checked_add(raw.len()) else {
        return false;
    };
    if next_total > MAX_SUB_TOTAL_BYTES {
        return false;
    }
    track.data = raw;
    tracks.push(track);
    *total_bytes = next_total;
    true
}

fn ok_reply(tracks: Vec<SubTrack>) -> SubsReply {
    SubsReply {
        ok: true,
        error: None,
        tracks,
        partial: false,
    }
}

fn error_reply(error: &'static str, tracks: Vec<SubTrack>) -> SubsReply {
    let refusal = is_refusal(Some(error));
    SubsReply {
        ok: false,
        error: Some(error),
        tracks: if refusal { Vec::new() } else { tracks },
        partial: !refusal,
    }
}

fn remembered_reply(result: Option<&'static str>, tracks: Vec<SubTrack>) -> SubsReply {
    match result {
        None => ok_reply(tracks),
        Some("ffmpeg_timeout") => error_reply("cached_ffmpeg_timeout", tracks),
        Some(_) => error_reply("cached_ffmpeg_failed", tracks),
    }
}

fn run_ffprobe(
    ctx: &SubsCtx<'_>,
    slot: &MediaSlot,
    input: File,
    rel: &str,
) -> Result<Result<(Vec<WantedTrack>, usize), &'static str>, SubsError> {
    let args = [
        "-v",
        "error",
        "-protocol_whitelist",
        "fd",
        "-fd",
        "0",
        "-i",
        "fd:",
        "-select_streams",
        "s",
        "-show_entries",
        "stream=index,codec_name:stream_disposition=default,forced:stream_tags=language,title",
        "-of",
        "json",
    ]
    .into_iter()
    .map(OsString::from)
    .collect::<Vec<_>>();
    let spec = ChildSpec {
        program: &ctx.config.ffprobe_path,
        args,
        input,
        out_dir: None,
        timeout: ctx.config.probe_timeout,
        max_stdout: 1_048_576,
        limits: Limits {
            memory_mb: ctx.config.child_memory_limit_mb,
            ..Default::default()
        },
    };
    let output = match sandbox::run(slot, spec, ctx.config.landlock, ctx.is_stopped) {
        Ok(output) => output,
        Err(ChildError::Stopped) => return Err(SubsError::Stopped),
        Err(error) => {
            let error_name = match error {
                ChildError::Timeout => "ffprobe_timeout",
                _ => "ffprobe_failed",
            };
            warn_failure("ffprobe", rel, error_name, "");
            return Ok(Err(error_name));
        }
    };
    if !output.status_ok {
        warn_failure("ffprobe", rel, "ffprobe_failed", &output.stderr_tail);
        return Ok(Err("ffprobe_failed"));
    }
    match parse_wanted(&output.stdout) {
        Ok(wanted) => Ok(Ok(wanted)),
        Err(_) => {
            warn_failure("ffprobe", rel, "ffprobe_failed", &output.stderr_tail);
            Ok(Err("ffprobe_failed"))
        }
    }
}

#[derive(Debug)]
struct WantedTrack {
    index: i64,
    ext: String,
    codec: &'static str,
    lang: String,
    title: String,
    forced: bool,
    default: bool,
}

#[derive(Debug, Deserialize)]
struct ProbeDocument {
    #[serde(default)]
    streams: Option<Vec<ProbeStream>>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    #[serde(default)]
    index: Option<Value>,
    #[serde(default)]
    codec_name: Option<Value>,
    #[serde(default)]
    tags: Option<HashMap<String, Value>>,
    #[serde(default)]
    disposition: Option<HashMap<String, Value>>,
}

fn parse_wanted(raw: &[u8]) -> Result<(Vec<WantedTrack>, usize), ()> {
    let document: ProbeDocument = serde_json::from_slice(raw).map_err(|_| ())?;
    let mut wanted = Vec::new();
    let mut left_out = 0;
    for stream in document.streams.unwrap_or_default() {
        let ProbeStream {
            index,
            codec_name,
            tags,
            disposition,
        } = stream;
        let codec = codec_name
            .as_ref()
            .filter(|value| truthy(Some(value)))
            .map(value_string)
            .unwrap_or_default()
            .to_lowercase();
        if !TEXT_SUBTITLE_CODECS.contains(&codec.as_str()) {
            continue;
        }
        let Some(index) = index.as_ref().and_then(stream_index) else {
            continue;
        };
        if wanted.len() >= MAX_EMBEDDED_TRACKS {
            left_out += 1;
            continue;
        }
        let mut title = String::new();
        let mut language = String::new();
        if let Some(tags) = tags {
            for (key, value) in tags {
                if !truthy(Some(&value)) {
                    continue;
                }
                match key.to_lowercase().as_str() {
                    "title" => title = value_string(&value).trim().to_owned(),
                    "language" => language = value_string(&value),
                    _ => {}
                }
            }
        }
        let mut forced_disposition = false;
        let mut default_disposition = false;
        if let Some(disposition) = disposition {
            for (key, value) in disposition {
                match key.to_lowercase().as_str() {
                    "forced" => forced_disposition = truthy(Some(&value)),
                    "default" => default_disposition = truthy(Some(&value)),
                    _ => {}
                }
            }
        }
        let (lang, forced_from_title) = guess_lang(&title, &language);
        let (ext, codec) = match codec.as_str() {
            "ass" | "ssa" => (format!(".{codec}"), "copy"),
            "webvtt" | "vtt" => (".vtt".to_owned(), "copy"),
            _ => (".srt".to_owned(), "srt"),
        };
        wanted.push(WantedTrack {
            index,
            ext,
            codec,
            lang,
            title: title.chars().take(64).collect(),
            forced: forced_disposition || forced_from_title,
            default: default_disposition,
        });
    }
    Ok((wanted, left_out))
}

fn stream_index(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => {
            if let Some(index) = number.as_i64() {
                return Some(index);
            }
            if let Some(index) = number.as_u64() {
                return i64::try_from(index).ok();
            }
            let index = number.as_f64()?;
            if !index.is_finite() || index < i64::MIN as f64 || index > i64::MAX as f64 {
                return None;
            }
            Some(index.trunc() as i64)
        }
        Value::String(value) => value.parse().ok(),
        Value::Bool(value) => Some(if *value { 1 } else { 0 }),
        _ => None,
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn value_string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

pub fn subtitle_timeout(config: &Config, file_size: u64) -> Duration {
    let megabytes = file_size as f64 / (1024.0 * 1024.0);
    let rate = config.sub_min_read_mbytes_per_sec;
    let extra = if rate.is_finite() && rate > 0.0 {
        megabytes / rate
    } else {
        0.0
    };
    let seconds = (60.0 + extra).max(90.0);
    let maximum = config.sub_timeout_max;
    let maximum_nanos = maximum.as_nanos();
    if !seconds.is_finite() || seconds <= 0.0 {
        return Duration::ZERO;
    }
    let desired_nanos = seconds * 1_000_000_000.0;
    if desired_nanos >= maximum_nanos as f64 {
        return maximum;
    }
    if desired_nanos <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_nanos(desired_nanos as u64).min(maximum)
}

fn resolve_path(root: &MediaRoot, rel: &str) -> Option<ResolvedNode> {
    let normalized = normalize_rel(rel)?;
    let mut pending = normalized
        .split('/')
        .map(str::to_owned)
        .collect::<VecDeque<_>>();
    let mut parts = Vec::<String>::new();
    let mut links = 0usize;
    while let Some(component) = pending.pop_front() {
        match component.as_str() {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            _ if component.contains('\\') => return None,
            _ => {
                let candidate = if parts.is_empty() {
                    component.clone()
                } else {
                    format!("{}/{}", parts.join("/"), component)
                };
                let metadata = root.dir().symlink_metadata(Path::new(&candidate)).ok()?;
                if metadata.file_type().is_symlink() {
                    links += 1;
                    if links > 40 {
                        return None;
                    }
                    let target = root.dir().read_link(Path::new(&candidate)).ok()?;
                    if target.is_absolute() {
                        return None;
                    }
                    let target = target.into_os_string().into_string().ok()?;
                    let mut replacement = target
                        .split('/')
                        .map(str::to_owned)
                        .collect::<VecDeque<_>>();
                    replacement.append(&mut pending);
                    pending = replacement;
                    continue;
                }
                parts.push(component);
            }
        }
    }
    let resolved_rel = parts.join("/");
    let metadata_path = if resolved_rel.is_empty() {
        "."
    } else {
        resolved_rel.as_str()
    };
    let metadata = root.dir().symlink_metadata(Path::new(metadata_path)).ok()?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_file() {
        NodeKind::File
    } else if file_type.is_dir() {
        NodeKind::Directory
    } else {
        NodeKind::Other
    };
    Some(ResolvedNode {
        rel: resolved_rel,
        kind,
        id: FileId::of(&metadata),
    })
}

fn list_entries(ctx: &SubsCtx<'_>, root: &MediaRoot, dir: &str) -> Option<Vec<EntryInfo>> {
    list_entries_at(ctx, root, dir, dir)
}

fn list_entries_at(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    dir: &str,
    logical_dir: &str,
) -> Option<Vec<EntryInfo>> {
    let path = if dir.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir)
    };
    let read = root.dir().read_dir(path).ok()?;
    let mut entries = Vec::new();
    for entry in read {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_video_name(&name) && !is_subtitle_name(&name) && !is_subtitle_directory(&name) {
            continue;
        }
        if entries.len() >= MAX_FOLDER_ENTRIES {
            log::warn!(
                "more than {MAX_FOLDER_ENTRIES} videos and subtitles in {}: the rest is left out",
                escape_log(logical_dir)
            );
            break;
        }
        let rel = if logical_dir.is_empty() {
            name.clone()
        } else {
            format!("{logical_dir}/{name}")
        };
        if name.contains('\\') {
            if !is_video_name(&name) {
                warn_refused(&rel);
            }
            continue;
        }
        let resolved = resolve_path(root, &rel);
        if resolved.is_none() && !is_video_name(&name) {
            warn_refused(&rel);
        }
        let is_dir = resolved
            .as_ref()
            .is_some_and(|resolved| resolved.kind == NodeKind::Directory);
        let excluded = (ctx.is_excluded)(&rel, is_dir)
            || resolved.as_ref().is_some_and(|resolved| {
                resolved.rel != rel && (ctx.is_excluded)(&resolved.rel, is_dir)
            });
        entries.push(EntryInfo {
            name,
            resolved,
            excluded,
        });
    }
    Some(entries)
}

fn is_subtitle_name(name: &str) -> bool {
    let (_, extension) = split_name(name);
    is_subtitle_extension(extension)
}

fn read_capped(
    file: File,
    size: u64,
    minimum_size: usize,
    maximum_size: usize,
    total_bytes: usize,
) -> Option<Vec<u8>> {
    let size_usize = usize::try_from(size).ok()?;
    if !(minimum_size..=maximum_size).contains(&size_usize) {
        return None;
    }
    if total_bytes.checked_add(size_usize)? > MAX_SUB_TOTAL_BYTES {
        return None;
    }
    let mut raw = Vec::new();
    file.take(size.checked_add(1)?).read_to_end(&mut raw).ok()?;
    if raw.len() != size_usize {
        return None;
    }
    Some(raw)
}

fn split_name(name: &str) -> (&str, &str) {
    if let Some((stem, extension)) = name.rsplit_once('.')
        && !stem.is_empty()
        && !extension.is_empty()
    {
        return (stem, extension);
    }
    (name, "")
}

fn is_video_name(name: &str) -> bool {
    let (_, extension) = split_name(name);
    is_video_extension(extension)
}

fn is_video_extension(extension: &str) -> bool {
    VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

fn is_subtitle_extension(extension: &str) -> bool {
    SUBTITLE_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

fn is_subtitle_directory(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "subs" | "subtitles" | "sub" | "субтитры"
    )
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(tmpdir: &Path) -> io::Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        for _ in 0..100 {
            let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = tmpdir.join(format!(
                "{TEMP_PREFIX}{}_{counter}_{nonce}",
                std::process::id()
            ));
            match builder.create(&path) {
                Ok(()) => {
                    let guard = Self { path };
                    if let Err(error) = std::fs::set_permissions(
                        &guard.path,
                        std::fs::Permissions::from_mode(0o700),
                    ) {
                        drop(guard);
                        return Err(error);
                    }
                    return Ok(guard);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create subtitle temporary directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn sweep_leftovers(tmpdir: &Path) {
    let Ok(entries) = std::fs::read_dir(tmpdir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_temp_dir = entry.file_type().is_ok_and(|kind| kind.is_dir())
            && name
                .to_str()
                .is_some_and(|name| name.starts_with(TEMP_PREFIX));
        if is_temp_dir {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn warn_failure(tool: &str, rel: &str, error: &str, stderr: &str) {
    log::warn!(
        "{} subtitle extraction failed for {}: {}; stderr: {}",
        tool,
        escape_log(rel),
        escape_log(error),
        escape_log(cap_stderr(stderr))
    );
}

fn warn_refused(rel: &str) {
    log::warn!("refused sidecar {}", escape_log(rel));
}

pub fn cap_stderr(text: &str) -> &str {
    let mut start = text.len().saturating_sub(STDERR_TAIL_BYTES);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or("")
}

fn escape_log(text: &str) -> String {
    let mut escaped = String::new();
    for character in text.chars() {
        if character.is_control() {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
