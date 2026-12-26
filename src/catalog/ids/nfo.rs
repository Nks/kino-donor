use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex_lite::Regex;

use crate::fsroot::{MediaRoot, normalize_rel};
use crate::types::{Kind, ProviderIds};

use super::merge;

const MAX_NFO_BYTES: u64 = 256 * 1024;
const MAX_NFO_READ: usize = 256 * 1024;
const NARRATIVE_TAGS: [&str; 11] = [
    "plot",
    "outline",
    "tagline",
    "review",
    "biography",
    "credits",
    "title",
    "originaltitle",
    "sorttitle",
    "studio",
    "tag",
];

pub fn parse_guid_ids(text: &str) -> ProviderIds {
    parse_guid(text, false)
}

pub fn parse_provider_urls_only(text: &str) -> ProviderIds {
    parse_guid(text, true)
}

pub fn parse(text: &str) -> ProviderIds {
    let mut out = ProviderIds::default();
    for tag in ["imdbid", "tmdbid", "tvdbid"] {
        let Some(regex) = dedicated_tag_regex(tag) else {
            continue;
        };
        let Some(captures) = regex.captures(text) else {
            continue;
        };
        let Some(raw) = captures.get(1) else {
            continue;
        };
        let value = raw.as_str().trim().to_lowercase();
        match tag {
            "imdbid" => {
                if valid_imdb(&value) && out.imdb.is_none() {
                    out.imdb = Some(value);
                }
            }
            "tmdbid" => {
                if valid_numeric(&value) && out.tmdb.is_none() {
                    out.tmdb = Some(value);
                }
            }
            "tvdbid" => {
                if valid_numeric(&value) && out.tvdb.is_none() {
                    out.tvdb = Some(value);
                }
            }
            _ => {}
        }
    }

    if let Some(regex) = uniqueid_regex() {
        for captures in regex.captures_iter(text) {
            let Some(key) = captures.get(1) else {
                continue;
            };
            let Some(raw) = captures.get(2) else {
                continue;
            };
            let key = key.as_str().to_lowercase();
            let value = raw.as_str().trim().to_lowercase();
            match key.as_str() {
                "imdb" => {
                    if valid_imdb(&value) && out.imdb.is_none() {
                        out.imdb = Some(value);
                    }
                }
                "tmdb" => {
                    if valid_numeric(&value) && out.tmdb.is_none() {
                        out.tmdb = Some(value);
                    }
                }
                "tvdb" => {
                    if valid_numeric(&value) && out.tvdb.is_none() {
                        out.tvdb = Some(value);
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(regex) = dedicated_id_regex() {
        for captures in regex.captures_iter(text) {
            let Some(raw) = captures.get(1) else {
                continue;
            };
            let inner = raw.as_str().trim();
            let lowered = inner.to_lowercase();
            if valid_imdb(&lowered) {
                if out.imdb.is_none() {
                    out.imdb = Some(lowered);
                }
            } else {
                overlay_missing(&mut out, parse_provider_urls_only(inner));
            }
        }
    }

    let stripped = strip_narrative(text);
    overlay_missing(&mut out, parse_provider_urls_only(&stripped));
    out
}

pub fn for_video(root: &MediaRoot, rel: &str) -> ProviderIds {
    if rel.is_empty()
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || Path::new(rel).is_absolute()
    {
        return ProviderIds::default();
    }
    let Some(normalized) = normalize_rel(rel) else {
        return ProviderIds::default();
    };
    let video = PathBuf::from(normalized);
    let candidates = match root.kind() {
        Kind::Movies => movie_candidates(&video),
        Kind::Tv => tv_candidates(&video),
    };
    let mut sources = Vec::new();
    for candidate in candidates {
        let Some(candidate_rel) = candidate.to_str() else {
            continue;
        };
        let Ok(opened) = root.open_file(candidate_rel) else {
            continue;
        };
        if opened.size > MAX_NFO_BYTES {
            continue;
        }
        let mut bytes = Vec::new();
        let mut reader = opened.file.take(MAX_NFO_BYTES + 1);
        if reader.read_to_end(&mut bytes).is_err() || bytes.len() > MAX_NFO_READ {
            continue;
        }
        let text = decode_utf8_ignore(&bytes);
        let parsed = parse(&text);
        if !parsed.is_empty() {
            sources.push(parsed);
        }
    }
    merge::merge(&sources)
}

fn parse_guid(text: &str, urls_only: bool) -> ProviderIds {
    let mut out = ProviderIds::default();
    if text.is_empty() {
        return out;
    }
    let imdb_regex = if urls_only {
        urls_imdb_regex()
    } else {
        all_imdb_regex()
    };
    if let Some(regex) = imdb_regex {
        if let Some(captures) = regex.captures(text) {
            if let Some(raw) = captures.get(1).or_else(|| captures.get(2)) {
                let raw = raw.as_str().to_lowercase();
                out.imdb = Some(if raw.starts_with("tt") {
                    raw
                } else {
                    format!("tt{raw}")
                });
            }
        }
    }
    let tmdb_regex = if urls_only {
        urls_tmdb_regex()
    } else {
        all_tmdb_regex()
    };
    if let Some(regex) = tmdb_regex {
        if let Some(value) = regex.captures(text).and_then(|captures| captures.get(1)) {
            out.tmdb = Some(value.as_str().to_owned());
        }
    }
    let tvdb_regex = if urls_only {
        urls_tvdb_regex()
    } else {
        all_tvdb_regex()
    };
    if let Some(regex) = tvdb_regex {
        if let Some(value) = regex.captures(text).and_then(|captures| captures.get(1)) {
            out.tvdb = Some(value.as_str().to_owned());
        }
    }
    out
}

fn dedicated_tag_regex(tag: &str) -> Option<Regex> {
    Regex::new(&format!(r"(?i)<{tag}\b[^>]*>\s*([^<\s]+)\s*</{tag}>")).ok()
}

fn uniqueid_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r#"(?i)<uniqueid\b[^>]*\btype=["'](imdb|tmdb|tvdb)["'][^>]*>\s*([^<\s]+)\s*</uniqueid>"#,
    )
}

fn dedicated_id_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)<(?:id|guid|url)\b[^>]*>\s*([^<]+?)\s*</(?:id|guid|url)>",
    )
}

