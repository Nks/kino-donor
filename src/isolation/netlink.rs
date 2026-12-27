use std::io;
use std::net::IpAddr;
use std::time::Duration;

use rustix::fd::OwnedFd;
use rustix::net::sockopt::{Timeout, set_socket_timeout};
use rustix::net::{
    AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, send, socket_with,
};

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_BYTES: usize = 32 * 1024;
const HEADER_BYTES: usize = 16;
const LINK_BYTES: usize = 16;
const ADDRESS_BYTES: usize = 8;
const ROUTE_BYTES: usize = 12;
const NEIGHBOUR_BYTES: usize = 12;

const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLA_TYPE_MASK: u16 = 0x3fff;

const IFF_LOOPBACK: u32 = 8;
const IFLA_IFNAME: u16 = 3;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_VIA: u16 = 18;
const RTM_F_CLONED: u32 = 0x200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Loopback,
    Tunnel,
    Host,
    Shared,
    Other,
}

impl LinkKind {
    pub fn is_outside(self) -> bool {
        matches!(self, Self::Shared | Self::Other)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub index: u32,
    pub name: String,
    pub kind: LinkKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub link: u32,
    pub ip: IpAddr,
    pub prefix: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub link: Option<u32>,
    pub gateway: Option<IpAddr>,
    pub target: Option<IpAddr>,
    pub prefix: u8,
    pub leaves: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Neighbour {
    Answered,
    Unsure,
    Silent,
}

#[derive(Debug)]
pub struct Netlink {
    socket: OwnedFd,
}

impl Netlink {
    pub fn open() -> io::Result<Self> {
        let socket = socket_with(
            AddressFamily::NETLINK,
            SocketType::RAW,
            SocketFlags::CLOEXEC,
            None,
        )?;
        set_socket_timeout(&socket, Timeout::Recv, Some(REPLY_TIMEOUT))?;
        Ok(Self { socket })
    }

    pub fn links(&self) -> io::Result<Vec<Link>> {
        self.dump(libc::RTM_GETLINK, LINK_BYTES, parse_link)
    }

    pub fn addresses(&self) -> io::Result<Vec<Address>> {
        self.dump(libc::RTM_GETADDR, ADDRESS_BYTES, parse_address)
    }

    pub fn exits(&self) -> io::Result<Vec<Route>> {
        self.dump(libc::RTM_GETROUTE, ROUTE_BYTES, parse_exit)
    }

    pub fn attached(&self) -> io::Result<Vec<Route>> {
        self.dump(libc::RTM_GETROUTE, ROUTE_BYTES, parse_attached)
    }

    pub fn neighbours(&self) -> io::Result<Vec<(IpAddr, Neighbour)>> {
        self.dump(libc::RTM_GETNEIGH, NEIGHBOUR_BYTES, parse_neighbour)
    }

    pub fn way_to(&self, target: IpAddr) -> io::Result<Option<Route>> {
        let mut way = None;
        let asked = self.ask(
            libc::RTM_GETROUTE,
            NLM_F_REQUEST,
            &route_question(target),
            &mut |reply| way = parse_route(reply),
        );
        match asked {
            Ok(()) => Ok(way),
            Err(error) if is_no_way(target, &error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn dump<T>(
        &self,
        kind: u16,
        body_bytes: usize,
        parse: fn(&[u8]) -> Option<T>,
    ) -> io::Result<Vec<T>> {
        let mut found = Vec::new();
        let body = vec![0; body_bytes];
        self.ask(kind, NLM_F_REQUEST | NLM_F_DUMP, &body, &mut |reply| {
            found.extend(parse(reply));
        })?;
        Ok(found)
    }

    fn ask(
        &self,
        kind: u16,
        flags: u16,
        body: &[u8],
        take: &mut dyn FnMut(&[u8]),
    ) -> io::Result<()> {
        let length = u32::try_from(HEADER_BYTES.saturating_add(body.len()));
        let mut question = length.map_err(io::Error::other)?.to_ne_bytes().to_vec();
        question.extend(kind.to_ne_bytes());
        question.extend(flags.to_ne_bytes());
        question.extend([0; 8]);
        question.extend(body);
        send(&self.socket, &question, SendFlags::empty())?;
        let mut buffer = vec![0; REPLY_BYTES];
        loop {
            let (_, count) = recv(&self.socket, buffer.as_mut_slice(), RecvFlags::empty())?;
            let mut rest = buffer.get(..count).unwrap_or_default();
            while !rest.is_empty() {
                let length = u32_at(rest, 0).map_or(0, |length| length as usize);
                let (Some(kind), Some(reply)) = (u16_at(rest, 4), rest.get(HEADER_BYTES..length))
                else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                if matches!(kind, NLMSG_DONE | NLMSG_ERROR) {
                    return match u32_at(reply, 0).map_or(0, u32::cast_signed) {
                        0.. => Ok(()),
                        code => Err(io::Error::from_raw_os_error(code.saturating_neg())),
                    };
                }
                take(reply);
                if flags & NLM_F_DUMP == 0 {
                    return Ok(());
                }
                rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
            }
        }
    }
}

fn is_no_way(target: IpAddr, error: &io::Error) -> bool {
    match error.raw_os_error() {
        Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::EACCES | libc::EINVAL) => true,
        // The answer of a kernel without IPv6.
        Some(libc::EOPNOTSUPP) => target.is_ipv6(),
        _ => false,
    }
}

fn route_question(target: IpAddr) -> Vec<u8> {
    let (family, address) = match target {
        IpAddr::V4(ip) => (libc::AF_INET, ip.octets().to_vec()),
        IpAddr::V6(ip) => (libc::AF_INET6, ip.octets().to_vec()),
    };
    let length = address.len() as u8;
    let mut question = vec![family as u8, length.saturating_mul(8)];
    question.extend([0; 10]);
    question.extend(u16::from(length.saturating_add(4)).to_ne_bytes());
    question.extend(libc::RTA_DST.to_ne_bytes());
    question.extend(address);
    question
}

fn parse_link(reply: &[u8]) -> Option<Link> {
    let mut name = String::new();
    let mut driver = None;
    for (kind, value) in attributes(reply.get(LINK_BYTES..)?) {
        match kind {
            IFLA_IFNAME => name = text(value),
            IFLA_LINKINFO => {
                driver = attributes(value)
                    .find(|(kind, _)| *kind == IFLA_INFO_KIND)
                    .map(|(_, value)| text(value));
            }
            _ => {}
        }
    }
    let carries_ip_only = u16_at(reply, 2)? == libc::ARPHRD_NONE;
    let kind = match driver.as_deref() {
        _ if u32_at(reply, 8)? & IFF_LOOPBACK != 0 => LinkKind::Loopback,
        Some("tun" | "wireguard" | "ovpn" | "ovpn-dco") if carries_ip_only => LinkKind::Tunnel,
        None | Some("bridge") => LinkKind::Host,
        Some("macvlan" | "ipvlan") => LinkKind::Shared,
        Some(_) => LinkKind::Other,
    };
    Some(Link {
        index: u32_at(reply, 4)?,
        name,
        kind,
    })
}

fn parse_address(reply: &[u8]) -> Option<Address> {
    let mut found = None;
    for (kind, value) in attributes(reply.get(ADDRESS_BYTES..)?) {
        if kind == IFA_LOCAL || (kind == IFA_ADDRESS && found.is_none()) {
            found = ip(value);
        }
    }
    Some(Address {
        link: u32_at(reply, 4)?,
        ip: found?,
        prefix: *reply.get(1)?,
    })
}

fn parse_exit(reply: &[u8]) -> Option<Route> {
    parse_route(reply).filter(|route| route.leaves && !is_cached(reply))
}

fn parse_attached(reply: &[u8]) -> Option<Route> {
    let unicast = *reply.get(7)? == libc::RTN_UNICAST;
    parse_route(reply).filter(|route| {
        unicast
            && !route.leaves
            && !is_cached(reply)
            && !route.target.is_some_and(|ip| ip.is_multicast())
    })
}

/// What the kernel has learned about one address on the way of a real route, for example from an
/// ICMP packet that a neighbour sent.
fn is_cached(reply: &[u8]) -> bool {
    u32_at(reply, 8).is_some_and(|flags| flags & RTM_F_CLONED != 0)
}

fn parse_route(reply: &[u8]) -> Option<Route> {
    let kind = *reply.get(7)?;
    if !matches!(kind, libc::RTN_UNICAST | libc::RTN_LOCAL) {
        return None;
    }
    let prefix = *reply.get(1)?;
    let mut route = Route {
        link: None,
        gateway: None,
        target: None,
        prefix,
        leaves: kind == libc::RTN_UNICAST && prefix == 0,
    };
    for (kind, value) in attributes(reply.get(ROUTE_BYTES..)?) {
        match kind {
            libc::RTA_OIF => route.link = u32_at(value, 0),
            libc::RTA_DST => route.target = ip(value),
            libc::RTA_GATEWAY => {
                route.gateway = ip(value);
                route.leaves = true;
            }
            libc::RTA_MULTIPATH | RTA_VIA => route.leaves = true,
            _ => {}
        }
    }
    Some(route)
}

fn parse_neighbour(reply: &[u8]) -> Option<(IpAddr, Neighbour)> {
    let state = match u16_at(reply, 8)? {
        libc::NUD_REACHABLE | libc::NUD_PERMANENT => Neighbour::Answered,
        libc::NUD_STALE | libc::NUD_DELAY | libc::NUD_PROBE => Neighbour::Unsure,
        _ => Neighbour::Silent,
    };
    attributes(reply.get(NEIGHBOUR_BYTES..)?)
        .find(|(kind, _)| *kind == libc::NDA_DST)
        .and_then(|(_, value)| ip(value))
        .map(|ip| (ip, state))
}

fn attributes(mut rest: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let length = usize::from(u16_at(rest, 0)?);
        let kind = u16_at(rest, 2)? & NLA_TYPE_MASK;
        let value = rest.get(4..length)?;
        rest = rest.get(length.next_multiple_of(4)..).unwrap_or_default();
        Some((kind, value))
    })
}

fn text(value: &[u8]) -> String {
    String::from_utf8_lossy(value)
        .trim_end_matches('\0')
        .to_owned()
}

fn ip(value: &[u8]) -> Option<IpAddr> {
    <[u8; 4]>::try_from(value)
        .map(IpAddr::from)
        .or_else(|_| <[u8; 16]>::try_from(value).map(IpAddr::from))
        .ok()
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let value = bytes.get(at..at.checked_add(2)?)?;
    value.try_into().ok().map(u16::from_ne_bytes)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let value = bytes.get(at..at.checked_add(4)?)?;
    value.try_into().ok().map(u32::from_ne_bytes)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::disallowed_methods,
        clippy::indexing_slicing
    )]

