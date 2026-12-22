//! The network: an address from DHCP, names from DNS, and TCP connections to other computers.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use muru_crypto::tls::{Read, Session};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::dns::{GetQueryResultError, QueryHandle};
use smoltcp::socket::tcp::{RecvError, State};
use smoltcp::socket::{dhcpv4, dns, tcp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{DnsQueryType, EthernetAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr};

pub trait Card {
    fn address(&self) -> [u8; 6];
    /// Puts the next frame that has arrived into `frame`. False if there is none.
    fn receive(&mut self, frame: &mut Vec<u8>) -> bool;
    fn send(&mut self, frame: &[u8]);
}

const REFUSED: i32 = 14;
const RESET: i32 = 15;
const NO_HOST: i32 = 23;
const INVALID: i32 = 28;
const DOWN: i32 = 38;
const PIPE: i32 = 64;
const PROTOCOL: i32 = 65;
const TIMED_OUT: i32 = 73;

/// How long it can take to find and reach another computer
const PATIENCE_NS: u64 = 15_000_000_000;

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
    names: Vec<IpAddress>,
}

impl Settings {
    /// One setting in each line: `address 10.0.0.2/24`, `router 10.0.0.1`, or `names 10.0.0.1` for a DNS server
    pub fn read(text: &str) -> Settings {
        let mut all = Settings::default();
        for (what, value) in text.lines().filter_map(|l| l.trim().split_once(' ')) {
            let value = value.trim();
            match what {
                "address" => all.address = value.parse().ok(),
                "router" => all.router = value.parse().ok(),
                "names" => all.names.extend(value.parse::<Ipv4Address>().ok().map(IpAddress::from)),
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
    Asking(QueryHandle),
    Open(SocketHandle),
    Failed(i32),
}

struct Line {
    id: u64,
    port: u16,
    /// When to give up connecting or, once `leaving`, sending the rest
    until: u64,
    leaving: bool,
    user: Weak<Connection>,
    stage: Stage,
    /// What encrypts it, and until when both sides have time to agree
    session: Option<(Box<Session>, u64)>,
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
    next: u64,
}

impl Net {
    /// Without a card, only programs on this computer can connect to each other.
    pub fn new(card: Option<Box<dyn Card>>, settings: Settings, seed: u64) -> Net {
        let mut wire = Wire {
            address: card.as_ref().map_or([2, 0, 0, 0, 0, 1], |c| c.address()),
            card,
            own: VecDeque::new(),
            callers: Vec::new(),
        };
        let mut config = Config::new(EthernetAddress(wire.address).into());
        config.random_seed = seed;
        let interface = Interface::new(config, &mut wire, Instant::ZERO);
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = Some(sockets.add(dhcpv4::Socket::new()));
        let dns = sockets.add(dns::Socket::new(&[], vec![]));
        let (lines, doors, next) = (Vec::new(), Vec::new(), seed >> 32);
        let mut net = Net { wire, interface, sockets, dhcp, dns, ready: false, lines, doors, next };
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
                let IpAddress::Ipv4(address) = from.addr;
                self.wire.callers.push((address.octets(), from.port, to.port));
            }
        }
        self.interface.poll(Instant::from_micros((now / 1000) as i64), &mut self.wire, &mut self.sockets);
        self.look_for_address();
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
            all.clear();
            let _ = all.push(IpCidr::new(IpAddress::v4(127, 0, 0, 1), 8));
            _ = address.map(|a| all.push(IpCidr::Ipv4(a)));
        });
        self.interface.routes_mut().remove_default_ipv4_route();
        if let Some(router) = router {
            let _ = self.interface.routes_mut().add_default_ipv4_route(router);
        }
        self.sockets.get_mut::<dns::Socket>(self.dns).update_servers(names);
    }

    /// The address of this computer, once it has one
    pub fn address(&self) -> Option<IpAddress> {
        self.interface.ip_addrs().get(1).map(|a| a.address())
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
        self.lines.push(Line { id, port, until: 0, user: Arc::downgrade(&user), stage, session: None, leaving: false });
        self.open_doors();
        Some(Ok(user))
    }

    pub fn connect(&mut self, name: String, port: u16, now: u64) -> Arc<Connection> {
        self.next += 1;
        let user = Arc::new(Connection(self.next));
        let (id, until) = (self.next, now + PATIENCE_NS);
        self.lines.push(Line {
            id,
            port,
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
        let next = match &self.lines[i].stage {
            Stage::Waiting(name) if name == "localhost" => Some(self.dial(i, IpAddress::v4(127, 0, 0, 1))),
            Stage::Waiting(name) if !self.ready && !name.starts_with("127.") => {
                (late || self.dhcp.is_none()).then_some(Stage::Failed(DOWN))
            }
            Stage::Waiting(name) => Some(match name.parse::<Ipv4Address>() {
                Ok(address) => self.dial(i, address.into()),
                Err(_) => {
                    let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
                    let asked = dns.start_query(self.interface.context(), name, DnsQueryType::A);
                    asked.map_or(Stage::Failed(NO_HOST), Stage::Asking)
                }
            }),
            Stage::Asking(query) => {
                let query = *query;
                let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
                match dns.get_query_result(query) {
                    Ok(addresses) if !addresses.is_empty() => Some(self.dial(i, addresses[0])),
                    Err(GetQueryResultError::Pending) if late => {
                        dns.cancel_query(query);
                        Some(Stage::Failed(TIMED_OUT))
                    }
                    Err(GetQueryResultError::Pending) => None,
                    _ => Some(Stage::Failed(NO_HOST)),
                }
            }
            Stage::Open(handle) => {
                let socket = self.sockets.get_mut::<tcp::Socket>(*handle);
                if late && socket.state() == State::SynSent {
                    self.sockets.remove(*handle);
                    Some(Stage::Failed(TIMED_OUT))
                } else {
                    None
                }
            }
            Stage::Failed(_) => None,
        };
        if let Some(next) = next {
            self.lines[i].stage = next;
        }
    }

    fn dial(&mut self, i: usize, address: IpAddress) -> Stage {
        let mut socket = new_socket();
        // One of the ports for this. Two connections at a time don't get the same one.
        let own = 49152 + (self.lines[i].id % 16384) as u16;
        match socket.connect(self.interface.context(), (address, self.lines[i].port), own) {
            Ok(()) => Stage::Open(self.sockets.add(socket)),
            Err(_) => Stage::Failed(NO_HOST),
        }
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
                socket.close();
                // What was written still has to arrive.
                let done = matches!(socket.state(), State::Closed | State::TimeWait);
                if done || now > self.lines[i].until {
                    self.sockets.remove(handle);
                    return true;
                }
                false
            }
            Stage::Asking(query) => {
                self.sockets.get_mut::<dns::Socket>(self.dns).cancel_query(query);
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
        match self.lines[self.index(c)].stage {
            Stage::Failed(why) => Some(Err(why)),
            Stage::Open(handle) => match self.sockets.get::<tcp::Socket>(handle).state() {
                State::SynSent => None,
                State::Closed => Some(Err(REFUSED)),
                _ => Some(Ok(())),
            },
            _ => None,
        }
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

fn new_socket() -> tcp::Socket<'static> {
    let buffer = || tcp::SocketBuffer::new(vec![0; 65535]);
    let mut socket = tcp::Socket::new(buffer(), buffer());
    // Another computer that is gone without a word is noticed.
    socket.set_keep_alive(Some(Duration::from_secs(30)));
    socket.set_timeout(Some(Duration::from_secs(120)));
    // Small answers aren't held back.
    socket.set_nagle_enabled(false);
    socket
}

/// The card, in the form that smoltcp asks for. What is for this computer itself doesn't get to the card.
struct Wire {
    card: Option<Box<dyn Card>>,
    address: [u8; 6],
    own: VecDeque<Vec<u8>>,
    /// The address and port of the other side of each connection, and the port here
    callers: Vec<([u8; 4], u16, u16)>,
}

impl Wire {
    /// Whether a frame asks for a connection that is there already. The other computer sends that again if it got no answer
    /// in time. Another socket that waits at the port would take it for a new one, and then get all that belongs to the first.
    fn asks_again(&mut self, frame: &[u8]) -> bool {
        if frame.get(12..14) != Some(&[8, 0]) || frame.get(23) != Some(&6) {
            return false;
        }
        let start = 14 + (frame[14] & 15) as usize * 4;
        let Some(&[a, b, c, d]) = frame.get(start..start + 4) else { return false };
        // SYN without ACK
        if frame.get(start + 13).is_none_or(|flags| flags & 0x12 != 2) {
            return false;
        }
        let from = frame[26..30].try_into().unwrap();
        let caller = (from, u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
        let again = self.callers.contains(&caller);
        if !again {
            self.callers.push(caller);
        }
        again
    }

    fn send(&mut self, frame: Vec<u8>) {
        // A question for the address of a computer: ARP, and the IP address at the end is the one asked for.
        let asks = frame.get(12..14) == Some(&[8, 6]) && frame.get(20..22) == Some(&[0, 1]);
        let for_us = asks && (frame[38] == 127 || frame[28..32] == frame[38..42]);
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
            if !self.asks_again(&frame) {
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
