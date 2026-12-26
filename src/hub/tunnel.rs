#[derive(Debug)]
pub struct TlsSetup;

#[derive(Debug)]
pub struct Tunnel;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    Auth(u16),
    Timeout,
    Failed(String),
}
