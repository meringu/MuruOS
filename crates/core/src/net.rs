//! The network: addresses from DHCP and from IPv6 routers, names from DNS, TCP, UDP, and `ping`

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use muru_crypto::tls::{Read, Session};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::dns::{GetQueryResultError, QueryHandle};
use smoltcp::socket::tcp::{RecvError, State};
use smoltcp::socket::{dhcpv4, dns, icmp, tcp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, Icmpv4Packet, Icmpv4Repr, Icmpv6Packet, Icmpv6Repr, IpAddress, IpCidr, IpEndpoint,
    Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr,
};

pub trait Card {
    fn address(&self) -> [u8; 6];
    /// Puts the next frame that has arrived into `frame`. False if there is none.
    fn receive(&mut self, frame: &mut Vec<u8>) -> bool;
    fn send(&mut self, frame: &[u8]);
}

const AGAIN: i32 = 6;
const REFUSED: i32 = 14;
const RESET: i32 = 15;
const NO_HOST: i32 = 23;
const INVALID: i32 = 28;
const TOO_LONG: i32 = 35;
const DOWN: i32 = 38;
const PIPE: i32 = 64;
const PROTOCOL: i32 = 65;
const TIMED_OUT: i32 = 73;

/// How long it can take to find and reach another computer
const PATIENCE_NS: u64 = 15_000_000_000;
/// How long to try one address of a computer that has others
const NEXT_ADDRESS_NS: u64 = 2_000_000_000;
/// What fits into one frame, without the headers of Ethernet, IPv6 and UDP
const DATAGRAM: usize = 1500 - 40 - 8;

/// How much of an encrypted connection waits for a program to read it, and for the network to send it
const UNREAD: usize = 1 << 18;
const UNSENT: usize = 1 << 16;

/// Closed when the last program that has it closes it. It can also be a port that waits for connections.
#[derive(Debug)]
pub struct Connection(u64);

/// Addresses that don't come from the network, from the file `/etc/network`
#[derive(Default)]
pub struct Settings {
    address: Option<Ipv4Cidr>,
    router: Option<Ipv4Address>,
    address6: Option<Ipv6Cidr>,
    router6: Option<Ipv6Address>,
    names: Vec<IpAddress>,
}

impl Settings {
    /// One setting in each line: `address 10.0.0.2/24`, `router 10.0.0.1`, or `names 10.0.0.1` for a DNS server. The
    /// addresses can also be those of IPv6.
    pub fn read(text: &str) -> Settings {
        let mut all = Settings::default();
        for (what, value) in text.lines().filter_map(|l| l.trim().split_once(' ')) {
            let value = value.trim();
            match what {
                "address" if value.contains(':') => all.address6 = value.parse().ok(),
                "address" => all.address = value.parse().ok(),
                "router" if value.contains(':') => all.router6 = value.parse().ok(),
                "router" => all.router = value.parse().ok(),
                "names" => all.names.extend(value.parse::<IpAddress>().ok()),
                _ => {}
            }
        }
        all
    }
}

/// A port of this computer that waits for others to connect
struct Door {
    id: u64,
    port: u16,
    user: Weak<Connection>,
    /// Each takes one connection.
    sockets: Vec<SocketHandle>,
}

/// How many connections can wait until the program takes them
const WAITING: usize = 16;

enum Stage {
    /// Until this computer has an address
    Waiting(String),
    /// The questions for its IPv6 and its IPv4 addresses, and what was found so far
    Asking(Vec<QueryHandle>, Vec<IpAddress>),
    Open(SocketHandle),
    /// Only the addresses were asked for.
    Found(Vec<IpAddress>),
    Failed(i32),
}

struct Line {
    id: u64,
    /// 0 if only the addresses are asked for
    port: u16,
    /// Other addresses to try, and when to go on with the next
    others: Vec<IpAddress>,
    next_at: u64,
    /// When to give up connecting or, once `leaving`, sending the rest
    until: u64,
    leaving: bool,
    user: Weak<Connection>,
    stage: Stage,
    /// What encrypts it, and until when both sides have time to agree
    session: Option<(Box<Session>, u64)>,
}

/// A port for datagrams
struct Mailbox {
    id: u64,
    user: Weak<Connection>,
    handle: SocketHandle,
}

/// A question whether a computer is there
struct Echo {
    id: u64,
    user: Weak<Connection>,
    handle: SocketHandle,
    to: IpAddress,
    sent: u64,
    until: u64,
    /// Nanoseconds until the answer, or an error
    result: Option<Result<u64, i32>>,
}

pub struct Net {
    wire: Wire,
    interface: Interface,
    sockets: SocketSet<'static>,
    /// Asks for an address, if there is none in the settings
    dhcp: Option<SocketHandle>,
    dns: SocketHandle,
    ready: bool,
    lines: Vec<Line>,
    doors: Vec<Door>,
    mailboxes: Vec<Mailbox>,
    echoes: Vec<Echo>,
    next: u64,
    /// The DNS servers from the settings or DHCP. Those from IPv6 routers are in `wire`.
    names: Vec<IpAddress>,
}

