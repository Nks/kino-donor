use std::fmt;
use std::fs::{File, read_link};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{StatVfsMountFlags, statvfs};

use crate::config::{Config, HubAddress, HubRelay};
use crate::landlock::Enforced;
use crate::logging::escape_text;
use crate::shutdown::Stop;

pub mod call;
pub mod names;
pub mod netlink;

use call::{Call, Reply};
use netlink::{Address, Link, LinkKind, Neighbour, Netlink, Route};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub const VPN_START_WAIT: Duration = Duration::from_secs(60);
const VPN_START_POLL: Duration = Duration::from_secs(2);
const BYPASS_WAIT: Duration = Duration::from_millis(2500);
const REPLY_WAIT: Duration = Duration::from_millis(1500);
const NEIGHBOUR_WAIT: Duration = Duration::from_secs(10);
const REPLY_POLL: Duration = Duration::from_millis(50);
const MAX_PROC_BYTES: u64 = 4 * 1024 * 1024;
const DNS_PORT: u16 = 53;
const ENGINE_SOCKETS: [&str; 3] = ["docker.sock", "podman.sock", "containerd.sock"];
const ENGINE_FOLDERS: [&str; 6] = [
    "",
    "containerd",
    "podman",
    "run",
    "run/containerd",
    "run/podman",
];
const HOME_NETWORKS: [(IpAddr, IpAddr, u8); 4] = [
    (
        IpAddr::V4(Ipv4Addr::new(10, 255, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)),
        8,
    ),
    (
        IpAddr::V4(Ipv4Addr::new(172, 31, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 0)),
        12,
    ),
    (
        IpAddr::V4(Ipv4Addr::new(192, 168, 255, 254)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 0, 0)),
        16,
    ),
    HOME_NETWORK_V6,
];
const HOME_NETWORK_V6: (IpAddr, IpAddr, u8) = (
    IpAddr::V6(Ipv6Addr::new(0xfdff, 0xffff, 0, 0, 0, 0, 0, 1)),
    IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0)),
    7,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warning,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub level: Level,
    pub text: String,
}

impl fmt::Display for Line {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let level = match self.level {
            Level::Ok => "OK",
            Level::Warning => "WARNING",
            Level::Fail => "FAIL",
        };
        write!(formatter, "{level:<8}{}", self.text)
    }
}

fn line(level: Level, text: impl Into<String>) -> Line {
    Line {
        level,
        text: escape_text(&text.into()),
    }
}

fn choose(good: bool, ok: &str, fail: &str) -> Line {
    if good {
        line(Level::Ok, ok)
    } else {
        line(Level::Fail, fail)
    }
}

pub fn failed(lines: &[Line]) -> bool {
    lines.iter().any(|line| line.level == Level::Fail)
}

pub struct Container {
    status: String,
    process_ids: PathBuf,
    shared_memory: PathBuf,
    mounts: String,
    webhook: bool,
}

impl Container {
    pub fn read() -> Self {
        Self {
            status: read_proc("/proc/self/status"),
            process_ids: read_link("/proc/self/ns/pid").unwrap_or_default(),
            shared_memory: read_link("/proc/self/ns/ipc").unwrap_or_default(),
            mounts: read_proc("/proc/self/mountinfo"),
            // Not from the config: check-isolation does not read the password of the webhook.
            webhook: std::env::var_os("WEBHOOK_PORT")
                .is_some_and(|port| !port.to_string_lossy().trim().is_empty()),
        }
    }

    pub fn check(&self, config: &Config, enforced: Option<&Enforced>) -> Vec<Line> {
        let mut lines = judge_process(&self.status);
        lines.extend(judge_namespaces(&self.process_ids, &self.shared_memory));
        lines.extend(judge_files(config, &self.mounts, &read_only, &Path::exists));
        lines.extend(judge_landlock(enforced));
        if self.webhook {
            lines.push(line(
                Level::Warning,
                "network: WEBHOOK_PORT opens a port for all containers in the same network",
            ));
        }
        lines
    }
}

fn read_proc(path: &str) -> String {
    let mut text = Vec::new();
    let _ = File::open(path).and_then(|file| file.take(MAX_PROC_BYTES).read_to_end(&mut text));
    String::from_utf8_lossy(&text).into_owned()
}

fn read_only(path: &Path) -> bool {
    match statvfs(path) {
        Ok(stat) => stat.f_flag.contains(StatVfsMountFlags::RDONLY),
        Err(error) => error == rustix::io::Errno::NOENT,
    }
}

