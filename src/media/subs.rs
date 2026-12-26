use serde::Serialize;

use crate::types::SubTrack;

#[derive(Debug, Clone, Serialize)]
pub struct SubsReply {
    pub ok: bool,
    pub error: Option<&'static str>,
    pub tracks: Vec<SubTrack>,
}