impl Net {
    /// Without a card, only programs on this computer can connect to each other.
    pub fn new(card: Option<Box<dyn Card>>, settings: Settings, seed: u64) -> Net {
        let mut wire = Wire {
            address: card.as_ref().map_or([2, 0, 0, 0, 0, 1], |c| c.address()),
            card,
            own: VecDeque::new(),
            callers: Vec::new(),
            room: Vec::new(),
            own6: Vec::new(),
            names: Vec::new(),
        };
        let mut config = Config::new(EthernetAddress(wire.address).into());
        config.random_seed = seed;
        config.slaac = wire.card.is_some();
        let mut interface = Interface::new(config, &mut wire, Instant::ZERO);
        interface.update_ip_addrs(|all| {
            let [a, b, c, d, e, f] = wire.address;
            let half = |a, b| u16::from_be_bytes([a, b]);
            let local = Ipv6Address::new(0xfe80, 0, 0, 0, half(a ^ 2, b), half(c, 0xff), half(0xfe, d), half(e, f));
            let _ = all.push(IpCidr::new(Ipv6Address::LOCALHOST.into(), 128));
            let _ = all.push(IpCidr::new(local.into(), 64));
            _ = settings.address6.map(|a| all.push(IpCidr::Ipv6(a)));
        });
        if let Some(router) = settings.router6 {
            let _ = interface.routes_mut().add_default_ipv6_route(router);
        }
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = Some(sockets.add(dhcpv4::Socket::new()));
        let dns = sockets.add(dns::Socket::new(&[], vec![]));
        let (lines, doors, next) = (Vec::new(), Vec::new(), seed >> 32);
        let mut net = Net {
            wire,
            interface,
            sockets,
            dhcp,
            dns,
            ready: false,
            lines,
            doors,
            mailboxes: Vec::new(),
            echoes: Vec::new(),
            next,
            names: Vec::new(),
        };
        net.use_address(settings.address, settings.router, &settings.names);
        if net.ready || net.wire.card.is_none() {
            net.dhcp.take().map(|dhcp| net.sockets.remove(dhcp));
        }
        net
    }

    /// Sends and receives what there is, and goes on with the connections that are being made.
    pub fn poll(&mut self, now: u64) {
        // The connections that are there, so that `Wire` can tell when one is asked for again
        self.wire.callers.clear();
        for (_, socket) in self.sockets.iter() {
            let smoltcp::socket::Socket::Tcp(socket) = socket else { continue };
            if let (Some(from), Some(to)) = (socket.remote_endpoint(), socket.local_endpoint()) {
                self.wire.callers.push((from.addr, from.port, to.port));
            }
        }
        self.wire.room.clear();
        for door in &self.doors {
            let free = |s: &&SocketHandle| self.sockets.get::<tcp::Socket>(**s).state() == State::Listen;
            self.wire.room.push((door.port, door.sockets.iter().filter(free).count()));
        }
        self.wire.own6.clear();
        self.wire.own6.extend(self.interface.ip_addrs().iter().map(|a| a.address()));
        let known = self.wire.names.len();
        self.interface.poll(Instant::from_micros((now / 1000) as i64), &mut self.wire, &mut self.sockets);
        if self.wire.names.len() != known {
            self.use_names();
        }
        self.look_for_address();
        self.look_for_answers(now);
        self.mailboxes.retain(|m| {
            let used = m.user.strong_count() > 0;
            if !used && self.sockets.get::<udp::Socket>(m.handle).send_queue() == 0 {
                self.sockets.remove(m.handle);
                return false;
            }
            true
        });
        self.doors.retain(|door| {
            let used = door.user.strong_count() > 0;
            if !used {
                door.sockets.iter().for_each(|&s| _ = self.sockets.remove(s));
            }
            used
        });
        self.open_doors();
        for i in (0..self.lines.len()).rev() {
            self.carry(i);
            let line = &mut self.lines[i];
            if line.user.strong_count() == 0 && !line.leaving {
                line.leaving = true;
                line.until = now + PATIENCE_NS;
            }
            if self.lines[i].leaving && self.hang_up(i, now) {
                self.lines.swap_remove(i);
            } else {
                self.go_on(i, now);
            }
        }
    }

    fn look_for_address(&mut self) {
        let Some(dhcp) = self.dhcp else { return };
        match self.sockets.get_mut::<dhcpv4::Socket>(dhcp).poll() {
            None => {}
            Some(dhcpv4::Event::Deconfigured) => self.use_address(None, None, &[]),
            Some(dhcpv4::Event::Configured(config)) => {
                let names: Vec<IpAddress> = config.dns_servers.iter().map(|&s| s.into()).collect();
                let (address, router) = (config.address, config.router);
                self.use_address(Some(address), router, &names);
            }
        }
    }

    fn use_address(&mut self, address: Option<Ipv4Cidr>, router: Option<Ipv4Address>, names: &[IpAddress]) {
        self.ready = address.is_some();
        self.interface.update_ip_addrs(|all| {
            all.retain(|a| matches!(a, IpCidr::Ipv6(_)));
            // smoltcp uses the first one for connections beyond the router.
            _ = address.map(|a| all.push(IpCidr::Ipv4(a)));
            let _ = all.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
        });
        self.interface.routes_mut().remove_default_ipv4_route();
        if let Some(router) = router {
            let _ = self.interface.routes_mut().add_default_ipv4_route(router);
        }
        self.names = names.to_vec();
        self.use_names();
    }

    fn use_names(&mut self) {
        let mut all = self.names.clone();
        all.extend(&self.wire.names);
        all.truncate(4);
        self.sockets.get_mut::<dns::Socket>(self.dns).update_servers(&all);
    }

