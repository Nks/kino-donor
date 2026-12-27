use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use regex_lite::Regex;

use crate::catalog::decode_utf8_ignore;
use crate::fsroot::{MediaRoot, OpenFile, normalize_rel};
use crate::types::{Kind, ProviderIds};

use super::merge;

const MAX_NFO_BYTES: u64 = 256 * 1024;
const NFO_CACHE_CAPACITY: usize = 256;

#[derive(Hash, PartialEq, Eq)]
struct NfoCacheKey {
    path: PathBuf,
    mtime_ns: i64,
    size: u64,
}

static NFO_CACHE: LazyLock<Mutex<HashMap<NfoCacheKey, ProviderIds>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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

macro_rules! regex {
    ($pattern:literal) => {{
        static CELL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new($pattern).ok());
        (&*CELL).as_ref()
    }};
}

pub fn parse_guid_ids(text: &str) -> ProviderIds {
    parse_guid(text, false)
}

pub fn parse_provider_urls_only(text: &str) -> ProviderIds {
    parse_guid(text, true)
}

pub fn parse(text: &str) -> ProviderIds {
    let lowered = text.to_ascii_lowercase();
    let mut out = ProviderIds::default();
    for tag in ["imdbid", "tmdbid", "tvdbid"] {
        let Some(regex) = dedicated_tag_regex(tag) else {
            continue;
        };
        let Some(captures) =
            tagged_part(text, &lowered, &[tag]).and_then(|part| regex.captures(part))
        else {
            continue;
        };
        let Some(raw) = captures.get(1) else {
            continue;
        };
        let value = raw.as_str().trim().to_lowercase();
        match tag {
            "imdbid" if valid_imdb(&value) && out.imdb.is_none() => {
                out.imdb = Some(value);
            }
            "tmdbid" if valid_numeric(&value) && out.tmdb.is_none() => {
                out.tmdb = Some(value);
            }
            "tvdbid" if valid_numeric(&value) && out.tvdb.is_none() => {
                out.tvdb = Some(value);
            }
            _ => {}
        }
    }

    if let Some(regex) = uniqueid_regex()
        && let Some(part) = tagged_part(text, &lowered, &["uniqueid"])
    {
        for captures in regex.captures_iter(part) {
            let Some(key) = captures.get(1) else {
                continue;
            };
            let Some(raw) = captures.get(2) else {
                continue;
            };
            let key = key.as_str().to_lowercase();
            let value = raw.as_str().trim().to_lowercase();
            match key.as_str() {
                "imdb" if valid_imdb(&value) && out.imdb.is_none() => {
                    out.imdb = Some(value);
                }
                "tmdb" if valid_numeric(&value) && out.tmdb.is_none() => {
                    out.tmdb = Some(value);
                }
                "tvdb" if valid_numeric(&value) && out.tvdb.is_none() => {
                    out.tvdb = Some(value);
                }
                _ => {}
            }
        }
    }

    if let Some(regex) = dedicated_id_regex()
        && let Some(part) = tagged_part(text, &lowered, &["id", "guid", "url"])
    {
        for captures in regex.captures_iter(part) {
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

    let stripped = strip_narrative(text, &lowered);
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
        let Ok(mut opened) = root.open_file(candidate_rel) else {
            continue;
        };
        if opened.size > MAX_NFO_BYTES {
            continue;
        }
        let Some(parsed) = parse_cached(root, candidate_rel, &mut opened) else {
            continue;
        };
        if !parsed.is_empty() {
            sources.push(parsed);
        }
    }
    merge::merge(&sources)
}

pub fn clear_cache() {
    nfo_cache().clear();
}

fn parse_cached(
    root: &MediaRoot,
    candidate_rel: &str,
    opened: &mut OpenFile,
) -> Option<ProviderIds> {
    let key = NfoCacheKey {
        path: root.path().join(candidate_rel),
        mtime_ns: opened.mtime_ns,
        size: opened.size,
    };
    let mut cache = nfo_cache();
    if let Some(ids) = cache.get(&key) {
        return Some(ids.clone());
    }
    let max_read = usize::try_from(MAX_NFO_BYTES).ok()?;
    let mut bytes = Vec::new();
    let mut reader = (&mut opened.file).take(MAX_NFO_BYTES + 1);
    if reader.read_to_end(&mut bytes).is_err() || bytes.len() > max_read {
        return None;
    }
    let parsed = parse(&decode_utf8_ignore(&bytes));
    if cache.len() >= NFO_CACHE_CAPACITY {
        cache.clear();
    }
    cache.insert(key, parsed.clone());
    Some(parsed)
}

fn nfo_cache() -> MutexGuard<'static, HashMap<NfoCacheKey, ProviderIds>> {
    match NFO_CACHE.lock() {
        Ok(cache) => cache,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn parse_guid(text: &str, urls_only: bool) -> ProviderIds {
    let mut out = ProviderIds::default();
    let lowered = text.to_ascii_lowercase();
    let holds = |words: &[&str]| words.iter().any(|word| lowered.contains(word));
    let imdb_regex = if urls_only {
        urls_imdb_regex()
    } else {
        all_imdb_regex()
    };
    let imdb_words: &[&str] = if urls_only {
        &["imdb://", "imdb.com/title/"]
    } else {
        &["imdb://", "imdb.com/title/", "tt"]
    };
    if holds(imdb_words)
        && let Some(regex) = imdb_regex
        && let Some(captures) = regex.captures(text)
        && let Some(raw) = captures.get(1).or_else(|| captures.get(2))
    {
        let raw = raw.as_str().to_lowercase();
        out.imdb = Some(if raw.starts_with("tt") {
            raw
        } else {
            format!("tt{raw}")
        });
    }
    let tmdb_regex = if urls_only {
        urls_tmdb_regex()
    } else {
        all_tmdb_regex()
    };
    if holds(&["tmdb://", "themoviedb"])
        && let Some(regex) = tmdb_regex
        && let Some(value) = regex.captures(text).and_then(|captures| captures.get(1))
    {
        out.tmdb = Some(value.as_str().to_owned());
    }
    let tvdb_regex = if urls_only {
        urls_tvdb_regex()
    } else {
        all_tvdb_regex()
    };
    if holds(&["tvdb://", "thetvdb.com/"])
        && let Some(regex) = tvdb_regex
        && let Some(value) = regex.captures(text).and_then(|captures| captures.get(1))
    {
        out.tvdb = Some(value.as_str().to_owned());
    }
    out
}

fn dedicated_tag_regex(tag: &str) -> Option<&'static Regex> {
    match tag {
        "imdbid" => imdbid_tag_regex(),
        "tmdbid" => tmdbid_tag_regex(),
        "tvdbid" => tvdbid_tag_regex(),
        _ => None,
    }
}

fn imdbid_tag_regex() -> Option<&'static Regex> {
    regex!(r"(?i)<imdbid\b[^>]*>\s*([^<\s]+)\s*</imdbid>")
}

