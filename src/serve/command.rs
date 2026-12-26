use crate::types::Kind;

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
