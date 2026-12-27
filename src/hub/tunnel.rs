use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::{SendFlags, send};
use rustls::client::ClientConnection;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore, StreamOwned};
use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};
use zeroize::Zeroizing;

use crate::config::{Config, HubUrl};

const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const TRANSFER_WRITE_TIMEOUT: Duration = Duration::from_secs(260);
const PROGRESS_CHECK: Duration = Duration::from_millis(250);
pub(crate) const KEEPALIVE: TcpKeepalive = TcpKeepalive::new()
    .with_time(Duration::from_secs(30))
    .with_interval(Duration::from_secs(10))
    .with_retries(3);
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_COMMAND_BYTES: usize = 8 * 1024;
const INVALID_COMMAND_REPLY: &[u8] = b"{\"ok\": false, \"error\": \"invalid_command\"}\n";

#[derive(Clone)]
pub struct TlsSetup {
    config: Arc<ClientConfig>,
    ca_certificates: Option<Vec<Vec<u8>>>,
}

impl fmt::Debug for TlsSetup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("TlsSetup")
    }
}

impl TlsSetup {
    pub fn new(cfg: &Config) -> Result<Self, io::Error> {
        #[expect(
            deprecated,
            reason = "ring has no post-quantum algorithms; the provider that has them needs a new crate"
        )]
        let provider = rustls::crypto::ring::default_provider();
        // An error only means that an earlier call has installed this provider.
        let _ = provider.clone().install_default();
        let mut ca_certificates = None;
        let root_store = match cfg.hub_ca_file.as_ref() {
            Some(path) => {
                let mut root_store = RootCertStore::empty();
                let certs = load_ca_certificates(path).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("HUB_CA_FILE {}: {error}", path.display()),
                    )
                })?;
                if certs.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("HUB_CA_FILE {}: no certificate in it", path.display()),
                    ));
                }
                for cert in &certs {
                    root_store.add(cert.clone()).map_err(|error| {
                        io::Error::other(format!("HUB_CA_FILE {}: {error}", path.display()))
                    })?;
                }
                ca_certificates = Some(certs.iter().map(|cert| cert.as_ref().to_vec()).collect());
                root_store
            }
            None => public_roots(),
        };
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|error| io::Error::other(error.to_string()))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            config: Arc::new(config),
            ca_certificates,
        })
    }

    pub fn client_config(&self) -> Arc<ClientConfig> {
        Arc::clone(&self.config)
    }

    pub fn ca_certificates(&self) -> Option<&[Vec<u8>]> {
        self.ca_certificates.as_deref()
    }
}

pub fn public_roots() -> RootCertStore {
    webpki_roots::TLS_SERVER_ROOTS.iter().cloned().collect()
}

pub fn load_ca_certificates(
    path: &std::path::Path,
) -> Result<Vec<CertificateDer<'static>>, io::Error> {
    let data = std::fs::read(path)?;
    let certificates = CertificateDer::pem_slice_iter(&data)
        .collect::<Result<Vec<CertificateDer<'static>>, _>>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    Ok(certificates)
}

#[derive(Debug)]
pub struct RefusedCommand;

impl fmt::Display for RefusedCommand {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("command line too long")
    }
}

impl std::error::Error for RefusedCommand {}

#[derive(Clone, Copy)]
enum StreamRule {
    Until(Instant),
    Transfer(Duration),
}

struct DeadlineStream {
    socket: TcpStream,
    rule: StreamRule,
    stuck: bool,
}

impl DeadlineStream {
    fn before_io(&self) -> io::Result<()> {
        if self.stuck {
            return Err(deadline_error());
        }
        match self.rule {
            StreamRule::Until(deadline) => {
                let left = remaining(deadline).ok_or_else(deadline_error)?;
                self.socket.set_read_timeout(Some(left))?;
                self.socket.set_write_timeout(Some(left))?;
            }
            StreamRule::Transfer(idle) => {
                if idle.is_zero() {
                    return Err(deadline_error());
                }
                self.socket.set_read_timeout(Some(idle))?;
            }
        }
        Ok(())
    }

