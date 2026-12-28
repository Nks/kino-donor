use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const VIDEO_EXTENSIONS: [&str; 7] = ["mkv", "mp4", "m4v", "avi", "ts", "webm", "mov"];
const SUBTITLE_EXTENSIONS: [&str; 4] = ["srt", "ass", "ssa", "vtt"];

pub(crate) fn is_video_name(path: &str) -> bool {
    has_extension(path, &VIDEO_EXTENSIONS)
}

pub(crate) fn is_subtitle_name(path: &str) -> bool {
    has_extension(path, &SUBTITLE_EXTENSIONS)
}

fn has_extension(path: &str, extensions: &[&str]) -> bool {
    let extension = Path::new(path).extension().and_then(|value| value.to_str());
    extension.is_some_and(|extension| {
        extensions
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(extension))
    })
}

pub(crate) fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movies,
    Tv,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Movies, Kind::Tv];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Kind::Movies => "movies",
            Kind::Tv => "tv",
        }
    }

    pub fn parse(value: &str) -> Option<Kind> {
        match value {
            "movies" => Some(Kind::Movies),
            "tv" => Some(Kind::Tv),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Accepted,
    Unavailable,
    Malformed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmdb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tvdb: Option<String>,
}

impl ProviderIds {
    pub fn is_empty(&self) -> bool {
        self.imdb.is_none() && self.tmdb.is_none() && self.tvdb.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeMeta {
    pub br: f64,
    pub res: String,
    pub w: u32,
    pub h: u32,
    pub dur: f64,
    pub tags: String,
}

impl Default for ProbeMeta {
    fn default() -> Self {
        Self {
            br: 12.0,
            res: String::new(),
            w: 0,
            h: 0,
            dur: 0.0,
            tags: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ProbeOutcome {
    Ok(ProbeMeta),
    Failed { at_unix: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubTrack {
    pub ext: String,
    pub lang: String,
    pub title: String,
    pub forced: bool,
    pub default: bool,
    pub source: &'static str,
    pub data: Vec<u8>,
}
