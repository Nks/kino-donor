use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::time::Duration;

const DOCKER_NAME_SERVER: (Ipv4Addr, u16) = (Ipv4Addr::new(127, 0, 0, 11), 53);
const ANSWER_WAIT: Duration = Duration::from_secs(2);
const MAX_ANSWER_BYTES: usize = 512;
const ONE_QUESTION: [u8; 12] = [0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
const POINTER_RECORD: [u8; 4] = [0, 12, 0, 1];
const IPV4_RECORD: [u8; 4] = [0, 1, 0, 1];
const IPV6_RECORD: [u8; 4] = [0, 28, 0, 1];
const LIFETIME_BYTES: usize = 4;
const MAX_LABEL_BYTES: usize = 63;
const MAX_SPLITS: usize = 4;

/// The Docker network in which a container has this address. Docker calls the container
/// `<container>.<network>`. It has no such name for its host, but another name server may.
pub fn network_of(ip: IpAddr) -> Option<Vec<u8>> {
    let question = reverse_name(ip);
    let answer = ask(&question, POINTER_RECORD)?;
    let owner = records(&answer, &question, POINTER_RECORD).next()?;
    network_in(&labels(owner)?, &|container| has_address(container, ip))
}

/// The name of the container and the name of the network can both contain dots. Docker also knows
/// the container without its network, so it can tell where the name of the container ends.
fn network_in(name: &[&[u8]], is_container: &dyn Fn(&[&[u8]]) -> bool) -> Option<Vec<u8>> {
    let end = (2..name.len())
        .rev()
        .take(MAX_SPLITS)
        .find(|end| name.get(..*end).is_some_and(is_container))
        .unwrap_or(1);
    let network = name.get(end..).filter(|network| !network.is_empty())?;
    Some(encode(network))
}

fn has_address(container: &[&[u8]], ip: IpAddr) -> bool {
    let (record, address) = match ip {
        IpAddr::V4(ip) => (IPV4_RECORD, ip.octets().to_vec()),
        IpAddr::V6(ip) => (IPV6_RECORD, ip.octets().to_vec()),
    };
    let question = encode(container);
    ask(&question, record)
        .is_some_and(|answer| records(&answer, &question, record).any(|found| found == address))
}

fn ask(name: &[u8], record: [u8; 4]) -> Option<Vec<u8>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.set_read_timeout(Some(ANSWER_WAIT)).ok()?;
    socket.connect(DOCKER_NAME_SERVER).ok()?;
    socket
        .send(&[&ONE_QUESTION[..], name, &record].concat())
        .ok()?;
    let mut answer = vec![0; MAX_ANSWER_BYTES];
    let count = socket.recv(&mut answer).ok()?;
    answer.truncate(count);
    Some(answer)
}

fn records<'a>(
    answer: &'a [u8],
    name: &'a [u8],
    record: [u8; 4],
) -> impl Iterator<Item = &'a [u8]> {
    let about = move |rest: &'a [u8]| rest.strip_prefix(name)?.strip_prefix(&record);
    let mut rest = answer.get(ONE_QUESTION.len()..).and_then(about);
    std::iter::from_fn(move || {
        let (_, sized) = about(rest?)?.split_at_checked(LIFETIME_BYTES)?;
        let (length, data) = sized.split_first_chunk()?;
        let (value, next) = data.split_at_checked(u16::from_be_bytes(*length).into())?;
        rest = Some(next);
        Some(value)
    })
}

fn labels(mut name: &[u8]) -> Option<Vec<&[u8]>> {
    let mut labels = Vec::new();
    loop {
        let (length, rest) = name.split_first()?;
        match usize::from(*length) {
            0 => return Some(labels),
            length if length > MAX_LABEL_BYTES => return None,
            length => {
                let (label, next) = rest.split_at_checked(length)?;
                labels.push(label);
                name = next;
            }
        }
    }
}

fn encode(labels: &[&[u8]]) -> Vec<u8> {
    let mut name = Vec::new();
    for label in labels {
        name.push(label.len() as u8);
        name.extend(*label);
    }
    name.push(0);
    name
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
    labels.extend([zone.to_owned(), "arpa".to_owned()]);
    encode(&labels.iter().map(String::as_bytes).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn answer(name: &[u8], record: [u8; 4], values: &[&[u8]]) -> Vec<u8> {
        let header = [0, 0, 0x81, 0x80, 0, 1, 0, values.len() as u8, 0, 0, 0, 0];
        let mut answer = [&header[..], name, &record].concat();
        for value in values {
            let lifetime_and_length = [0, 0, 2, 0x58, 0, value.len() as u8];
            answer.extend([name, &record, &lifetime_and_length, value].concat());
        }
        answer
    }

    fn name(dotted: &str) -> Vec<u8> {
        encode(&dotted.split('.').map(str::as_bytes).collect::<Vec<_>>())
    }

    #[test]
    fn only_a_whole_answer_to_the_question_counts() {
        let asked = reverse_name(IpAddr::from([172, 18, 0, 1]));
        assert_eq!(asked, b"\x011\x010\x0218\x03172\x07in-addr\x04arpa\0");
        let owner = name("caller.kino_isolated");
        let read = |answer: &[u8], asked: &[u8]| {
            let owner = records(answer, asked, POINTER_RECORD).next()?;
            labels(owner).map(|labels| labels.concat())
        };
        let full = answer(&asked, POINTER_RECORD, &[&owner]);
        assert_eq!(read(&full, &asked).unwrap(), b"callerkino_isolated");
        for length in 0..full.len() {
            assert_eq!(read(&full[..length], &asked), None, "{length}");
        }
        let compressed = answer(&asked, POINTER_RECORD, &[b"\xc0\x0c"]);
        assert_eq!(read(&compressed, &asked), None);
        assert_eq!(read(&answer(&asked, POINTER_RECORD, &[]), &asked), None);
        assert_eq!(
            read(&full, &reverse_name(IpAddr::from([172, 18, 0, 2]))),
            None
        );

        let asked = name("caller");
        let addresses = [&[10, 0, 0, 1][..], &[10, 0, 0, 2]];
        let full = answer(&asked, IPV4_RECORD, &addresses);
        assert!(records(&full, &asked, IPV4_RECORD).eq(addresses));
        assert_eq!(records(&full, &asked, IPV6_RECORD).count(), 0);
    }

    #[test]
    fn a_dot_belongs_to_the_container_only_if_docker_knows_the_container_by_that_name() {
        let many = "a.b.c.d.e.f.g.kino";
        for (full, containers, network) in [
            ("media.kino", &[][..], Some("kino")),
            (
                "media.server.kino",
                &["media.server", "media"],
                Some("kino"),
            ),
            ("media.my.net", &["media"], Some("my.net")),
            ("media.server.my.net", &["media.server"], Some("my.net")),
            // The Docker host with a name from another name server.
            ("server.home.lan", &[], Some("home.lan")),
            ("host", &[], None),
            (many, &["a.b.c.d.e.f.g"], Some("kino")),
            (many, &["a.b"], Some("b.c.d.e.f.g.kino")),
        ] {
            let encoded = name(full);
            let found = network_in(&labels(&encoded).unwrap(), &|asked| {
                containers.iter().any(|known| encode(asked) == name(known))
            });
            assert_eq!(found, network.map(name), "{full} {containers:?}");
        }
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
