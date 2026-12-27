use std::io;
use std::net::SocketAddr;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use socket2::{Domain, Socket, Type};

const NOW: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 0,
};

const NO_WAY: [i32; 5] = [
    libc::ENETUNREACH,
    libc::EHOSTUNREACH,
    libc::EADDRNOTAVAIL,
    libc::EACCES,
    libc::EPERM,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Pending,
    Connected,
    Refused,
    Blocked,
    Silent,
    Untested,
}

pub struct Call {
    pub target: SocketAddr,
    pub link: Option<String>,
    socket: Option<Socket>,
    reply: Reply,
}

impl Call {
    pub fn start(target: SocketAddr, link: Option<&str>) -> Self {
        let mut call = Self {
            target,
            link: link.map(str::to_owned),
            socket: None,
            reply: Reply::Untested,
        };
        let socket = match Socket::new(Domain::for_address(target), Type::STREAM, None) {
            Ok(socket) => socket,
            Err(error) => {
                if error.raw_os_error() == Some(libc::EAFNOSUPPORT) {
                    call.reply = Reply::Blocked;
                }
                return call;
            }
        };
        let bound = link.is_none_or(|link| socket.bind_device(Some(link.as_bytes())).is_ok());
        if !bound || socket.set_nonblocking(true).is_err() {
            return call;
        }
        call.reply = match socket.connect(&target.into()) {
            Err(error) if error.raw_os_error() == Some(libc::EINPROGRESS) => Reply::Pending,
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(|code| NO_WAY.contains(&code)) =>
            {
                Reply::Blocked
            }
            ended => judge(ended),
        };
        call.socket = Some(socket);
        call
    }

    pub fn reply(&mut self) -> Reply {
        if self.reply == Reply::Pending
            && let Some(socket) = &self.socket
            && poll(&mut [PollFd::new(socket, PollFlags::OUT)], Some(&NOW)).is_ok_and(|n| n > 0)
        {
            self.reply = judge(match socket.take_error() {
                Ok(None) => Ok(()),
                Ok(Some(error)) | Err(error) => Err(error),
            });
            self.socket = None;
        }
        self.reply
    }
}

fn judge(ended: io::Result<()>) -> Reply {
    match ended {
        Ok(()) => Reply::Connected,
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Reply::Refused,
        Err(_) => Reply::Silent,
    }
}
