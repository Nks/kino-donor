#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

#[path = "common/no_answer.rs"]
mod no_answer;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use kino_donor::catalog::state::Publish;
use kino_donor::config::{Config, HubRelay};
use kino_donor::hub::http::{Heartbeat, HubClient, HubError};
use kino_donor::hub::pool::{PoolHandle, Supervisor, SupervisorCtx, TunnelHandler};
use kino_donor::hub::tunnel::{
    ConnectError, RefusedCommand, TlsSetup, connect, connect_to_first, connect_with_deadline,
    connect_with_timeouts, load_ca_certificates, public_roots,
};
use kino_donor::shutdown::Stop;
use kino_donor::types::Verdict;
use no_answer::NoAnswer;
use rcgen::DnType;
use rustls::pki_types::{CertificateDer, UnixTime};

const TOKEN: &str = "tok-secret-abc123";

#[derive(Debug, Clone)]
struct Captured {
    head: Vec<u8>,
    body: Vec<u8>,
}

type CapturedList = Arc<Mutex<Vec<Captured>>>;

struct TestCert {
    ca_file: PathBuf,
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    _temp: tempfile::TempDir,
}

fn make_cert() -> TestCert {
    make_cert_for(&["127.0.0.1", "localhost"])
}

fn make_cert_for(names: &[&str]) -> TestCert {
    let temp = tempfile::tempdir().unwrap();
    let names = names
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let certified = rcgen::generate_simple_self_signed(names).unwrap();
    let ca_file = temp.path().join("ca.pem");
    std::fs::write(&ca_file, certified.cert.pem()).unwrap();
    TestCert {
        ca_file,
        cert_der: certified.cert.der().to_vec(),
        key_der: certified.signing_key.serialize_der(),
        _temp: temp,
    }
}

const PUBLIC_ROOT_NAME: [(DnType, &str); 3] = [
    (DnType::CountryName, "US"),
    (DnType::OrganizationName, "Amazon"),
    (DnType::CommonName, "Amazon Root CA 3"),
];

fn make_cert_forged_in_the_name_of_a_public_root() -> TestCert {
    let mut issuer = rcgen::CertificateParams::default();
    issuer.distinguished_name = rcgen::DistinguishedName::new();
    for (kind, value) in PUBLIC_ROOT_NAME {
        issuer.distinguished_name.push(
            kind,
            rcgen::DnValue::PrintableString(value.try_into().unwrap()),
        );
    }
    let issuer = rcgen::Issuer::new(issuer, rcgen::KeyPair::generate().unwrap());
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let temp = tempfile::tempdir().unwrap();
    TestCert {
        ca_file: temp.path().join("unused.pem"),
        cert_der: cert.der().to_vec(),
        key_der: key.serialize_der(),
        _temp: temp,
    }
}

fn make_config(host: &str, port: u16, ca_file: Option<PathBuf>) -> Config {
    make_config_with_scheme(host, port, ca_file, true)
}

fn make_http_config(host: &str, port: u16, ca_file: Option<PathBuf>) -> Config {
    make_config_with_scheme(host, port, ca_file, false)
}

fn make_config_with_scheme(host: &str, port: u16, ca_file: Option<PathBuf>, https: bool) -> Config {
    let scheme = if https { "https" } else { "http" };
    let hub_url = format!("{scheme}://{host}:{port}");
    config_from_parts(&hub_url, TOKEN, ca_file, !https)
}

fn config_from_parts(
    hub_url: &str,
    token: &str,
    ca_file: Option<PathBuf>,
    allow_insecure_http: bool,
) -> Config {
    let ca_file = ca_file.map(|path| path.to_string_lossy().into_owned());
    let (config, warnings) = Config::from_lookup(&|name| match name {
        "HUB_URL" => Some(OsString::from(hub_url)),
        "DONOR_TOKEN" => Some(OsString::from(token)),
        "ALLOW_INSECURE_HTTP" => Some(OsString::from(if allow_insecure_http {
            "true"
        } else {
            "false"
        })),
        "HUB_CA_FILE" => ca_file.clone().map(OsString::from),
        _ => None,
    })
    .unwrap();
    assert!(warnings.is_empty(), "config warnings: {warnings:?}");
    config
}

fn tls_for(cfg: &Config) -> TlsSetup {
    TlsSetup::new(cfg).unwrap()
}

#[allow(deprecated)]
fn server_config(cert: &TestCert) -> Arc<rustls::ServerConfig> {
    Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(
                cert.cert_der.clone(),
            )],
            rustls::pki_types::PrivateKeyDer::from(rustls::pki_types::PrivatePkcs8KeyDer::from(
                cert.key_der.clone(),
            )),
        )
        .unwrap(),
    )
}

fn tls_stream(
    config: &Arc<rustls::ServerConfig>,
    stream: TcpStream,
) -> rustls::StreamOwned<rustls::ServerConnection, TcpStream> {
    let connection = rustls::ServerConnection::new(config.clone()).unwrap();
    rustls::StreamOwned::new(connection, stream)
}

fn read_head(stream: &mut impl Read) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => head.push(byte[0]),
        }
    }
    head
}

fn read_body(stream: &mut impl Read, head: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(head).into_owned();
    let mut length = 0usize;
    let mut chunked = false;
    for line in text.lines() {
        let lowered = line.to_ascii_lowercase();
        if let Some(value) = lowered.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
        if lowered.contains("transfer-encoding:") && lowered.contains("chunked") {
            chunked = true;
        }
    }
    if chunked {
        let mut body = Vec::new();
        loop {
            let mut size_line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            break;
                        }
                        size_line.push(byte[0]);
                    }
                }
            }
            let size_text = String::from_utf8_lossy(&size_line);
            let size =
                usize::from_str_radix(size_text.trim().trim_start_matches('\r'), 16).unwrap_or(0);
            if size == 0 {
                let mut tail = [0u8; 2];
                let _ = stream.read_exact(&mut tail);
                break;
            }
            let mut chunk = vec![0u8; size];
            stream.read_exact(&mut chunk).unwrap();
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            stream.read_exact(&mut crlf).unwrap();
        }
        return body;
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        let mut read = 0usize;
        while read < length {
            match stream.read(&mut body[read..]) {
                Ok(0) | Err(_) => break,
                Ok(count) => read += count,
            }
        }
        body.truncate(read);
    }
    body
}