    /// Whether it has an address of IPv6 that works further than the cable
    fn has_ipv6(&self) -> bool {
        let far = |a: &IpCidr| match a.address() {
            IpAddress::Ipv6(a) => !a.is_loopback() && !a.is_unicast_link_local(),
            _ => false,
        };
        self.interface.ip_addrs().iter().any(far)
    }

    /// The addresses of this computer, the routers, the DNS servers and the ports that programs have opened, a line for each
    pub fn describe(&mut self) -> String {
        let mut out = String::new();
        self.interface.ip_addrs().iter().for_each(|a| out += &format!("address {a}\n"));
        self.interface.routes_mut().update(|all| all.iter().for_each(|r| out += &format!("router {}\n", r.via_router)));
        self.names.iter().chain(&self.wire.names).for_each(|a| out += &format!("names {a}\n"));
        self.doors.iter().for_each(|d| out += &format!("tcp {}\n", d.port));
        for m in &self.mailboxes {
            out += &format!("udp {}\n", self.sockets.get::<udp::Socket>(m.handle).endpoint().port);
        }
        for line in &self.lines {
            let Stage::Open(handle) = line.stage else { continue };
            let socket = self.sockets.get::<tcp::Socket>(handle);
            if let (Some(here), Some(there)) = (socket.local_endpoint(), socket.remote_endpoint()) {
                out += &format!("connection {here} {there} {}\n", socket.state());
            }
        }
        out
    }

    fn new_user(&mut self) -> Arc<Connection> {
        self.next += 1;
        Arc::new(Connection(self.next))
    }

