use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::Duration;

const DOCKER_NAME_SERVER: (Ipv4Addr, u16) = (Ipv4Addr::new(127, 0, 0, 11), 53);
const ANSWER_WAIT: Duration = Duration::from_secs(2);
const MAX_ANSWER_BYTES: usize = 512;
const ONE_QUESTION: [u8; 12] = [0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
const POINTER_RECORD: [u8; 4] = [0, 12, 0, 1];
const LIFETIME_AND_LENGTH_BYTES: usize = 6;

/// The Docker network in which a container has this address. Docker calls the container
/// `<container>.<network>`. It has no such name for its host, but another name server may.
pub fn network_of(ip: IpAddr) -> Option<Vec<u8>> {
    let name = reverse_name(ip);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.set_read_timeout(Some(ANSWER_WAIT)).ok()?;
    socket.connect(DOCKER_NAME_SERVER).ok()?;
    let question = [&ONE_QUESTION[..], &name, &POINTER_RECORD].concat();
    socket.send(&question).ok()?;
    let mut answer = [0; MAX_ANSWER_BYTES];
    let count = socket.recv(&mut answer).ok()?;
    network_in(&name, answer.get(..count)?)
}

fn network_in(name: &[u8], answer: &[u8]) -> Option<Vec<u8>> {
    let mut rest = answer.get(ONE_QUESTION.len()..)?;
    for part in [name, &POINTER_RECORD, name, &POINTER_RECORD] {
        rest = rest.strip_prefix(part)?;
    }
    let owner = rest.get(LIFETIME_AND_LENGTH_BYTES..)?;
    let container = usize::from(*owner.first()?);
    let network = owner.get(container.saturating_add(1)..)?;
    (network.len() > 1).then(|| network.to_vec())
}

fn reverse_name(ip: IpAddr) -> Vec<u8> {
    let (mut labels, zone) = match ip {
        IpAddr::V4(ip) => (ip.octets().map(|byte| byte.to_string()).to_vec(), "in-addr"),
        IpAddr::V6(ip) => {
            let halves = ip
                .octets()
                .into_iter()
                .flat_map(|byte| [byte >> 4, byte & 15]);
            (halves.map(|half| format!("{half:x}")).collect(), "ip6")
        }
    };
    labels.reverse();
    let mut name = Vec::new();
    for label in labels.iter().map(String::as_str).chain([zone, "arpa", ""]) {
        name.push(label.len() as u8);
        name.extend(label.as_bytes());
    }
    name
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn answer(name: &[u8], owner: &[u8]) -> Vec<u8> {
        let header = [0, 0, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        let lifetime_and_length = [0, 0, 2, 0x58, 0, owner.len() as u8];
        [
            &header[..],
            name,
            &POINTER_RECORD,
            name,
            &POINTER_RECORD,
            &lifetime_and_length,
            owner,
        ]
        .concat()
    }

    #[test]
    fn the_network_is_what_follows_the_name_of_the_container() {
        let name = reverse_name(IpAddr::from([172, 18, 0, 1]));
        assert_eq!(name, b"\x011\x010\x0218\x03172\x07in-addr\x04arpa\0");
        let full = answer(&name, b"\x06caller\x0dkino_isolated\0");
        assert_eq!(network_in(&name, &full).unwrap(), b"\x0dkino_isolated\0");
        for length in 0..full.len() {
            let cut = network_in(&name, &full[..length]);
            assert_ne!(cut.as_deref(), Some(&b"\x0dkino_isolated\0"[..]));
        }
        assert_eq!(network_in(&name, &answer(&name, b"\x04host\0")), None);
        assert_eq!(network_in(&name, &answer(&name, b"\xc0\x0c")), None);
        let unknown = [&ONE_QUESTION[..], &name, &POINTER_RECORD].concat();
        assert_eq!(network_in(&name, &unknown), None);
        let other = reverse_name(IpAddr::from([172, 18, 0, 2]));
        assert_eq!(network_in(&other, &full), None);
    }

    #[test]
    fn an_ipv6_address_is_asked_digit_by_digit() {
        let name = reverse_name("fd12:3456:789a::1".parse().unwrap());
        assert!(name.starts_with(b"\x011\x010\x010"));
        assert!(name.ends_with(
            b"\x01a\x019\x018\x017\x016\x015\x014\x013\x012\x011\x01d\x01f\x03ip6\x04arpa\0"
        ));
        assert_eq!(name.len(), 32 * 2 + 4 + 5 + 1);
    }
}