    fn write_until_stuck(&mut self, buffer: &[u8], idle: Duration) -> io::Result<usize> {
        let started = Instant::now();
        loop {
            match send(
                &self.socket,
                buffer,
                SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
            ) {
                Err(Errno::AGAIN) => {}
                result => return Ok(result?),
            }
            let left = idle.saturating_sub(started.elapsed());
            if left.is_zero() {
                self.stuck = true;
                return Err(deadline_error());
            }
            let wait = Timespec::try_from(left.min(PROGRESS_CHECK)).map_err(io::Error::other)?;
            match poll(
                &mut [PollFd::new(&self.socket, PollFlags::OUT)],
                Some(&wait),
            ) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            self.before_io()?;
            match (self.socket.read(buffer), self.rule) {
                (Err(error), StreamRule::Until(_)) if error.kind() == io::ErrorKind::WouldBlock => {
                }
                (result, _) => return result,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.before_io()?;
        match self.rule {
            StreamRule::Until(_) => self.socket.write(buffer),
            StreamRule::Transfer(idle) => self.write_until_stuck(buffer, idle),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.before_io()?;
        self.socket.flush()
    }
}

enum TunnelIo {
    Tls(Box<StreamOwned<ClientConnection, DeadlineStream>>),
    Plain(DeadlineStream),
}

impl TunnelIo {
    fn set_rule(&mut self, rule: StreamRule) {
        match self {
            Self::Tls(stream) => stream.sock.rule = rule,
            Self::Plain(stream) => stream.rule = rule,
        }
    }
}

impl Read for TunnelIo {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tls(stream) => stream.read(buffer),
            Self::Plain(stream) => stream.read(buffer),
        }
    }
}

impl Write for TunnelIo {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tls(stream) => stream.write(buffer),
            Self::Plain(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tls(stream) => stream.flush(),
            Self::Plain(stream) => stream.flush(),
        }
    }
}

pub struct Tunnel {
    stream: TunnelIo,
    raw: Arc<TcpStream>,
    pending: Vec<u8>,
    transfer_write_timeout: Duration,
}

impl fmt::Debug for Tunnel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Tunnel")
    }
}

impl Tunnel {
    pub fn closer(&self) -> TunnelCloser {
        TunnelCloser {
            socket: Arc::clone(&self.raw),
        }
    }

    #[doc(hidden)]
    pub fn write_timeout(&self) -> io::Result<Option<Duration>> {
        self.raw.write_timeout()
    }

    pub fn read_command(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid command timeout",
            ));
        };
        self.stream.set_rule(StreamRule::Until(deadline));
        let result = self.read_command_inner();
        let restore = self.set_transfer_mode();
        match result {
            Err(error) => Err(error),
            Ok(line) => {
                restore?;
                Ok(line)
            }
        }
    }

    fn set_transfer_mode(&mut self) -> io::Result<()> {
        self.stream
            .set_rule(StreamRule::Transfer(self.transfer_write_timeout));
        self.raw
            .set_read_timeout(Some(self.transfer_write_timeout))?;
        self.raw
            .set_write_timeout(Some(self.transfer_write_timeout))
    }

    fn read_command_inner(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let mut carriage_return = false;
        loop {
            if self.pending.is_empty() {
                let read_len = MAX_COMMAND_BYTES
                    .saturating_add(1)
                    .saturating_sub(line.len())
                    .min(4096);
                let mut chunk = vec![0u8; read_len];
                let count = self.stream.read(&mut chunk)?;
                if count == 0 {
                    if carriage_return {
                        if line.len() == MAX_COMMAND_BYTES {
                            self.reject_command()?;
                            return Err(io::Error::other(RefusedCommand));
                        }
                        line.push(b'\r');
                    }
                    if line.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "connection closed before command",
                        ));
                    }
                    return Ok(line);
                }
                self.pending.extend(chunk.iter().take(count).copied());
            }
            let byte = self.pending.remove(0);
            if byte == b'\n' {
                if line.is_empty() {
                    self.reject_command()?;
                }
                return Ok(line);
            }
            if carriage_return {
                carriage_return = false;
                if line.len() == MAX_COMMAND_BYTES {
                    self.reject_command()?;
                    return Err(io::Error::other(RefusedCommand));
                }
                line.push(b'\r');
            }
            if byte == b'\r' {
                carriage_return = true;
                continue;
            }
            if line.len() == MAX_COMMAND_BYTES {
                self.reject_command()?;
                return Err(io::Error::other(RefusedCommand));
            }
            line.push(byte);
        }
    }

    fn reject_command(&mut self) -> io::Result<()> {
        self.stream.write_all(INVALID_COMMAND_REPLY)?;
        self.stream.flush()
    }
}

