use serde::{Deserialize, Serialize};

pub(crate) const VIDEO_EXTENSIONS: [&str; 7] = ["mkv", "mp4", "m4v", "avi", "ts", "webm", "mov"];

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

pub const ALL: [Kind; 2] = Kind::ALL;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubTrack {
    pub ext: String,
    pub lang: String,
    pub title: String,
    pub forced: bool,
    pub default: bool,
    pub source: &'static str,
    pub data: Vec<u8>,
}
