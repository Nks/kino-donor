use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::{Errno, retry_on_intr};
use rustix::pipe::{PipeFlags, SpliceFlags, pipe_with, splice};
use socket2::SockRef;

use crate::cli::owner_config;
use crate::config::HubUrl;
use crate::hub::tunnel::{KEEPALIVE, connect_share, open_socket};
use crate::landlock::{self, Policy};
use crate::logging;
use crate::run;
use crate::serve::permits::Permits;
use crate::shutdown::{Stop, install_signal_handlers};

const CHUNK: usize = 64 * 1024;
const BUFFER: u32 = 128 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
const LOG_GAP: Duration = Duration::from_secs(60);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub connections: usize,
    pub first_byte: Duration,
    pub connect: Duration,
    pub stuck: Duration,
}

impl Limits {
    pub const DEFAULT: Self = Self {
        connections: 64,
        first_byte: Duration::from_secs(15),
        connect: Duration::from_secs(15),
        stuck: Duration::from_secs(300),
    };
}

struct Relay {
    host: String,
    port: u16,
    limits: Limits,
    full: LogGap,
    unreachable: LogGap,
}

pub fn relay() -> ExitCode {
    if run::refuses_root() {
        eprintln!("{}", run::ROOT_REFUSED);
        return ExitCode::from(1);
    }
    let config = match owner_config() {
        Ok(config) => config,
        Err(code) => return code,
    };
    logging::init(&config);
    let hub: &HubUrl = &config.hub;
    let listener = match listen(hub.port) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("relay: cannot listen on port {}: {error}", hub.port);
            return ExitCode::from(1);
        }
    };
    match landlock::enforce(&policy(hub.port), config.landlock) {
        Ok(enforced) => log::info!("{enforced}"),
        Err(error) => {
            eprintln!("relay: could not enforce landlock: {error}");
            return ExitCode::from(1);
        }
    }
    let stop = Stop::new();
    let (host, port) = (hub.host.clone(), hub.port);
    let started = install_signal_handlers(&stop).and_then(|()| {
        thread::Builder::new()
            .name("relay-accept".to_owned())
            .spawn(move || serve(&listener, host, port, Limits::DEFAULT))
    });
    if let Err(error) = started {
        eprintln!("relay: cannot start: {error}");
        return ExitCode::from(1);
    }
    log::info!(
        "Relay {} passes connections on port {} to {}",
        env!("CARGO_PKG_VERSION"),
        hub.port,
        hub.host
    );
    while !stop.wait(Duration::from_secs(3600)) {}
    log::info!("Relay stopped cleanly");
    ExitCode::SUCCESS
}

fn policy(port: u16) -> Policy {
    Policy {
        read: ["/etc/resolv.conf", "/etc/hosts"]
            .map(PathBuf::from)
            .to_vec(),
        connect_ports: vec![port, 53],
        ..Policy::default()
    }
}

pub fn healthcheck() -> ExitCode {
    let port = match owner_config() {
        Ok(config) => config.hub.port,
        Err(code) => return code,
    };
    match answers(port) {
        Ok(()) => {
            println!("healthcheck: ok");
            ExitCode::SUCCESS
        }
        Err(error) => {
            println!("healthcheck: {error}");
            ExitCode::from(1)
        }
    }
}

fn answers(port: u16) -> io::Result<()> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut relay = TcpStream::connect_timeout(&address, HEALTH_TIMEOUT)?;
    let _ = relay.shutdown(Shutdown::Write);
    relay.set_read_timeout(Some(HEALTH_TIMEOUT))?;
    relay.read(&mut [0]).map(drop)
}

fn listen(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv6Addr::UNSPECIFIED, port))
        .or_else(|_| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)))
}

pub fn serve(listener: &TcpListener, host: String, port: u16, limits: Limits) {
    let relay = Arc::new(Relay {
        host,
        port,
        limits,
        full: LogGap::default(),
        unreachable: LogGap::default(),
    });
    let permits = Permits::new(limits.connections);
    loop {
        let Ok((client, _)) = listener.accept() else {
            thread::sleep(ACCEPT_RETRY);
            continue;
        };
        let started = permits.acquire(Duration::ZERO).is_some_and(|permit| {
            let relay = Arc::clone(&relay);
            thread::Builder::new()
                .spawn(move || {
                    let _ = relay.pass(&client);
                    drop(client);
                    drop(permit);
                })
                .is_ok()
        });
        if !started && relay.full.is_over() {
            log::warn!(
                "Relay is full: refused a connection beyond {}",
                limits.connections
            );
        }
    }
}