    use rustix::net::socketpair;

    use super::*;

    fn attribute(kind: u16, value: &[u8]) -> Vec<u8> {
        let mut bytes = (value.len() as u16 + 4).to_ne_bytes().to_vec();
        bytes.extend(kind.to_ne_bytes());
        bytes.extend(value);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes
    }

    fn link(hardware: u16, flags: u32, driver: Option<&str>) -> LinkKind {
        let mut reply = vec![0; 2];
        reply.extend(hardware.to_ne_bytes());
        reply.extend(5u32.to_ne_bytes());
        reply.extend(flags.to_ne_bytes());
        reply.extend([0; 4]);
        reply.extend(attribute(IFLA_IFNAME, b"some0\0"));
        if let Some(driver) = driver {
            let info = attribute(IFLA_INFO_KIND, format!("{driver}\0").as_bytes());
            reply.extend(attribute(IFLA_LINKINFO | 0x8000, &info));
        }
        let link = parse_link(&reply).unwrap();
        assert_eq!((link.index, link.name.as_str()), (5, "some0"));
        link.kind
    }

    #[test]
    fn a_tunnel_is_known_by_its_type_and_the_docker_host_by_its_real_cards() {
        let ethernet = libc::ARPHRD_ETHER;
        for (hardware, flags, driver, kind) in [
            (libc::ARPHRD_NONE, 0, Some("wireguard"), LinkKind::Tunnel),
            (libc::ARPHRD_NONE, 0, Some("tun"), LinkKind::Tunnel),
            (libc::ARPHRD_NONE, 0, Some("ovpn"), LinkKind::Tunnel),
            (libc::ARPHRD_NONE, 0, Some("ovpn-dco"), LinkKind::Tunnel),
            (ethernet, 0, Some("tun"), LinkKind::Other),
            (ethernet, 0, Some("ovpn"), LinkKind::Other),
            (ethernet, 0, Some("veth"), LinkKind::Other),
            (ethernet, 0, Some("macvlan"), LinkKind::Shared),
            (ethernet, 0, Some("ipvlan"), LinkKind::Shared),
            (ethernet, 0, Some("bridge"), LinkKind::Host),
            (ethernet, 0, None, LinkKind::Host),
            (
                libc::ARPHRD_LOOPBACK,
                IFF_LOOPBACK,
                None,
                LinkKind::Loopback,
            ),
        ] {
            assert_eq!(link(hardware, flags, driver), kind, "{hardware} {driver:?}");
        }
    }