    /// Opens a port for datagrams, or any that is free if it is 0. `None` if a program has it already.
    pub fn open_mailbox(&mut self, port: u16) -> Option<Arc<Connection>> {
        let taken = |net: &Net, port| {
            net.mailboxes.iter().any(|m| net.sockets.get::<udp::Socket>(m.handle).endpoint().port == port)
        };
        let port = match port {
            0 => (49152..=u16::MAX).find(|&p| !taken(self, p))?,
            // DHCP has this one.
            68 => return None,
            _ if taken(self, port) => return None,
            _ => port,
        };
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 64], vec![0; 65536]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        socket.bind(port).ok()?;
        let user = self.new_user();
        let handle = self.sockets.add(socket);
        self.mailboxes.push(Mailbox { id: user.0, user: Arc::downgrade(&user), handle });
        Some(user)
    }

    fn mailbox(&mut self, c: &Connection) -> Option<&mut udp::Socket<'static>> {
        let handle = self.mailboxes.iter().find(|m| m.id == c.0)?.handle;
        Some(self.sockets.get_mut(handle))
    }

    /// The next datagram: a line with the address and port that it is from, and what it says. What doesn't fit is lost.
    fn take_datagram(&mut self, c: &Connection, buf: &mut [u8]) -> Option<usize> {
        let (data, about) = self.mailbox(c)?.recv().ok()?;
        let mut all = format!("{} {}\n", about.endpoint.addr, about.endpoint.port).into_bytes();
        all.extend(data);
        let n = all.len().min(buf.len());
        buf[..n].copy_from_slice(&all[..n]);
        Some(n)
    }

    /// Sends one that starts with such a line. It isn't certain that a datagram arrives, or that somebody hears if not.
    fn send_datagram(&mut self, c: &Connection, data: &[u8]) -> Result<usize, i32> {
        let end = data.iter().position(|&b| b == b'\n').ok_or(INVALID)?;
        let to = core::str::from_utf8(&data[..end]).ok().and_then(|line| line.split_once(' ')).ok_or(INVALID)?;
        let address = to.0.parse::<IpAddress>().map_err(|_| INVALID)?;
        let to = IpEndpoint::new(address, to.1.parse().map_err(|_| INVALID)?);
        let text = &data[end + 1..];
        if text.len() > DATAGRAM {
            return Err(TOO_LONG);
        }
        match self.mailbox(c).ok_or(INVALID)?.send_slice(text, to) {
            Ok(()) => Ok(data.len()),
            Err(udp::SendError::BufferFull) => Err(AGAIN),
            Err(udp::SendError::Unaddressable) => Err(NO_HOST),
        }
    }

    /// Asks a computer to answer, as `ping` does.
    pub fn ping(&mut self, address: &str, now: u64, patience: u64) -> Result<Arc<Connection>, i32> {
        let address = through_ipv4(address.parse::<IpAddress>().map_err(|_| INVALID)?);
        let own = self.interface.get_source_address(&address).ok_or(DOWN)?;
        let user = self.new_user();
        let (ident, data) = (user.0 as u16, &[b'm'; 56][..]);
        let buffer = || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 4], vec![0; 1024]);
        let mut socket = icmp::Socket::new(buffer(), buffer());
        socket.bind(icmp::Endpoint::Ident(ident)).map_err(|_| INVALID)?;
        let sums = DeviceCapabilities::default().checksum;
        match (own, address) {
            (IpAddress::Ipv6(own), IpAddress::Ipv6(to)) => {
                let question = Icmpv6Repr::EchoRequest { ident, seq_no: 1, data };
                let space = socket.send(question.buffer_len(), address).map_err(|_| NO_HOST)?;
                question.emit(&own, &to, &mut Icmpv6Packet::new_unchecked(space), &sums);
            }
            _ => {
                let question = Icmpv4Repr::EchoRequest { ident, seq_no: 1, data };
                let space = socket.send(question.buffer_len(), address).map_err(|_| NO_HOST)?;
                question.emit(&mut Icmpv4Packet::new_unchecked(space), &sums);
            }
        }
        let handle = self.sockets.add(socket);
        let (id, until) = (user.0, now + patience);
        self.echoes.push(Echo { id, user: Arc::downgrade(&user), handle, to: address, sent: now, until, result: None });
        Ok(user)
    }

    fn look_for_answers(&mut self, now: u64) {
        for echo in self.echoes.iter_mut().filter(|e| e.result.is_none()) {
            // Only answers with its number get to the socket, but also reports that the computer can't be reached.
            if let Ok((data, from)) = self.sockets.get_mut::<icmp::Socket>(echo.handle).recv() {
                // This computer gets its own question here instead of an answer.
                let answers = matches!(data.first(), Some(0 | 129 | 8 | 128)) && from == echo.to;
                echo.result = Some(if answers { Ok(now - echo.sent) } else { Err(NO_HOST) });
            } else if now > echo.until {
                echo.result = Some(Err(TIMED_OUT));
            }
        }
        self.echoes.retain(|echo| {
            let used = echo.user.strong_count() > 0;
            if !used {
                self.sockets.remove(echo.handle);
            }
            used
        });
    }

    /// How many nanoseconds the answer took. `None` means that there is none yet.
    pub fn answered(&self, c: &Connection) -> Option<Result<u64, i32>> {
        self.echoes.iter().find(|e| e.id == c.0).map_or(Some(Err(INVALID)), |e| e.result)
    }

    /// The addresses for a name, best first. `None` means not yet.
    pub fn found(&self, c: &Connection) -> Option<Result<String, i32>> {
        match &self.lines[self.index(c)].stage {
            Stage::Found(all) => Some(Ok(all.iter().map(|a| a.to_string() + "\n").collect())),
            Stage::Failed(why) => Some(Err(*why)),
            _ => None,
        }
    }

    /// Waits for connections to a port. `None` if a program has it already.
    pub fn listen(&mut self, port: u16) -> Option<Arc<Connection>> {
        if port == 0 || self.doors.iter().any(|d| d.port == port) {
            return None;
        }
        self.next += 1;
        let user = Arc::new(Connection(self.next));
        self.doors.push(Door { id: self.next, port, user: Arc::downgrade(&user), sockets: Vec::new() });
        self.open_doors();
        Some(user)
    }

    /// Makes room for more connections to the ports that wait for them.
    fn open_doors(&mut self) {
        for door in &mut self.doors {
            // What failed before anybody took it
            door.sockets.retain(|&s| {
                let gone = !self.sockets.get::<tcp::Socket>(s).is_open();
                if gone {
                    self.sockets.remove(s);
                }
                !gone
            });
            while door.sockets.len() < WAITING {
                let mut socket = new_socket();
                socket.listen(door.port).expect("the port isn't 0");
                door.sockets.push(self.sockets.add(socket));
            }
        }
    }

    /// The next connection to a port that waits for them, and where it is from. `None` means not yet.
    pub fn accept(&mut self, c: &Connection) -> Option<Result<Arc<Connection>, i32>> {
        let Some(d) = self.doors.iter().position(|d| d.id == c.0) else { return Some(Err(INVALID)) };
        let i = self.doors[d].sockets.iter().position(|&s| self.is_there(s))?;
        let handle = self.doors[d].sockets.remove(i);
        let port = self.doors[d].port;
        self.next += 1;
        let user = Arc::new(Connection(self.next));
        let (stage, id) = (Stage::Open(handle), self.next);
        self.lines.push(Line {
            id,
            port,
            others: Vec::new(),
            next_at: 0,
            until: 0,
            user: Arc::downgrade(&user),
            stage,
            session: None,
            leaving: false,
        });
        self.open_doors();
        Some(Ok(user))
    }

    /// Connects to a port of another computer, or only finds its addresses if the port is 0.
    pub fn connect(&mut self, name: String, port: u16, now: u64) -> Arc<Connection> {
        self.next += 1;
        let user = Arc::new(Connection(self.next));
        let (id, until) = (self.next, now + PATIENCE_NS);
        self.lines.push(Line {
            id,
            port,
            others: Vec::new(),
            next_at: 0,
            until,
            user: Arc::downgrade(&user),
            stage: Stage::Waiting(name),
            session: None,
            leaving: false,
        });
        user
    }

    /// The next step towards a connection
    fn go_on(&mut self, i: usize, now: u64) {
        let late = now > self.lines[i].until;
        let next = match &mut self.lines[i].stage {
            Stage::Waiting(name) => {
                let name = name.trim_start_matches('[').trim_end_matches(']').to_string();
                match name.parse::<IpAddress>() {
                    _ if name == "localhost" => Some(self.try_all(i, vec![IpAddress::v4(127, 0, 0, 1)], now)),
                    Ok(address) if address.is_unicast() && is_own(address) => Some(self.try_all(i, vec![address], now)),
                    _ if !self.ready && !self.has_ipv6() => {
                        (late || self.dhcp.is_none()).then_some(Stage::Failed(DOWN))
                    }
                    Ok(address) => Some(self.try_all(i, vec![address], now)),
                    Err(_) => {
                        // Without an address of the same kind, the other computer can't be reached at one.
                        let kinds = [(self.has_ipv6(), DnsQueryType::Aaaa), (self.ready, DnsQueryType::A)];
                        let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
                        let ask = |kind| dns.start_query(self.interface.context(), &name, kind).ok();
                        let all: Vec<_> = kinds.into_iter().filter(|k| k.0).map(|k| k.1).filter_map(ask).collect();
                        Some(if all.is_empty() { Stage::Failed(NO_HOST) } else { Stage::Asking(all, Vec::new()) })
                    }
                }
            }
            Stage::Asking(queries, found) => {
                let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
                queries.retain(|&query| match dns.get_query_result(query) {
                    Err(GetQueryResultError::Pending) if late => {
                        dns.cancel_query(query);
                        false
                    }
                    Err(GetQueryResultError::Pending) => true,
                    Err(_) => false,
                    Ok(addresses) => {
                        // IPv6 first
                        let at = if matches!(addresses.first(), Some(IpAddress::Ipv6(_))) { 0 } else { found.len() };
                        found.splice(at..at, addresses);
                        false
                    }
                });
                match (queries.is_empty(), core::mem::take(found)) {
                    (true, found) if found.is_empty() => Some(Stage::Failed(if late { TIMED_OUT } else { NO_HOST })),
                    (true, found) => Some(self.try_all(i, found, now)),
                    (false, so_far) => {
                        *found = so_far;
                        None
                    }
                }
            }
            Stage::Open(handle) => {
                let handle = *handle;
                let more = !self.lines[i].others.is_empty();
                let late = late || more && now > self.lines[i].next_at;
                match self.sockets.get::<tcp::Socket>(handle).state() {
                    State::SynSent if late && !more => Some(Stage::Failed(TIMED_OUT)),
                    // Refused, or no answer: the next address
                    State::Closed | State::SynSent if more && (late || !self.is_trying(handle)) => {
                        let others = core::mem::take(&mut self.lines[i].others);
                        Some(self.try_all(i, others, now))
                    }
                    State::Established => {
                        self.lines[i].others.clear();
                        None
                    }
                    _ => None,
                }
                .inspect(|_| _ = self.sockets.remove(handle))
            }
            Stage::Failed(_) | Stage::Found(_) => None,
        };
        if let Some(next) = next {
            self.lines[i].stage = next;
        }
    }

    fn is_trying(&self, handle: SocketHandle) -> bool {
        self.sockets.get::<tcp::Socket>(handle).state() == State::SynSent
    }

    /// Connects to the first of these addresses that is possible, and keeps the others for later.
    fn try_all(&mut self, i: usize, mut addresses: Vec<IpAddress>, now: u64) -> Stage {
        if self.lines[i].port == 0 {
            return Stage::Found(addresses);
        }
        while !addresses.is_empty() {
            let address = through_ipv4(addresses.remove(0));
            let mut socket = new_socket();
            // One of the ports for this. Two connections at a time don't get the same one.
            let own = 49152 + (self.lines[i].id % 16384) as u16;
            if socket.connect(self.interface.context(), (address, self.lines[i].port), own).is_ok() {
                self.lines[i].others = addresses;
                self.lines[i].next_at = now + NEXT_ADDRESS_NS;
                return Stage::Open(self.sockets.add(socket));
            }
        }
        Stage::Failed(NO_HOST)
    }

    /// Ends a connection that no program has any more. True once it is gone.
    fn hang_up(&mut self, i: usize, now: u64) -> bool {
        match self.lines[i].stage {
            Stage::Open(handle) => {
                if let Some((session, _)) = &mut self.lines[i].session {
                    session.close();
                    self.carry(i);
                    let waits = self.lines[i].session.as_mut().is_some_and(|s| !s.0.to_send().is_empty());
                    let open = self.sockets.get_mut::<tcp::Socket>(handle).may_send();
                    if waits && open && now <= self.lines[i].until {
                        return false;
                    }
                }
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                // Nobody will read what still arrives. This tells the other side, which would otherwise wait for room.
                if socket.can_recv() && socket.send_queue() == 0 {
                    socket.abort();
                    return false;
                }
                socket.close();
                // What was written still has to arrive.
                let done = matches!(socket.state(), State::Closed | State::TimeWait);
                if done || now > self.lines[i].until {
                    self.sockets.remove(handle);
                    return true;
                }
                false
            }
            Stage::Asking(ref queries, _) => {
                let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
                queries.iter().for_each(|&query| dns.cancel_query(query));
                true
            }
            _ => true,
        }
    }

    fn index(&self, c: &Connection) -> usize {
        self.lines.iter().position(|l| l.id == c.0).expect("it is kept while a program has it")
    }

    /// Whether the other computer has answered. `None` means not yet.
    pub fn connected(&self, c: &Connection) -> Option<Result<(), i32>> {
        let line = &self.lines[self.index(c)];
        match line.stage {
            Stage::Failed(why) => Some(Err(why)),
            Stage::Open(handle) => match self.sockets.get::<tcp::Socket>(handle).state() {
                State::SynSent => None,
                State::Closed if !line.others.is_empty() => None,
                State::Closed => Some(Err(REFUSED)),
                _ => Some(Ok(())),
            },
            _ => None,
        }
    }

    /// The address and the port of the other computer
    pub fn peer(&self, c: &Connection) -> Option<String> {
        let line = self.lines.iter().find(|l| l.id == c.0)?;
        let Stage::Open(handle) = line.stage else { return None };
        let end = self.sockets.get::<tcp::Socket>(handle).remote_endpoint()?;
        Some(format!("{} {}", end.addr, end.port))
    }

    /// Encrypts everything from now on.
    pub fn encrypt(&mut self, c: &Connection, session: Session, now: u64) {
        let i = self.index(c);
        self.lines[i].session = Some((Box::new(session), now + PATIENCE_NS));
    }

    /// Whether both sides have agreed on the keys, or why not. `None` means not yet.
    pub fn encrypted(&mut self, c: &Connection, now: u64) -> Option<Result<(), String>> {
        let i = self.index(c);
        self.carry(i);
        let line = &self.lines[i];
        let Stage::Open(handle) = line.stage else { return Some(Err("The connection was closed".into())) };
        let (session, until) = line.session.as_ref()?;
        if let Some(why) = session.problem() {
            return Some(Err(why.into()));
        }
        match () {
            _ if session.is_ready() => Some(Ok(())),
            _ if !self.sockets.get::<tcp::Socket>(handle).may_recv() => {
                Some(Err("The other side closed the connection".into()))
            }
            _ if now > *until => Some(Err("There was no answer".into())),
            _ => None,
        }
    }

    /// Moves encrypted bytes between the connection and what decrypts them, as many as there is room for.
    fn carry(&mut self, i: usize) {
        let line = &mut self.lines[i];
        let (Stage::Open(handle), Some((session, _))) = (&line.stage, &mut line.session) else { return };
        let socket = self.sockets.get_mut::<tcp::Socket>(*handle);
        while session.unread() < UNREAD && socket.can_recv() {
            let _ = socket.recv(|data| {
                session.receive(data);
                (data.len(), ())
            });
        }
        while !session.to_send().is_empty() && socket.can_send() {
            let Ok(n) = socket.send_slice(session.to_send()) else { break };
            session.to_send().drain(..n);
        }
    }

    /// How much there is to read, or `None` if reading would have to wait. For a port it is 1 if somebody has connected.
    pub fn ready_to_read(&mut self, c: &Connection) -> Option<usize> {
        if let Some(door) = self.doors.iter().find(|d| d.id == c.0) {
            return door.sockets.iter().any(|&s| self.is_there(s)).then_some(1);
        }
        if let Some(socket) = self.mailbox(c) {
            return socket.can_recv().then_some(socket.recv_queue().max(1));
        }
        self.connected(c)?.ok();
        let i = self.index(c);
        self.carry(i);
        let Stage::Open(handle) = self.lines[i].stage else { return Some(0) };
        let socket = self.sockets.get::<tcp::Socket>(handle);
        match &self.lines[i].session {
            Some((session, _)) if session.unread() > 0 => Some(session.unread()),
            Some((session, _)) => (session.has_ended() || !socket.may_recv()).then_some(0),
            None => (socket.can_recv() || !socket.may_recv()).then_some(socket.recv_queue()),
        }
    }

    /// How much fits, or `None` if writing would have to wait
    pub fn ready_to_write(&mut self, c: &Connection) -> Option<usize> {
        if let Some(socket) = self.mailbox(c) {
            return socket.can_send().then_some(DATAGRAM);
        }
        // While it connects, there is nowhere to write to.
        self.connected(c)?.ok();
        let i = self.index(c);
        let Stage::Open(handle) = self.lines[i].stage else { return Some(0) };
        let socket = self.sockets.get::<tcp::Socket>(handle);
        let room = match &mut self.lines[i].session {
            Some((session, _)) => (session.to_send().len() <= UNSENT).then_some(UNSENT),
            None => socket.can_send().then_some(socket.send_capacity() - socket.send_queue()),
        };
        room.or((!socket.may_send()).then_some(0))
    }

    /// Tells the other side that nothing more comes. Reading still works.
    pub fn finish(&mut self, c: &Connection) {
        if self.mailbox(c).is_some() {
            return;
        }
        let i = self.index(c);
        let Stage::Open(handle) = self.lines[i].stage else { return };
        match &mut self.lines[i].session {
            Some((session, _)) => session.close(),
            None => self.sockets.get_mut::<tcp::Socket>(handle).close(),
        }
        self.carry(i);
    }

    /// Whether somebody has connected
    fn is_there(&self, s: SocketHandle) -> bool {
        matches!(self.sockets.get::<tcp::Socket>(s).state(), State::Established | State::CloseWait)
    }

    /// `Some(Ok(0))` is the end, `None` means that there may be more later.
    pub fn read(&mut self, c: &Connection, buf: &mut [u8]) -> Option<Result<usize, i32>> {
        if self.mailbox(c).is_some() {
            return self.take_datagram(c, buf).map(Ok);
        }
        let i = self.index(c);
        self.carry(i);
        let Stage::Open(handle) = self.lines[i].stage else { return Some(Err(RESET)) };
        if let Some((session, _)) = &mut self.lines[i].session {
            return match session.read(buf) {
                Read::Bytes(n) => Some(Ok(n)),
                Read::End => Some(Ok(0)),
                Read::Failed => Some(Err(PROTOCOL)),
                // Someone else may have cut the connection, so this isn't an end like any other.
                Read::Later if !self.sockets.get::<tcp::Socket>(handle).may_recv() => Some(Err(RESET)),
                Read::Later => None,
            };
        }
        match self.sockets.get_mut::<tcp::Socket>(handle).recv_slice(buf) {
            Ok(0) if !buf.is_empty() => None,
            Ok(n) => Some(Ok(n)),
            Err(RecvError::Finished) => Some(Ok(0)),
            Err(RecvError::InvalidState) => Some(Err(RESET)),
        }
    }

    /// `None` means that nothing fits until some of it was sent.
    pub fn write(&mut self, c: &Connection, data: &[u8]) -> Option<Result<usize, i32>> {
        if self.mailbox(c).is_some() {
            return Some(self.send_datagram(c, data)).filter(|r| *r != Err(AGAIN));
        }
        let i = self.index(c);
        let Stage::Open(handle) = self.lines[i].stage else { return Some(Err(RESET)) };
        if let Some((session, _)) = &mut self.lines[i].session {
            if session.problem().is_some() || !self.sockets.get::<tcp::Socket>(handle).may_send() {
                return Some(Err(PIPE));
            }
            if !data.is_empty() && session.to_send().len() > UNSENT {
                return None;
            }
            let n = session.write(data);
            self.carry(i);
            return if n == 0 && !data.is_empty() { None } else { Some(Ok(n)) };
        }
        match self.sockets.get_mut::<tcp::Socket>(handle).send_slice(data) {
            Ok(0) if !data.is_empty() => None,
            Ok(n) => Some(Ok(n)),
            Err(_) => Some(Err(PIPE)),
        }
    }
}