fn judge_files(
    config: &Config,
    mounts: &str,
    read_only: &dyn Fn(&Path) -> bool,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<Line> {
    if mounts.is_empty() {
        return vec![line(Level::Fail, "files: the mounts cannot be read")];
    }
    let mut lines = vec![choose(
        read_only(Path::new("/")),
        "files: the root file system is read-only",
        "files: the root file system is writable. Set read_only: true",
    )];
    let databases = || config.plex_db.iter().chain(&config.jellyfin_db);
    let mount_points = mount_points(mounts);
    let mut writable = Vec::new();
    for path in [&config.movies_dir, &config.tv_dir]
        .into_iter()
        .chain(databases())
    {
        let folder = path.canonicalize().unwrap_or_else(|_| path.clone());
        let below = mount_points
            .iter()
            .filter(|mount| mount.starts_with(&folder));
        writable.extend(
            std::iter::once(path)
                .chain(below)
                .filter(|path| !read_only(path))
                .map(|path| path.display().to_string()),
        );
    }
    writable.dedup();
    lines.push(choose(
        writable.is_empty(),
        "files: films and databases are read-only",
        &format!(
            "files: {} is writable. Mount it with read_only: true",
            writable.join(", ")
        ),
    ));
    lines.extend(databases().map(|path| {
        line(
            Level::Warning,
            format!(
                "files: {} can contain password hashes and access tokens. Do without the database if you can",
                path.display()
            ),
        )
    }));
    let socket = ENGINE_SOCKETS.iter().any(|name| {
        mounts.contains(name)
            || mount_points.iter().any(|mount| {
                ENGINE_FOLDERS
                    .iter()
                    .any(|folder| exists(&mount.join(folder).join(name)))
            })
    });
    lines.push(choose(
        !socket,
        "files: no socket of Docker, Podman or containerd",
        "files: a socket of Docker, Podman or containerd is mounted. It gives full control over the host: remove it",
    ));
    lines
}

fn judge_process(status: &str) -> Vec<Line> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
            .unwrap_or_default()
    };
    let no_root = |name| {
        let mut ids = field(name).split_whitespace().peekable();
        ids.peek().is_some() && ids.all(|id| id != "0")
    };
    let empty = |name| u64::from_str_radix(field(name), 16) == Ok(0);
    vec![
        choose(
            no_root("Uid") && no_root("Gid"),
            "process: not root",
            "process: runs as root. Set user: \"1000:1000\"",
        ),
        choose(
            ["CapEff", "CapPrm", "CapBnd"].into_iter().all(empty),
            "process: no capabilities",
            "process: has capabilities. Set cap_drop: [ALL], without cap_add and privileged",
        ),
        choose(
            field("NoNewPrivs") == "1",
            "process: cannot get new rights",
            "process: can get new rights. Set security_opt: [\"no-new-privileges:true\"]",
        ),
        choose(
            field("Seccomp") == "2",
            "process: a seccomp filter is active",
            "process: no seccomp filter. Remove seccomp=unconfined and privileged",
        ),
    ]
}

/// Linux gives the same numbers to the first namespaces on every machine.
fn judge_namespaces(process_ids: &Path, shared_memory: &Path) -> [Line; 2] {
    let own =
        |found: &Path, first: &str| !found.as_os_str().is_empty() && found != Path::new(first);
    [
        choose(
            own(process_ids, "pid:[4026531836]"),
            "process: does not see the processes of the host",
            "process: sees the processes of the host. Remove pid: host",
        ),
        choose(
            own(shared_memory, "ipc:[4026531839]"),
            "process: does not share memory with the host",
            "process: shares memory with the host. Remove ipc: host",
        ),
    ]
}

fn judge_landlock(enforced: Option<&Enforced>) -> [Line; 2] {
    let ports = enforced.is_some_and(|enforced| enforced.network_enforced);
    [
        choose(
            enforced.is_some_and(|enforced| enforced.files_enforced),
            "files: Landlock limits the files",
            "files: Landlock does not limit the files. It needs Linux 5.13 and must not be switched off",
        ),
        if ports {
            line(Level::Ok, "network: Landlock limits the TCP ports")
        } else {
            line(
                Level::Warning,
                "network: Landlock does not limit the TCP ports. It needs Linux 6.7",
            )
        },
    ]
}

fn mount_points(mounts: &str) -> Vec<PathBuf> {
    mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .map(unescape)
        .collect()
}

fn unescape(field: &str) -> PathBuf {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((first, tail)) = rest.split_first() {
        let code = (*first == b'\\')
            .then(|| tail.get(..3))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        bytes.push(code.unwrap_or(*first));
        rest = match code {
            Some(_) => tail.get(3..).unwrap_or_default(),
            None => tail,
        };
    }
    std::ffi::OsString::from_vec(bytes).into()
}

pub struct Isolation {
    hub: HubAddress,
    relay: Option<HubRelay>,
    known: Vec<IpAddr>,
    no_tunnel: bool,
}

impl Isolation {
    pub fn new(config: &Config) -> Self {
        Self {
            hub: config.hub.clone(),
            relay: config.hub_relay.clone(),
            known: Vec::new(),
            no_tunnel: false,
        }
    }

    /// Without `may_call_hub`, no connection to the hub is opened, and the line about it is missing.
    pub fn check(&mut self, may_call_hub: bool) -> Vec<Line> {
        self.no_tunnel = false;
        self.look(may_call_hub).unwrap_or_else(|error| {
            vec![line(
                Level::Fail,
                format!("network: the kernel does not show the network: {error}"),
            )]
        })
    }

    pub fn check_when_the_vpn_is_up(&mut self, stop: &Stop, wait: Duration) -> Vec<Line> {
        let started = Instant::now();
        loop {
            let lines = self.check(true);
            if !self.no_tunnel || started.elapsed() >= wait || stop.wait(VPN_START_POLL) {
                return lines;
            }
        }
    }

    fn look(&mut self, may_call_hub: bool) -> io::Result<Vec<Line>> {
        let netlink = Netlink::open()?;
        let links = netlink.links()?;
        if links.iter().any(|link| link.kind == LinkKind::Host) {
            return Ok(vec![line(
                Level::Fail,
                "network: this is the network of the Docker host. Remove network_mode: host",
            )]);
        }
        let mut exits = netlink.exits()?;
        let addresses = netlink.addresses()?;
        let foreign = foreign(netlink.attached()?, &addresses, &links);
        let Some(relay) = self.relay.clone() else {
            let mut lines = self.look_at_vpn(&netlink, &links, &exits, &addresses, may_call_hub)?;
            lines.extend(judge_foreign(&foreign, &links));
            return Ok(lines);
        };
        exits.extend(foreign);
        self.known.extend(look_up(&relay.host, relay.port));
        let suspects = self.suspects(&addresses, &[]);
        let mut strangers = strangers(&netlink, &suspects, relay.port)?;
        if !strangers.is_empty() {
            self.known.extend(look_up(&relay.host, relay.port));
            strangers.retain(|ip| !self.known.contains(ip));
        }
        let containers = containers(&strangers, &addresses, &names::network_of);
        strangers.retain(|ip| !containers.contains(ip));
        self.known.extend(&containers);
        self.known.sort();
        self.known.dedup();
        let mut lines = vec![judge_exits(&exits, &links), judge_strangers(&strangers)];
        lines.extend(judge_containers(&containers));
        Ok(lines)
    }