    #[test]
    fn only_routes_that_leave_the_own_networks_are_exits() {
        let gateway = attribute(libc::RTA_GATEWAY, &[10, 0, 0, 1]);
        let several = attribute(libc::RTA_MULTIPATH, &[0; 8]);
        for (prefix, kind, extra, leaves, attached) in [
            (0, libc::RTN_UNICAST, &[][..], true, false),
            (0, libc::RTN_UNICAST, &gateway, true, false),
            (1, libc::RTN_UNICAST, &gateway, true, false),
            (24, libc::RTN_UNICAST, &gateway, true, false),
            (24, libc::RTN_UNICAST, &several, true, false),
            (24, libc::RTN_UNICAST, &[], false, true),
            (0, libc::RTN_UNREACHABLE, &[], false, false),
            (32, libc::RTN_LOCAL, &[], false, false),
        ] {
            let mut reply = vec![0, prefix, 0, 0, 0, 0, 0, kind, 0, 0, 0, 0];
            reply.extend(attribute(libc::RTA_DST, &[10, 9, 0, 0]));
            reply.extend(attribute(libc::RTA_OIF, &9u32.to_ne_bytes()));
            reply.extend(extra);
            let exit = parse_exit(&reply);
            assert_eq!(exit.is_some(), leaves, "{prefix} {kind} {extra:?}");
            let direct = parse_attached(&reply);
            assert_eq!(direct.is_some(), attached, "{prefix} {kind} {extra:?}");
            assert!(exit.is_none_or(|exit| {
                (exit.link, exit.target, exit.prefix) == (Some(9), ip(&[10, 9, 0, 0]), prefix)
            }));
        }
    }

