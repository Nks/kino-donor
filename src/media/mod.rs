use std::io::{self, Write};

use base64::Engine as _;

use crate::types::SubTrack;

use self::subs::SubsReply;

const BASE64_CHUNK_BYTES: usize = 4 * 1024;
const BASE64_RAW_CHUNK_BYTES: usize = BASE64_CHUNK_BYTES / 4 * 3;

pub mod probe;
pub mod sandbox;
pub mod subs;
pub mod syscalls;

impl SubsReply {
    pub fn write_json(&self, out: &mut impl Write) -> io::Result<()> {
        let refusal = is_refusal(self.error);
        out.write_all(b"{\"ok\": ")?;
        write!(out, "{}", self.ok)?;
        if !refusal && self.partial {
            out.write_all(b", \"partial\": true")?;
        }
        if self.error.is_some() || (!self.ok && !refusal) {
            out.write_all(b", \"error\": ")?;
            match self.error {
                Some(error) => write_json_string(out, error)?,
                None => out.write_all(b"null")?,
            }
        }
        if !refusal {
            out.write_all(b", \"tracks\": [")?;
            for (index, track) in self.tracks.iter().enumerate() {
                if index > 0 {
                    out.write_all(b", ")?;
                }
                write_track_json(out, track)?;
            }
            out.write_all(b"]")?;
        }
        out.write_all(b"}\n")
    }
}

pub(crate) fn is_refusal(error: Option<&str>) -> bool {
    matches!(
        error,
        Some("not_allowed") | Some("not_found") | Some("busy")
    )
}

fn write_track_json(out: &mut impl Write, track: &SubTrack) -> io::Result<()> {
    out.write_all(b"{\"ext\": ")?;
    write_json_string(out, &track.ext)?;
    out.write_all(b", \"lang\": ")?;
    write_json_string(out, &track.lang)?;
    out.write_all(b", \"title\": ")?;
    write_json_string(out, &track.title)?;
    out.write_all(b", \"forced\": ")?;
    write!(out, "{}", track.forced)?;
    out.write_all(b", \"default\": ")?;
    write!(out, "{}", track.default)?;
    out.write_all(b", \"source\": ")?;
    write_json_string(out, track.source)?;
    out.write_all(b", \"data_b64\": ")?;
    write_base64_string(out, &track.data)?;
    out.write_all(b"}")
}

fn write_json_string(out: &mut impl Write, text: &str) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut run_start = 0;
    for (index, character) in text.char_indices() {
        let escaped = match character {
            '"' => Some("\\\"".to_owned()),
            '\\' => Some("\\\\".to_owned()),
            '\u{08}' => Some("\\b".to_owned()),
            '\t' => Some("\\t".to_owned()),
            '\n' => Some("\\n".to_owned()),
            '\u{0c}' => Some("\\f".to_owned()),
            '\r' => Some("\\r".to_owned()),
            ' '..='~' => None,
            _ => Some(unicode_escape(character as u32)),
        };
        let Some(escaped) = escaped else {
            continue;
        };
        if let Some(run) = text.get(run_start..index) {
            out.write_all(run.as_bytes())?;
        }
        out.write_all(escaped.as_bytes())?;
        run_start = index + character.len_utf8();
    }
    if let Some(run) = text.get(run_start..) {
        out.write_all(run.as_bytes())?;
    }
    out.write_all(b"\"")
}

fn write_base64_string(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut encoded = [0u8; BASE64_CHUNK_BYTES];
    for chunk in data.chunks(BASE64_RAW_CHUNK_BYTES) {
        let written = base64::engine::general_purpose::STANDARD
            .encode_slice(chunk, &mut encoded)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "base64 encoding failed"))?;
        let Some(bytes) = encoded.get(..written) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid base64 length",
            ));
        };
        out.write_all(bytes)?;
    }
    out.write_all(b"\"")
}

fn unicode_escape(code: u32) -> String {
    if code <= 0xffff {
        return format!("\\u{code:04x}");
    }
    let value = code - 0x1_0000;
    let high = 0xd800 + (value >> 10);
    let low = 0xdc00 + (value & 0x3ff);
    format!("\\u{high:04x}\\u{low:04x}")
}

#[cfg(test)]
mod tests {
    use super::subs::output_limit;

    #[test]
    fn output_limits_share_temp_budget() {
        assert_eq!(output_limit(1), 6 * 1024 * 1024);
        assert_eq!(output_limit(5), 3_984_588);
        assert_eq!(output_limit(12), 1024 * 1024);
    }
}