enum TunnelResponse {
    Upgrade { glued: Vec<u8> },
    Status(u16),
    Oversized,
    Stall,
    TrickleHandshake,
    TrickleCommand,
    StopReading,
}

fn start_tunnel_server(
    cert: &TestCert,
    bind: &str,
    response: TunnelResponse,
) -> (u16, CapturedList) {
    let listener = TcpListener::bind((bind, 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured: CapturedList = Arc::new(Mutex::new(Vec::new()));
    let captured_inner = Arc::clone(&captured);
    let config = server_config(cert);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            if matches!(&response, TunnelResponse::TrickleHandshake) {
                if stream.write_all(&[0x16, 0x03, 0x03, 0x40, 0x00]).is_err() {
                    continue;
                }
                for _ in 0..50 {
                    if stream.write_all(&[0x00]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
            if matches!(&response, TunnelResponse::Stall) {
                std::thread::sleep(Duration::from_secs(30));
                continue;
            }
            if matches!(&response, TunnelResponse::StopReading) {
                let _ = socket2::SockRef::from(&stream).set_recv_buffer_size(4096);
            }
            let mut tls = tls_stream(&config, stream);
            let head = read_head(&mut tls);
            captured_inner.lock().unwrap().push(Captured {
                head,
                body: Vec::new(),
            });
            match &response {
                TunnelResponse::Upgrade { glued } => {
                    let _ = tls.write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
                    );
                    if !glued.is_empty() {
                        let _ = tls.write_all(glued);
                    }
                    let _ = tls.flush();
                    let mut sink = [0u8; 1024];
                    loop {
                        match tls.read(&mut sink) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                }
                TunnelResponse::Status(code) => {
                    let _ = tls.write_all(
                        format!("HTTP/1.1 {code} Test\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                    );
                }
                TunnelResponse::Oversized => {
                    let mut oversized = b"HTTP/1.1 101 Switching Protocols\r\nX-Pad: ".to_vec();
                    oversized.extend(std::iter::repeat_n(b'x', 17_000));
                    oversized.extend_from_slice(b"\r\n\r\n");
                    let _ = tls.write_all(&oversized);
                }
                TunnelResponse::Stall | TunnelResponse::TrickleHandshake => {}
                TunnelResponse::TrickleCommand => {
                    let _ = tls.write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
                    );
                    let _ = tls.flush();
                    for _ in 0..20 {
                        if tls.write_all(b"x").is_err() {
                            break;
                        }
                        let _ = tls.flush();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                TunnelResponse::StopReading => {
                    let _ = tls.write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
                    );
                    let _ = tls.flush();
                    std::thread::sleep(Duration::from_secs(30));
                }
            }
        }
    });
    (port, captured)
}

fn start_plain_tunnel_server() -> (u16, CapturedList) {
    let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured: CapturedList = Arc::new(Mutex::new(Vec::new()));
    let captured_inner = Arc::clone(&captured);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let head = read_head(&mut stream);
            captured_inner.lock().unwrap().push(Captured {
                head,
                body: Vec::new(),
            });
            let _ = stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n{\"op\":\"ping\"}\n",
            );
            let _ = stream.flush();
            let mut sink = [0u8; 1024];
            loop {
                match stream.read(&mut sink) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    });
    (port, captured)
}

fn start_closing_tunnel_server() -> (u16, CapturedList) {
    let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured: CapturedList = Arc::new(Mutex::new(Vec::new()));
    let captured_inner = Arc::clone(&captured);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let head = read_head(&mut stream);
            captured_inner.lock().unwrap().push(Captured {
                head,
                body: Vec::new(),
            });
            let _ = stream.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
            );
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
    (port, captured)
}

fn start_invalid_command_server(input: Vec<u8>) -> (u16, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let reply = Arc::new(Mutex::new(Vec::new()));
    let reply_inner = Arc::clone(&reply);
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        if read_head(&mut stream).is_empty() {
            return;
        }
        let _ = stream.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: vas3k-donor\r\nConnection: Upgrade\r\n\r\n",
        );
        let _ = stream.write_all(&input);
        let _ = stream.flush();
        let mut received = Vec::new();
        let mut byte = [0u8; 1];
        while !received.ends_with(b"\n") {
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => break,
                Ok(_) => received.push(byte[0]),
            }
        }
        *reply_inner.lock().unwrap() = received;
    });
    (port, reply)
}

enum HttpResponse {
    Json {
        paused: bool,
        hub_url: Option<String>,
    },
    Raw(&'static str),
    Status(u16),
    Redirect,
    Transport,
    TrickleHealth,
}

fn start_http_server(cert: &TestCert, response: HttpResponse) -> (u16, CapturedList) {
    start_http_server_on(cert, "127.0.0.1", response)
}

fn start_http_server_on(
    cert: &TestCert,
    bind: &str,
    response: HttpResponse,
) -> (u16, CapturedList) {
    let listener = TcpListener::bind((bind, 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured: CapturedList = Arc::new(Mutex::new(Vec::new()));
    let captured_inner = Arc::clone(&captured);
    let config = server_config(cert);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let mut tls = tls_stream(&config, stream);
            let head = read_head(&mut tls);
            let body = read_body(&mut tls, &head);
            let request_line = String::from_utf8_lossy(&head)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            captured_inner.lock().unwrap().push(Captured { head, body });
            if request_line.contains("/bridge/health") {
                if matches!(&response, HttpResponse::TrickleHealth) {
                    std::thread::sleep(Duration::from_secs(5));
                    if tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\n\r\n",
                        )
                        .is_err()
                    {
                        continue;
                    }
                    for _ in 0..200 {
                        if tls.write_all(b"x").is_err() {
                            break;
                        }
                        let _ = tls.flush();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                } else {
                    let _ = tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}");
                }
            } else {
                match &response {
                    HttpResponse::Json { paused, hub_url } => {
                        let mut text = format!("{{\"paused\":{paused}");
                        if let Some(url) = hub_url {
                            text.push_str(&format!(",\"hub_url\":\"{url}\""));
                        }
                        text.push('}');
                        let _ = tls.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                                text.len()
                            )
                            .as_bytes(),
                        );
                    }
                    HttpResponse::Raw(text) => {
                        let _ = tls.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                                text.len()
                            )
                            .as_bytes(),
                        );
                    }
                    HttpResponse::Status(code) => {
                        let _ = tls.write_all(
                            format!("HTTP/1.1 {code} Test\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                        );
                    }
                    HttpResponse::Redirect => {
                        let _ = tls.write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid/\r\nContent-Length: 0\r\n\r\n",
                        );
                    }
                    HttpResponse::Transport | HttpResponse::TrickleHealth => {}
                }
            }
            let _ = tls.flush();
        }
    });
    (port, captured)
}