    #[test]
    fn a_route_that_the_kernel_only_remembers_is_no_way_out() {
        let gateway = attribute(libc::RTA_GATEWAY, &[172, 18, 0, 9]);
        for (flags, is_real) in [(0u32, true), (0x10, true), (0x200, false), (0x210, false)] {
            for extra in [&[][..], &gateway] {
                let mut reply = vec![0, 32, 0, 0, 0, 0, 0, libc::RTN_UNICAST];
                reply.extend(flags.to_ne_bytes());
                reply.extend(attribute(libc::RTA_DST, &[172, 18, 0, 3]));
                reply.extend(attribute(libc::RTA_OIF, &9u32.to_ne_bytes()));
                reply.extend(extra);
                let found = parse_exit(&reply).or_else(|| parse_attached(&reply));
                assert_eq!(found.is_some(), is_real, "{flags:#x} {extra:?}");
                assert_eq!(parse_route(&reply).unwrap().link, Some(9));
            }
        }
    }

    #[test]
    fn cut_replies_are_no_answer_and_do_no_harm() {
        let mut reply = vec![0; 12];
        reply.extend(attribute(libc::NDA_DST, &[10, 0, 0, 1]));
        for length in 0..reply.len() {
            let cut = &reply[..length];
            assert!(parse_neighbour(cut).is_none(), "{length}");
            let _ = (parse_link(cut), parse_address(cut), parse_exit(cut));
            let _ = parse_attached(cut);
        }
        assert!(parse_neighbour(&reply).is_some());
        assert_eq!(attributes(&[0; 64]).count(), 0);
    }

