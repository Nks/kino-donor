use std::fmt;

use serde_json::{Map, Value};

use crate::fsroot::normalize_rel;
use crate::types::{Kind, Verdict, is_video_name};

const MAX_LINE_BYTES: usize = 8 * 1024;
const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Ping,
    Range {
        kind: Kind,
        path: String,
        range: Result<(u64, u64), WireError>,
    },
    ExtractSubs {
        kind: Kind,
        path: String,
        max_bytes: Result<usize, WireError>,
        sidecars_only: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireError {
    InvalidCommand,
    UnknownOp,
    InvalidKind,
    InvalidPath,
    NotAllowed,
    NotFound,
    InvalidMaxBytes,
    InvalidRange,
    EmptyFile,
    RangeOutOfBounds,
    Busy,
}

impl WireError {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::InvalidCommand => "invalid_command",
            Self::UnknownOp => "unknown_op",
            Self::InvalidKind => "invalid_kind",
            Self::InvalidPath => "invalid_path",
            Self::NotAllowed => "not_allowed",
            Self::NotFound => "not_found",
            Self::InvalidMaxBytes => "invalid_max_bytes",
            Self::InvalidRange => "invalid_range",
            Self::EmptyFile => "empty_file",
            Self::RangeOutOfBounds => "range_out_of_bounds",
            Self::Busy => "busy",
        }
    }

    pub const fn verdict(&self) -> Verdict {
        match self {
            Self::InvalidCommand
            | Self::UnknownOp
            | Self::InvalidKind
            | Self::InvalidPath
            | Self::InvalidMaxBytes
            | Self::InvalidRange => Verdict::Malformed,
            Self::NotAllowed | Self::NotFound | Self::EmptyFile | Self::RangeOutOfBounds => {
                Verdict::Unavailable
            }
            Self::Busy => Verdict::Accepted,
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl std::error::Error for WireError {}

pub fn parse(line: &[u8]) -> Result<Command, WireError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(WireError::InvalidCommand);
    }
    let value: Value = serde_json::from_slice(line).map_err(|_| WireError::InvalidCommand)?;
    let Value::Object(object) = value else {
        return Err(WireError::InvalidCommand);
    };
    match object.get("op").and_then(|value| value.as_str()) {
        Some("ping") => Ok(Command::Ping),
        Some("range") => {
            let (kind, path) = parse_identity(&object)?;
            Ok(Command::Range {
                kind,
                path,
                range: parse_range(&object),
            })
        }
        Some("extract_subs") => {
            let (kind, path) = parse_identity(&object)?;
            Ok(Command::ExtractSubs {
                kind,
                path,
                max_bytes: parse_max_bytes(&object),
                sidecars_only: parse_sidecars_only(&object),
            })
        }
        _ => Err(WireError::UnknownOp),
    }
}

fn parse_sidecars_only(object: &Map<String, Value>) -> bool {
    // Only absent, null or false means false. A broken value must not cost
    // the owner a full read of the film.
    !matches!(
        object.get("sidecars_only"),
        None | Some(Value::Null) | Some(Value::Bool(false))
    )
}

fn parse_identity(object: &Map<String, Value>) -> Result<(Kind, String), WireError> {
    let kind = match object.get("kind") {
        None => Kind::Movies,
        Some(Value::String(value)) => Kind::parse(value).ok_or(WireError::InvalidKind)?,
        Some(_) => return Err(WireError::InvalidKind),
    };
    let raw_path = match object.get("path") {
        Some(Value::String(value)) if !value.trim().is_empty() && !value.contains('\0') => value,
        _ => return Err(WireError::InvalidPath),
    };
    let path = normalize_rel(raw_path).ok_or(WireError::NotAllowed)?;
    if !is_video_name(&path) {
        return Err(WireError::NotAllowed);
    }
    Ok((kind, path))
}

fn parse_range(object: &Map<String, Value>) -> Result<(u64, u64), WireError> {
    let start = strict_integer(object.get("start")).ok_or(WireError::InvalidRange)?;
    let end = strict_integer(object.get("end")).ok_or(WireError::InvalidRange)?;
    if start < 0 || end < start {
        return Err(WireError::InvalidRange);
    }
    let start = u64::try_from(start).map_err(|_| WireError::InvalidRange)?;
    let end = u64::try_from(end).map_err(|_| WireError::InvalidRange)?;
    Ok((start, end))
}

fn strict_integer(value: Option<&Value>) -> Option<i64> {
    let Value::Number(number) = value? else {
        return None;
    };
    if number.is_f64() {
        return None;
    }
    number.as_i64()
}

fn parse_max_bytes(object: &Map<String, Value>) -> Result<usize, WireError> {
    match object.get("max_bytes") {
        None | Some(Value::Null) => Ok(DEFAULT_MAX_BYTES),
        Some(Value::Number(number)) if !number.is_f64() => {
            let value = number.as_u64().ok_or(WireError::InvalidMaxBytes)?;
            if value == 0 {
                return Err(WireError::InvalidMaxBytes);
            }
            usize::try_from(value).map_err(|_| WireError::InvalidMaxBytes)
        }
        Some(_) => Err(WireError::InvalidMaxBytes),
    }
}