/// Whether an address means the computer itself, which needs no network
fn is_own(address: IpAddress) -> bool {
    match address {
        IpAddress::Ipv4(a) => a.is_loopback(),
        IpAddress::Ipv6(a) => a.is_loopback(),
    }
}

/// `::1` is the same computer as 127.0.0.1, but smoltcp sends nothing to it.
fn through_ipv4(address: IpAddress) -> IpAddress {
    if address == Ipv6Address::LOCALHOST.into() {
        IpAddress::v4(127, 0, 0, 1)
    } else {
        address
    }
}

fn new_socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; 65535]);
    let mut socket = tcp::Socket::new(buffer(), buffer());
    // Another computer that is gone without a word is noticed.
    socket.set_keep_alive(Some(Duration::from_secs(30)));
    socket.set_timeout(Some(Duration::from_secs(120)));
    // Small answers aren't held back.
    socket.set_nagle_enabled(false);
    // The network of the website sends the next packet only when it knows that the last one has arrived.
    socket.set_ack_delay(None);
    socket
}

/// The card, in the form that smoltcp asks for. What is for this computer itself doesn't get to the card.
struct Wire {
    card: Option<Box<dyn Card>>,
    address: [u8; 6],
    own: VecDeque<Vec<u8>>,
    /// The address and port of the other side of each connection, and the port here
    callers: Vec<(IpAddress, u16, u16)>,
    /// How many more connections each port that waits for them can take now
    room: Vec<(u16, usize)>,
    /// The addresses of this computer
    own6: Vec<IpAddress>,
    /// DNS servers that IPv6 routers have told
    names: Vec<IpAddress>,
}

