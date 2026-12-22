//! The network: an address from DHCP, names from DNS, and TCP connections to other computers.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium};
use smoltcp::socket::dns::{GetQueryResultError, QueryHandle};
use smoltcp::socket::tcp::{RecvError, State};
use smoltcp::socket::{dhcpv4, dns, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{DnsQueryType, EthernetAddress, IpAddress, IpCidr, Ipv4Address};

pub trait Card {
    fn address(&self) -> [u8; 6];
    /// Puts the next frame that has arrived into `frame`. False if there is none.
    fn receive(&mut self, frame: &mut Vec<u8>) -> bool;
    fn send(&mut self, frame: &[u8]);
}

const REFUSED: i32 = 14;
const RESET: i32 = 15;
const NO_HOST: i32 = 23;
const DOWN: i32 = 38;
const PIPE: i32 = 64;
const TIMED_OUT: i32 = 73;

/// How long it can take to find and reach another computer
const PATIENCE_NS: u64 = 15_000_000_000;

/// Closed when the last program that has it closes it.
#[derive(Debug)]
pub struct Connection(u64);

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
    until: u64,
    user: Weak<Connection>,
    stage: Stage,
}

pub struct Net {
    wire: Wire,
    interface: Interface,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    dns: SocketHandle,
    ready: bool,
    lines: Vec<Line>,
    next: u64,
}

impl Net {
    pub fn new(card: Box<dyn Card>, seed: u64) -> Net {
        let mut wire = Wire(card);
        let mut config = Config::new(EthernetAddress(wire.0.address()).into());
        config.random_seed = seed;
        let interface = Interface::new(config, &mut wire, Instant::ZERO);
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = sockets.add(dhcpv4::Socket::new());
        let dns = sockets.add(dns::Socket::new(&[], vec![]));
        Net { wire, interface, sockets, dhcp, dns, ready: false, lines: Vec::new(), next: seed >> 32 }
    }

    /// Sends and receives what there is, and goes on with the connections that are being made.
    pub fn poll(&mut self, now: u64) {
        self.interface.poll(Instant::from_micros((now / 1000) as i64), &mut self.wire, &mut self.sockets);
        self.look_for_address();
        for i in (0..self.lines.len()).rev() {
            if self.lines[i].user.strong_count() == 0 && self.hang_up(i, now) {
                self.lines.swap_remove(i);
            } else {
                self.go_on(i, now);
            }
        }
    }

    fn look_for_address(&mut self) {
        let Some(event) = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll() else { return };
        self.ready = false;
        self.interface.update_ip_addrs(|all| all.clear());
        self.interface.routes_mut().remove_default_ipv4_route();
        if let dhcpv4::Event::Configured(config) = event {
            self.interface.update_ip_addrs(|all| _ = all.push(IpCidr::Ipv4(config.address)));
            if let Some(router) = config.router {
                let _ = self.interface.routes_mut().add_default_ipv4_route(router);
            }
            let servers: Vec<IpAddress> = config.dns_servers.iter().map(|&s| s.into()).collect();
            self.sockets.get_mut::<dns::Socket>(self.dns).update_servers(&servers);
            self.ready = true;
        }
    }

    pub fn connect(&mut self, name: String, port: u16, now: u64) -> Arc<Connection> {
        self.next += 1;
        let user = Arc::new(Connection(self.next));
        let (id, until) = (self.next, now + PATIENCE_NS);
        self.lines.push(Line { id, port, until, user: Arc::downgrade(&user), stage: Stage::Waiting(name) });
        user
    }

    /// The next step towards a connection
    fn go_on(&mut self, i: usize, now: u64) {
        let late = now > self.lines[i].until;
        let next = match &self.lines[i].stage {
            Stage::Waiting(_) if !self.ready => late.then_some(Stage::Failed(DOWN)),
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
        let buffer = |size| tcp::SocketBuffer::new(vec![0; size]);
        let mut socket = tcp::Socket::new(buffer(65535), buffer(16384));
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

    fn line(&self, c: &Connection) -> &Line {
        self.lines.iter().find(|l| l.id == c.0).expect("it is kept while a program has it")
    }

    /// Whether the other computer has answered. `None` means not yet.
    pub fn connected(&self, c: &Connection) -> Option<Result<(), i32>> {
        match self.line(c).stage {
            Stage::Failed(why) => Some(Err(why)),
            Stage::Open(handle) => match self.sockets.get::<tcp::Socket>(handle).state() {
                State::SynSent => None,
                State::Closed => Some(Err(REFUSED)),
                _ => Some(Ok(())),
            },
            _ => None,
        }
    }

    /// `Some(Ok(0))` is the end, `None` means that there may be more later.
    pub fn read(&mut self, c: &Connection, buf: &mut [u8]) -> Option<Result<usize, i32>> {
        let Stage::Open(handle) = self.line(c).stage else { return Some(Err(RESET)) };
        match self.sockets.get_mut::<tcp::Socket>(handle).recv_slice(buf) {
            Ok(0) if !buf.is_empty() => None,
            Ok(n) => Some(Ok(n)),
            Err(RecvError::Finished) => Some(Ok(0)),
            Err(RecvError::InvalidState) => Some(Err(RESET)),
        }
    }

    /// `None` means that nothing fits until some of it was sent.
    pub fn write(&mut self, c: &Connection, data: &[u8]) -> Option<Result<usize, i32>> {
        let Stage::Open(handle) = self.line(c).stage else { return Some(Err(RESET)) };
        match self.sockets.get_mut::<tcp::Socket>(handle).send_slice(data) {
            Ok(0) if !data.is_empty() => None,
            Ok(n) => Some(Ok(n)),
            Err(_) => Some(Err(PIPE)),
        }
    }
}

/// The card, in the form that smoltcp asks for
struct Wire(Box<dyn Card>);

struct Received(Vec<u8>);

struct Sending<'a>(&'a mut dyn Card);

impl Device for Wire {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sending<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Received, Sending<'_>)> {
        let mut frame = Vec::new();
        self.0.receive(&mut frame).then_some((Received(frame), Sending(&mut *self.0)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Sending<'_>> {
        Some(Sending(&mut *self.0))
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
        self.0.send(&frame);
        result
    }
}