#[test]
fn hub_tunnel_handshake_bytes_are_exact() {
    let cert = make_cert();
    let (port, captured) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let tunnel = connect(&cfg, &tls).unwrap();
    drop(tunnel);
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].head,
        format!("GET /bridge/tunnel HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: vas3k-donor\r\nX-Donor-Token: {TOKEN}\r\n\r\n").into_bytes()
    );
}

#[test]
fn hub_tunnel_command_glued_to_response_head() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade {
            glued: b"{\"op\":\"ping\"}\n".to_vec(),
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    assert_eq!(
        tunnel.read_command(Duration::from_secs(5)).unwrap(),
        b"{\"op\":\"ping\"}".to_vec()
    );
}

#[test]
fn hub_tunnel_status_codes_map_to_errors() {
    for (status, expected) in [
        (401u16, ConnectError::Auth(401)),
        (403, ConnectError::Auth(403)),
    ] {
        let cert = make_cert();
        let (port, _captured) =
            start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::Status(status));
        let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
        let tls = tls_for(&cfg);
        assert_eq!(connect(&cfg, &tls).unwrap_err(), expected);
    }
    for status in [302u16, 500] {
        let cert = make_cert();
        let (port, _captured) =
            start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::Status(status));
        let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
        let tls = tls_for(&cfg);
        match connect(&cfg, &tls).unwrap_err() {
            ConnectError::Failed(message) => {
                assert!(message.contains(&status.to_string()), "message: {message}");
                assert!(!message.contains(TOKEN));
            }
            other => panic!("unexpected error for {status}: {other:?}"),
        }
    }
}

#[test]
fn hub_tunnel_refused_token_is_not_offered_to_the_next_address() {
    let cert = make_cert();
    let server = |response| start_tunnel_server(&cert, "127.0.0.1", response);
    let (open, open_requests) = server(TunnelResponse::Upgrade { glued: Vec::new() });
    let dead = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = make_config("127.0.0.1", open, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let connect_to = |ports: [u16; 2]| {
        let addresses = ports.map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let deadline = Instant::now() + Duration::from_secs(10);
        connect_to_first(&cfg, &tls, &addresses, deadline, Duration::from_secs(10)).map(drop)
    };
    for status in [401, 403] {
        let (refusing, refusals) = server(TunnelResponse::Status(status));
        for (number, ports) in [[refusing, open], [refusing, dead], [dead, refusing]]
            .into_iter()
            .enumerate()
        {
            assert_eq!(connect_to(ports), Err(ConnectError::Auth(status)));
            assert_eq!(refusals.lock().unwrap().len(), number + 1);
        }
    }
    assert!(open_requests.lock().unwrap().is_empty());
    let (busy, _) = server(TunnelResponse::Status(503));
    assert_eq!(connect_to([busy, open]), Ok(()));
}

#[test]
fn hub_tunnel_oversized_head_is_failed() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::Oversized);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    assert!(matches!(
        connect(&cfg, &tls).unwrap_err(),
        ConnectError::Failed(_)
    ));
}

#[test]
fn hub_tunnel_connect_stall_times_out() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::Stall);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    assert_eq!(connect(&cfg, &tls).unwrap_err(), ConnectError::Timeout);
}

#[test]
fn hub_tunnel_trickling_handshake_respects_deadline() {
    let cert = make_cert();
    let (port, _captured) =
        start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::TrickleHandshake);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let started = Instant::now();
    let error =
        connect_with_deadline(&cfg, &tls, started + Duration::from_millis(400)).unwrap_err();
    assert_eq!(error, ConnectError::Timeout);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300),
        "elapsed: {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(2), "elapsed: {elapsed:?}");
}

#[test]
fn hub_tunnel_plain_http_uses_socket() {
    let (port, captured) = start_plain_tunnel_server();
    let cfg = make_http_config("127.0.0.1", port, None);
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    assert_eq!(
        tunnel.read_command(Duration::from_secs(5)).unwrap(),
        b"{\"op\":\"ping\"}".to_vec()
    );
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(
        String::from_utf8_lossy(&requests[0].head).contains(TOKEN),
        "request head contains token"
    );
}

#[test]
fn hub_tunnel_trickling_command_respects_deadline() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::TrickleCommand);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let started = Instant::now();
    let error = tunnel.read_command(Duration::from_millis(500)).unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn hub_tunnel_write_timeout_is_260_seconds() {
    let (port, _captured) = start_plain_tunnel_server();
    let cfg = make_http_config("127.0.0.1", port, None);
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let expected = Some(Duration::from_secs(260));
    assert_eq!(tunnel.write_timeout().unwrap(), expected);
    tunnel.read_command(Duration::from_secs(5)).unwrap();
    assert_eq!(tunnel.write_timeout().unwrap(), expected);
    tunnel.write_all(b"x").unwrap();
    assert_eq!(tunnel.write_timeout().unwrap(), expected);
}

#[test]
fn hub_tunnel_stalled_transfer_times_out() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::StopReading);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect_with_timeouts(
        &cfg,
        &tls,
        Instant::now() + Duration::from_secs(5),
        Duration::from_millis(200),
    )
    .unwrap();
    let payload = vec![b'x'; 1024 * 1024];
    let started = Instant::now();
    let mut write_error = None;
    for _ in 0..64 {
        if let Err(error) = tunnel.write_all(&payload) {
            write_error = Some(error);
            break;
        }
    }
    assert!(write_error.is_some());
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn damaged_ca_file_is_rejected() {
    let cert = make_cert();
    let pem = std::fs::read_to_string(&cert.ca_file).unwrap();
    let damaged = pem.replace("-----END CERTIFICATE-----", "");
    let path = cert.ca_file.with_extension("damaged.pem");
    std::fs::write(&path, damaged).unwrap();
    assert!(load_ca_certificates(&path).is_err());
}