/// The kinds of frames, after the two addresses in one
const IPV4: [u8; 2] = [0x08, 0];
const ARP: [u8; 2] = [0x08, 0x06];
const IPV6: [u8; 2] = [0x86, 0xdd];

/// An IPv6 address in a frame
fn address6(frame: &[u8], at: usize) -> Option<IpAddress> {
    let octets: [u8; 16] = frame.get(at..at + 16)?.try_into().ok()?;
    Some(Ipv6Address::from(octets).into())
}

impl Wire {
    /// Whether a frame asks for a connection that is there already, or for which there is no room yet. The other computer
    /// sends that again if it got no answer in time. In the first case, another socket that waits at the port would take it
    /// for a new one, and then get all that belongs to the first. In the second one smoltcp would refuse the connection.
    fn is_too_early(&mut self, frame: &[u8]) -> bool {
        let kind = frame.get(12..14).unwrap_or_default();
        let (from, start) = match (frame.get(14), frame.get(20), frame.get(23)) {
            (Some(first), _, Some(6)) if kind == IPV4 => {
                (Some(IpAddress::v4(frame[26], frame[27], frame[28], frame[29])), 14 + (first & 15) as usize * 4)
            }
            (_, Some(6), _) if kind == IPV6 => (address6(frame, 22), 54),
            _ => return false,
        };
        let (Some(from), Some(&[a, b, c, d])) = (from, frame.get(start..start + 4)) else { return false };
        // SYN without ACK
        if frame.get(start + 13).is_none_or(|flags| flags & 0x12 != 2) {
            return false;
        }
        let caller = (from, u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
        if self.callers.contains(&caller) {
            return true;
        }
        if let Some((_, room)) = self.room.iter_mut().find(|(port, _)| *port == caller.2) {
            if *room == 0 {
                return true;
            }
            *room -= 1;
        }
        self.callers.push(caller);
        false
    }

    /// Keeps the DNS servers in what an IPv6 router tells everybody. smoltcp takes only the addresses from that.
    fn learn_names(&mut self, frame: &[u8]) {
        const ADVERTISEMENT: u8 = 134;
        const SERVERS: u8 = 25;
        // Only a router on this cable can send one with this limit.
        let is_one = frame.len() > 70 && frame[12..14] == IPV6 && frame[20] == 58 && frame[21] == 255;
        if !is_one || frame[54] != ADVERTISEMENT {
            return;
        }
        let mut at = 70;
        while let Some(&[kind, length]) = frame.get(at..at + 2) {
            let end = at + length as usize * 8;
            if length == 0 || end > frame.len() {
                return;
            }
            if kind == SERVERS {
                for name in (at + 8..end).step_by(16).filter_map(|at| address6(frame, at)) {
                    if self.names.len() < 4 && !self.names.contains(&name) {
                        self.names.push(name);
                    }
                }
            }
            at = end;
        }
    }

    fn send(&mut self, frame: Vec<u8>) {
        // A question for the card that has an address: ARP, where the IP address at the end is the one asked for, or the
        // same in IPv6.
        let asks = frame.get(12..14) == Some(&ARP) && frame.get(20..22) == Some(&[0, 1]);
        let asks6 = frame.get(12..14) == Some(&IPV6) && frame.get(20) == Some(&58) && frame.get(54) == Some(&135);
        let for_us = asks && (frame[38] == 127 || frame[28..32] == frame[38..42])
            || asks6 && address6(&frame, 62).is_some_and(|a| self.own6.contains(&a));
        if frame[..6] == self.address || for_us {
            self.own.push_back(frame);
        } else if let Some(card) = &mut self.card {
            card.send(&frame);
        }
    }
}

struct Received(Vec<u8>);

struct Sending<'a>(&'a mut Wire);