    fn look_at_vpn(
        &mut self,
        netlink: &Netlink,
        links: &[Link],
        exits: &[Route],
        addresses: &[Address],
        may_call_hub: bool,
    ) -> io::Result<Vec<Line>> {
        let port = self.hub.port;
        let found = look_up(&self.hub.host, port);
        if !found.is_empty() {
            self.known = found;
        }
        let mut ways = Vec::new();
        for ip in &self.known {
            let index = netlink.way_to(*ip)?.and_then(|way| way.link);
            ways.extend(links.iter().filter(|link| Some(link.index) == index));
        }
        let tunnel = judge_ways(&self.known, &ways);
        self.no_tunnel = tunnel.level == Level::Fail;
        if self.no_tunnel {
            return Ok(vec![tunnel]);
        }
        let near = addresses
            .iter()
            .filter(|address| outside(links, address.link));
        let gateways = exits
            .iter()
            .filter(|exit| exit.link.is_some_and(|index| outside(links, index)))
            .filter_map(|exit| exit.gateway)
            .collect::<Vec<_>>();
        let suspects = self.suspects(&near.cloned().collect::<Vec<_>>(), &gateways);
        let mut homes = Vec::new();
        for (ip, network, prefix) in HOME_NETWORKS {
            homes.extend(netlink.way_to(ip)?.map(|way| Route {
                target: Some(network),
                prefix,
                ..way
            }));
        }
        let hub = [IpAddr::is_ipv4, IpAddr::is_ipv6]
            .iter()
            .filter(|_| may_call_hub)
            .filter_map(|family| self.known.iter().find(|ip| family(ip)))
            .map(|ip| SocketAddr::new(*ip, port))
            .collect::<Vec<_>>();
        let call = |link| hub.iter().map(move |hub| Call::start(*hub, link));
        let mut hosts = calls(&suspects, port);
        let mut through = call(None).collect::<Vec<_>>();
        let mut bypasses = links
            .iter()
            .filter(|link| link.kind.is_outside())
            .flat_map(|link| call(Some(link.name.as_str())))
            .collect::<Vec<_>>();
        let started = Instant::now();
        while [&mut hosts, &mut through, &mut bypasses]
            .into_iter()
            .flatten()
            .any(|call| call.reply() == Reply::Pending)
            && started.elapsed() < BYPASS_WAIT
        {
            thread::sleep(REPLY_POLL);
        }
        let mut lines = vec![tunnel, judge_routes(exits, &homes, links)];
        if may_call_hub {
            lines.push(judge_bypasses(&tried(&mut bypasses), &tried(&mut through)));
        }
        lines.push(judge_docker_host(&tried(&mut hosts)));
        Ok(lines)
    }

    fn suspects(&self, own: &[Address], gateways: &[IpAddr]) -> Vec<IpAddr> {
        let mut suspects = own.iter().flat_map(ends).collect::<Vec<_>>();
        suspects.extend(gateways);
        suspects.sort();
        suspects.dedup();
        suspects.retain(|ip| !self.known.contains(ip) && own.iter().all(|own| own.ip != *ip));
        suspects
    }
}

fn look_up(host: &str, port: u16) -> Vec<IpAddr> {
    (host, port)
        .to_socket_addrs()
        .map(|found| found.map(|address| address.ip()).collect())
        .unwrap_or_default()
}

fn ends(own: &Address) -> Vec<IpAddr> {
    match own.ip {
        IpAddr::V4(ip) if !ip.is_loopback() && own.prefix < 31 => {
            let hosts = u32::MAX.checked_shr(own.prefix.into()).unwrap_or(0);
            let network = u32::from(ip) & !hosts;
            [network | 1, network | (hosts ^ 1)]
                .map(|ip| Ipv4Addr::from(ip).into())
                .to_vec()
        }
        IpAddr::V6(ip) if !ip.is_loopback() && !ip.is_unicast_link_local() && own.prefix < 127 => {
            let hosts = u128::MAX.checked_shr(own.prefix.into()).unwrap_or(0);
            vec![Ipv6Addr::from((u128::from(ip) & !hosts) | 1).into()]
        }
        _ => Vec::new(),
    }
}

fn calls(targets: &[IpAddr], port: u16) -> Vec<Call> {
    targets
        .iter()
        .flat_map(|ip| [port, DNS_PORT].map(|port| Call::start(SocketAddr::new(*ip, port), None)))
        .collect()
}

fn strangers(netlink: &Netlink, suspects: &[IpAddr], port: u16) -> io::Result<Vec<IpAddr>> {
    let mut calls = calls(suspects, port);
    let started = Instant::now();
    loop {
        thread::sleep(REPLY_POLL);
        let replied = calls
            .iter_mut()
            .filter_map(|call| answered(call.reply()).then(|| call.target.ip()))
            .collect::<Vec<_>>();
        let neighbours = netlink.neighbours()?;
        let seen = |ip: &IpAddr, state| neighbours.contains(&(*ip, state));
        let mut strangers = suspects.to_vec();
        strangers.retain(|ip| replied.contains(ip) || seen(ip, Neighbour::Answered));
        let unsure = suspects.iter().any(|ip| seen(ip, Neighbour::Unsure));
        let wait = if unsure { NEIGHBOUR_WAIT } else { REPLY_WAIT };
        if strangers.len() == suspects.len() || started.elapsed() >= wait {
            strangers.extend(suspects.iter().filter(|ip| seen(ip, Neighbour::Unsure)));
            return Ok(strangers);
        }
    }
}