fn tmdbid_tag_regex() -> Option<&'static Regex> {
    regex!(r"(?i)<tmdbid\b[^>]*>\s*([^<\s]+)\s*</tmdbid>")
}

fn tvdbid_tag_regex() -> Option<&'static Regex> {
    regex!(r"(?i)<tvdbid\b[^>]*>\s*([^<\s]+)\s*</tvdbid>")
}

fn uniqueid_regex() -> Option<&'static Regex> {
    regex!(r#"(?i)<uniqueid\b[^>]*\btype=["'](imdb|tmdb|tvdb)["'][^>]*>\s*([^<\s]+)\s*</uniqueid>"#)
}

fn dedicated_id_regex() -> Option<&'static Regex> {
    regex!(r"(?i)<(?:id|guid|url)\b[^>]*>\s*([^<]+?)\s*</(?:id|guid|url)>")
}

pub(super) fn valid_imdb(value: &str) -> bool {
    regex!(r"(?i)\Att\d{7,8}\z").is_some_and(|regex| regex.is_match(value))
}

pub(super) fn valid_numeric(value: &str) -> bool {
    regex!(r"\A\d{1,10}\z").is_some_and(|regex| regex.is_match(value))
}

fn tagged_part<'t>(text: &'t str, lowered: &str, tags: &[&str]) -> Option<&'t str> {
    let first = |tag: &&str| lowered.find(&format!("<{tag}"));
    let end = |tag: &&str| {
        let closing = format!("</{tag}>");
        lowered.rfind(&closing).map(|start| start + closing.len())
    };
    text.get(tags.iter().filter_map(first).min()?..tags.iter().filter_map(end).max()?)
}

fn strip_narrative(text: &str, lowered: &str) -> String {
    let mut closable = NARRATIVE_TAGS.to_vec();
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut position = 0;
    while let Some((before, rest)) = lowered
        .get(position..)
        .and_then(|rest| rest.split_once('<'))
    {
        let start = position + before.len();
        position = start + 1;
        let Some(tag) = closable.iter().copied().find(|tag| opens(rest, tag)) else {
            continue;
        };
        let Some((attributes, body)) = rest.split_once('>') else {
            break;
        };
        let closing = format!("</{tag}>");
        let Some((narrative, _)) = body.split_once(closing.as_str()) else {
            closable.retain(|other| *other != tag);
            continue;
        };
        output.push_str(text.get(copied..start).unwrap_or_default());
        output.push(' ');
        position += attributes.len() + 1 + narrative.len() + closing.len();
        copied = position;
    }
    output.push_str(text.get(copied..).unwrap_or_default());
    output
}

fn opens(text: &str, tag: &str) -> bool {
    text.strip_prefix(tag)
        .is_some_and(|rest| !rest.starts_with(|next: char| next.is_alphanumeric() || next == '_'))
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

fn all_imdb_regex() -> Option<&'static Regex> {
    regex!(
        r"(?i)(?:imdb://|com\.plexapp\.agents\.imdb://|imdb\.com/title/)(tt\d{7,8}|\d{7,8})\b|\b(tt\d{7,8})\b"
    )
}

fn urls_imdb_regex() -> Option<&'static Regex> {
    regex!(
        r"(?i)(?:https?://(?:www\.)?imdb\.com/title/|imdb://|com\.plexapp\.agents\.imdb://)(tt\d{7,8}|\d{7,8})\b"
    )
}

fn all_tmdb_regex() -> Option<&'static Regex> {
    regex!(
        r"(?i)(?:tmdb://|com\.plexapp\.agents\.themoviedb://|themoviedb\.org/(?:movie|tv)/)(\d{1,10})\b"
    )
}

fn urls_tmdb_regex() -> Option<&'static Regex> {
    regex!(
        r"(?i)(?:https?://(?:www\.)?themoviedb\.org/(?:movie|tv)/|tmdb://|com\.plexapp\.agents\.themoviedb://)(\d{1,10})\b"
    )
}

fn all_tvdb_regex() -> Option<&'static Regex> {
    regex!(r"(?i)(?:tvdb://|com\.plexapp\.agents\.thetvdb://|thetvdb\.com/\S*?id=)(\d{1,10})\b")
}

fn urls_tvdb_regex() -> Option<&'static Regex> {
    regex!(
        r"(?i)(?:https?://(?:www\.)?thetvdb\.com/\S*?id=|tvdb://|com\.plexapp\.agents\.thetvdb://)(\d{1,10})\b"
    )
}