impl Write for Tunnel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[derive(Debug, Clone)]
pub struct TunnelCloser {
    socket: Arc<TcpStream>,
}

impl TunnelCloser {
    pub fn close(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    Auth(u16),
    Timeout,
    Failed(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Auth(status) => {
                write!(formatter, "hub authentication rejected ({status})")
            }
            ConnectError::Timeout => formatter.write_str("hub connection timed out"),
            ConnectError::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ConnectError {}

pub fn connect(cfg: &Config, tls: &TlsSetup) -> Result<Tunnel, ConnectError> {
    connect_with_timeouts(
        cfg,
        tls,
        Instant::now() + CONNECT_DEADLINE,
        TRANSFER_WRITE_TIMEOUT,
    )
}

#[doc(hidden)]
pub fn connect_with_deadline(
    cfg: &Config,
    tls: &TlsSetup,
    deadline: Instant,
) -> Result<Tunnel, ConnectError> {
    connect_with_timeouts(cfg, tls, deadline, TRANSFER_WRITE_TIMEOUT)
}

#[doc(hidden)]
pub fn connect_with_timeouts(
    cfg: &Config,
    tls: &TlsSetup,
    deadline: Instant,
    transfer_write_timeout: Duration,
) -> Result<Tunnel, ConnectError> {
    if transfer_write_timeout.is_zero() {
        return Err(ConnectError::Failed(
            "invalid transfer write timeout".to_owned(),
        ));
    }
    if remaining(deadline).is_none() {
        return Err(ConnectError::Timeout);
    }
    let hub: &HubUrl = &cfg.hub;
    let (host, port) = match &cfg.hub_relay {
        Some(relay) => (relay.host.as_str(), relay.port),
        None => (hub.host.as_str(), hub.port),
    };
    let addresses = match (host, port).to_socket_addrs() {
        Ok(iter) => iter.collect::<Vec<_>>(),
        Err(error) => {
            return Err(ConnectError::Failed(format!(
                "cannot resolve hub host: {error}"
            )));
        }
    };
    if addresses.is_empty() {
        return Err(ConnectError::Failed("no addresses for hub host".to_owned()));
    }
    connect_to_first(cfg, tls, &addresses, deadline, transfer_write_timeout)
}

#[doc(hidden)]
pub fn connect_to_first(
    cfg: &Config,
    tls: &TlsSetup,
    addresses: &[SocketAddr],
    deadline: Instant,
    transfer_write_timeout: Duration,
) -> Result<Tunnel, ConnectError> {
    let hub: &HubUrl = &cfg.hub;
    let mut last_error = ConnectError::Timeout;
    for (tried, address) in addresses.iter().enumerate() {
        let Some(left) = remaining(deadline) else {
            break;
        };
        let share = connect_share(left, addresses.len().saturating_sub(tried));
        match try_connect(
            cfg,
            hub,
            tls,
            *address,
            deadline,
            share,
            transfer_write_timeout,
        ) {
            Ok(tunnel) => return Ok(tunnel),
            Err(error @ ConnectError::Auth(_)) => return Err(error),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

pub(crate) fn connect_share(left: Duration, remaining: usize) -> Duration {
    if remaining == 0 {
        return left;
    }
    let divisor = u32::try_from(remaining).unwrap_or(u32::MAX);
    let fair = left / divisor;
    let reserve = Duration::from_secs(3)
        .saturating_mul(u32::try_from(remaining.saturating_sub(1)).unwrap_or(u32::MAX));
    let share = match left.checked_sub(reserve) {
        Some(available) if !available.is_zero() => fair.min(available),
        _ => fair,
    };
    if share.is_zero() {
        Duration::from_nanos(1)
    } else {
        share
    }
}

pub(crate) fn open_socket(address: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.set_tcp_nodelay(true)?;
    socket.set_keepalive(true)?;
    socket.set_tcp_keepalive(&KEEPALIVE)?;
    socket.connect_timeout(&socket2::SockAddr::from(address), timeout)?;
    Ok(socket.into())
}

fn try_connect(
    cfg: &Config,
    hub: &HubUrl,
    tls: &TlsSetup,
    address: SocketAddr,
    deadline: Instant,
    connect_timeout: Duration,
    transfer_write_timeout: Duration,
) -> Result<Tunnel, ConnectError> {
    let stream = open_socket(address, connect_timeout).map_err(map_connect_io_error)?;
    let raw = Arc::new(
        stream
            .try_clone()
            .map_err(|error| ConnectError::Failed(error.to_string()))?,
    );
    let socket = DeadlineStream {
        socket: stream,
        rule: StreamRule::Until(deadline),
        stuck: false,
    };
    let mut io = if hub.https {
        let server_name = ServerName::try_from(hub.host.clone())
            .map_err(|_| ConnectError::Failed("invalid hub server name".to_owned()))?;
        let mut connection = ClientConnection::new(tls.client_config(), server_name)
            .map_err(|error| ConnectError::Failed(error.to_string()))?;
        connection.set_buffer_limit(Some(64 * 1024));
        let mut socket = socket;
        while connection.is_handshaking() {
            connection
                .complete_io(&mut socket)
                .map_err(map_connect_io_error)?;
            if connection.is_handshaking() && remaining(deadline).is_none() {
                return Err(ConnectError::Timeout);
            }
        }
        TunnelIo::Tls(Box::new(StreamOwned::new(connection, socket)))
    } else {
        TunnelIo::Plain(socket)
    };
    let request = Zeroizing::new(
        [
            "GET /bridge/tunnel HTTP/1.1\r\nHost: ",
            hub.host.as_str(),
            "\r\nConnection: Upgrade\r\nUpgrade: vas3k-donor\r\nX-Donor-Token: ",
            cfg.token.expose(),
            "\r\n\r\n",
        ]
        .concat(),
    );
    io.write_all(request.as_bytes())
        .map_err(map_connect_io_error)?;
    io.flush().map_err(map_connect_io_error)?;
    let pending = read_response_head(&mut io, deadline)?;
    io.set_rule(StreamRule::Transfer(transfer_write_timeout));
    raw.set_read_timeout(Some(transfer_write_timeout))
        .map_err(map_connect_io_error)?;
    raw.set_write_timeout(Some(transfer_write_timeout))
        .map_err(map_connect_io_error)?;
    Ok(Tunnel {
        stream: io,
        raw,
        pending,
        transfer_write_timeout,
    })
}

fn read_response_head(stream: &mut impl Read, deadline: Instant) -> Result<Vec<u8>, ConnectError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        if remaining(deadline).is_none() {
            return Err(ConnectError::Timeout);
        }
        let count = stream.read(&mut chunk).map_err(map_connect_io_error)?;
        if count == 0 {
            return Err(ConnectError::Failed(
                "connection closed before tunnel response".to_owned(),
            ));
        }
        buffer.extend(chunk.iter().take(count).copied());
        if buffer.len() > MAX_HEAD_BYTES {
            return Err(ConnectError::Failed(
                "tunnel response head too large".to_owned(),
            ));
        }
        let parsed = {
            let mut headers: [httparse::Header<'_>; MAX_HEADERS] =
                std::array::from_fn(|_| httparse::Header {
                    name: "",
                    value: &[],
                });
            let mut response = httparse::Response::new(&mut headers);
            match response.parse(&buffer) {
                Ok(httparse::Status::Complete(head_len)) => Some((response.code, head_len)),
                Ok(httparse::Status::Partial) => None,
                Err(_) => {
                    return Err(ConnectError::Failed(
                        "invalid tunnel response head".to_owned(),
                    ));
                }
            }
        };
        let Some((code, head_len)) = parsed else {
            if buffer.len() >= MAX_HEAD_BYTES {
                return Err(ConnectError::Failed(
                    "tunnel response head too large".to_owned(),
                ));
            }
            continue;
        };
        let Some(status) = code else {
            return Err(ConnectError::Failed(
                "invalid tunnel response head".to_owned(),
            ));
        };
        let pending: Vec<u8> = buffer.drain(head_len..).collect();
        if status == 401 || status == 403 {
            return Err(ConnectError::Auth(status));
        }
        if status != 101 {
            return Err(ConnectError::Failed(format!(
                "unexpected tunnel response ({status})"
            )));
        }
        return Ok(pending);
    }
}

fn remaining(deadline: Instant) -> Option<Duration> {
    let now = Instant::now();
    if deadline <= now {
        None
    } else {
        Some(deadline - now)
    }
}

fn deadline_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "deadline exceeded")
}

fn map_connect_io_error(error: io::Error) -> ConnectError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ConnectError::Timeout,
        _ => ConnectError::Failed(error.to_string()),
    }
}