fn valid_imdb(value: &str) -> bool {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&CELL, r"(?i)\Att\d{7,8}\z").is_some_and(|regex| regex.is_match(value))
}

fn valid_numeric(value: &str) -> bool {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&CELL, r"\A\d{1,10}\z").is_some_and(|regex| regex.is_match(value))
}

fn strip_narrative(text: &str) -> String {
    let mut stripped = text.to_owned();
    for tag in NARRATIVE_TAGS {
        let pattern = format!(r"(?is)<{tag}\b[^>]*>.*?</{tag}>");
        if let Ok(regex) = Regex::new(&pattern) {
            stripped = regex.replace_all(&stripped, " ").into_owned();
        }
    }
    stripped
}

fn overlay_missing(out: &mut ProviderIds, source: ProviderIds) {
    if out.imdb.is_none() {
        out.imdb = source.imdb;
    }
    if out.tmdb.is_none() {
        out.tmdb = source.tmdb;
    }
    if out.tvdb.is_none() {
        out.tvdb = source.tvdb;
    }
}

fn movie_candidates(video: &Path) -> Vec<PathBuf> {
    let parent = video.parent().unwrap_or_else(|| Path::new(""));
    vec![video.with_extension("nfo"), parent.join("movie.nfo")]
}

fn tv_candidates(video: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut current = video
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    for _ in 0..3 {
        candidates.push(current.join("tvshow.nfo"));
        if current.as_os_str().is_empty() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current.as_path() {
            break;
        }
        current = parent.to_path_buf();
    }
    candidates
}

fn decode_utf8_ignore(bytes: &[u8]) -> String {
    let mut remaining = bytes;
    let mut output = String::new();
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                output.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if let Some(valid) = remaining
                    .get(..valid_up_to)
                    .and_then(|slice| std::str::from_utf8(slice).ok())
                {
                    output.push_str(valid);
                }
                let skip = error
                    .error_len()
                    .unwrap_or_else(|| remaining.len().saturating_sub(valid_up_to));
                let next = valid_up_to.saturating_add(skip);
                remaining = remaining.get(next..).unwrap_or_default();
            }
        }
    }
    output
}

fn cached_regex(
    cell: &'static OnceLock<Option<Regex>>,
    pattern: &'static str,
) -> Option<&'static Regex> {
    cell.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

fn all_imdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:imdb://|com\.plexapp\.agents\.imdb://|imdb\.com/title/)(tt\d{7,8}|\d{7,8})\b|\b(tt\d{7,8})\b",
    )
}

fn urls_imdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:https?://(?:www\.)?imdb\.com/title/|imdb://|com\.plexapp\.agents\.imdb://)(tt\d{7,8}|\d{7,8})\b",
    )
}

fn all_tmdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:tmdb://|com\.plexapp\.agents\.themoviedb://|themoviedb\.org/(?:movie|tv)/)(\d{1,10})\b",
    )
}

fn urls_tmdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:https?://(?:www\.)?themoviedb\.org/(?:movie|tv)/|tmdb://|com\.plexapp\.agents\.themoviedb://)(\d{1,10})\b",
    )
}

fn all_tvdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:tvdb://|com\.plexapp\.agents\.thetvdb://|thetvdb\.com/\S*?id=)(\d{1,10})\b",
    )
}

fn urls_tvdb_regex() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &CELL,
        r"(?i)(?:https?://(?:www\.)?thetvdb\.com/\S*?id=|tvdb://|com\.plexapp\.agents\.thetvdb://)(\d{1,10})\b",
    )
}