#[test]
fn hub_tunnel_read_command_timeout() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let error = tunnel.read_command(Duration::from_millis(200)).unwrap_err();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ));
}

#[test]
fn hub_tunnel_read_command_never_times_out_early() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let timeout = Duration::from_millis(5);
    for _ in 0..100 {
        let started = Instant::now();
        let error = tunnel.read_command(timeout).unwrap_err();
        assert!(started.elapsed() >= timeout);
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }
}

#[test]
fn hub_tunnel_oversized_command_line_is_error() {
    let cert = make_cert();
    let mut glued = vec![b'a'; 9_000];
    glued.push(b'\n');
    let (port, _captured) =
        start_tunnel_server(&cert, "127.0.0.1", TunnelResponse::Upgrade { glued });
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let error = tunnel.read_command(Duration::from_secs(5)).unwrap_err();
    assert_ne!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.get_ref().unwrap().is::<RefusedCommand>());
}

#[test]
fn hub_tunnel_invalid_command_lines_get_invalid_command_reply() {
    let oversized = {
        let mut line = vec![b'a'; 9_000];
        line.push(b'\n');
        line
    };
    for (input, empty) in [(b"\n".to_vec(), true), (oversized, false)] {
        let (port, replies) = start_invalid_command_server(input);
        let cfg = make_http_config("127.0.0.1", port, None);
        let tls = tls_for(&cfg);
        let mut tunnel = connect(&cfg, &tls).unwrap();
        let result = tunnel.read_command(Duration::from_secs(5));
        if empty {
            assert_eq!(result.unwrap(), Vec::<u8>::new());
        } else {
            assert!(result.is_err());
        }
        drop(tunnel);
        let deadline = Instant::now() + Duration::from_secs(2);
        let reply = loop {
            let current = replies.lock().unwrap().clone();
            if !current.is_empty() || Instant::now() >= deadline {
                break current;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            reply,
            b"{\"ok\": false, \"error\": \"invalid_command\"}\n".to_vec()
        );
    }
}

#[test]
fn hub_tunnel_wrong_hostname_is_refused() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &cert,
        "0.0.0.0",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.2", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    assert!(matches!(
        connect(&cfg, &tls).unwrap_err(),
        ConnectError::Failed(_)
    ));
}

#[test]
fn hub_tunnel_untrusted_certificate_is_refused() {
    let server_cert = make_cert();
    let other_cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &server_cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.1", port, Some(other_cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    assert!(matches!(
        connect(&cfg, &tls).unwrap_err(),
        ConnectError::Failed(_)
    ));
}

#[test]
fn hub_http_untrusted_certificate_is_refused() {
    let server_cert = make_cert();
    let other_cert = make_cert();
    let (port, _captured) = start_http_server(
        &server_cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(other_cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let error = client.heartbeat(&Heartbeat::default(), None).unwrap_err();
    assert!(matches!(error, HubError::Transport(_)));
    assert!(!format!("{error}").contains(TOKEN));
}

fn certificates_refused_by_the_public_roots() -> [(TestCert, &'static str); 2] {
    [
        (make_cert(), "UnknownIssuer"),
        (
            make_cert_forged_in_the_name_of_a_public_root(),
            "BadSignature",
        ),
    ]
}

fn assert_refused_without_ca_file(
    request: impl Fn(&HubClient) -> HubError,
    cert: &TestCert,
    reason: &str,
) {
    let (port, captured) = start_http_server(
        cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, None);
    let error = request(&HubClient::new(&cfg, &tls_for(&cfg)));
    let (HubError::Transport(message) | HubError::NotOffered(message)) = error else {
        panic!("not a transport error: {error:?}");
    };
    assert!(message.contains(reason), "{message}");
    assert!(
        captured
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.head.is_empty())
    );
}

#[test]
#[allow(deprecated)]
fn public_roots_accept_a_real_chain() {
    let leaf = CertificateDer::from(&include_bytes!("data/public-chain/leaf.der")[..]);
    let intermediate =
        CertificateDer::from(&include_bytes!("data/public-chain/intermediate.der")[..]);
    let valid_at = UnixTime::since_unix_epoch(Duration::from_secs(1_493_668_479));
    let algorithms = rustls::crypto::ring::default_provider().signature_verification_algorithms;
    let verify = |roots: &rustls::RootCertStore| {
        rustls::client::verify_server_cert_signed_by_trust_anchor(
            &rustls::server::ParsedCertificate::try_from(&leaf).unwrap(),
            roots,
            std::slice::from_ref(&intermediate),
            valid_at,
            algorithms.all,
        )
    };
    let roots = public_roots();
    assert!(roots.len() > 100, "only {} public roots", roots.len());
    verify(&roots).unwrap();
    assert!(verify(&rustls::RootCertStore::empty()).is_err());
}

#[test]
fn hub_health_without_ca_file_checks_against_the_public_roots() {
    for (cert, reason) in certificates_refused_by_the_public_roots() {
        assert_refused_without_ca_file(|client| client.rtt_ms().unwrap_err(), &cert, reason);
    }
}

#[test]
fn hub_heartbeat_without_ca_file_checks_against_the_public_roots() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("publish.v1.json");
    std::fs::write(&path, b"[]").unwrap();
    let publish = Publish {
        path,
        len: 2,
        sha256: "abc".to_owned(),
        items: 0,
    };
    for (cert, reason) in certificates_refused_by_the_public_roots() {
        assert_refused_without_ca_file(
            |client| {
                client
                    .heartbeat(&Heartbeat::default(), Some(&publish))
                    .unwrap_err()
            },
            &cert,
            reason,
        );
    }
}

#[test]
fn hub_tunnel_without_ca_file_checks_against_the_public_roots() {
    for (cert, reason) in certificates_refused_by_the_public_roots() {
        let (port, captured) = start_tunnel_server(
            &cert,
            "127.0.0.1",
            TunnelResponse::Upgrade { glued: Vec::new() },
        );
        let cfg = make_config("127.0.0.1", port, None);
        let error = connect(&cfg, &tls_for(&cfg)).unwrap_err();
        let ConnectError::Failed(message) = error else {
            panic!("not a failed connect: {error:?}");
        };
        assert!(message.contains(reason), "{message}");
        assert!(
            captured
                .lock()
                .unwrap()
                .iter()
                .all(|request| request.head.is_empty())
        );
    }
}

#[test]
fn hub_http_wrong_hostname_is_refused() {
    let cert = make_cert();
    let (port, _captured) = start_http_server_on(
        &cert,
        "0.0.0.0",
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.2", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let error = client.heartbeat(&Heartbeat::default(), None).unwrap_err();
    assert!(matches!(error, HubError::Transport(_)));
    assert!(!format!("{error}").contains(TOKEN));
}

#[test]
fn hub_tunnel_closer_shuts_down_socket_from_another_thread() {
    let cert = make_cert();
    let (port, _captured) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let mut tunnel = connect(&cfg, &tls).unwrap();
    let closer = tunnel.closer();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        closer.close();
    });
    let started = Instant::now();
    let result = tunnel.read_command(Duration::from_secs(10));
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    handle.join().unwrap();
}