impl Relay {
    fn pass(&self, client: &TcpStream) -> io::Result<()> {
        client.set_nodelay(true)?;
        self.limit(client)?;
        client.set_read_timeout(Some(self.limits.first_byte))?;
        if client.peek(&mut [0])? == 0 {
            return Ok(());
        }
        let hub = match self.connect() {
            Ok(hub) => hub,
            Err(error) => {
                if self.unreachable.is_over() {
                    log::warn!("Relay cannot reach {}: {error}", self.host);
                }
                return Err(error);
            }
        };
        self.limit(&hub)?;
        for side in [client, &hub] {
            side.set_read_timeout(Some(self.limits.stuck / 10))?;
        }
        let one_ended = OnceLock::new();
        thread::scope(|scope| {
            thread::Builder::new().spawn_scoped(scope, || self.pump(&hub, client, &one_ended))?;
            self.pump(client, &hub, &one_ended);
            Ok(())
        })
    }

    fn limit(&self, stream: &TcpStream) -> io::Result<()> {
        let socket = SockRef::from(stream);
        socket.set_recv_buffer_size(BUFFER as usize)?;
        socket.set_tcp_notsent_lowat(BUFFER)?;
        socket.set_keepalive(true)?;
        socket.set_tcp_keepalive(&KEEPALIVE)?;
        socket.set_write_timeout(Some(self.limits.stuck / 10))
    }

    fn pump(&self, from: &TcpStream, to: &TcpStream, one_ended: &OnceLock<Instant>) {
        if copy(from, to, self.limits.stuck, one_ended).is_ok() {
            let _ = one_ended.set(Instant::now());
            let _ = to.shutdown(Shutdown::Write);
            let _ = SockRef::from(to).set_tcp_user_timeout(Some(self.limits.stuck));
        } else {
            let _ = from.shutdown(Shutdown::Both);
            let _ = to.shutdown(Shutdown::Both);
        }
    }

    fn connect(&self) -> io::Result<TcpStream> {
        let started = Instant::now();
        let addresses = (self.host.as_str(), self.port)
            .to_socket_addrs()?
            .collect::<Vec<_>>();
        let mut last_error = io::Error::other("the name has no address");
        for (tried, address) in addresses.iter().enumerate() {
            let left = self.limits.connect.saturating_sub(started.elapsed());
            let share = connect_share(left, addresses.len().saturating_sub(tried));
            match open_socket(*address, share) {
                Ok(hub) => return Ok(hub),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }
}

fn copy(
    from: &TcpStream,
    to: &TcpStream,
    stuck: Duration,
    one_ended: &OnceLock<Instant>,
) -> rustix::io::Result<()> {
    let (output, input) = pipe_with(PipeFlags::CLOEXEC)?;
    let mut moved = Instant::now();
    loop {
        let mut left =
            match retry_on_intr(|| splice(from, None, &input, None, CHUNK, SpliceFlags::MOVE)) {
                Ok(0) => return Ok(()),
                Ok(taken) => taken,
                Err(Errno::AGAIN)
                    if one_ended
                        .get()
                        .is_none_or(|ended| moved.max(*ended).elapsed() < stuck) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
        moved = Instant::now();
        while left > 0 {
            match retry_on_intr(|| splice(&output, None, to, None, left, SpliceFlags::MOVE)) {
                Ok(sent) => {
                    left = left.saturating_sub(sent);
                    moved = Instant::now();
                }
                Err(Errno::AGAIN) if moved.elapsed() < stuck => {}
                Err(error) => return Err(error),
            }
        }
    }
}

#[derive(Default)]
struct LogGap {
    last: Mutex<Option<Instant>>,
}

impl LogGap {
    fn is_over(&self) -> bool {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let over = last.is_none_or(|at| at.elapsed() >= LOG_GAP);
        if over {
            *last = Some(Instant::now());
        }
        over
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn a_dead_path_ends_by_keepalive_and_a_stuck_one_by_the_write_limit() {
        let relay = Relay {
            host: String::new(),
            port: 0,
            limits: Limits::DEFAULT,
            full: LogGap::default(),
            unreachable: LogGap::default(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        relay.limit(&stream).unwrap();
        let socket = SockRef::from(&stream);
        let user_timeout_would_replace_keepalive = socket.tcp_user_timeout().unwrap();
        assert_eq!(user_timeout_would_replace_keepalive, None);
        assert!(socket.keepalive().unwrap());
        assert_eq!(
            socket.tcp_keepalive_time().unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(
            socket.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(10)
        );
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), 3);
        assert_eq!(
            stream.write_timeout().unwrap(),
            Some(Duration::from_secs(30))
        );
        peer.shutdown(Shutdown::Write).unwrap();
        relay.pump(&stream, &stream, &OnceLock::new());
        assert_eq!(
            socket.tcp_user_timeout().unwrap(),
            Some(Duration::from_secs(300))
        );
    }

    #[test]
    fn the_relay_may_look_up_names_and_call_the_hub_and_nothing_else() {
        assert_eq!(
            policy(8443),
            Policy {
                read: vec!["/etc/resolv.conf".into(), "/etc/hosts".into()],
                read_files: Vec::new(),
                execute: Vec::new(),
                write: Vec::new(),
                write_files: Vec::new(),
                connect_ports: vec![8443, 53],
            }
        );
    }
}
