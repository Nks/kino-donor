#[derive(Debug)]
pub struct HubClient;

#[derive(Debug, Default)]
pub struct Heartbeat;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatReply {
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    Auth(u16),
    Status(u16),
    Transport(String),
}
