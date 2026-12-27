use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

use super::sandbox::{self, ChildError, ChildOutput, ChildSpec, Limits, MediaSlot, SlotError};
use crate::config::Config;
use crate::fsroot::{
    FileId, FsError, MediaRoot, OpenFile, canonical_relative, normalize_rel, path_or_root,
    resolve_error,
};
use crate::types::{Kind, SubTrack, is_subtitle_name, is_video_name};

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
const TEXT_SUBTITLE_CODECS: [&str; 9] = [
    "subrip", "srt", "ass", "ssa", "webvtt", "vtt", "mov_text", "text", "utf8",
];

pub struct SubsCtx<'a> {
    pub config: &'a Config,
    pub is_stopped: &'a dyn Fn() -> bool,
    pub failures: &'a FailureMemory,
    pub is_excluded: &'a dyn Fn(&str, bool) -> bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsFailure {
    NotAllowed,
    NotFound,
    Busy,
    FfprobeTimeout,
    FfprobeFailed,
    FfmpegError,
    FfmpegTimeout,
    FfmpegFailed,
    CachedFfmpegTimeout,
    CachedFfmpegFailed,
}

impl SubsFailure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotAllowed => "not_allowed",
            Self::NotFound => "not_found",
            Self::Busy => "busy",
            Self::FfprobeTimeout => "ffprobe_timeout",
            Self::FfprobeFailed => "ffprobe_failed",
            Self::FfmpegError => "ffmpeg_error",
            Self::FfmpegTimeout => "ffmpeg_timeout",
            Self::FfmpegFailed => "ffmpeg_failed",
            Self::CachedFfmpegTimeout => "cached_ffmpeg_timeout",
            Self::CachedFfmpegFailed => "cached_ffmpeg_failed",
        }
    }

    pub(super) const fn is_refusal(self) -> bool {
        matches!(self, Self::NotAllowed | Self::NotFound)
    }

    const fn remembered(self) -> Self {
        match self {
            Self::FfmpegTimeout => Self::CachedFfmpegTimeout,
            Self::FfmpegFailed => Self::CachedFfmpegFailed,
            _ => self,
        }
    }
}

