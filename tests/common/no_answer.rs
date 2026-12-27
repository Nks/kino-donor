use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use socket2::{Domain, Socket, Type};

/// A port with a full queue: Linux drops every new connection to it without a word.
pub struct NoAnswer {
    pub port: u16,
    _listener: Socket,
    _queue: Vec<TcpStream>,
}

impl NoAnswer {
    pub fn start() -> Self {
        let listener = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let any_port = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        listener.bind(&any_port.into()).unwrap();
        listener.listen(0).unwrap();
        let address = listener.local_addr().unwrap().as_socket().unwrap();
        let connect = || TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok();
        Self {
            port: address.port(),
            _queue: std::iter::from_fn(connect).collect(),
            _listener: listener,
        }
    }
}