    #[test]
    fn an_answer_that_is_too_large_is_refused() {
        let pair = socketpair(
            AddressFamily::UNIX,
            SocketType::DGRAM,
            SocketFlags::CLOEXEC,
            None,
        );
        let (socket, kernel) = pair.unwrap();
        let netlink = Netlink { socket };
        for (length, is_read) in [(1024_u32, true), (64 * 1024, false)] {
            let mut answer = length.to_ne_bytes().to_vec();
            answer.resize(length as usize, 0);
            send(&kernel, &answer, SendFlags::empty()).unwrap();
            let mut taken = false;
            let asked = netlink.ask(0, 0, &[], &mut |_| taken = true);
            let refused = asked.err().map(|error| error.kind());
            assert_eq!(taken, is_read, "{length}");
            assert_eq!(
                refused,
                (!is_read).then_some(io::ErrorKind::InvalidData),
                "{length}"
            );
        }
    }

    #[test]
    fn a_kernel_that_does_not_answer_is_not_waited_for_without_an_end() {
        const NOT_A_REQUEST: u16 = 0;
        let (answer, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let asked = Netlink::open().unwrap().ask(
                libc::RTM_GETLINK,
                NOT_A_REQUEST,
                &[0; LINK_BYTES],
                &mut |_| {},
            );
            let _ = answer.send(asked.map_err(|error| error.kind()));
        });
        assert_eq!(
            answers.recv_timeout(Duration::from_secs(60)),
            Ok(Err(io::ErrorKind::WouldBlock))
        );
    }

    #[test]
    fn a_family_that_the_kernel_does_not_have_is_no_way_only_for_ipv6() {
        // The kernel answers the same for IPv6 when it has none.
        const REMOVED_FROM_LINUX: u8 = libc::AF_DECnet as u8;
        let mut question = route_question(IpAddr::from([0; 4]));
        question[0] = REMOVED_FROM_LINUX;
        let missing = Netlink::open()
            .unwrap()
            .ask(libc::RTM_GETROUTE, NLM_F_REQUEST, &question, &mut |_| {})
            .unwrap_err();
        let (four, six) = (IpAddr::from([10, 0, 0, 1]), IpAddr::from([0xfd; 16]));
        assert!(is_no_way(six, &missing), "{missing}");
        assert!(!is_no_way(four, &missing), "{missing}");
        for (code, no_way) in [(libc::ENETUNREACH, true), (libc::ENOBUFS, false)] {
            let error = io::Error::from_raw_os_error(code);
            assert_eq!([four, six].map(|ip| is_no_way(ip, &error)), [no_way; 2]);
        }
    }

    #[test]
    fn the_kernel_answers_all_questions() {
        let netlink = Netlink::open().unwrap();
        let links = netlink.links().unwrap();
        let own = links
            .iter()
            .find(|link| link.kind == LinkKind::Loopback)
            .unwrap();
        let home = IpAddr::from([127, 0, 0, 1]);
        assert!(
            netlink
                .addresses()
                .unwrap()
                .iter()
                .any(|address| address.ip == home && address.link == own.index)
        );
        let way = netlink.way_to(home).unwrap().unwrap();
        assert_eq!((way.link, way.leaves), (Some(own.index), false));
        let mut flags = None;
        let question = route_question(home);
        netlink
            .ask(libc::RTM_GETROUTE, NLM_F_REQUEST, &question, &mut |reply| {
                flags = u32_at(reply, 8)
            })
            .unwrap();
        assert_eq!(flags.unwrap() & RTM_F_CLONED, RTM_F_CLONED);
        assert_eq!(netlink.way_to(IpAddr::from([0; 16])).ok().flatten(), None);
        let routes = std::fs::read_to_string("/proc/net/route").unwrap();
        let default = routes
            .lines()
            .any(|line| line.split('\t').nth(1) == Some("00000000"));
        assert_eq!(!netlink.exits().unwrap().is_empty(), default);
        netlink.neighbours().unwrap();
    }
}