impl fmt::Display for SubsFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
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
    outcome: Result<(), SubsFailure>,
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

    fn cached(&self, key: &FailureKey, retry: Duration) -> Option<Result<(), SubsFailure>> {
        let mut entries = lock(&self.entries);
        let entry = entries.get(key)?;
        // A disk that wakes up can cause this timeout, so the film may be fine.
        let least = match entry.outcome {
            Err(SubsFailure::FfprobeTimeout) => Duration::ZERO,
            _ => retry,
        };
        if entry.at.elapsed() < least.max(entry.cost.saturating_mul(FAILURE_COST_FACTOR)) {
            return Some(entry.outcome.map_err(SubsFailure::remembered));
        }
        entries.remove(key);
        None
    }

    fn remember(&self, key: FailureKey, outcome: Result<(), SubsFailure>, cost: Duration) {
        let mut entries = lock(&self.entries);
        if entries.len() >= FAILURE_CACHE_MAX {
            entries.clear();
        }
        entries.insert(
            key,
            FailureEntry {
                at: Instant::now(),
                cost,
                outcome,
            },
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubsError {
    Stopped,
}

#[derive(Debug, Clone)]
pub struct SubsReply {
    pub ok: bool,
    pub error: Option<SubsFailure>,
    pub tracks: Vec<SubTrack>,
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

enum Ended {
    Stopped,
    Failed(SubsFailure),
}

impl From<SubsFailure> for Ended {
    fn from(failure: SubsFailure) -> Self {
        Self::Failed(failure)
    }
}

struct Found {
    tracks: Vec<SubTrack>,
    bytes: usize,
    max_track_bytes: usize,
    left_out: usize,
}

impl Found {
    fn new(max_bytes: usize) -> Self {
        Self {
            tracks: Vec::new(),
            bytes: 0,
            max_track_bytes: if max_bytes == 0 {
                MAX_SUB_TRACK_BYTES
            } else {
                max_bytes.clamp(MIN_MAX_TRACK_BYTES, MAX_SUB_TRACK_BYTES)
            },
            left_out: 0,
        }
    }

    fn is_full(&self) -> bool {
        self.tracks.len() >= MAX_TRACKS
    }

    fn fits(&self, size: u64) -> bool {
        usize::try_from(size).is_ok_and(|size| {
            size <= self.max_track_bytes && self.bytes.saturating_add(size) <= MAX_SUB_TOTAL_BYTES
        })
    }

    fn add(&mut self, file: File, size: u64, track: SubTrack) -> bool {
        let data = if self.fits(size) && !self.is_full() {
            read_exactly(file, size)
        } else {
            None
        };
        let Some(data) = data else {
            self.left_out += 1;
            return false;
        };
        self.bytes += data.len();
        self.tracks.push(SubTrack { data, ..track });
        true
    }
}

pub fn extract(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    rel: &str,
    max_bytes: usize,
) -> Result<SubsReply, SubsError> {
    let mut found = Found::new(max_bytes);
    let result = collect(ctx, root, rel, &mut found);
    let Found {
        tracks, left_out, ..
    } = found;
    if left_out > 0 {
        log::warn!("{left_out} subtitle tracks left out for {rel}");
    }
    match result {
        Ok(()) => Ok(ok_reply(tracks)),
        Err(Ended::Failed(failure)) => Ok(error_reply(failure, tracks)),
        Err(Ended::Stopped) => Err(SubsError::Stopped),
    }
}

fn collect(ctx: &SubsCtx<'_>, root: &MediaRoot, rel: &str, found: &mut Found) -> Result<(), Ended> {
    if (ctx.is_stopped)() {
        return Err(Ended::Stopped);
    }
    let normalized = normalize_rel(rel).ok_or(SubsFailure::NotAllowed)?;
    let target = resolve_path(root, &normalized).map_err(|error| film_error(&normalized, error))?;
    let is_hidden = (ctx.is_excluded)(&normalized, false)
        || (target.rel != normalized && (ctx.is_excluded)(&target.rel, false));
    if is_hidden || target.kind != NodeKind::File || !is_video_name(&target.rel) {
        return Err(SubsFailure::NotAllowed.into());
    }
    add_sidecars(ctx, root, &target.rel, found)?;
    add_embedded(ctx, root, &target, found)
}

struct FilmName {
    stem: String,
    stem_low: String,
    is_alone: bool,
}

impl FilmName {
    fn label_of(&self, sidecar: &str) -> Option<String> {
        if !is_subtitle_name(sidecar) {
            return None;
        }
        let (stem, _) = split_name(sidecar);
        let stem_low = stem.to_lowercase();
        let rest = stem_low.strip_prefix(&self.stem_low);
        let is_named_after_film =
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '_']));
        if !self.is_alone && !is_named_after_film {
            return None;
        }
        let label = match rest {
            Some(_) => stem.chars().skip(self.stem.chars().count()).collect(),
            None => stem.to_owned(),
        };
        Some(label.trim_matches(['.', '_', '-', ' ']).to_owned())
    }
}

