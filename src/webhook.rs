use std::hint::black_box;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};

use crate::config::Secret;

const BUFFER_BYTES: usize = 8 * 1024;
const MAX_CONTENT_BYTES: u64 = 4 * 1024 * 1024;
const HEAD_TIME: Duration = Duration::from_secs(2);
const REQUEST_TIME: Duration = Duration::from_secs(5);
const ACCEPT_RETRY: Duration = Duration::from_secs(1);
const LOG_DISTANCE: Duration = Duration::from_secs(60);
const HEAD_END: &[u8] = b"\r\n\r\n";
const ACCEPTED: &[u8] = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
const REFUSED: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub fn open(port: u16) -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
}

pub fn serve(listener: &TcpListener, token: &Secret, look_now: impl Fn()) {
    let mut buffer = [0; BUFFER_BYTES];
    let (mut accepted_logged, mut refused_logged) = (None, None);
    loop {
        let Ok((stream, peer)) = listener.accept() else {
            thread::sleep(ACCEPT_RETRY);
            continue;
        };
        if answer(stream, &mut buffer, token, &look_now) {
            if log_due(&mut accepted_logged) {
                info!("Webhook call accepted from {}", peer.ip());
            }
        } else if log_due(&mut refused_logged) {
            warn!("Webhook call refused from {}", peer.ip());
        }
    }
}

fn log_due(logged: &mut Option<Instant>) -> bool {
    let due = logged.is_none_or(|at| at.elapsed() >= LOG_DISTANCE);
    if due {
        *logged = Some(Instant::now());
    }
    due
}

fn answer(
    mut stream: TcpStream,
    buffer: &mut [u8; BUFFER_BYTES],
    token: &Secret,
    look_now: impl Fn(),
) -> bool {
    let started = Instant::now();
    let mut deadline = started + HEAD_TIME;
    let mut accepted = false;
    let mut content_left = 0;
    if let Some((head, received)) = read_head(&mut stream, buffer, deadline) {
        accepted = is_call(head, token);
        content_left = content_length(head).saturating_sub(received);
    }
    if accepted {
        deadline = started + REQUEST_TIME;
        look_now();
    }
    let mut budget = MAX_CONTENT_BYTES;
    discard(&mut stream, buffer, content_left.min(budget), deadline);
    budget = budget.saturating_sub(content_left);
    let answer = if accepted { ACCEPTED } else { REFUSED };
    let _ = stream.set_write_timeout(Some(REQUEST_TIME));
    if stream.write_all(answer).is_ok() && stream.shutdown(Shutdown::Write).is_ok() {
        discard(&mut stream, buffer, budget, deadline);
    }
    accepted
}

fn read_head<'b>(
    stream: &mut TcpStream,
    buffer: &'b mut [u8; BUFFER_BYTES],
    deadline: Instant,
) -> Option<(&'b [u8], u64)> {
    let mut filled = 0;
    let length = loop {
        let count = read_some(stream, buffer.get_mut(filled..)?, deadline)?;
        let from = filled.saturating_sub(HEAD_END.len());
        filled += count;
        let end = buffer
            .get(from..filled)?
            .windows(HEAD_END.len())
            .position(|window| window == HEAD_END);
        if let Some(end) = end {
            break from + end;
        }
    };
    let content = filled - length - HEAD_END.len();
    Some((buffer.get(..length)?, content as u64))
}

fn read_some(stream: &mut TcpStream, buffer: &mut [u8], deadline: Instant) -> Option<usize> {
    let left = deadline.saturating_duration_since(Instant::now());
    stream.set_read_timeout(Some(left)).ok()?;
    stream.read(buffer).ok().filter(|count| *count > 0)
}

fn discard(stream: &mut TcpStream, buffer: &mut [u8], mut left: u64, deadline: Instant) {
    while left > 0 {
        let Some(count) = read_some(stream, buffer, deadline) else {
            return;
        };
        left = left.saturating_sub(count as u64);
    }
}

fn is_call(head: &[u8], token: &Secret) -> bool {
    let mut parts = head.split(|byte| matches!(byte, b' ' | b'\r'));
    parts.next() == Some(b"POST")
        && parts
            .next()
            .and_then(|path| path.strip_prefix(b"/webhook/"))
            .is_some_and(|given| is_same(given, token.expose().as_bytes()))
        && parts
            .next()
            .is_some_and(|version| version.starts_with(b"HTTP/1."))
}

fn is_same(given: &[u8], token: &[u8]) -> bool {
    let difference = given
        .iter()
        .zip(token)
        .fold(0, |sum, (left, right)| black_box(sum | (left ^ right)));
    given.len() == token.len() && difference == 0
}

fn content_length(head: &[u8]) -> u64 {
    head.split(|byte| *byte == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok()?.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0)
}