#[test]
fn hub_heartbeat_body_matches_publish_file() {
    let cert = make_cert();
    let (port, captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: true,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let temp = tempfile::tempdir().unwrap();
    let publish_path = temp.path().join("publish.v1.json");
    let publish_bytes = br#"[{"kind":"movies","path":"a.mkv","size":42}]"#.to_vec();
    std::fs::write(&publish_path, &publish_bytes).unwrap();
    let publish = Publish {
        path: publish_path,
        len: publish_bytes.len() as u64,
        sha256: "abc".to_owned(),
        items: 1,
    };
    let reply = client
        .heartbeat(
            &Heartbeat {
                pledged_mbps: 300.0,
                rtt_ms: 12.3,
                scanning: false,
                observed_mbps: Some(250.0),
            },
            Some(&publish),
        )
        .unwrap();
    assert!(reply.paused);
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let head = String::from_utf8_lossy(&requests[0].head).into_owned();
    assert!(
        head.starts_with("POST /bridge/api/heartbeat HTTP/1.1"),
        "{head}"
    );
    assert!(head.contains(&format!("x-donor-token: {TOKEN}")), "{head}");
    assert!(head.contains("user-agent: Vas3kDonor/1.2"), "{head}");
    assert!(head.contains("content-type: application/json"), "{head}");
    assert!(
        head.contains(&format!("content-length: {}", requests[0].body.len())),
        "{head}"
    );
    assert!(!head.contains("transfer-encoding"), "{head}");
    let parsed: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        parsed["agent_version"],
        concat!(env!("CARGO_PKG_VERSION"), "-rust")
    );
    assert_eq!(parsed["measured_mbps"], 300.0);
    assert_eq!(parsed["pledged_mbps"], 300.0);
    assert_eq!(parsed["rtt_ms"], 12.3);
    assert_eq!(parsed["scanning"], false);
    assert_eq!(parsed["observed_mbps"], 250.0);
    assert_eq!(parsed["sidecars_only"], true);
    assert_eq!(
        parsed["items"],
        serde_json::from_slice::<serde_json::Value>(&publish_bytes).unwrap()
    );
    drop(requests);
    let reply = client
        .heartbeat(
            &Heartbeat {
                pledged_mbps: 300.0,
                rtt_ms: 12.3,
                scanning: true,
                observed_mbps: None,
            },
            None,
        )
        .unwrap();
    assert!(reply.paused);
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let parsed: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(parsed.get("items").is_none());
    assert_eq!(parsed["scanning"], true);
    assert_eq!(parsed["sidecars_only"], true);
}