fn add_sidecars(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    film: &str,
    found: &mut Found,
) -> Result<(), Ended> {
    let (parent, name) = film.rsplit_once('/').unwrap_or(("", film));
    if (ctx.is_excluded)(parent, true) {
        return Ok(());
    }
    let names = list_names(ctx, root, parent, parent)?;
    let films_beside = names
        .iter()
        .filter(|name| is_video_name(name) && root.leads_to_file(&join_rel(parent, name)))
        .take(2)
        .count();
    let (stem, _) = split_name(name);
    let film = FilmName {
        stem: stem.to_owned(),
        stem_low: stem.to_lowercase(),
        is_alone: films_beside <= 1,
    };
    let subfolders: Vec<String> = names
        .iter()
        .filter(|name| is_subtitle_directory(name))
        .map(|name| join_rel(parent, name))
        .collect();
    add_folder(ctx, root, parent, names, &film, found)?;
    let mut listed = HashSet::from([parent.to_owned()]);
    for rel in subfolders {
        if let Some(folder) = visible_node(ctx, root, &rel)?
            && folder.kind == NodeKind::Directory
            && listed.insert(folder.rel.clone())
        {
            let names = list_names(ctx, root, &folder.rel, &rel)?;
            add_folder(ctx, root, &rel, names, &film, found)?;
        }
    }
    Ok(())
}

fn add_folder(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    folder: &str,
    names: Vec<String>,
    film: &FilmName,
    found: &mut Found,
) -> Result<(), Ended> {
    let mut sidecars: Vec<(String, String)> = names
        .into_iter()
        .filter_map(|name| Some((film.label_of(&name)?, name)))
        .collect();
    sidecars.sort_by_cached_key(|(_, name)| name.to_lowercase());
    for (label, name) in sidecars {
        if found.is_full() {
            found.left_out += 1;
            continue;
        }
        let Some(sidecar) = visible_node(ctx, root, &join_rel(folder, &name))? else {
            continue;
        };
        if sidecar.kind != NodeKind::File {
            continue;
        }
        let opened = match sidecar.open(root) {
            Ok(opened) => opened,
            Err(error) => {
                warn_refused(&sidecar.rel, error);
                found.left_out += 1;
                continue;
            }
        };
        if opened.size == 0 {
            continue;
        }
        let (_, extension) = split_name(&name);
        let (lang, forced) = guess_lang(&label, "");
        let track = SubTrack {
            ext: format!(".{}", extension.to_lowercase()),
            lang,
            title: label.chars().take(64).collect(),
            forced,
            default: false,
            source: "external",
            data: Vec::new(),
        };
        found.add(opened.file, opened.size, track);
    }
    Ok(())
}