impl Device for Wire {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sending<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Received, Sending<'_>)> {
        let frame = loop {
            let frame = self.own.pop_front().or_else(|| {
                let mut frame = Vec::new();
                self.card.as_mut()?.receive(&mut frame).then_some(frame)
            })?;
            self.learn_names(&frame);
            if !self.is_too_early(&frame) {
                break frame;
            }
        };
        Some((Received(frame), Sending(self)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Sending<'_>> {
        Some(Sending(self))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut all = DeviceCapabilities::default();
        all.medium = Medium::Ethernet;
        all.max_transmission_unit = 1514;
        all
    }
}

impl smoltcp::phy::RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl smoltcp::phy::TxToken for Sending<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.send(frame);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::rc::Rc;
    use core::cell::RefCell;

    /// A cable with an IPv6 router that has the prefix 2001:db8:: and the DNS server 2001:db8::53
    #[derive(Clone, Default)]
    struct Router(Rc<RefCell<VecDeque<Vec<u8>>>>);

    impl Card for Router {
        fn address(&self) -> [u8; 6] {
            [2, 0, 0, 0, 0, 9]
        }
        fn receive(&mut self, frame: &mut Vec<u8>) -> bool {
            self.0.borrow_mut().pop_front().map(|f| *frame = f).is_some()
        }
        fn send(&mut self, frame: &[u8]) {
            // Only when a computer asks for routers
            if frame[12..14] != IPV6 || frame[20] != 58 || frame[54] != 133 {
                return;
            }
            let router = Ipv6Address::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
            let everybody = Ipv6Address::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
            let prefix = Ipv6Address::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0).octets();
            let mut text = vec![134, 0, 0, 0, 64, 0, 7, 8, 0, 0, 0, 0, 0, 0, 0, 0];
            text.extend([3, 4, 64, 0xc0, 0, 0, 14, 16, 0, 0, 14, 16, 0, 0, 0, 0]);
            text.extend(prefix);
            text.extend([25, 3, 0, 0, 0, 0, 14, 16]);
            text.extend(prefix);
            *text.last_mut().unwrap() = 0x53;
            Icmpv6Packet::new_unchecked(&mut text[..]).fill_checksum(&router, &everybody);
            let mut out =
                vec![0x33, 0x33, 0, 0, 0, 1, 2, 0, 0, 0, 0, 1, 0x86, 0xdd, 0x60, 0, 0, 0, 0, text.len() as u8, 58, 255];
            out.extend(router.octets());
            out.extend(everybody.octets());
            out.extend(text);
            self.0.borrow_mut().push_back(out);
        }
    }

    #[test]
    fn a_router_gives_ipv6_addresses() {
        let mut net = Net::new(Some(Box::new(Router::default())), Settings::default(), 7);
        assert!(!net.has_ipv6());
        (0..20).for_each(|i| net.poll(i * 500_000_000));
        let text = net.describe();
        for line in ["address 2001:db8::ff:fe00:9/64", "router fe80::1", "names 2001:db8::53"] {
            assert!(text.lines().any(|l| l == line), "{line}: {text}");
        }
        assert!(net.has_ipv6());
    }

    #[test]
    fn connections_beyond_the_router_come_from_the_address_of_the_card() {
        let mut net = Net::new(Some(Box::new(Router::default())), Settings::default(), 7);
        let own = Ipv4Address::new(10, 0, 2, 15);
        net.use_address(Some(Ipv4Cidr::new(own, 24)), Some(Ipv4Address::new(10, 0, 2, 2)), &[]);
        let from = |to| net.interface.get_source_address(&to);
        assert_eq!(from(IpAddress::v4(192, 0, 2, 1)), Some(own.into()));
        assert_eq!(from(IpAddress::v4(127, 0, 0, 1)), Some(IpAddress::v4(127, 0, 0, 1)));
    }
}
