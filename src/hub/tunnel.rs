use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rustls::client::ClientConnection;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, StreamOwned};
use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};

use crate::config::Config;

const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_COMMAND_BYTES: usize = 8 * 1024;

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
    #[allow(deprecated)]
    pub fn new(cfg: &Config) -> Result<Self, io::Error> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut root_store = rustls::RootCertStore::empty();
        let mut ca_certificates = None;
        match cfg.hub_ca_file.as_ref() {
            Some(path) => {
                let certs = load_ca_certificates(path)?;
                if certs.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "HUB_CA_FILE contains no certificates",
                    ));
                }
                for cert in &certs {
                    root_store
                        .add(cert.clone())
                        .map_err(|error| io::Error::other(error.to_string()))?;
                }
                ca_certificates = Some(certs.iter().map(|cert| cert.as_ref().to_vec()).collect());
            }
            None => {
                root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
        }
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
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

pub fn load_ca_certificates(
    path: &std::path::Path,
) -> Result<Vec<CertificateDer<'static>>, io::Error> {
    let data = std::fs::read(path)?;
    parse_pem_certificates(&data)
}

pub struct Tunnel {
    stream: StreamOwned<ClientConnection, std::net::TcpStream>,
    raw: Arc<std::net::TcpStream>,
    pending: Vec<u8>,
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

    pub fn read_command(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        let _ = self.raw.set_read_timeout(Some(timeout));
        let result = self.read_command_inner();
        let _ = self.raw.set_read_timeout(None);
        result
    }

    fn read_command_inner(&mut self) -> io::Result<Vec<u8>> {
        if let Some(position) = self.pending.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=position).collect();
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.len() > MAX_COMMAND_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "command line too long",
                ));
            }
            return Ok(line);
        }
        let mut line: Vec<u8> = self.pending.drain(..).collect();
        if line.len() > MAX_COMMAND_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "command line too long",
            ));
        }
        let mut chunk = vec![0u8; 4096];
        loop {
            let count = self.stream.read(&mut chunk)?;
            if count == 0 {
                if line.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed before command",
                    ));
                }
                return Ok(line);
            }
            for (consumed, byte) in chunk.iter().take(count).enumerate() {
                if *byte == b'\n' {
                    self.pending.extend(
                        chunk
                            .iter()
                            .skip(consumed + 1)
                            .take(count - consumed - 1)
                            .copied(),
                    );
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(line);
                }
                line.push(*byte);
                if line.len() > MAX_COMMAND_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "command line too long",
                    ));
                }
            }
        }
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
    socket: Arc<std::net::TcpStream>,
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
    let deadline = Instant::now() + CONNECT_DEADLINE;
    let mut addresses = match (cfg.hub.host.as_str(), cfg.hub.port).to_socket_addrs() {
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
    let mut last_error: Option<ConnectError> = None;
    for address in addresses.drain(..) {
        match try_connect(cfg, tls, address, deadline) {
            Ok(tunnel) => return Ok(tunnel),
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Err(last_error.unwrap_or_else(|| ConnectError::Failed("hub connection failed".to_owned())))
}

fn try_connect(
    cfg: &Config,
    tls: &TlsSetup,
    address: SocketAddr,
    deadline: Instant,
) -> Result<Tunnel, ConnectError> {
    let Some(left) = remaining(deadline) else {
        return Err(ConnectError::Timeout);
    };
    let domain = if address.is_ipv4() {
        Domain::IPV4
    } else if address.is_ipv6() {
        Domain::IPV6
    } else {
        return Err(ConnectError::Failed(
            "unsupported hub address family".to_owned(),
        ));
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .set_tcp_nodelay(true)
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .set_keepalive(true)
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .set_tcp_keepalive(
            &TcpKeepalive::new()
                .with_time(Duration::from_secs(30))
                .with_interval(Duration::from_secs(10))
                .with_retries(3),
        )
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .set_read_timeout(Some(left))
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .set_write_timeout(Some(left))
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    socket
        .connect(&socket2::SockAddr::from(address))
        .map_err(map_connect_io_error)?;
    let mut stream: std::net::TcpStream = socket.into();
    let server_name = ServerName::try_from(cfg.hub.host.clone())
        .map_err(|_| ConnectError::Failed("invalid hub server name".to_owned()))?;
    let mut connection = ClientConnection::new(tls.client_config(), server_name)
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    connection.set_buffer_limit(Some(64 * 1024));
    loop {
        connection
            .complete_io(&mut stream)
            .map_err(map_connect_io_error)?;
        if !connection.is_handshaking() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(ConnectError::Timeout);
        }
        let Some(left) = remaining(deadline) else {
            return Err(ConnectError::Timeout);
        };
        stream
            .set_read_timeout(Some(left))
            .map_err(|error| ConnectError::Failed(error.to_string()))?;
        stream
            .set_write_timeout(Some(left))
            .map_err(|error| ConnectError::Failed(error.to_string()))?;
    }
    let Some(left) = remaining(deadline) else {
        return Err(ConnectError::Timeout);
    };
    stream
        .set_read_timeout(Some(left))
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    stream
        .set_write_timeout(Some(left))
        .map_err(|error| ConnectError::Failed(error.to_string()))?;
    let raw = Arc::new(
        stream
            .try_clone()
            .map_err(|error| ConnectError::Failed(error.to_string()))?,
    );
    let mut tls_stream = StreamOwned::new(connection, stream);
    let request = format!(
        "GET /bridge/tunnel HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: vas3k-donor\r\nX-Donor-Token: {}\r\n\r\n",
        cfg.hub.host,
        cfg.token.expose()
    );
    tls_stream
        .write_all(request.as_bytes())
        .map_err(map_connect_io_error)?;
    tls_stream.flush().map_err(map_connect_io_error)?;
    let pending = read_response_head(&mut tls_stream, deadline)?;
    let _ = raw.set_read_timeout(None);
    let _ = raw.set_write_timeout(None);
    Ok(Tunnel {
        stream: tls_stream,
        raw,
        pending,
    })
}

fn read_response_head(
    stream: &mut StreamOwned<ClientConnection, std::net::TcpStream>,
    deadline: Instant,
) -> Result<Vec<u8>, ConnectError> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        if Instant::now() >= deadline {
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
    if deadline <= Instant::now() {
        None
    } else {
        Some(deadline - Instant::now())
    }
}

fn map_connect_io_error(error: io::Error) -> ConnectError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => ConnectError::Timeout,
        _ => ConnectError::Failed(error.to_string()),
    }
}

fn parse_pem_certificates(data: &[u8]) -> Result<Vec<CertificateDer<'static>>, io::Error> {
    let text = std::str::from_utf8(data)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HUB_CA_FILE is not UTF-8"))?;
    let mut certs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
        let body_start = start + "-----BEGIN CERTIFICATE-----".len();
        let Some(after_begin) = rest.get(body_start..) else {
            break;
        };
        let Some(end_offset) = after_begin.find("-----END CERTIFICATE-----") else {
            break;
        };
        let Some(body) = after_begin.get(..end_offset) else {
            break;
        };
        let compact: String = body.chars().filter(|ch| !ch.is_whitespace()).collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(compact)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid base64 in HUB_CA_FILE")
            })?;
        certs.push(CertificateDer::from(der));
        let Some(after_end) = after_begin.get(end_offset + "-----END CERTIFICATE-----".len()..)
        else {
            break;
        };
        rest = after_end;
    }
    Ok(certs)
}