/// Those that Docker names as containers in a network of the agent. In a network without a
/// gateway address, Docker gives the first address to a container.
fn containers(
    strangers: &[IpAddr],
    own: &[Address],
    network_of: &dyn Fn(IpAddr) -> Option<Vec<u8>>,
) -> Vec<IpAddr> {
    let mut found = strangers.to_vec();
    if !found.is_empty() {
        let networks = own
            .iter()
            .filter(|own| !own.ip.is_loopback())
            .filter_map(|own| network_of(own.ip))
            .collect::<Vec<_>>();
        found.retain(|ip| network_of(*ip).is_some_and(|name| networks.contains(&name)));
    }
    found
}

fn judge_containers(containers: &[IpAddr]) -> Option<Line> {
    (!containers.is_empty()).then(|| {
        line(
            Level::Warning,
            "network: there is another container at an address where Docker normally puts its host. The agent can reach it, and through a fault in it all that it can reach",
        )
    })
}

fn answered(reply: Reply) -> bool {
    matches!(reply, Reply::Connected | Reply::Refused)
}

fn link_name<'a>(route: &Route, links: &'a [Link]) -> &'a str {
    links
        .iter()
        .find(|link| Some(link.index) == route.link)
        .map_or("another network", |link| link.name.as_str())
}

fn outside(links: &[Link], index: u32) -> bool {
    links
        .iter()
        .any(|link| link.index == index && link.kind.is_outside())
}

fn network(own: &Address) -> IpAddr {
    let bits = u32::from(own.prefix);
    match own.ip {
        IpAddr::V4(ip) => {
            let hosts = u32::MAX.checked_shr(bits).unwrap_or(0);
            Ipv4Addr::from(u32::from(ip) & !hosts).into()
        }
        IpAddr::V6(ip) => {
            let hosts = u128::MAX.checked_shr(bits).unwrap_or(0);
            Ipv6Addr::from(u128::from(ip) & !hosts).into()
        }
    }
}

/// Networks without a gateway in between, except the own networks that Docker made.
fn foreign(mut attached: Vec<Route>, own: &[Address], links: &[Link]) -> Vec<Route> {
    attached.retain(|route| {
        let link = links.iter().find(|link| Some(link.index) == route.link);
        let is_own = own.iter().any(|own| {
            (Some(own.link), Some(network(own)), own.prefix)
                == (route.link, route.target, route.prefix)
        });
        link.is_none_or(|link| match link.kind {
            LinkKind::Shared => true,
            kind => kind.is_outside() && !is_own,
        })
    });
    attached
}

fn named(routes: &[&Route], links: &[Link]) -> String {
    let mut names = routes
        .iter()
        .map(|route| {
            let target = route.target.map(|ip| ip.to_string());
            format!(
                "{}/{} through {}",
                target.as_deref().unwrap_or("?"),
                route.prefix,
                link_name(route, links)
            )
        })
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names.join(", ")
}

fn judge_foreign(foreign: &[Route], links: &[Link]) -> Option<Line> {
    let names = named(&foreign.iter().collect::<Vec<_>>(), links);
    (!foreign.is_empty()).then(|| {
        line(
            Level::Warning,
            format!(
                "network: all devices in {names} can be reached directly. Connect the VPN container only to normal Docker networks, not to macvlan or ipvlan"
            ),
        )
    })
}

fn judge_routes(exits: &[Route], homes: &[Route], links: &[Link]) -> Line {
    let past = exits
        .iter()
        .filter(|exit| exit.prefix != 0)
        .chain(homes)
        .filter(|route| route.leaves && route.link.is_none_or(|index| outside(links, index)))
        .collect::<Vec<_>>();
    let names = named(&past, links);
    // Only the question about the home networks gives this target: it is the default route for IPv6.
    let (_, home_v6, bits_v6) = HOME_NETWORK_V6;
    let one_address = |route: &&Route| {
        let bits = route.target.map(|ip| if ip.is_ipv4() { 32 } else { 128 });
        bits == Some(route.prefix)
    };
    if past.is_empty() {
        line(Level::Ok, "network: no route to a network past the VPN")
    } else if past.iter().all(one_address) {
        line(
            Level::Warning,
            format!(
                "network: there is a route past the VPN to {names}. That is right only for the server of the VPN"
            ),
        )
    } else if past
        .iter()
        .all(|route| (route.target, route.prefix) == (Some(home_v6), bits_v6))
    {
        line(
            Level::Fail,
            format!(
                "network: IPv6 goes past the VPN, also to {names}. Use a Docker network without IPv6 for the VPN container"
            ),
        )
    } else {
        line(
            Level::Fail,
            format!(
                "network: there is a route past the VPN to {names}. Remove it: in gluetun, FIREWALL_OUTBOUND_SUBNETS makes such routes"
            ),
        )
    }
}

fn judge_exits(exits: &[Route], links: &[Link]) -> Line {
    let mut names = exits
        .iter()
        .map(|exit| link_name(exit, links))
        .collect::<Vec<_>>();
    names.dedup();
    choose(
        names.is_empty(),
        "network: the relay is the only way out",
        &format!(
            "network: there is a way out through {}. Connect the agent only to the isolated network",
            names.join(", ")
        ),
    )
}

fn judge_strangers(strangers: &[IpAddr]) -> Line {
    choose(
        strangers.is_empty(),
        "network: the Docker host does not answer",
        &format!(
            "network: {} answers, probably the Docker host. The network needs gateway_mode_ipv4: isolated and Docker 28, and no other containers",
            list(strangers)
        ),
    )
}

fn judge_ways(hub: &[IpAddr], ways: &[&Link]) -> Line {
    if hub.is_empty() {
        return line(
            Level::Fail,
            "network: the name of the hub cannot be looked up. Is the VPN running?",
        );
    }
    let open = ways.iter().find(|link| link.kind != LinkKind::Tunnel);
    match (open, ways.first()) {
        (Some(open), _) => line(
            Level::Fail,
            format!(
                "network: the way to the hub is {}, not a VPN. Use one of the setups in docs/paranoid.md",
                open.name
            ),
        ),
        (None, Some(tunnel)) => line(
            Level::Ok,
            format!("network: the way to the hub is the VPN ({})", tunnel.name),
        ),
        (None, None) => line(
            Level::Fail,
            "network: there is no way to the hub. Is the VPN running?",
        ),
    }
}