#[test]
fn hub_heartbeat_paused_counts_by_truth_value() {
    let cert = make_cert();
    for (body, expected) in [
        (r#"{"paused":true}"#, true),
        (r#"{"paused":1}"#, true),
        (r#"{"paused":0.5}"#, true),
        (r#"{"paused":"true"}"#, true),
        (r#"{"paused":"false"}"#, true),
        (r#"{"paused":[0]}"#, true),
        (r#"{"paused":{"a":1}}"#, true),
        (r#"{"paused":false}"#, false),
        (r#"{"paused":0}"#, false),
        (r#"{"paused":0.0}"#, false),
        (r#"{"paused":""}"#, false),
        (r#"{"paused":null}"#, false),
        (r#"{"paused":[]}"#, false),
        (r#"{"paused":{}}"#, false),
        ("{}", false),
        ("[]", false),
        ("not json", false),
    ] {
        let (port, _captured) = start_http_server(&cert, HttpResponse::Raw(body));
        let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
        let tls = tls_for(&cfg);
        let client = HubClient::new(&cfg, &tls);
        let reply = client.heartbeat(&Heartbeat::default(), None).unwrap();
        assert_eq!(reply.paused, expected, "body: {body}");
    }
}

fn start_plain_heartbeat_server(status: u16, body: &'static str) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let head = read_head(&mut stream);
            let _ = read_body(&mut stream, &head);
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    port
}

fn own_info_lines() -> Vec<String> {
    THREAD_LOGS.with_borrow(|logs| {
        logs.iter()
            .filter(|entry| entry.starts_with("INFO"))
            .cloned()
            .collect()
    })
}

#[test]
fn hub_switch_moves_every_client_to_the_built_in_address() {
    install_capture_logger();
    let port = start_plain_heartbeat_server(200, r#"{"hub_url":"https://kino.vas3k.cloud/"}"#);
    let cfg = make_http_config("127.0.0.1", port, None);
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let tunnel_view = cfg.hub.clone();
    client.heartbeat(&Heartbeat::default(), None).unwrap();
    for hub in [&cfg.hub, &tunnel_view] {
        assert!(hub.https);
        assert_eq!(hub.host, "kino.vas3k.cloud");
        assert_eq!(hub.port, 443);
        assert_eq!(hub.base, "https://kino.vas3k.cloud");
    }
    assert!(format!("{client:?}").contains("https://kino.vas3k.cloud"));
    assert_eq!(
        own_info_lines(),
        ["INFO Switching HUB_URL -> https://kino.vas3k.cloud"]
    );
    assert!(!cfg.hub.switch_to_built_in());
}

#[test]
fn hub_switch_ignores_every_other_reply() {
    for (status, body) in [
        (200, r#"{"hub_url":"http://kino.vas3k.cloud"}"#),
        (200, r#"{"hub_url":"https://kino.vas3k.cloud.example"}"#),
        (200, r#"{"hub_url":"https://kino.vas3k.cloud:8443"}"#),
        (200, r#"{"hub_url":"https://KINO.vas3k.cloud"}"#),
        (200, r#"{"hub_url":"https://kino.vas3k.cloud/x"}"#),
        (200, r#"{"hub_url":" https://kino.vas3k.cloud"}"#),
        (200, r#"{"hub_url":["https://kino.vas3k.cloud"]}"#),
        (200, r#"{"hub_url":null}"#),
        (500, r#"{"hub_url":"https://kino.vas3k.cloud"}"#),
        (302, r#"{"hub_url":"https://kino.vas3k.cloud"}"#),
        (401, r#"{"hub_url":"https://kino.vas3k.cloud"}"#),
    ] {
        let port = start_plain_heartbeat_server(status, body);
        let cfg = make_http_config("127.0.0.1", port, None);
        let tls = tls_for(&cfg);
        let client = HubClient::new(&cfg, &tls);
        let _ = client.heartbeat(&Heartbeat::default(), None);
        assert!(!cfg.hub.https, "switched on {status} {body}");
        assert_eq!(cfg.hub.host, "127.0.0.1");
        assert_eq!(cfg.hub.port, port);
    }
}

#[test]
fn hub_switch_is_refused_once_when_the_certificates_are_replaced() {
    install_capture_logger();
    let cert = make_cert();
    let port = start_plain_heartbeat_server(200, r#"{"hub_url":"https://kino.vas3k.cloud"}"#);
    let cfg = make_http_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    for _ in 0..3 {
        client.heartbeat(&Heartbeat::default(), None).unwrap();
    }
    assert_eq!(cfg.hub.host, "127.0.0.1");
    assert_eq!(cfg.hub.port, port);
    assert!(!cfg.hub.https);
    assert_eq!(
        own_info_lines(),
        ["INFO Not switching HUB_URL -> https://kino.vas3k.cloud: HUB_CA_FILE is set"]
    );
}

fn relayed(mut cfg: Config, port: u16) -> Config {
    cfg.hub_relay = Some(HubRelay {
        host: "127.0.0.1".to_owned(),
        port,
    });
    cfg
}

#[test]
fn hub_relay_carries_both_kinds_of_connection_in_the_name_of_the_hub() {
    let cert = make_cert_for(&["hub.invalid"]);
    let (port, tunnels) = start_tunnel_server(
        &cert,
        "127.0.0.1",
        TunnelResponse::Upgrade { glued: Vec::new() },
    );
    let cfg = relayed(
        make_config("hub.invalid", 4443, Some(cert.ca_file.clone())),
        port,
    );
    connect(&cfg, &tls_for(&cfg)).unwrap();
    let head = String::from_utf8(tunnels.lock().unwrap()[0].head.clone()).unwrap();
    assert!(head.contains("\r\nHost: hub.invalid\r\n"), "{head}");

    let (port, requests) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = relayed(cfg, port);
    let client = HubClient::new(&cfg, &tls_for(&cfg));
    client.heartbeat(&Heartbeat::default(), None).unwrap();
    client.rtt_ms().unwrap();
    for request in requests.lock().unwrap().iter() {
        let head = String::from_utf8(request.head.clone()).unwrap();
        assert!(
            head.to_ascii_lowercase()
                .contains("\r\nhost: hub.invalid:4443\r\n"),
            "{head}"
        );
    }
}

#[test]
fn hub_relay_with_a_certificate_for_its_own_name_is_refused() {
    let cert = make_cert();
    let (port, _) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = relayed(
        make_config("hub.invalid", 4443, Some(cert.ca_file.clone())),
        port,
    );
    let tls = tls_for(&cfg);
    let error = connect(&cfg, &tls).unwrap_err().to_string();
    assert!(error.contains("certificate"), "{error}");
    let error = HubClient::new(&cfg, &tls)
        .heartbeat(&Heartbeat::default(), None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("certificate"), "{error}");
}

#[test]
fn hub_switch_is_ignored_with_a_relay() {
    let port = start_plain_heartbeat_server(200, r#"{"hub_url":"https://kino.vas3k.cloud"}"#);
    let cfg = relayed(make_http_config("hub.invalid", 80, None), port);
    let client = HubClient::new(&cfg, &tls_for(&cfg));
    client.heartbeat(&Heartbeat::default(), None).unwrap();
    assert_eq!(cfg.hub.host, "hub.invalid");
}

#[test]
fn hub_heartbeat_rejects_publish_length_mismatch() {
    let cert = make_cert();
    let (port, captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let temp = tempfile::tempdir().unwrap();
    let publish_path = temp.path().join("publish.v1.json");
    let publish_bytes = b"[]".to_vec();
    std::fs::write(&publish_path, &publish_bytes).unwrap();
    let publish = Publish {
        path: publish_path,
        len: publish_bytes.len() as u64 + 1,
        sha256: "abc".to_owned(),
        items: 0,
    };
    let error = client
        .heartbeat(&Heartbeat::default(), Some(&publish))
        .unwrap_err();
    assert!(matches!(error, HubError::PublishChanged));
    assert!(captured.lock().unwrap().is_empty());
}

#[test]
fn hub_heartbeat_tells_whether_the_publish_file_was_offered() {
    let cert = make_cert();
    let (port, captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let temp = tempfile::tempdir().unwrap();
    let missing = Publish {
        path: temp.path().join("missing-publish.json"),
        len: 0,
        sha256: "abc".to_owned(),
        items: 0,
    };
    let error = client
        .heartbeat(&Heartbeat::default(), Some(&missing))
        .unwrap_err();
    assert!(matches!(error, HubError::NotOffered(_)), "{error:?}");
    assert!(captured.lock().unwrap().is_empty());

    let path = temp.path().join("publish.json");
    std::fs::write(&path, b"[]").unwrap();
    let publish = Publish {
        path,
        len: 2,
        ..missing
    };
    let offer_to = |port| {
        let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
        HubClient::new(&cfg, &tls_for(&cfg))
            .heartbeat(&Heartbeat::default(), Some(&publish))
            .unwrap_err()
    };
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    let closing = std::thread::spawn(move || drop(closed.accept().unwrap()));
    let error = offer_to(port);
    assert!(matches!(error, HubError::NotOffered(_)), "{error:?}");
    closing.join().unwrap();
    let error = offer_to(port);
    assert!(matches!(error, HubError::NotOffered(_)), "{error:?}");
    let (silent, _captured) = start_http_server(&cert, HttpResponse::Transport);
    let error = offer_to(silent);
    assert!(matches!(error, HubError::Transport(_)), "{error:?}");
}

#[test]
fn hub_catalog_upload_ends_when_it_is_interrupted() {
    let cert = make_cert();
    let (port, captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("publish.json");
    let length = 32 * 1024 * 1024;
    std::fs::File::create(&path)
        .unwrap()
        .set_len(length)
        .unwrap();
    let publish = Publish {
        path,
        len: length,
        sha256: "abc".to_owned(),
        items: 0,
    };
    let left = AtomicUsize::new(4);
    let client = HubClient::new(&cfg, &tls_for(&cfg)).interrupted_by(Arc::new(move || {
        left.try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .is_err()
    }));
    let error = client
        .heartbeat(&Heartbeat::default(), Some(&publish))
        .unwrap_err();
    assert!(
        matches!(&error, HubError::NotOffered(message) if message.contains("stop or a pause")),
        "{error}"
    );
    client.heartbeat(&Heartbeat::default(), None).unwrap();
    let requests = captured.lock().unwrap();
    let sent = requests[0].body.len();
    assert!(sent > 0 && sent < 1024 * 1024, "sent {sent} bytes");
}

#[test]
fn hub_rtt_uses_health_endpoint() {
    let cert = make_cert();
    let (port, captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: None,
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let rtt = client.rtt_ms().unwrap();
    assert!(rtt > 0.0);
    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let head = String::from_utf8_lossy(&requests[0].head).into_owned();
    assert!(head.starts_with("GET /bridge/health HTTP/1.1"), "{head}");
    assert!(head.contains("user-agent: Vas3kDonor/1.2"), "{head}");
}

#[test]
fn hub_health_request_has_global_deadline() {
    let cert = make_cert();
    let (port, _captured) = start_http_server(&cert, HttpResponse::TrickleHealth);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let started = Instant::now();
    let error = client.rtt_ms().unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(error, HubError::Transport(_)));
    assert!(elapsed >= Duration::from_secs(7), "elapsed: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(11), "elapsed: {elapsed:?}");
}

#[test]
fn hub_http_status_and_redirect_are_errors() {
    for (response, expected) in [
        (HttpResponse::Status(401), HubError::Auth(401)),
        (HttpResponse::Status(403), HubError::Auth(403)),
        (HttpResponse::Status(500), HubError::Status(500)),
        (HttpResponse::Redirect, HubError::Status(302)),
    ] {
        let cert = make_cert();
        let (port, _captured) = start_http_server(&cert, response);
        let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
        let tls = tls_for(&cfg);
        let client = HubClient::new(&cfg, &tls);
        let error = client
            .heartbeat(
                &Heartbeat {
                    pledged_mbps: 300.0,
                    rtt_ms: 20.0,
                    scanning: false,
                    observed_mbps: None,
                },
                None,
            )
            .unwrap_err();
        assert_eq!(error, expected);
        assert!(!format!("{error:?}").contains(TOKEN));
        assert!(!format!("{error}").contains(TOKEN));
    }
}

struct CaptureLogger;

static CAPTURED_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

thread_local! {
    static THREAD_LOGS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Debug
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = format!("{} {}", record.level(), record.args());
        THREAD_LOGS.with_borrow_mut(|logs| logs.push(line.clone()));
        if let Ok(mut guard) = CAPTURED_LOGS.lock() {
            guard.push(line);
        }
    }

    fn flush(&self) {}
}

fn install_capture_logger() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        static LOGGER: CaptureLogger = CaptureLogger;
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Debug);
    });
}

struct RunningPool {
    handle: PoolHandle,
    stop: Stop,
}

impl Drop for RunningPool {
    fn drop(&mut self) {
        self.stop.request();
        self.handle.notify();
        let _ = self.handle.wait_stopped(Duration::from_secs(5));
    }
}

fn start_closing_pool() -> (RunningPool, CapturedList) {
    let (port, captured) = start_closing_tunnel_server();
    let mut config = make_http_config("127.0.0.1", port, None);
    config.pool_size = 1;
    config.pool_backoff_base = Duration::from_millis(100);
    config.pool_backoff_max = Duration::from_secs(1);
    let tls = tls_for(&config);
    let stop = Stop::new();
    let handler: TunnelHandler = Arc::new(|_, _, judge| judge(Verdict::Accepted));
    let handle = Supervisor::run(SupervisorCtx::new(
        Arc::new(config),
        tls,
        stop.clone(),
        Arc::new(|| true),
        Arc::new(|| false),
        handler,
    ));
    (RunningPool { handle, stop }, captured)
}

#[test]
fn hub_short_lived_failures_are_logged_once_per_series() {
    install_capture_logger();
    CAPTURED_LOGS.lock().unwrap().clear();
    let (_pool, captured) = start_closing_pool();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && captured.lock().unwrap().len() < 10 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(captured.lock().unwrap().len() >= 10);
    std::thread::sleep(Duration::from_millis(200));
    let logs = CAPTURED_LOGS.lock().unwrap();
    let warnings = logs
        .iter()
        .filter(|entry| {
            entry.starts_with("WARN") && entry.contains("hub tunnel ended before a command")
        })
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "logs: {logs:?}");
    assert!(warnings[0].contains("(count: 1)"));
    assert!(
        !logs
            .iter()
            .any(|entry| entry.contains("connected after recovery"))
    );
}

#[test]
fn hub_token_never_appears_in_errors_or_logs() {
    install_capture_logger();
    let cert = make_cert();
    let (port, _captured) = start_http_server(&cert, HttpResponse::Status(401));
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let error = client
        .heartbeat(
            &Heartbeat {
                pledged_mbps: 300.0,
                rtt_ms: 20.0,
                scanning: false,
                observed_mbps: None,
            },
            None,
        )
        .unwrap_err();
    assert!(!format!("{error:?}").contains(TOKEN));
    assert!(!format!("{error}").contains(TOKEN));

    let cert = make_cert();
    let (port, _captured) = start_http_server(
        &cert,
        HttpResponse::Json {
            paused: false,
            hub_url: Some(TOKEN.to_owned()),
        },
    );
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    client
        .heartbeat(
            &Heartbeat {
                pledged_mbps: 300.0,
                rtt_ms: 20.0,
                scanning: false,
                observed_mbps: None,
            },
            None,
        )
        .unwrap();

    let cert = make_cert();
    let (port, _captured) = start_http_server(&cert, HttpResponse::Transport);
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let tls = tls_for(&cfg);
    let client = HubClient::new(&cfg, &tls);
    let error = client.heartbeat(&Heartbeat::default(), None).unwrap_err();
    assert!(matches!(error, HubError::Transport(_)));
    assert!(!format!("{error:?}").contains(TOKEN));
    assert!(!format!("{error}").contains(TOKEN));

    let logs = CAPTURED_LOGS.lock().unwrap();
    for entry in logs.iter() {
        assert!(!entry.contains(TOKEN), "log entry contains token: {entry}");
    }
}

#[test]
fn hub_that_puts_the_token_into_its_certificate_does_not_get_it_into_an_error() {
    let cert = make_cert_for(&[TOKEN]);
    let (port, _captured) = start_http_server(&cert, HttpResponse::Status(401));
    let cfg = make_config("127.0.0.1", port, Some(cert.ca_file.clone()));
    let client = HubClient::new(&cfg, &tls_for(&cfg));
    let heartbeat = client.heartbeat(&Heartbeat::default(), None).unwrap_err();
    let health = client.rtt_ms().unwrap_err();
    for error in [heartbeat.to_string(), health.to_string()] {
        assert!(error.contains("[redacted]"), "{error}");
        assert!(!error.contains(TOKEN), "{error}");
    }
}

fn start_slow_server(head: &'static str, chunk: Vec<u8>, pause: Duration) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0u16)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let chunk = chunk.clone();
            std::thread::spawn(move || {
                let request = read_head(&mut stream);
                let _ = read_body(&mut stream, &request);
                let _ = stream.write_all(head.as_bytes());
                while stream.write_all(&chunk).is_ok() {
                    std::thread::sleep(pause);
                }
            });
        }
    });
    port
}

fn asked_in_the_background<T: Send + 'static>(
    port: u16,
    ask: impl FnOnce(&HubClient) -> T + Send + 'static,
) -> std::sync::mpsc::Receiver<(T, Duration)> {
    let (answer, answers) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let cfg = make_http_config("127.0.0.1", port, None);
        let client = HubClient::new(&cfg, &tls_for(&cfg));
        let started = Instant::now();
        let result = ask(&client);
        let _ = answer.send((result, started.elapsed()));
    });
    answers
}

#[test]
fn hub_reply_of_any_size_is_read_up_to_64_kib_only() {
    const ENDLESS: &str = "HTTP/1.1 200 OK\r\nContent-Length: 10000000000\r\n\r\n";
    let too_much = || {
        let mut body = br#"{"paused":true}"#.to_vec();
        body.resize(64 * 1024 + 1, b' ');
        start_slow_server(ENDLESS, body, Duration::from_secs(60))
    };
    let heartbeat = asked_in_the_background(too_much(), |client| {
        client.heartbeat(&Heartbeat::default(), None).map(drop)
    });
    let health = asked_in_the_background(too_much(), |client| client.rtt_ms().map(drop));
    for answers in [heartbeat, health] {
        let (result, took) = answers.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(
            result,
            Err(HubError::Transport(
                "hub response body too large".to_owned()
            )),
            "{took:?}"
        );
    }
    let paused = r#"{"paused":true}"#.to_owned();
    let largest = paused.clone() + &" ".repeat(64 * 1024 - paused.len());
    let port = start_plain_heartbeat_server(200, largest.leak());
    let fits =
        asked_in_the_background(port, |client| client.heartbeat(&Heartbeat::default(), None));
    let (result, _) = fits.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(result.unwrap().paused);
}

#[test]
fn hub_that_never_finishes_a_heartbeat_reply_is_left_after_20_seconds() {
    let waits = [
        "",
        "HTTP/1.1 200 OK\r\nX-Slow: ",
        "HTTP/1.1 200 OK\r\nContent-Length: 60000\r\n\r\n",
    ]
    .map(|head| {
        let chunk = if head.is_empty() { "" } else { " " };
        let port = start_slow_server(head, chunk.into(), Duration::from_millis(500));
        let beat = |client: &HubClient| client.heartbeat(&Heartbeat::default(), None).map(drop);
        (head, asked_in_the_background(port, beat))
    });
    for (head, answers) in waits {
        let (result, took) = answers
            .recv_timeout(Duration::from_secs(45))
            .unwrap_or_else(|_| panic!("still waiting after {head:?}"));
        assert!(matches!(result, Err(HubError::Transport(_))), "{head:?}");
        assert!(took >= Duration::from_secs(19), "{head:?}: {took:?}");
    }
}

#[test]
fn hub_that_does_not_take_a_connection_is_left_after_15_seconds() {
    let hub = NoAnswer::start();
    let beat = |client: &HubClient| client.heartbeat(&Heartbeat::default(), None).map(drop);
    let answers = asked_in_the_background(hub.port, beat);
    let (result, took) = answers.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(matches!(result, Err(HubError::Transport(_))), "{result:?}");
    assert!(took >= Duration::from_secs(14), "{took:?}");
}

#[test]
fn hub_that_does_not_read_the_catalog_is_left() {
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let catalog = tempfile::NamedTempFile::new().unwrap();
    let publish = Publish {
        path: catalog.path().to_owned(),
        len: 256 * 1024 * 1024,
        sha256: "abc".to_owned(),
        items: 0,
    };
    catalog.as_file().set_len(publish.len).unwrap();
    let cfg = make_http_config("127.0.0.1", hub.local_addr().unwrap().port(), None);
    let write_timeout = Duration::from_secs(1);
    let client = HubClient::with_write_timeout(&cfg, &tls_for(&cfg), write_timeout);
    let (answer, answers) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let result = client.heartbeat(&Heartbeat::default(), Some(&publish));
        let _ = answer.send((result, started.elapsed()));
    });
    let (result, took) = answers.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(matches!(result, Err(HubError::Transport(_))), "{result:?}");
    assert!(took >= write_timeout, "{took:?}");
}