fn add_embedded(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    target: &ResolvedNode,
    found: &mut Found,
) -> Result<(), Ended> {
    let opened = target
        .open(root)
        .map_err(|error| film_error(&target.rel, error))?;
    let film = FailureKey {
        kind: root.kind(),
        path: target.rel.clone(),
        mtime_ns: opened.mtime_ns,
        size: opened.size,
    };
    if let Some(outcome) = ctx.failures.cached(&film, ctx.config.sub_fail_retry) {
        return outcome.map_err(Ended::Failed);
    }
    if (ctx.is_stopped)() {
        return Err(Ended::Stopped);
    }
    let slot =
        match sandbox::media_slot(ctx.is_stopped, Some(ctx.config.transfer_semaphore_timeout)) {
            Ok(slot) => slot,
            Err(SlotError::Stopped) => return Err(Ended::Stopped),
            Err(SlotError::Busy) => return Err(SubsFailure::Busy.into()),
        };
    if let Some(outcome) = ctx.failures.cached(&film, ctx.config.sub_fail_retry) {
        return outcome.map_err(Ended::Failed);
    }
    let (wanted, wanted_left_out) = run_ffprobe(ctx, &slot, opened.file, &film)?;
    found.left_out += wanted_left_out;
    if wanted.is_empty() {
        return Ok(());
    }
    if found.bytes >= MAX_SUB_TOTAL_BYTES || found.is_full() {
        found.left_out += wanted.len();
        return Ok(());
    }
    if (ctx.is_stopped)() {
        return Err(Ended::Stopped);
    }
    let temp = match TempDirGuard::create(&ctx.config.tmpdir) {
        Ok(temp) => temp,
        Err(error) => {
            warn_failure("ffmpeg", &target.rel, error, "");
            return Err(SubsFailure::FfmpegError.into());
        }
    };
    let input = match target.open(root) {
        Ok(input) => input.file,
        Err(error) => {
            warn_failure("ffmpeg", &target.rel, error, "");
            return Err(SubsFailure::FfmpegError.into());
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
    let (_, cost) = run_tool(ctx, &slot, &FFMPEG, spec, &film)?;
    if (ctx.is_stopped)() {
        return Err(Ended::Stopped);
    }
    let mut delivered = false;
    for (path, wanted) in output_tracks {
        let size = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            _ => {
                found.left_out += 1;
                continue;
            }
        };
        if size == 0 {
            continue;
        }
        if size <= 8 {
            found.left_out += 1;
            continue;
        }
        let Ok(file) = File::open(&path) else {
            found.left_out += 1;
            continue;
        };
        let is_over_a_limit = !found.fits(size) || found.is_full();
        let track = SubTrack {
            ext: wanted.ext,
            lang: wanted.lang,
            title: wanted.title,
            forced: wanted.forced,
            default: wanted.default,
            source: "embedded",
            data: Vec::new(),
        };
        delivered |= found.add(file, size, track) || is_over_a_limit;
    }
    if !delivered {
        ctx.failures.remember(film, Ok(()), cost);
    }
    Ok(())
}

fn ok_reply(tracks: Vec<SubTrack>) -> SubsReply {
    SubsReply {
        ok: true,
        error: None,
        tracks,
        partial: false,
    }
}

fn error_reply(error: SubsFailure, tracks: Vec<SubTrack>) -> SubsReply {
    let refusal = error.is_refusal();
    SubsReply {
        ok: false,
        error: Some(error),
        tracks: if refusal { Vec::new() } else { tracks },
        partial: !refusal,
    }
}

fn run_ffprobe(
    ctx: &SubsCtx<'_>,
    slot: &MediaSlot,
    input: File,
    film: &FailureKey,
) -> Result<(Vec<WantedTrack>, usize), Ended> {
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
    let (output, cost) = run_tool(ctx, slot, &FFPROBE, spec, film)?;
    parse_wanted(&output.stdout).map_err(|()| {
        film_failed(
            ctx,
            &FFPROBE,
            film,
            FFPROBE.failed,
            cost,
            &output.stderr_tail,
        )
    })
}

struct Tool {
    name: &'static str,
    not_started: SubsFailure,
    timed_out: SubsFailure,
    failed: SubsFailure,
}

const FFPROBE: Tool = Tool {
    name: "ffprobe",
    not_started: SubsFailure::FfprobeFailed,
    timed_out: SubsFailure::FfprobeTimeout,
    failed: SubsFailure::FfprobeFailed,
};

const FFMPEG: Tool = Tool {
    name: "ffmpeg",
    not_started: SubsFailure::FfmpegError,
    timed_out: SubsFailure::FfmpegTimeout,
    failed: SubsFailure::FfmpegFailed,
};

fn run_tool(
    ctx: &SubsCtx<'_>,
    slot: &MediaSlot,
    tool: &Tool,
    spec: ChildSpec<'_>,
    film: &FailureKey,
) -> Result<(ChildOutput, Duration), Ended> {
    let started = Instant::now();
    let result = sandbox::run(slot, spec, ctx.config.landlock, ctx.is_stopped);
    let cost = started.elapsed();
    let not_started = |cause: &str| {
        warn_failure(tool.name, &film.path, tool.not_started, cause);
        Err(tool.not_started.into())
    };
    let (failure, stderr) = match result {
        Ok(output) if output.status_ok => return Ok((output, cost)),
        Ok(output) if output.set_up_failed => return not_started(&output.stderr_tail),
        Ok(output) => (tool.failed, output.why_it_failed()),
        Err(ChildError::Stopped) => return Err(Ended::Stopped),
        Err(ChildError::Spawn(cause)) => return not_started(&cause.to_string()),
        Err(ChildError::Timeout) => (tool.timed_out, String::new()),
        Err(ChildError::OutputTooLarge) => (tool.failed, String::new()),
    };
    Err(film_failed(ctx, tool, film, failure, cost, &stderr))
}

fn film_failed(
    ctx: &SubsCtx<'_>,
    tool: &Tool,
    film: &FailureKey,
    failure: SubsFailure,
    cost: Duration,
    stderr: &str,
) -> Ended {
    warn_failure(tool.name, &film.path, failure, stderr);
    ctx.failures.remember(film.clone(), Err(failure), cost);
    failure.into()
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

fn resolve_path(root: &MediaRoot, rel: &str) -> Result<ResolvedNode, FsError> {
    let rel = canonical_relative(root, rel)?;
    let metadata = root
        .dir()
        .symlink_metadata(path_or_root(&rel))
        .map_err(resolve_error)?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_file() {
        NodeKind::File
    } else if file_type.is_dir() {
        NodeKind::Directory
    } else {
        NodeKind::Other
    };
    Ok(ResolvedNode {
        rel,
        kind,
        id: FileId::of(&metadata),
    })
}

fn join_rel(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

fn visible_node(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    rel: &str,
) -> Result<Option<ResolvedNode>, Ended> {
    if (ctx.is_stopped)() {
        return Err(Ended::Stopped);
    }
    let resolved = if rel.contains('\\') {
        Err(FsError::NotAllowed)
    } else {
        resolve_path(root, rel)
    };
    let node = match resolved {
        Ok(node) => node,
        Err(error) => {
            warn_refused(rel, error);
            return Ok(None);
        }
    };
    let is_dir = node.kind == NodeKind::Directory;
    let is_hidden =
        (ctx.is_excluded)(rel, is_dir) || (node.rel != rel && (ctx.is_excluded)(&node.rel, is_dir));
    Ok((!is_hidden).then_some(node))
}

fn list_names(
    ctx: &SubsCtx<'_>,
    root: &MediaRoot,
    dir: &str,
    logical_dir: &str,
) -> Result<Vec<String>, Ended> {
    let mut names = Vec::new();
    let Ok(entries) = root.dir().read_dir(path_or_root(dir)) else {
        return Ok(names);
    };
    for entry in entries {
        if (ctx.is_stopped)() {
            return Err(Ended::Stopped);
        }
        let Some(name) = entry
            .ok()
            .and_then(|entry| entry.file_name().into_string().ok())
        else {
            continue;
        };
        let is_film = is_video_name(&name) && !name.contains('\\');
        if !is_film && !is_subtitle_name(&name) && !is_subtitle_directory(&name) {
            continue;
        }
        if names.len() >= MAX_FOLDER_ENTRIES {
            log::warn!(
                "more than {MAX_FOLDER_ENTRIES} videos and subtitles in {logical_dir}: the rest is left out"
            );
            break;
        }
        names.push(name);
    }
    Ok(names)
}

fn read_exactly(file: File, size: u64) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    file.take(size.checked_add(1)?)
        .read_to_end(&mut data)
        .ok()?;
    (u64::try_from(data.len()) == Ok(size)).then_some(data)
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

fn warn_failure(tool: &str, rel: &str, error: impl fmt::Display, stderr: &str) {
    log::warn!(
        "{tool} subtitle extraction failed for {rel}: {error}; stderr: {}",
        cap_stderr(stderr)
    );
}

fn film_error(rel: &str, error: FsError) -> SubsFailure {
    match error {
        FsError::NotFound => SubsFailure::NotFound,
        FsError::NotAllowed => SubsFailure::NotAllowed,
        FsError::Io(_) => {
            warn_failure("ffprobe", rel, error, "");
            SubsFailure::FfprobeFailed
        }
    }
}

fn warn_refused(rel: &str, error: FsError) {
    log::warn!("refused sidecar {rel}: {error}");
}

pub fn cap_stderr(text: &str) -> &str {
    let mut start = text.len().saturating_sub(STDERR_TAIL_BYTES);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or("")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