type Tried = (IpAddr, Option<String>, Reply);

fn tried(calls: &mut [Call]) -> Vec<Tried> {
    calls
        .iter_mut()
        .map(|call| (call.target.ip(), call.link.clone(), call.reply()))
        .collect()
}

fn judge_bypasses(past: &[Tried], through: &[Tried]) -> Line {
    let with = |reply| {
        let (_, link, _) = past.iter().find(|(_, _, found)| *found == reply)?;
        link.as_deref()
    };
    let up = |hub| {
        through
            .iter()
            .any(|(ip, _, reply)| ip == hub && answered(*reply))
    };
    let unclear = past
        .iter()
        .any(|(hub, _, reply)| matches!(reply, Reply::Silent | Reply::Pending) && !up(hub));
    if let Some(link) = with(Reply::Connected) {
        line(
            Level::Fail,
            format!(
                "network: the hub also answers through {link}, past the VPN. The VPN container needs a kill switch"
            ),
        )
    } else if let Some(link) = with(Reply::Refused) {
        line(
            Level::Warning,
            format!(
                "network: a connection through {link}, past the VPN, was refused. It is not clear by whom"
            ),
        )
    } else if with(Reply::Untested).is_some() {
        line(
            Level::Warning,
            "network: cannot test the way past the VPN. It needs Linux 5.7",
        )
    } else if unclear {
        line(
            Level::Warning,
            "network: cannot test the way past the VPN now: the hub does not answer through the VPN either",
        )
    } else {
        line(Level::Ok, "network: the hub answers only through the VPN")
    }
}

fn judge_docker_host(tried: &[Tried]) -> Line {
    if tried.iter().any(|(_, _, reply)| answered(*reply)) {
        return line(
            Level::Warning,
            "network: the Docker host probably answers. The relay setup in docs/paranoid.md closes this",
        );
    }
    line(Level::Ok, "network: the Docker host does not answer")
}

fn list(ips: &[IpAddr]) -> String {
    let mut ips = ips.iter().map(IpAddr::to_string).collect::<Vec<_>>();
    ips.dedup();
    ips.join(", ")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    const STATUS: &str = "Name:\tkino-donor\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\nCapBnd:\t0000000000000000\nNoNewPrivs:\t1\nSeccomp:\t2\n";
    const MOUNTS: &str = "1 0 0:50 / / ro - overlay overlay ro\n2 1 8:1 /films /media/movies ro - ext4 /dev/sda1 rw\n3 2 8:2 / /media/movies/New\\040films ro - ext4 /dev/sdb1 rw\n";

    fn levels(lines: &[Line]) -> Vec<Level> {
        lines.iter().map(|line| line.level).collect()
    }

    fn fails(lines: &[Line]) -> Vec<&str> {
        lines
            .iter()
            .filter(|line| line.level == Level::Fail)
            .map(|line| line.text.as_str())
            .collect()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn link(index: u32, name: &str, kind: LinkKind) -> Link {
        Link {
            index,
            name: name.to_owned(),
            kind,
        }
    }

    fn route(link: u32, target: &str, prefix: u8) -> Route {
        Route {
            link: Some(link),
            gateway: Some(ip("172.17.0.1")),
            target: Some(ip(target)),
            prefix,
            leaves: true,
        }
    }

    #[test]
    fn a_route_past_the_vpn_fails_and_one_to_a_single_address_warns() {
        let links = [
            link(3, "tun0", LinkKind::Tunnel),
            link(7, "eth0", LinkKind::Other),
        ];
        for (past, level, about) in [
            (vec![], Level::Ok, "no route"),
            (
                vec![
                    route(7, "0.0.0.0", 0),
                    route(3, "0.0.0.0", 1),
                    route(3, "10.8.0.0", 16),
                ],
                Level::Ok,
                "no route",
            ),
            (vec![route(7, "128.0.0.0", 1)], Level::Fail, "128.0.0.0/1"),
            (
                vec![route(7, "192.0.2.5", 32)],
                Level::Warning,
                "192.0.2.5/32 through eth0",
            ),
            (
                vec![route(7, "2001:db8::5", 128)],
                Level::Warning,
                "2001:db8::5/128",
            ),
            (
                vec![route(7, "192.168.1.0", 24)],
                Level::Fail,
                "192.168.1.0/24 through eth0",
            ),
            (vec![route(7, "192.168.1.4", 31)], Level::Fail, "/31"),
            (
                vec![route(7, "2001:db8::", 32)],
                Level::Fail,
                "2001:db8::/32",
            ),
            (
                vec![route(7, "192.0.2.5", 32), route(7, "fd00::", 64)],
                Level::Fail,
                "192.0.2.5/32 through eth0, fd00::/64",
            ),
            (
                vec![Route {
                    link: None,
                    ..route(7, "10.0.0.0", 8)
                }],
                Level::Fail,
                "another network",
            ),
        ] {
            let line = judge_routes(&past, &[], &links);
            assert_eq!(line.level, level, "{line}");
            assert!(line.text.contains(about), "{line}");
        }
        let own = Route {
            leaves: false,
            ..route(7, "172.16.0.0", 12)
        };
        let tunnel = route(3, "10.0.0.0", 8);
        let home = route(7, "192.168.0.0", 16);
        let home_v6 = route(7, "fc00::", 7);
        let subnets = "FIREWALL_OUTBOUND_SUBNETS";
        for (exits, homes, level, about) in [
            (vec![], vec![&own, &tunnel], Level::Ok, "no route"),
            (vec![], vec![&own, &tunnel, &home], Level::Fail, subnets),
            (vec![], vec![&own, &home_v6], Level::Fail, "without IPv6"),
            (vec![], vec![&home, &home_v6], Level::Fail, subnets),
            (
                vec![route(7, "fd00::", 8)],
                vec![&home_v6],
                Level::Fail,
                subnets,
            ),
        ] {
            let homes = homes.into_iter().cloned().collect::<Vec<_>>();
            let line = judge_routes(&exits, &homes, &links);
            assert_eq!(line.level, level, "{homes:?}");
            assert!(line.text.contains(about), "{line}");
        }
    }

    #[test]
    fn a_directly_attached_network_that_docker_did_not_make_warns() {
        let links = [
            link(1, "lo", LinkKind::Loopback),
            link(3, "tun0", LinkKind::Tunnel),
            link(7, "eth0", LinkKind::Other),
            link(8, "eth1", LinkKind::Shared),
        ];
        let address = |link, text, prefix| Address {
            link,
            ip: ip(text),
            prefix,
        };
        let own = [
            address(3, "10.8.0.2", 24),
            address(7, "172.18.0.2", 16),
            address(7, "fe80::5", 64),
            address(7, "fd00:1::2", 64),
            address(8, "192.168.1.50", 24),
        ];
        for (attached, about) in [
            (route(1, "127.0.0.0", 8), None),
            (route(3, "10.8.0.0", 24), None),
            (route(3, "10.9.0.0", 16), None),
            (route(7, "172.18.0.0", 16), None),
            (route(7, "fe80::", 64), None),
            (route(7, "fd00:1::", 64), None),
            (
                route(7, "172.16.0.0", 12),
                Some("172.16.0.0/12 through eth0"),
            ),
            (
                route(7, "192.168.1.0", 24),
                Some("192.168.1.0/24 through eth0"),
            ),
            (
                route(8, "192.168.1.0", 24),
                Some("192.168.1.0/24 through eth1"),
            ),
            (
                route(9, "10.1.0.0", 16),
                Some("10.1.0.0/16 through another"),
            ),
        ] {
            let found = foreign(vec![attached.clone()], &own, &links);
            let line = judge_foreign(&found, &links);
            assert_eq!(line.is_some(), about.is_some(), "{attached:?}: {line:?}");
            if let (Some(line), Some(about)) = (line, about) {
                assert_eq!(line.level, Level::Warning);
                assert!(line.text.contains(about), "{line}");
            }
        }
    }

    #[test]
    fn a_name_of_an_interface_cannot_change_the_terminal() {
        let links = [link(7, "e\u{1b}[31mX\n", LinkKind::Other)];
        let away = route(7, "192.168.1.0", 24);
        let hub = [ip("192.0.2.1")];
        let bypass = [(hub[0], Some(links[0].name.clone()), Reply::Connected)];
        for line in [
            judge_routes(std::slice::from_ref(&away), &[], &links),
            judge_exits(std::slice::from_ref(&away), &links),
            judge_foreign(&[away], &links).unwrap(),
            judge_ways(&hub, &[&links[0]]),
            judge_bypasses(&bypass, &[]),
        ] {
            assert!(line.text.contains("e\\u001b[31mX\\n"), "{line}");
            assert!(!line.text.contains(char::is_control), "{line}");
        }
    }

    #[test]
    fn a_warning_stays_the_same_when_other_addresses_answer() {
        let (first, second) = (ip("192.0.2.1"), ip("192.0.2.2"));
        let silent = |hub| (hub, Some("eth0".to_owned()), Reply::Silent);
        let refused = |host| (host, None, Reply::Refused);
        let texts = |found: &[IpAddr]| {
            [
                judge_bypasses(&found.iter().map(|ip| silent(*ip)).collect::<Vec<_>>(), &[]),
                judge_docker_host(&found.iter().map(|ip| refused(*ip)).collect::<Vec<_>>()),
                judge_containers(found).unwrap(),
            ]
        };
        let before = texts(&[first, second]);
        assert_eq!(levels(&before), [Level::Warning; 3]);
        for now in [&[second, first][..], &[first], &[second]] {
            assert_eq!(texts(now), before);
        }
    }

    #[test]
    fn a_blocked_agent_checks_the_way_to_the_hub_without_a_connection_to_it() {
        let hub = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        hub.set_nonblocking(true).unwrap();
        let url = format!("https://{}", hub.local_addr().unwrap());
        let (config, _) = Config::from_lookup(&|name| match name {
            "DONOR_TOKEN" => Some("test-token".into()),
            "HUB_URL" => Some(url.clone().into()),
            _ => None,
        })
        .unwrap();
        let netlink = Netlink::open().unwrap();
        let mut links = netlink.links().unwrap();
        for link in &mut links {
            link.kind = LinkKind::Tunnel;
        }
        for (may_call_hub, calls) in [(false, 0), (true, 1)] {
            let lines = Isolation::new(&config)
                .look_at_vpn(&netlink, &links, &[], &[], may_call_hub)
                .unwrap();
            let about = |text: &str| lines.iter().any(|line| line.text.contains(text));
            assert!(about("the way to the hub is the VPN"), "{lines:?}");
            assert_eq!(about("answers only through the VPN"), may_call_hub);
            assert_eq!(hub.incoming().map_while(Result::ok).count(), calls);
        }
    }

    #[test]
    fn a_huge_file_of_proc_is_not_read_to_its_end() {
        const HUGE: u64 = 64 * 1024 * 1024;
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(HUGE).unwrap();
        let text = read_proc(file.path().to_str().unwrap());
        assert!((text.len() as u64) < HUGE, "{}", text.len());
    }

    #[test]
    fn a_hardened_process_passes_and_each_missing_limit_fails() {
        assert_eq!(levels(&judge_process(STATUS)), [Level::Ok; 4]);
        for (from, to, about) in [
            ("Uid:\t1000", "Uid:\t0", "root"),
            ("1000\nGid", "0\nGid", "root"),
            ("Gid:\t1000", "Gid:\t0", "root"),
            ("Uid", "Other", "root"),
            (
                "CapEff:\t0000000000000000",
                "CapEff:\t0000000000000400",
                "capabilities",
            ),
            (
                "CapPrm:\t0000000000000000",
                "CapPrm:\t0000000000001000",
                "capabilities",
            ),
            (
                "CapBnd:\t0000000000000000",
                "CapBnd:\t00000000a80425fb",
                "capabilities",
            ),
            ("CapBnd", "Other", "capabilities"),
            ("NoNewPrivs:\t1", "NoNewPrivs:\t0", "new rights"),
            ("Seccomp:\t2", "Seccomp:\t0", "seccomp"),
        ] {
            let lines = judge_process(&STATUS.replacen(from, to, 1));
            let fails = fails(&lines);
            assert_eq!(fails.len(), 1, "{from} -> {to}: {fails:?}");
            assert!(fails[0].contains(about), "{from} -> {to}: {fails:?}");
        }
        assert_eq!(fails(&judge_process("")).len(), 4);
    }

    #[test]
    fn the_first_namespaces_of_the_machine_fail() {
        let judge =
            |pid: &str, ipc: &str| levels(&judge_namespaces(Path::new(pid), Path::new(ipc)));
        let (own_pid, own_ipc) = ("pid:[4026536194]", "ipc:[4026535404]");
        let (first_pid, first_ipc) = ("pid:[4026531836]", "ipc:[4026531839]");
        assert_eq!(judge(own_pid, own_ipc), [Level::Ok, Level::Ok]);
        assert_eq!(judge(first_pid, own_ipc), [Level::Fail, Level::Ok]);
        assert_eq!(judge(own_pid, first_ipc), [Level::Ok, Level::Fail]);
        assert_eq!(judge("", ""), [Level::Fail, Level::Fail]);
    }

    #[test]
    fn writable_files_and_a_docker_socket_fail_and_a_database_warns() {
        let judge = |plex: Option<&str>, mounts: &str, writable: &str, present: &str| {
            let (config, _) = Config::from_lookup(&|name| match name {
                "DONOR_TOKEN" => Some("test-token".into()),
                "PLEX_DB" => plex.map(Into::into),
                _ => None,
            })
            .unwrap();
            judge_files(
                &config,
                mounts,
                &|path| path != Path::new(writable),
                &|path| path == Path::new(present),
            )
        };
        assert_eq!(levels(&judge(None, MOUNTS, "", "")), [Level::Ok; 3]);
        for (plex, mounts, writable, present, about) in [
            (None, MOUNTS, "/", "", "read_only: true"),
            (None, MOUNTS, "/media/movies", "", "/media/movies is"),
            (None, MOUNTS, "/media/tv", "", "/media/tv is"),
            (None, MOUNTS, "/media/movies/New films", "", "/New films is"),
            (
                Some("/plex/a.db"),
                MOUNTS,
                "/plex/a.db",
                "",
                "/plex/a.db is",
            ),
            (None, MOUNTS, "", "/run/docker.sock", "socket of"),
            (None, MOUNTS, "", "/run/podman/podman.sock", "socket of"),
            (
                None,
                MOUNTS,
                "",
                "/run/containerd/containerd.sock",
                "socket of",
            ),
            (
                None,
                "4 1 0:9 /docker.sock /tmp/x rw - tmpfs tmpfs rw",
                "",
                "",
                "socket of",
            ),
            (
                None,
                "4 1 0:9 /user/1000/podman/podman.sock /tmp/x rw - tmpfs tmpfs rw",
                "",
                "",
                "socket of",
            ),
            (
                None,
                "4 1 0:9 / /host/run ro - tmpfs tmpfs rw",
                "",
                "/host/run/docker.sock",
                "socket of",
            ),
            (
                None,
                "4 1 0:9 / /host/run ro - tmpfs tmpfs rw",
                "",
                "/host/run/containerd/containerd.sock",
                "socket of",
            ),
            (
                None,
                "4 1 8:1 / /host ro - ext4 /dev/sda1 rw",
                "",
                "/host/run/podman/podman.sock",
                "socket of",
            ),
            (None, "", "", "", "cannot be read"),
        ] {
            let lines = judge(plex, mounts, writable, present);
            let fails = fails(&lines);
            assert_eq!(fails.len(), 1, "{about}: {fails:?}");
            assert!(fails[0].contains(about), "{about}: {fails:?}");
        }
        let lines = judge(Some("/plex/a.db"), MOUNTS, "", "");
        assert!(!failed(&lines));
        assert!(
            lines
                .iter()
                .any(|line| line.level == Level::Warning && line.text.contains("/plex/a.db")),
            "{lines:?}"
        );
    }

    #[test]
    fn landlock_must_limit_the_files_and_should_limit_the_ports() {
        let enforced = |files_enforced, network_enforced| Enforced {
            disabled: false,
            abi: Some(3),
            files_enforced,
            network_enforced,
            scope_enforced: false,
            skipped: Vec::new(),
        };
        for (enforced, expected) in [
            (Some(enforced(true, true)), [Level::Ok, Level::Ok]),
            (Some(enforced(true, false)), [Level::Ok, Level::Warning]),
            (Some(enforced(false, false)), [Level::Fail, Level::Warning]),
            (None, [Level::Fail, Level::Warning]),
        ] {
            assert_eq!(levels(&judge_landlock(enforced.as_ref())), expected);
        }
    }

    #[test]
    fn with_a_relay_every_way_out_and_every_stranger_fails() {
        let links = [link(7, "eth1", LinkKind::Other)];
        assert_eq!(judge_exits(&[], &links).level, Level::Ok);
        let exit = route(7, "192.168.1.0", 24);
        let line = judge_exits(&[exit], &links);
        assert_eq!(line.level, Level::Fail);
        assert!(line.text.contains("eth1"), "{line}");
        assert_eq!(judge_strangers(&[]).level, Level::Ok);
        let line = judge_strangers(&[ip("172.18.0.1")]);
        assert_eq!(line.level, Level::Fail);
        assert!(line.text.contains("172.18.0.1"), "{line}");
    }

    #[test]
    fn a_container_on_the_first_address_warns_and_a_named_docker_host_still_fails() {
        let own = [("127.0.0.1", 8), ("172.18.0.3", 16)].map(|(text, prefix)| Address {
            link: 2,
            ip: ip(text),
            prefix,
        });
        let first = ip("172.18.0.1");
        for (name_of_first, is_container) in [
            (Some("kino_isolated"), true),
            (Some("local"), false),
            (None, false),
        ] {
            let network_of = |asked: IpAddr| {
                let name = match asked.to_string().as_str() {
                    "172.18.0.3" => Some("kino_isolated"),
                    "127.0.0.1" => Some("local"),
                    _ => name_of_first,
                };
                name.map(|name| name.as_bytes().to_vec())
            };
            let found = containers(&[first], &own, &network_of);
            assert_eq!(found == [first], is_container, "{name_of_first:?}");
        }
        let nobody = |_: IpAddr| -> Option<Vec<u8>> { None };
        assert!(containers(&[first], &own, &nobody).is_empty());
        assert!(judge_containers(&[]).is_none());
        let line = judge_containers(&[first]).unwrap();
        assert_eq!(line.level, Level::Warning);
    }

    #[test]
    fn the_way_to_every_address_of_the_hub_must_be_a_tunnel() {
        let tunnel = link(3, "tun0", LinkKind::Tunnel);
        let open = link(2, "eth0", LinkKind::Other);
        let own = link(1, "lo", LinkKind::Loopback);
        let hub = [ip("192.0.2.1")];
        for (hub, ways, level, about) in [
            (&hub[..], vec![&tunnel], Level::Ok, "tun0"),
            (&hub, vec![&tunnel, &tunnel], Level::Ok, "tun0"),
            (&hub, vec![&tunnel, &open], Level::Fail, "eth0"),
            (&hub, vec![&open], Level::Fail, "eth0"),
            (&hub, vec![&own], Level::Fail, "lo"),
            (&hub, vec![], Level::Fail, "no way"),
            (&[], vec![], Level::Fail, "name"),
        ] {
            let line = judge_ways(hub, &ways);
            assert_eq!(line.level, level, "{line}");
            assert!(line.text.contains(about), "{line}");
        }
    }

    #[test]
    fn a_connection_past_the_vpn_fails_and_a_docker_host_warns() {
        let tried = |replies: &[Reply]| {
            replies
                .iter()
                .map(|reply| (ip("192.0.2.1"), Some("eth0".to_owned()), *reply))
                .collect::<Vec<_>>()
        };
        for (replies, bypass, host) in [
            (&[][..], Level::Ok, Level::Ok),
            (
                &[Reply::Silent, Reply::Pending, Reply::Blocked],
                Level::Ok,
                Level::Ok,
            ),
            (
                &[Reply::Untested, Reply::Connected],
                Level::Fail,
                Level::Warning,
            ),
            (
                &[Reply::Silent, Reply::Refused],
                Level::Warning,
                Level::Warning,
            ),
            (&[Reply::Untested], Level::Warning, Level::Ok),
        ] {
            let tried = tried(replies);
            for up in [Reply::Connected, Reply::Refused] {
                let through = [(ip("192.0.2.1"), None, up)];
                let line = judge_bypasses(&tried, &through);
                assert_eq!(line.level, bypass, "{replies:?}");
            }
            assert_eq!(judge_docker_host(&tried).level, host, "{replies:?}");
        }
        let other = [(ip("2001:db8::1"), None, Reply::Connected)];
        let down = [(ip("192.0.2.1"), None, Reply::Pending)];
        for (replies, level) in [
            (&[Reply::Silent][..], Level::Warning),
            (&[Reply::Pending], Level::Warning),
            (&[Reply::Blocked], Level::Ok),
            (&[Reply::Pending, Reply::Connected], Level::Fail),
        ] {
            for through in [&other[..], &down, &[]] {
                let line = judge_bypasses(&tried(replies), through);
                assert_eq!(line.level, level, "{replies:?}: {line}");
            }
        }
    }

    #[test]
    fn the_first_and_last_addresses_are_asked_but_not_the_relay_or_the_agent() {
        let address = |text: &str, prefix| Address {
            link: 2,
            ip: ip(text),
            prefix,
        };
        let suspects = |known: &[&str], own: &[Address], gateways: &[IpAddr]| {
            let mut isolation = Isolation::new(
                &Config::from_lookup(&|name| (name == "DONOR_TOKEN").then(|| "t".into()))
                    .unwrap()
                    .0,
            );
            isolation.known = known.iter().map(|text| ip(text)).collect();
            isolation
                .suspects(own, gateways)
                .iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
        };
        let own = [
            address("127.0.0.1", 8),
            address("172.18.5.3", 16),
            address("::1", 128),
            address("fe80::1", 64),
            address("fd00:1::3", 64),
        ];
        assert_eq!(
            suspects(&[], &own, &[]),
            ["172.18.0.1", "172.18.255.254", "fd00:1::1"]
        );
        assert_eq!(
            suspects(&["172.18.0.1", "fd00:1::1"], &own, &[]),
            ["172.18.255.254"]
        );
        assert_eq!(
            suspects(&[], &[address("10.1.1.1", 24)], &[ip("10.1.1.9")]),
            ["10.1.1.9", "10.1.1.254"]
        );
        assert!(suspects(&[], &[address("10.1.1.1", 32)], &[]).is_empty());
    }
}
