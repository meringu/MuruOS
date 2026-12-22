//! The functions that programs can call: WASI preview 1 with the files of [`Files`], and the module `muruos`

use crate::engine::Called;
use crate::files::{
    device, Answer, Attributes, Device, Error, Files, FsError, Held, Kind, Node, Receiver, Sending, NOT_FOUND,
};
use crate::host::{Host, NoHost};
use crate::net::{Connection, Net, Settings};
use crate::pipe::{pipe, ReadEnd, WriteEnd, Written};
use crate::remote::{Action, Remote, Shared};
use crate::tty::Tty;
use crate::users::{self, Problem, ROOT};
use alloc::boxed::Box;
use alloc::collections::{BTreeSet, VecDeque};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use muru_crypto::random;
use muru_crypto::sign::{self, Checksum};
use muru_crypto::ssh::{HostKey, Run};
use muru_crypto::tls::{self, Identity, Session};

const SUCCESS: i32 = 0;
const BADF: i32 = 8;
const EXIST: i32 = 20;
const FAULT: i32 = 21;
const INVAL: i32 = 28;
const ISDIR: i32 = 31;
const NETDOWN: i32 = 38;
const RESET: i32 = 15;
const NOTSOCK: i32 = 57;
const NOTSUP: i32 = 58;
const ACCES: i32 = 2;
const PERM: i32 = 63;
const NOTCAPABLE: i32 = 76;
const ADDRINUSE: i32 = 3;
const AGAIN: i32 = 6;
/// A flag of descriptors
const NONBLOCK: i32 = 4;
const NOENT: i32 = 44;
const NOSYS: i32 = 52;
const NOTDIR: i32 = 54;
const NOTEMPTY: i32 = 55;
pub const NOEXEC: i32 = 45;
const PIPE: i32 = 64;
const SPIPE: i32 = 70;
const BUSY: i32 = 10;
const DQUOT: i32 = 19;
const IO: i32 = 29;
const LOOP: i32 = 32;
const NOSPC: i32 = 51;
const ROFS: i32 = 69;
const STALE: i32 = 72;
const XDEV: i32 = 75;

/// The most memory that one program can have.
pub const MEMORY: usize = 64 << 20;

const MODULE: &str = "wasi_snapshot_preview1";
const MURUOS: &str = "muruos";
/// Files with certificates of authorities, for a company or a home that has its own
const CERTIFICATES: &str = "/etc/certificates";

/// The number of an error in WASI
pub fn errno(e: FsError) -> i32 {
    match e {
        FsError::Pool(e) => match e {
            Error::NotFound => NOENT,
            Error::Exists => EXIST,
            Error::NotFolder => NOTDIR,
            Error::IsFolder => ISDIR,
            Error::NotEmpty => NOTEMPTY,
            Error::Invalid => INVAL,
            Error::NoSpace => NOSPC,
            Error::OverQuota => DQUOT,
            Error::ReadOnly => ROFS,
            Error::Busy => BUSY,
            Error::Different => STALE,
            Error::Locked => ACCES,
            Error::WrongPassphrase => PERM,
            Error::Damaged | Error::Broken => IO,
        },
        FsError::Loop => LOOP,
        FsError::OtherFileSystem => XDEV,
        FsError::InUse => BUSY,
        FsError::NotTheLast => NOTEMPTY,
        FsError::Denied => ACCES,
        FsError::NotOwner => PERM,
    }
}

#[derive(Clone)]
pub enum Fd {
    Console,
    /// The terminal of somebody at another computer, or its input and output without one. True for error messages
    Remote(Shared, bool),
    PipeRead(Rc<ReadEnd>),
    PipeWrite(Rc<WriteEnd>),
    File(Rc<Open>),
    Device(Device),
    Socket(Arc<Connection>),
    /// A port that waits for connections
    Port(Arc<Connection>),
    /// A directory. `preopen` carries the name WASI libc sees for it.
    Dir {
        node: Node,
        preopen: Option<Arc<str>>,
    },
    /// An answer of the storage, and how much of it was read
    Text(Rc<str>, Rc<Cell<usize>>),
    /// A stream with a snapshot, to read or to write. `fd_sync` puts what was written in place.
    Send(Rc<RefCell<Box<Sending>>>),
    Receive(Rc<RefCell<Option<Box<Receiver>>>>),
    /// The signals that the program got, a byte each
    Signals(Signals),
    /// Takes data, and gives its checksum when it is read
    Checksum(Rc<RefCell<Checksum>>),
}

pub type Signals = Rc<RefCell<VecDeque<u8>>>;

/// An open file. Programs that got it from another one share the position in it.
pub struct Open {
    node: Node,
    /// What it was opened for
    reads: bool,
    writes: bool,
    offset: Cell<u64>,
    append: Cell<bool>,
    _held: Held,
}

/// The parts of the machine that all programs share. The running program has it.
pub struct System {
    pub fs: Files,
    pub host: Box<dyn Host>,
    pub tty: Tty,
    /// Ctrl-C was pressed, and hasn't ended anything yet.
    pub interrupting: bool,
    pub net: Option<Box<Net>>,
    /// Those who log in, or are logged in, from other computers
    pub remotes: Vec<Shared>,
    next_remote: u32,
    /// When the next password of one of them can be compared
    next_password: u64,
    /// How many cores run programs
    pub cores: usize,
    /// The disk failed, and the user knows.
    failed: bool,
}

impl System {
    pub fn new(fs: Files, host: Box<dyn Host>) -> Self {
        System {
            fs,
            host,
            tty: Tty::default(),
            interrupting: false,
            net: None,
            remotes: Vec::new(),
            next_remote: 1,
            next_password: 0,
            cores: 1,
            failed: false,
        }
    }

    /// The certificates that this computer trusts besides the usual ones
    fn certificates(&mut self) -> Vec<u8> {
        let folder = self.fs.resolve(self.fs.root(), CERTIFICATES, true);
        let all = folder.and_then(|f| self.fs.list(f, 0, usize::MAX)).unwrap_or_default();
        let names = all.iter().map(|(e, _)| &e.name).filter(|n| n.ends_with(".pem"));
        names.filter_map(|n| self.fs.read_all(&format!("{CERTIFICATES}/{n}")).ok()).collect::<Vec<_>>().join(&b'\n')
    }

    pub fn open_net(&mut self) {
        let settings = self.fs.read_all("/etc/network").unwrap_or_default();
        let settings = Settings::read(&String::from_utf8_lossy(&settings));
        let card = self.host.card();
        self.net = Some(Box::new(Net::new(card, settings, u64::from_le_bytes(random::bytes()))));
    }

    /// The address that `/etc/hosts` has for a name, or the name itself
    fn address_of(&mut self, name: String) -> String {
        let hosts = self.fs.read_all("/etc/hosts").unwrap_or_default();
        let hosts = String::from_utf8_lossy(&hosts);
        for line in hosts.lines() {
            let mut words = line.split('#').next().unwrap_or("").split_whitespace();
            if let Some(address) = words.next().filter(|_| words.any(|w| w == name)) {
                return address.into();
            }
        }
        name
    }

    /// Moves what goes to and comes from other computers, and gives what that does to the programs.
    pub fn poll_remotes(&mut self) -> Vec<(u32, Action)> {
        let now = self.host.monotonic_ns();
        let Some(net) = &mut self.net else { return Vec::new() };
        let mut all = Vec::new();
        for shared in &self.remotes {
            let mut remote = shared.borrow_mut();
            // The program that had it ended without a word.
            if Rc::strong_count(shared) == 1 && remote.run.is_some() {
                remote.finish(255, now);
            }
            let actions = remote.poll(net, &mut self.fs, now, &mut self.next_password);
            all.extend(actions.into_iter().map(|a| (remote.id, a)));
        }
        self.remotes.retain(|r| !r.borrow().gone);
        all
    }

    /// Writes what changed to the disk, at once if nothing runs.
    pub fn settle(&mut self, at_once: bool) {
        let now = self.host.monotonic_ns();
        let result = self.fs.settle(now, at_once);
        self.report(result);
    }

    pub fn report(&mut self, result: Result<(), FsError>) {
        if result.is_err() && !self.failed {
            self.failed = true;
            self.host.console_write(b"The disk doesn't work any more. The last changes aren't saved.\n");
        }
    }

    /// What a program has while another one runs.
    pub fn absent() -> Self {
        System::new(Files::default(), Box::new(NoHost))
    }
}

/// Everything a running program can touch.
pub struct Proc {
    pub sys: System,
    pub fds: Vec<Option<Fd>>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    /// Descriptors that give an error where others would wait
    pub impatient: BTreeSet<i32>,
    /// In the background: keys aren't for it.
    pub behind: bool,
    /// The one at another computer who it runs for. Otherwise it is for the one at this computer.
    pub remote: Option<Shared>,
    /// Where signals go, if it has asked for them. Without this they end it.
    pub signals: Option<Signals>,
    pub id: i32,
    /// Whose it is, which decides what files it can use
    pub user: u32,
}

/// What a program waits for with `poll_oneoff`
#[derive(Debug, Clone)]
pub struct Event {
    userdata: [u8; 8],
    what: Awaited,
}

#[derive(Debug, Clone)]
enum Awaited {
    Time(u64),
    Read(i32),
    Write(i32),
}

/// What a program asked for that can take a while. The host function fails with this, and the program goes on with an
/// answer once there is one.
#[derive(Debug, Clone)]
pub enum Request {
    Read {
        fd: i32,
        iovs: i32,
        n: i32,
        out: i32,
    },
    Write {
        fd: i32,
        iovs: i32,
        n: i32,
        out: i32,
    },
    Poll {
        events: Vec<Event>,
        to: i32,
        out: i32,
    },
    /// Until any of these is ready: 2 times the descriptor, plus 1 for writing. The time is in nanoseconds.
    Any {
        wanted: Vec<i32>,
        until: u64,
    },
    Wait {
        id: i32,
        until: Until,
    },
    /// Sends a signal to a program and those that it has started. 0 only asks whether there is such a program.
    Signal {
        id: i32,
        number: i32,
    },
    /// Brings a program to the foreground, or puts it into the background.
    Front {
        id: i32,
        front: bool,
    },
    /// A list of all programs
    Programs,
    Connect {
        to: Arc<Connection>,
    },
    /// The addresses of another computer
    Find {
        of: Arc<Connection>,
    },
    /// Whether another computer answers
    Ping {
        to: Arc<Connection>,
    },
    Encrypt {
        to: Arc<Connection>,
    },
    /// Somebody at another computer logs in.
    Admit {
        remote: u32,
    },
    /// `impatient` is for the new connection.
    Accept {
        fd: i32,
        at: Arc<Connection>,
        impatient: bool,
        /// Where its descriptor goes. Otherwise it is the result.
        out: Option<i32>,
    },
    Spawn {
        path: String,
        args: Vec<String>,
        env: Vec<String>,
        fds: [i32; 3],
        behind: bool,
    },
}

/// What waiting for a program is about
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Until {
    Ended,
    /// Or until ctrl-Z stops it
    Stopped,
    /// Only asks
    Now,
}

/// Why reading or writing gave nothing.
enum Stop {
    Later,
    Error(i32),
}

impl From<i32> for Stop {
    fn from(e: i32) -> Self {
        Stop::Error(e)
    }
}

impl Proc {
    pub fn new(args: Vec<String>, env: Vec<String>, [stdin, stdout, stderr]: [Option<Fd>; 3]) -> Self {
        Proc {
            sys: System::absent(),
            fds: alloc::vec![stdin, stdout, stderr],
            args,
            env,
            impatient: BTreeSet::new(),
            behind: false,
            remote: None,
            signals: None,
            id: 0,
            user: ROOT,
        }
    }

    /// Opens the current folder for programs in other languages, whose WASI library knows only the folders that are open at
    /// the start. It removes the `/` from a path, and looks for a folder whose name the path starts with, from the last
    /// one to the first. So the folders at the top need their names here, and any other path is in the current folder.
    pub fn open_folders(&mut self, fs: &mut Files) {
        let root = fs.root();
        self.fds.push(Some(Fd::Dir { node: root, preopen: Some("/".into()) }));
        let current = self.env.iter().find_map(|e| e.strip_prefix("PWD=")).unwrap_or("/");
        let Ok(current) = fs.resolve(root, current, true) else { return };
        if current == root || !fs.is_folder(current) {
            return;
        }
        for (entry, node) in fs.list(root, 0, usize::MAX).unwrap_or_default() {
            if entry.kind == Kind::Folder {
                self.fds.push(Some(Fd::Dir { node, preopen: Some(format!("/{}", entry.name).into()) }));
            }
        }
        self.fds.push(Some(Fd::Dir { node: current, preopen: Some(".".into()) }));
    }

    pub fn fd(&self, fd: i32) -> Option<&Fd> {
        self.fds.get(usize::try_from(fd).ok()?)?.as_ref()
    }

    /// Gives a program a text to read.
    pub fn answer_with(&mut self, text: &str) -> i32 {
        self.alloc_fd(Fd::Text(text.into(), Rc::default()))
    }

    fn alloc_fd(&mut self, f: Fd) -> i32 {
        if let Some(i) = self.fds.iter().skip(4).position(|s| s.is_none()) {
            self.fds[i + 4] = Some(f);
            return (i + 4) as i32;
        }
        self.fds.push(Some(f));
        (self.fds.len() - 1) as i32
    }

    /// Two that are next to each other, after the last one that is open. Gives the number of the first.
    fn alloc_pair(&mut self, first: Fd, second: Fd) -> i32 {
        while self.fds.last().is_some_and(|f| f.is_none()) {
            self.fds.pop();
        }
        self.fds.extend([Some(first), Some(second)]);
        self.fds.len() as i32 - 2
    }

    fn write_fd(&mut self, fd: i32, data: &[u8]) -> Result<usize, Stop> {
        match self.fd(fd).ok_or(BADF)?.clone() {
            Fd::Console => {
                self.sys.host.console_write(data);
                Ok(data.len())
            }
            Fd::Remote(remote, error) => match remote.borrow_mut().write(data, error) {
                Some(result) => result.map_err(|()| PIPE.into()),
                None => Err(Stop::Later),
            },
            Fd::PipeWrite(end) => match end.write(data) {
                Written::Bytes(n) => Ok(n),
                Written::Full => Err(Stop::Later),
                Written::Broken => Err(PIPE.into()),
            },
            Fd::Socket(c) => match &mut self.sys.net {
                Some(net) => net.write(&c, data).map_or(Err(Stop::Later), |r| r.map_err(Stop::Error)),
                None => Err(NETDOWN.into()),
            },
            Fd::File(open) if !open.writes => Err(BADF.into()),
            Fd::File(open) => {
                let end = if open.append.get() { Some(self.sys.fs.size(open.node).map_err(errno)?) } else { None };
                let at = end.unwrap_or(open.offset.get());
                self.sys.fs.write(open.node, at, data).map_err(errno)?;
                open.offset.set(at + data.len() as u64);
                Ok(data.len())
            }
            Fd::Device(_) => Ok(data.len()),
            Fd::Receive(r) => {
                let mut r = r.borrow_mut();
                let result = self.sys.fs.write_stream(r.as_mut().ok_or(BADF)?, data);
                if result.is_err() {
                    *r = None;
                }
                result.map(|_| data.len()).map_err(|e| errno(e).into())
            }
            Fd::Checksum(sum) => {
                sum.borrow_mut().add(data);
                Ok(data.len())
            }
            Fd::PipeRead(_) | Fd::Text(..) | Fd::Send(_) | Fd::Port(_) | Fd::Signals(_) => Err(BADF.into()),
            Fd::Dir { .. } => Err(ISDIR.into()),
        }
    }

    fn read_fd(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, Stop> {
        match self.fd(fd).ok_or(BADF)?.clone() {
            Fd::Console if self.behind => Err(Stop::Later),
            Fd::Console => self.sys.tty.read(buf).ok_or(Stop::Later),
            Fd::Remote(..) if self.behind => Err(Stop::Later),
            Fd::Remote(remote, _) => remote.borrow_mut().read(buf).ok_or(Stop::Later),
            Fd::PipeRead(end) => end.read(buf).ok_or(Stop::Later),
            Fd::Socket(c) => match &mut self.sys.net {
                Some(net) => net.read(&c, buf).map_or(Err(Stop::Later), |r| r.map_err(Stop::Error)),
                None => Err(NETDOWN.into()),
            },
            Fd::File(open) if !open.reads => Err(BADF.into()),
            Fd::File(open) => {
                let n = self.sys.fs.read(open.node, open.offset.get(), buf).map_err(errno)?;
                open.offset.set(open.offset.get() + n as u64);
                Ok(n)
            }
            Fd::Device(Device::Zero) => {
                buf.fill(0);
                Ok(buf.len())
            }
            Fd::Device(Device::Random) => {
                random::fill(buf);
                Ok(buf.len())
            }
            Fd::Device(_) => Ok(0),
            Fd::Text(text, at) => {
                let rest = &text.as_bytes()[at.get()..];
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                at.set(at.get() + n);
                Ok(n)
            }
            Fd::Checksum(sum) => {
                let text = sum.borrow().text();
                let n = text.len().min(buf.len());
                buf[..n].copy_from_slice(&text.as_bytes()[..n]);
                Ok(n)
            }
            Fd::Signals(all) => {
                let mut all = all.borrow_mut();
                let n = all.len().min(buf.len());
                buf.iter_mut().zip(all.drain(..n)).for_each(|(to, from)| *to = from);
                if n == 0 && !buf.is_empty() {
                    return Err(Stop::Later);
                }
                Ok(n)
            }
            Fd::Send(s) => self.sys.fs.read_stream(&mut s.borrow_mut(), buf).map_err(|e| errno(e).into()),
            Fd::PipeWrite(_) | Fd::Receive(_) | Fd::Port(_) => Err(BADF.into()),
            Fd::Dir { .. } => Err(ISDIR.into()),
        }
    }

    fn path(&mut self, folder: i32, path: &str, follow: bool) -> Result<Node, i32> {
        let base = self.dir_node(folder)?;
        self.sys.fs.resolve(base, path, follow).map_err(errno)
    }

    fn dir_node(&self, fd: i32) -> Result<Node, i32> {
        match self.fd(fd).ok_or(BADF)? {
            Fd::Dir { node, .. } => Ok(*node),
            _ => Err(NOTDIR),
        }
    }
}

impl Proc {
    /// The events that have happened, in the form in which a program gets them
    fn happened(&mut self, events: &[Event]) -> Vec<[u8; 32]> {
        let now = self.sys.host.monotonic_ns();
        let mut all = Vec::new();
        for event in events {
            let (kind, ready) = match event.what {
                Awaited::Time(until) => (0, (now >= until).then_some(Ok(0))),
                Awaited::Read(fd) => (1, self.ready(fd, false)),
                Awaited::Write(fd) => (2, self.ready(fd, true)),
            };
            if let Some(ready) = ready {
                let mut out = [0; 32];
                out[..8].copy_from_slice(&event.userdata);
                out[10] = kind;
                match ready {
                    Ok(n) => out[16..24].copy_from_slice(&(n as u64).to_le_bytes()),
                    Err(e) => out[8..10].copy_from_slice(&(e as u16).to_le_bytes()),
                }
                // Nothing to read, but ready: that is the end.
                out[24] = (kind == 1 && ready == Ok(0)) as u8;
                all.push(out);
            }
        }
        all
    }

    /// How much can be read or written at once, or `None` if a program would have to wait
    fn ready(&mut self, fd: i32, write: bool) -> Option<Result<usize, i32>> {
        let Some(f) = self.fd(fd).cloned() else { return Some(Err(BADF)) };
        let ready = match (f, write) {
            (Fd::Console, false) if self.behind => None,
            (Fd::Console, false) => self.sys.tty.ready(),
            (Fd::Remote(..), false) if self.behind => None,
            (Fd::Remote(remote, _), false) => remote.borrow().ready(),
            (Fd::Remote(remote, _), true) => remote.borrow_mut().can_write().then_some(1),
            (Fd::Signals(all), false) => Some(all.borrow().len()).filter(|&n| n > 0),
            (Fd::PipeRead(end), false) => end.ready(),
            (Fd::PipeWrite(end), true) => end.ready(),
            (Fd::Socket(c) | Fd::Port(c), false) => self.sys.net.as_mut().and_then(|net| net.ready_to_read(&c)),
            (Fd::Socket(c), true) => self.sys.net.as_mut().and_then(|net| net.ready_to_write(&c)),
            _ => Some(1),
        };
        ready.map(Ok)
    }
}

/// What `fd_fdstat_get` calls each kind: programs ask it whether they write to a terminal.
fn filetype(fd: &Fd) -> u8 {
    match fd {
        Fd::Remote(remote, _) if remote.borrow().screen.is_some() => 2,
        Fd::Console | Fd::Device(_) => 2,
        Fd::Dir { .. } => 3,
        Fd::File(_) => 4,
        Fd::Socket(_) | Fd::Port(_) => 6,
        _ => 0,
    }
}

// --- guest memory helpers -------------------------------------------------

struct Mem<'a>(&'a mut [u8]);

impl Mem<'_> {
    fn get(&self, ptr: i32, len: i32) -> Option<&[u8]> {
        let (p, l) = (ptr as u32 as usize, len as u32 as usize);
        self.0.get(p..p.checked_add(l)?)
    }
    fn get_mut(&mut self, ptr: i32, len: i32) -> Option<&mut [u8]> {
        let (p, l) = (ptr as u32 as usize, len as u32 as usize);
        self.0.get_mut(p..p.checked_add(l)?)
    }
    fn u32(&self, ptr: i32) -> Option<u32> {
        Some(u32::from_le_bytes(self.get(ptr, 4)?.try_into().ok()?))
    }
    fn put_u32(&mut self, ptr: i32, v: u32) -> Option<()> {
        self.get_mut(ptr, 4)?.copy_from_slice(&v.to_le_bytes());
        Some(())
    }
    fn put_u64(&mut self, ptr: i32, v: u64) -> Option<()> {
        self.get_mut(ptr, 8)?.copy_from_slice(&v.to_le_bytes());
        Some(())
    }
    /// Where a part of the data to read or write is, and its length
    fn vector(&self, iovs: i32, i: i32) -> Option<(i32, i32)> {
        let at = iovs.wrapping_add(i.wrapping_mul(8));
        Some((self.u32(at)? as i32, self.u32(at.wrapping_add(4))? as i32))
    }
    /// The data to write, from all its parts
    fn gather(&self, iovs: i32, n: i32) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        for i in 0..n {
            let (at, len) = self.vector(iovs, i)?;
            data.extend_from_slice(self.get(at, len)?);
        }
        Some(data)
    }
    /// Texts with a 0 after each
    fn strings(&self, ptr: i32, len: i32) -> Option<Vec<String>> {
        let all = self.str(ptr, len)?;
        Some(all.split_terminator('\0').map(|s| s.to_string()).collect())
    }
    fn str(&self, ptr: i32, len: i32) -> Option<String> {
        core::str::from_utf8(self.get(ptr, len)?).ok().map(|s| s.to_string())
    }
}

/// The program that calls, and its memory
struct Caller<'a> {
    memory: &'a mut [u8],
    proc: &'a mut Proc,
}

type C<'a> = Caller<'a>;

impl Caller<'_> {
    fn data(&self) -> &Proc {
        self.proc
    }
    fn data_mut(&mut self) -> &mut Proc {
        self.proc
    }
}

/// Why a function gives no result to the program
enum Halt {
    Later(Request),
    Exit(i32),
}

type Function = Box<dyn Fn(C, &[u64]) -> Result<u64, Halt>>;

/// All functions, by their numbers. The first one stands for those that MuruOS lacks.
pub struct Calls {
    names: Vec<(&'static str, &'static str)>,
    functions: Vec<Function>,
}

impl Calls {
    /// A function that isn't there gives `ENOSYS`, so a program that only mentions a feature still starts.
    pub fn new() -> Calls {
        let mut calls = Calls { names: Vec::new(), functions: Vec::new() };
        calls.add("", "", |_c: C| -> i32 { NOSYS });
        define(&mut calls);
        calls
    }

    pub fn number(&self, module: &str, name: &str) -> usize {
        self.names.iter().position(|&n| n == (module, name)).unwrap_or(0)
    }

    /// Calls one of them. If the result isn't there yet, `later` says what it is for.
    pub fn call(
        &self,
        number: usize,
        arguments: &[u64],
        memory: &mut [u8],
        proc: &mut Proc,
        later: &mut Option<Request>,
    ) -> Called {
        match self.functions[number](Caller { memory, proc }, arguments) {
            Ok(value) => Called::Value(value),
            Err(Halt::Exit(status)) => Called::Exit(status),
            Err(Halt::Later(request)) => {
                *later = Some(request);
                Called::Later
            }
        }
    }

    fn add<A>(&mut self, module: &'static str, name: &'static str, function: impl Typed<A> + 'static) {
        self.names.push((module, name));
        self.functions.push(Box::new(move |c, arguments| function.call(c, arguments)));
    }
}

impl Default for Calls {
    fn default() -> Self {
        Calls::new()
    }
}

/// A function with arguments of its own types
trait Typed<A> {
    fn call(&self, c: C, arguments: &[u64]) -> Result<u64, Halt>;
}

macro_rules! typed {
    ($($name:ident)*) => {
        impl<F, R: Outcome, $($name: Argument),*> Typed<($($name,)*)> for F
        where
            F: Fn(C, $($name),*) -> R,
        {
            #[allow(non_snake_case, unused_mut, unused_variables)]
            fn call(&self, c: C, arguments: &[u64]) -> Result<u64, Halt> {
                // A program that declares it with fewer arguments gives 0 for the others.
                let mut arguments = arguments.iter().copied().chain(core::iter::repeat(0));
                $(let $name = $name::from(arguments.next().unwrap_or(0));)*
                self(c, $($name),*).outcome()
            }
        }
    };
}
typed!();
typed!(A1);
typed!(A1 A2);
typed!(A1 A2 A3);
typed!(A1 A2 A3 A4);
typed!(A1 A2 A3 A4 A5);
typed!(A1 A2 A3 A4 A5 A6);
typed!(A1 A2 A3 A4 A5 A6 A7);
typed!(A1 A2 A3 A4 A5 A6 A7 A8);
typed!(A1 A2 A3 A4 A5 A6 A7 A8 A9);
typed!(A1 A2 A3 A4 A5 A6 A7 A8 A9 A10);

trait Argument {
    fn from(value: u64) -> Self;
}

impl Argument for i32 {
    fn from(value: u64) -> i32 {
        value as i32
    }
}

impl Argument for i64 {
    fn from(value: u64) -> i64 {
        value as i64
    }
}

trait Outcome {
    fn outcome(self) -> Result<u64, Halt>;
}

impl Outcome for () {
    fn outcome(self) -> Result<u64, Halt> {
        Ok(0)
    }
}

impl Outcome for i32 {
    fn outcome(self) -> Result<u64, Halt> {
        // An `i64` that isn't known here gets a number below 0 too.
        Ok(self as i64 as u64)
    }
}

impl Outcome for i64 {
    fn outcome(self) -> Result<u64, Halt> {
        Ok(self as u64)
    }
}

impl<T: Outcome> Outcome for Result<T, Halt> {
    fn outcome(self) -> Result<u64, Halt> {
        self?.outcome()
    }
}

/// Run `f` with the guest's linear memory and the process; maps any panic-free failure to FAULT.
fn with<R>(c: &mut C, f: impl FnOnce(Mem, &mut Proc) -> Option<R>) -> Result<R, i32> {
    f(Mem(c.memory), c.proc).ok_or(FAULT)
}

fn ret(r: Result<i32, i32>) -> i32 {
    match r {
        Ok(v) | Err(v) => v,
    }
}

// --- the preview1 surface -------------------------------------------------

fn define(l: &mut Calls) {
    l.add(MODULE, "args_sizes_get", |mut c: C, argc: i32, size: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let total: usize = p.args.iter().map(|a| a.len() + 1).sum();
            m.put_u32(argc, p.args.len() as u32)?;
            m.put_u32(size, total as u32)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "args_get", |mut c: C, argv: i32, buf: i32| -> i32 {
        ret(with(&mut c, |mut m, p| write_strings(&mut m, &p.args, argv, buf)))
    });
    l.add(MODULE, "environ_sizes_get", |mut c: C, n: i32, size: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let total: usize = p.env.iter().map(|a| a.len() + 1).sum();
            m.put_u32(n, p.env.len() as u32)?;
            m.put_u32(size, total as u32)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "environ_get", |mut c: C, envp: i32, buf: i32| -> i32 {
        ret(with(&mut c, |mut m, p| write_strings(&mut m, &p.env, envp, buf)))
    });
    l.add(MODULE, "clock_res_get", |mut c: C, _id: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, _| {
            m.put_u64(out, 1000)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "clock_time_get", |mut c: C, id: i32, _prec: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let t = if id == 0 { p.sys.host.realtime_ns() } else { p.sys.host.monotonic_ns() };
            m.put_u64(out, t)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "random_get", |mut c: C, buf: i32, len: i32| -> i32 {
        ret(with(&mut c, |mut m, _| {
            random::fill(m.get_mut(buf, len)?);
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "sched_yield", |_c: C| -> i32 { SUCCESS });
    l.add(MODULE, "proc_exit", |_c: C, code: i32| -> Result<(), Halt> { Err(Halt::Exit(code)) });

    l.add(MODULE, "fd_write", |c: C, fd: i32, iovs: i32, n: i32, out: i32| ask(c, Request::Write { fd, iovs, n, out }));
    l.add(MODULE, "fd_read", |c: C, fd: i32, iovs: i32, n: i32, out: i32| ask(c, Request::Read { fd, iovs, n, out }));
    l.add(MODULE, "fd_close", |mut c: C, fd: i32| -> i32 {
        let p = c.data_mut();
        p.impatient.remove(&fd);
        match usize::try_from(fd).ok().and_then(|i| p.fds.get_mut(i)) {
            Some(slot) if slot.is_some() => {
                *slot = None;
                SUCCESS
            }
            _ => BADF,
        }
    });
    l.add(MODULE, "fd_seek", |mut c: C, fd: i32, off: i64, whence: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd).cloned() {
                Some(Fd::File(open)) => {
                    let base = match whence {
                        0 => 0i64,
                        1 => open.offset.get() as i64,
                        2 => match p.sys.fs.size(open.node) {
                            Ok(size) => size as i64,
                            Err(e) => return Some(errno(e)),
                        },
                        _ => return Some(INVAL),
                    };
                    match base.checked_add(off).filter(|v| *v >= 0) {
                        Some(v) => {
                            open.offset.set(v as u64);
                            m.put_u64(out, v as u64)?;
                            SUCCESS
                        }
                        None => INVAL,
                    }
                }
                Some(_) => SPIPE,
                None => BADF,
            })
        }))
    });
    l.add(MODULE, "fd_tell", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd) {
                Some(Fd::File(open)) => {
                    m.put_u64(out, open.offset.get());
                    SUCCESS
                }
                Some(_) => SPIPE,
                None => BADF,
            })
        }))
    });
    l.add(MODULE, "fd_fdstat_get", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(f) = p.fd(fd).cloned() else { return Some(BADF) };
            let ft = filetype(&f);
            let b = m.get_mut(out, 24)?;
            b.fill(0);
            b[0] = ft;
            let append = matches!(&f, Fd::File(open) if open.append.get()) as i32;
            b[2] = (append | if p.impatient.contains(&fd) { NONBLOCK } else { 0 }) as u8;
            // wasi-libc's isatty() wants a character device without seek/tell rights.
            let rights = if ft == 2 && !matches!(f, Fd::Device(_)) { !((1u64 << 2) | (1 << 5)) } else { u64::MAX };
            b[8..16].copy_from_slice(&rights.to_le_bytes());
            b[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "fd_fdstat_set_flags", |mut c: C, fd: i32, flags: i32| -> i32 {
        let p = c.data_mut();
        match p.fd(fd) {
            None => return BADF,
            Some(Fd::File(open)) => open.append.set(flags & 1 != 0),
            Some(_) if flags & NONBLOCK != 0 => _ = p.impatient.insert(fd),
            Some(_) => _ = p.impatient.remove(&fd),
        }
        SUCCESS
    });
    l.add(MODULE, "fd_fdstat_set_rights", |_c: C, _fd: i32, _a: i64, _b: i64| -> i32 { SUCCESS });
    l.add(MODULE, "fd_sync", |mut c: C, fd: i32| -> i32 { sync(c.data_mut(), fd) });
    l.add(MODULE, "fd_datasync", |mut c: C, fd: i32| -> i32 { sync(c.data_mut(), fd) });
    l.add(MODULE, "fd_pread", |mut c: C, fd: i32, iovs: i32, n: i32, at: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(Fd::File(open)) = p.fd(fd).cloned() else { return Some(SPIPE) };
            if !open.reads {
                return Some(BADF);
            }
            let mut done = 0;
            for i in 0..n {
                let (to, len) = m.vector(iovs, i)?;
                match p.sys.fs.read(open.node, at as u64 + done, m.get_mut(to, len)?) {
                    Ok(n) => done += n as u64,
                    Err(e) => return Some(errno(e)),
                }
            }
            m.put_u32(out, done as u32)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "fd_pwrite", |mut c: C, fd: i32, iovs: i32, n: i32, at: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(Fd::File(open)) = p.fd(fd).cloned() else { return Some(SPIPE) };
            if !open.writes {
                return Some(BADF);
            }
            let data = m.gather(iovs, n)?;
            m.put_u32(out, data.len() as u32)?;
            Some(p.sys.fs.write(open.node, at as u64, &data).map_or_else(errno, |_| SUCCESS))
        }))
    });
    l.add(MODULE, "fd_advise", |_c: C, _fd: i32, _o: i64, _l: i64, _a: i32| -> i32 { SUCCESS });
    l.add(MODULE, "fd_allocate", |mut c: C, fd: i32, at: i64, len: i64| -> i32 {
        let p = c.data_mut();
        let Some(Fd::File(open)) = p.fd(fd).cloned().filter(can_write) else { return BADF };
        let Some(end) = (at as u64).checked_add(len as u64) else { return INVAL };
        let longer = p.sys.fs.size(open.node).and_then(|size| p.sys.fs.set_size(open.node, size.max(end)));
        longer.map_or_else(errno, |_| SUCCESS)
    });
    l.add(MODULE, "fd_prestat_get", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd) {
                Some(Fd::Dir { preopen: Some(name), .. }) => {
                    let len = name.len() as u32;
                    let b = m.get_mut(out, 8)?;
                    b.fill(0);
                    b[4..8].copy_from_slice(&len.to_le_bytes());
                    SUCCESS
                }
                _ => BADF,
            })
        }))
    });
    l.add(MODULE, "fd_prestat_dir_name", |mut c: C, fd: i32, buf: i32, len: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd) {
                Some(Fd::Dir { preopen: Some(name), .. }) => {
                    let dst = m.get_mut(buf, len)?;
                    let n = name.len().min(dst.len());
                    dst[..n].copy_from_slice(&name.as_bytes()[..n]);
                    SUCCESS
                }
                _ => BADF,
            })
        }))
    });
    l.add(MODULE, "fd_filestat_get", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(f) = p.fd(fd).cloned() else { return Some(BADF) };
            let node = match &f {
                Fd::File(open) => open.node,
                Fd::Dir { node, .. } => *node,
                other => {
                    let b = m.get_mut(out, 64)?;
                    b.fill(0);
                    b[16] = filetype(other);
                    return Some(SUCCESS);
                }
            };
            put_filestat(&mut m, out, node, p.sys.fs.attributes(node))
        }))
    });
    l.add(MODULE, "fd_filestat_set_size", |mut c: C, fd: i32, size: i64| -> i32 {
        let p = c.data_mut();
        match p.fd(fd).cloned() {
            Some(Fd::File(open)) if !open.writes => INVAL,
            Some(Fd::File(open)) => p.sys.fs.set_size(open.node, size as u64).map_or_else(errno, |_| SUCCESS),
            Some(_) => INVAL,
            None => BADF,
        }
    });
    l.add(MODULE, "fd_filestat_set_times", |mut c: C, fd: i32, _: i64, modified: i64, flags: i32| -> i32 {
        let p = c.data_mut();
        match p.fd(fd).cloned() {
            Some(Fd::File(open)) => set_times(p, Ok(open.node), modified, flags),
            Some(Fd::Dir { node, .. }) => set_times(p, Ok(node), modified, flags),
            _ => BADF,
        }
    });
    l.add(
        MODULE,
        "path_filestat_set_times",
        |mut c: C, fd: i32, follow: i32, path: i32, n: i32, _: i64, modified: i64, flags: i32| -> i32 {
            ret(with(&mut c, |m, p| {
                let path = m.str(path, n)?;
                let node = p.path(fd, &path, follow & 1 != 0);
                Some(set_times(p, node, modified, flags))
            }))
        },
    );
    l.add(MODULE, "fd_renumber", |mut c: C, from: i32, to: i32| -> i32 {
        let p = c.data_mut();
        let Some(f) = p.fd(from).cloned() else { return BADF };
        if p.fd(to).is_none() {
            return BADF;
        }
        p.fds[to as usize] = Some(f);
        p.impatient.remove(&to);
        if p.impatient.remove(&from) {
            p.impatient.insert(to);
        }
        p.fds[from as usize] = None;
        SUCCESS
    });
    l.add(MODULE, "fd_readdir", |mut c: C, fd: i32, buf: i32, len: i32, cookie: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let node = match p.dir_node(fd) {
                Ok(n) => n,
                Err(e) => return Some(e),
            };
            let dst = m.get_mut(buf, len)?;
            let (mut used, mut from) = (0, cookie as u64);
            while used < dst.len() {
                // 0 and 1 are for the folder itself and the one above it.
                let entries = match from {
                    0 => Ok(alloc::vec![(".".to_string(), Kind::Folder, node, 1)]),
                    1 => p.sys.fs.parent(node).map(|up| alloc::vec![("..".to_string(), Kind::Folder, up, 2)]),
                    _ => {
                        let from = if from == 2 { 0 } else { from };
                        let all = p.sys.fs.list(node, from, 32);
                        all.map(|all| all.into_iter().map(|(e, node)| (e.name, e.kind, node, e.next)).collect())
                    }
                };
                let entries = match entries {
                    Ok(entries) => entries,
                    Err(e) => return Some(errno(e)),
                };
                if entries.is_empty() {
                    break;
                }
                for (name, kind, node, next) in entries {
                    let mut rec = Vec::with_capacity(24 + name.len());
                    rec.extend_from_slice(&next.to_le_bytes());
                    rec.extend_from_slice(&node.id.to_le_bytes());
                    rec.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    rec.extend_from_slice(&[type_of(node, kind), 0, 0, 0]);
                    rec.extend_from_slice(name.as_bytes());
                    // A part of the last one tells the program that there is more.
                    let n = rec.len().min(dst.len() - used);
                    dst[used..used + n].copy_from_slice(&rec[..n]);
                    used += n;
                    from = next;
                }
            }
            m.put_u32(out, used as u32)?;
            Some(SUCCESS)
        }))
    });

    l.add(
        MODULE,
        "path_open",
        |mut c: C,
         dirfd: i32,
         follow: i32,
         pp: i32,
         pl: i32,
         oflags: i32,
         rights: i64,
         _ri: i64,
         fdflags: i32,
         out: i32|
         -> i32 {
            ret(with(&mut c, |mut m, p| {
                let path = m.str(pp, pl)?;
                Some(match path_open(p, dirfd, follow & 1 != 0, &path, oflags, rights, fdflags) {
                    Ok(fd) => {
                        m.put_u32(out, fd as u32)?;
                        SUCCESS
                    }
                    Err(e) => e,
                })
            }))
        },
    );
    l.add(MODULE, "path_filestat_get", |mut c: C, dirfd: i32, follow: i32, pp: i32, pl: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let path = m.str(pp, pl)?;
            let node = match p.path(dirfd, &path, follow & 1 != 0) {
                Ok(node) => node,
                Err(e) => return Some(e),
            };
            put_filestat(&mut m, out, node, p.sys.fs.attributes(node))
        }))
    });
    l.add(MODULE, "path_create_directory", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.make(d, n, Kind::Folder).map(|_| ())))
        }))
    });
    l.add(MODULE, "path_remove_directory", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.remove(d, n, true)))
        }))
    });
    l.add(MODULE, "path_unlink_file", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.remove(d, n, false)))
        }))
    });
    l.add(MODULE, "path_rename", |mut c: C, fd1: i32, p1: i32, l1: i32, fd2: i32, p2: i32, l2: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let (a, b) = (m.str(p1, l1)?, m.str(p2, l2)?);
            let (b1, b2) = match (p.dir_node(fd1), p.dir_node(fd2)) {
                (Ok(x), Ok(y)) => (x, y),
                (Err(e), _) | (_, Err(e)) => return Some(e),
            };
            let r = (|| {
                let (d1, n1) = p.sys.fs.resolve_parent(b1, &a)?;
                let (d2, n2) = p.sys.fs.resolve_parent(b2, &b)?;
                p.sys.fs.rename(d1, n1, d2, n2)
            })();
            Some(r.map_or_else(errno, |_| SUCCESS))
        }))
    });
    l.add(MODULE, "path_readlink", |mut c: C, fd: i32, path: i32, n: i32, to: i32, len: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let path = m.str(path, n)?;
            let link = match p.path(fd, &path, false).and_then(|node| p.sys.fs.read_link(node).map_err(errno)) {
                Ok(link) => link,
                Err(e) => return Some(e),
            };
            let n = link.len().min(len as u32 as usize);
            m.get_mut(to, n as i32)?.copy_from_slice(&link.as_bytes()[..n]);
            m.put_u32(out, n as u32)?;
            Some(SUCCESS)
        }))
    });
    l.add(MODULE, "path_symlink", |mut c: C, to: i32, tn: i32, fd: i32, path: i32, n: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let (to, path) = (m.str(to, tn)?, m.str(path, n)?);
            Some(path_op(p, fd, &path, |fs, folder, name| fs.make_link(folder, name, &to)))
        }))
    });
    l.add(
        MODULE,
        "path_link",
        |mut c: C, fd: i32, follow: i32, old: i32, on: i32, new_fd: i32, new: i32, nn: i32| -> i32 {
            ret(with(&mut c, |m, p| {
                let (old, new) = (m.str(old, on)?, m.str(new, nn)?);
                let node = match p.path(fd, &old, follow & 1 != 0) {
                    Ok(node) => node,
                    Err(e) => return Some(e),
                };
                Some(path_op(p, new_fd, &new, |fs, folder, name| fs.add_name(node, folder, name)))
            }))
        },
    );

    l.add(MODULE, "poll_oneoff", |mut c: C, input: i32, output: i32, nsubs: i32, out: i32| -> Result<i32, Halt> {
        let asked = with(&mut c, |m, p| {
            let mut events = Vec::new();
            for i in 0..nsubs {
                let sub = m.get(input.wrapping_add(i * 48), 48)?;
                let number = |at: usize| u64::from_le_bytes(sub[at..at + 8].try_into().expect("8 bytes"));
                let fd = number(16) as i32;
                let what = match sub[8] {
                    0 => {
                        // Either a time from now, or one on the clock for it
                        let now = match (sub[40] & 1 != 0, sub[16]) {
                            (false, _) => p.sys.host.monotonic_ns(),
                            (true, 0) => p.sys.host.monotonic_ns().wrapping_sub(p.sys.host.realtime_ns()),
                            (true, _) => 0,
                        };
                        let time = number(24);
                        Awaited::Time(if sub[40] & 1 != 0 { now.wrapping_add(time) } else { now.saturating_add(time) })
                    }
                    1 => Awaited::Read(fd),
                    _ => Awaited::Write(fd),
                };
                events.push(Event { userdata: sub[..8].try_into().expect("8 bytes"), what });
            }
            Some(events)
        });
        match asked {
            Ok(events) if events.is_empty() => Ok(INVAL),
            Ok(events) => ask(c, Request::Poll { events, to: output, out }),
            Err(e) => Ok(e),
        }
    });

    // What MuruOS has besides WASI, for its shell.
    l.add(MURUOS, "pipe", |mut c: C| -> i32 {
        let p = c.data_mut();
        let (from, to) = pipe();
        p.alloc_pair(Fd::PipeRead(from), Fd::PipeWrite(to))
    });
    l.add(MODULE, "sock_accept", |c: C, fd: i32, flags: i32, out: i32| {
        let Some(Fd::Port(at)) = c.data().fd(fd).cloned() else { return Ok(NOTSOCK) };
        ask(c, Request::Accept { fd, at, impatient: flags & NONBLOCK != 0, out: Some(out) })
    });
    l.add(MODULE, "sock_recv", |mut c: C, fd: i32, iovs: i32, n: i32, flags: i32, out: i32, about: i32| {
        if !matches!(c.data().fd(fd), Some(Fd::Socket(_))) {
            return Ok(NOTSOCK);
        }
        // Looking without taking isn't possible.
        if flags & 1 != 0 {
            return Ok(NOTSUP);
        }
        if with(&mut c, |mut m, _| m.get_mut(about, 2).map(|b| b.fill(0))).is_err() {
            return Ok(FAULT);
        }
        ask(c, Request::Read { fd, iovs, n, out })
    });
    l.add(MODULE, "sock_send", |c: C, fd: i32, iovs: i32, n: i32, _flags: i32, out: i32| {
        if !matches!(c.data().fd(fd), Some(Fd::Socket(_))) {
            return Ok(NOTSOCK);
        }
        ask(c, Request::Write { fd, iovs, n, out })
    });
    l.add(MODULE, "sock_shutdown", |mut c: C, fd: i32, how: i32| -> i32 {
        let p = c.data_mut();
        let Some(Fd::Socket(connection)) = p.fd(fd).cloned() else { return NOTSOCK };
        // 1 is for reading, and 2 for writing.
        if let Some(net) = p.sys.net.as_mut().filter(|_| how & 2 != 0) {
            net.finish(&connection);
        }
        SUCCESS
    });
    l.add(MURUOS, "dial", |mut c: C, name: i32, n: i32, port: i32| {
        let asked = with(&mut c, |m, p| {
            let name = p.sys.address_of(m.str(name, n)?);
            let now = p.sys.host.monotonic_ns();
            // 0 would only find the addresses.
            let port = u16::try_from(port).ok().filter(|&p| p != 0);
            let Some(port) = port else { return Some(Err(INVAL)) };
            let net = p.sys.net.as_mut().ok_or(NETDOWN);
            Some(net.map(|net| Request::Connect { to: net.connect(name, port, now) }))
        });
        match asked {
            Ok(Ok(request)) => ask(c, request),
            Ok(Err(e)) | Err(e) => Ok(-e),
        }
    });
    // The same without waiting: the descriptor can be written to once the other computer has answered.
    l.add(MURUOS, "dial_later", |mut c: C, name: i32, n: i32, port: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let name = p.sys.address_of(m.str(name, n)?);
            let now = p.sys.host.monotonic_ns();
            let Some(port) = u16::try_from(port).ok().filter(|&p| p != 0) else { return Some(-INVAL) };
            let Some(net) = &mut p.sys.net else { return Some(-NETDOWN) };
            let to = net.connect(name, port, now);
            Some(p.alloc_fd(Fd::Socket(to)))
        }))
    });
    // Writes as much as fits now. Gives how much that is, or below 0 the number of a problem.
    l.add(MURUOS, "write_now", |mut c: C, fd: i32, at: i32, n: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            Some(match p.write_fd(fd, m.get(at, n)?) {
                Ok(n) => n as i32,
                Err(Stop::Later) => 0,
                Err(Stop::Error(e)) => -e,
            })
        }))
    });
    // The address and the port of the other end of a connection, in a descriptor to read from
    l.add(MURUOS, "peer", |mut c: C, fd: i32| -> i32 {
        let p = c.data_mut();
        let Some(Fd::Socket(to)) = p.fd(fd).cloned() else { return -NOTSOCK };
        let peer = p.sys.net.as_ref().and_then(|net| net.peer(&to));
        p.answer_with(&peer.unwrap_or_default())
    });
    // Waits until one of several descriptors can be read or written, or for so many milliseconds. They are numbers of 32
    // bits: 2 times the descriptor, plus 1 if it is for writing. Gives a descriptor to read those from that are ready, a
    // line for each.
    l.add(MURUOS, "ready", |mut c: C, at: i32, n: i32, patience: i32| {
        let asked = with(&mut c, |m, p| {
            let until = p.sys.host.monotonic_ns().saturating_add(patience.max(0) as u64 * 1_000_000);
            let wanted = m.get(at, n)?.as_chunks::<4>().0.iter().map(|b| i32::from_le_bytes(*b)).collect();
            Some(Request::Any { wanted, until })
        });
        match asked {
            Ok(request) => ask(c, request),
            Err(e) => Ok(-e),
        }
    });
    // The addresses of another computer. Gives a descriptor to read them from, a line for each.
    l.add(MURUOS, "find", |mut c: C, name: i32, n: i32| {
        let asked = with(&mut c, |m, p| {
            let name = p.sys.address_of(m.str(name, n)?);
            let now = p.sys.host.monotonic_ns();
            let net = p.sys.net.as_mut().ok_or(NETDOWN);
            Some(net.map(|net| Request::Find { of: net.connect(name, 0, now) }))
        });
        match asked {
            Ok(Ok(request)) => ask(c, request),
            Ok(Err(e)) | Err(e) => Ok(-e),
        }
    });
    // How many microseconds a computer takes to answer, or a number below 0. The time to wait is in milliseconds.
    l.add(MURUOS, "ping", |mut c: C, address: i32, n: i32, patience: i32| {
        let asked = with(&mut c, |m, p| {
            let address = m.str(address, n)?;
            let now = p.sys.host.monotonic_ns();
            let net = p.sys.net.as_mut().ok_or(NETDOWN);
            Some(net.and_then(|net| net.ping(&address, now, patience.max(0) as u64 * 1_000_000)))
        });
        match asked {
            Ok(Ok(to)) => ask(c, Request::Ping { to }),
            Ok(Err(e)) | Err(e) => Ok(-e),
        }
    });
    // Opens a port for datagrams (UDP), or one that is free if it is 0. Each read gives one, after a line with the address
    // and the port that it is from, and each write sends one that starts with such a line.
    l.add(MURUOS, "datagrams", |mut c: C, port: i32| -> i32 {
        let p = c.data_mut();
        if (1..1024).contains(&port) && p.user != ROOT {
            return -ACCES;
        }
        let Some(net) = &mut p.sys.net else { return -NETDOWN };
        match u16::try_from(port).ok().and_then(|port| net.open_mailbox(port)) {
            Some(mailbox) => p.alloc_fd(Fd::Socket(mailbox)),
            None => -ADDRINUSE,
        }
    });
    // What the network of this computer is: a descriptor to read lines from
    l.add(MURUOS, "network", |mut c: C| -> i32 {
        let p = c.data_mut();
        let Some(net) = &mut p.sys.net else { return -NETDOWN };
        let text = net.describe();
        p.answer_with(&text)
    });
    // Waits for connections to a port. `sock_accept` takes them.
    l.add(MURUOS, "listen", |mut c: C, port: i32| -> i32 {
        let p = c.data_mut();
        if (1..1024).contains(&port) && p.user != ROOT {
            return -ACCES;
        }
        let Some(net) = &mut p.sys.net else { return -NETDOWN };
        match u16::try_from(port).ok().and_then(|port| net.listen(port)) {
            Some(door) => p.alloc_fd(Fd::Port(door)),
            None => -ADDRINUSE,
        }
    });
    // The next connection to a port, or below 0 the number of a problem
    l.add(MURUOS, "accept", |c: C, fd: i32| {
        let Some(Fd::Port(at)) = c.data().fd(fd).cloned() else { return Ok(-NOTSOCK) };
        ask(c, Request::Accept { fd, at, impatient: false, out: None })
    });
    // Encrypts a connection that another computer made, with the certificates and the key of this one. This doesn't wait:
    // reading and writing do, until both sides have agreed on the keys. The result is like that of `encrypt`.
    l.add(MURUOS, "encrypt_as", |mut c: C, fd: i32, certs: i32, n: i32, key: i32, key_n: i32| -> i32 {
        let done = with(&mut c, |m, p| {
            let identity = Identity::new(m.get(certs, n)?, m.get(key, key_n)?);
            let Some(Fd::Socket(to)) = p.fd(fd).cloned() else { return Some(-NOTSOCK) };
            tls::set_time(p.sys.host.realtime_ns() / 1_000_000_000);
            let now = p.sys.host.monotonic_ns();
            Some(match identity.and_then(|i| Session::server(&i)) {
                Err(why) => p.alloc_fd(Fd::Text(why.into(), Rc::default())),
                Ok(session) => {
                    let Some(net) = &mut p.sys.net else { return Some(-NETDOWN) };
                    net.encrypt(&to, session, now);
                    0
                }
            })
        });
        done.unwrap_or_else(|e| -e)
    });
    // Encrypts a connection with TLS, if the other computer has a certificate for this name. Gives 0, below 0 the number of
    // a problem, or a descriptor to read what is wrong.
    l.add(MURUOS, "encrypt", |mut c: C, fd: i32, name: i32, n: i32| {
        let asked = with(&mut c, |m, p| {
            let name = m.str(name, n)?;
            let Some(Fd::Socket(to)) = p.fd(fd).cloned() else { return Some(Err(-NOTSOCK)) };
            let more = p.sys.certificates();
            tls::set_time(p.sys.host.realtime_ns() / 1_000_000_000);
            let now = p.sys.host.monotonic_ns();
            Some(match (Session::client(&name, &more), &mut p.sys.net) {
                (_, None) => Err(-NETDOWN),
                (Ok(session), Some(net)) => {
                    net.encrypt(&to, session, now);
                    Ok(Request::Encrypt { to })
                }
                (Err(why), _) => Err(p.alloc_fd(Fd::Text(why.into(), Rc::default()))),
            })
        });
        match asked {
            Ok(Ok(request)) => ask(c, request),
            Ok(Err(e)) => Ok(e),
            Err(e) => Ok(-e),
        }
    });
    // A command for the storage, as texts with a 0 after each. Gives a descriptor to read the answer from.
    l.add(MURUOS, "ask_storage", |mut c: C, args: i32, n: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let args = m.strings(args, n)?;
            // 0 means that there is no snapshot.
            let random = u64::from_le_bytes(random::bytes()).max(1);
            Some(match p.sys.fs.command(&args, random) {
                Ok(Answer::Text(text)) => p.alloc_fd(Fd::Text(text.into(), Rc::default())),
                Ok(Answer::Send(s)) => p.alloc_fd(Fd::Send(Rc::new(RefCell::new(s)))),
                Ok(Answer::Receive(r)) => p.alloc_fd(Fd::Receive(Rc::new(RefCell::new(Some(r))))),
                Err(FsError::NotOwner) => -NOTCAPABLE,
                Err(e) => -errno(e),
            })
        }))
    });
    // From now on this program is that of another user. Root needs no password for it, unless `strict` is 1.
    l.add(MURUOS, "become", |mut c: C, name: i32, n: i32, password: i32, pn: i32, strict: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let (name, password) = (m.str(name, n)?, m.str(password, pn)?);
            let Some(user) = users::find(&mut p.sys.fs, &name) else { return Some(-NOENT) };
            let free = p.user == ROOT && strict == 0;
            let known = if free { Ok(()) } else { users::check(&mut p.sys.fs, &name, &password) };
            if let Err(e) = known {
                return Some(-problem(e));
            }
            p.user = user;
            p.sys.fs.set_user(user);
            Some(SUCCESS)
        }))
    });
    // Another password for a user, or none if it is empty. Root doesn't need the old one, and nobody can change others'.
    l.add(MURUOS, "set_password", |mut c: C, name: i32, n: i32, old: i32, on: i32, new: i32, nn: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let (name, old, new) = (m.str(name, n)?, m.str(old, on)?, m.str(new, nn)?);
            let fs = &mut p.sys.fs;
            Some(match users::find(fs, &name) {
                None => -NOENT,
                Some(user) if p.user != ROOT && p.user != user => -PERM,
                Some(_) => {
                    let may = if p.user == ROOT { Ok(()) } else { users::check(fs, &name, &old) };
                    may.and_then(|_| users::set(fs, &name, &new)).map_or_else(|e| -problem(e), |_| SUCCESS)
                }
            })
        }))
    });
    l.add(MURUOS, "user", |c: C| -> i32 { c.data().user as i32 });
    // The number of the owner of a file, above 16 bits for the mode
    l.add(MURUOS, "owner", |mut c: C, fd: i32, follow: i32, path: i32, n: i32| -> i64 {
        let about = with(&mut c, |m, p| {
            let path = m.str(path, n)?;
            Some(p.path(fd, &path, follow & 1 != 0).and_then(|node| p.sys.fs.attributes(node).map_err(errno)))
        });
        about.flatten().map_or_else(|e| -e as i64, |a| (a.user as i64) << 16 | a.mode as i64)
    });
    l.add(MURUOS, "set_mode", |mut c: C, fd: i32, path: i32, n: i32, mode: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(path, n)?;
            let node = p.path(fd, &path, true);
            Some(node.and_then(|n| p.sys.fs.set_mode(n, mode as u16).map_err(errno)).map_or_else(|e| e, |_| SUCCESS))
        }))
    });
    l.add(MURUOS, "set_owner", |mut c: C, fd: i32, path: i32, n: i32, user: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(path, n)?;
            // A symbolic link itself, not what it leads to
            let node = p.path(fd, &path, false);
            Some(node.and_then(|n| p.sys.fs.set_owner(n, user as u32).map_err(errno)).map_or_else(|e| e, |_| SUCCESS))
        }))
    });
    l.add(MURUOS, "raw", |mut c: C, on: i32| {
        if c.data().behind {
            return;
        }
        if let Some(remote) = &c.data().remote {
            return remote.borrow_mut().set_single_keys(on != 0);
        }
        let sys = &mut c.data_mut().sys;
        // The shell asks for the next command, so what an earlier Ctrl-C was for has ended.
        sys.interrupting &= on == 0;
        let mut shown = Vec::new();
        sys.interrupting |= sys.tty.set_single_keys(on != 0, &mut shown);
        sys.host.console_write(&shown);
    });
    // The columns of the terminal times 65536, and its rows
    l.add(MURUOS, "size", |c: C| -> i32 {
        let p = c.data();
        let remote = p.remote.as_ref().and_then(|r| r.borrow().screen.clone());
        let (columns, rows) = remote.map_or_else(|| p.sys.host.size(), |s| (s.columns as usize, s.rows as usize));
        // A client that doesn't know says 0.
        let (columns, rows) = (if columns == 0 { 80 } else { columns }, if rows == 0 { 25 } else { rows });
        (columns.min(9999) << 16 | rows.min(9999)) as i32
    });
    // Somebody at another computer logs in over a connection with SSH. The key is the secret one of this computer. Gives a
    // descriptor for what that one types and gets to see, with the one after it for error messages, once it is clear who it
    // is, or below 0 the number of a problem. The connection isn't usable for anything else after that.
    l.add(MURUOS, "admit", |mut c: C, fd: i32, key: i32, n: i32| {
        let asked = with(&mut c, |m, p| {
            let Ok(key) = <&[u8; 32]>::try_from(m.get(key, n)?) else { return Some(Err(INVAL)) };
            if p.user != ROOT {
                return Some(Err(PERM));
            }
            let Some(Fd::Socket(to)) = p.fd(fd).cloned() else { return Some(Err(NOTSOCK)) };
            p.fds[fd as usize] = None;
            let now = p.sys.host.monotonic_ns();
            let remote = p.sys.next_remote;
            p.sys.next_remote += 1;
            p.sys.remotes.push(Remote::new(remote, to, HostKey::new(key), now));
            Some(Ok(Request::Admit { remote }))
        });
        match asked {
            Ok(Ok(request)) => ask(c, request),
            Ok(Err(e)) | Err(e) => Ok(-e),
        }
    });
    // Who that is and what for, in lines: the name, what kind of terminal or nothing, and `shell`, `command` or `service`.
    // The rest is the command or the name of the service.
    l.add(MURUOS, "guest", |mut c: C, fd: i32| -> i32 {
        let p = c.data_mut();
        let Some(Fd::Remote(remote, _)) = p.fd(fd).cloned() else { return -BADF };
        let remote = remote.borrow();
        let kind = remote.screen.as_ref().map_or("", |s| &s.kind).replace('\n', "");
        let (what, which) = match &remote.run {
            Some(Run::Command(line)) => ("command", String::from_utf8_lossy(line).into_owned()),
            Some(Run::Service(name)) => ("service", name.clone()),
            _ => ("shell", String::new()),
        };
        let user = remote.user.clone().unwrap_or_default();
        p.answer_with(&format!("{user}\n{kind}\n{what}\n{which}"))
    });
    // Tells the client the status of what it wanted to run, and ends the connection.
    l.add(MURUOS, "dismiss", |mut c: C, fd: i32, status: i32| -> i32 {
        let p = c.data_mut();
        let Some(Fd::Remote(remote, _)) = p.fd(fd).cloned() else { return BADF };
        remote.borrow_mut().finish(status, p.sys.host.monotonic_ns());
        SUCCESS
    });
    // The public part of a key of this computer: the line for a file such as `known_hosts`, and the fingerprint
    l.add(MURUOS, "host_key", |mut c: C, key: i32, n: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let Ok(key) = <&[u8; 32]>::try_from(m.get(key, n)?) else { return Some(-INVAL) };
            let key = HostKey::new(key);
            Some(p.answer_with(&format!("{}\n{}\n", key.line(), key.fingerprint())))
        }))
    });
    l.add(MURUOS, "core_count", |c: C| -> i32 { c.data().sys.cores as i32 });
    l.add(MURUOS, "checksum", |mut c: C| -> i32 { c.data_mut().alloc_fd(Fd::Checksum(Rc::default())) });
    l.add(MURUOS, "is_signed", |mut c: C, data: i32, n: i32, signature: i32, ns: i32, key: i32, nk: i32| -> i32 {
        ret(with(&mut c, |m, _| Some(sign::is_signed(m.get(data, n)?, m.get(signature, ns)?, m.get(key, nk)?) as i32)))
    });
    l.add(MURUOS, "poweroff", |mut c: C| -> () {
        let sys = &mut c.data_mut().sys;
        let result = sys.fs.commit();
        sys.report(result);
        sys.host.console_write(b"Powering off.\n");
        sys.host.shutdown()
    });
    l.add(MURUOS, "wait", |c: C, id: i32, how: i32| {
        // 0 until it has ended, 1 also until ctrl-Z stops it, and 2 not at all
        let until = match how {
            0 => Until::Ended,
            1 => Until::Stopped,
            _ => Until::Now,
        };
        ask(c, Request::Wait { id, until })
    });
    l.add(MURUOS, "signal", |c: C, id: i32, number: i32| ask(c, Request::Signal { id, number }));
    l.add(MURUOS, "front", |c: C, id: i32, on: i32| ask(c, Request::Front { id, front: on != 0 }));
    l.add(MURUOS, "programs", |c: C| ask(c, Request::Programs));
    l.add(MURUOS, "id", |c: C| -> i32 { c.data().id });
    l.add(MURUOS, "signals", |mut c: C| -> i32 {
        let p = c.data_mut();
        let signals = p.signals.get_or_insert_default().clone();
        p.alloc_fd(Fd::Signals(signals))
    });
    l.add(
        MURUOS,
        "spawn",
        |mut c: C, path: i32, pn: i32, args: i32, an: i32, env: i32, en: i32, i: i32, o: i32, e: i32, behind: i32| {
            let asked = with(&mut c, |m, _| {
                Some(Request::Spawn {
                    path: m.str(path, pn)?,
                    args: m.strings(args, an)?,
                    env: m.strings(env, en)?,
                    fds: [i, o, e],
                    behind: behind != 0,
                })
            });
            match asked {
                Ok(request) => ask(c, request),
                Err(e) => Ok(-e),
            }
        },
    );
}

/// Answers a request, or stops the program until there is an answer.
fn ask(mut c: C, request: Request) -> Result<i32, Halt> {
    // Some descriptors give an error where others would wait.
    let fd = match request {
        Request::Read { fd, .. } | Request::Write { fd, .. } | Request::Accept { fd, .. } => fd,
        _ => -1,
    };
    match with(&mut c, |mut m, p| Some(answer(&mut m, p, &request))) {
        Ok(Some(result)) | Err(result) => Ok(result),
        Ok(None) if c.data().impatient.contains(&fd) => {
            // `accept` of `muruos` gives a descriptor, or a number below 0.
            Ok(if matches!(request, Request::Accept { out: None, .. }) { -AGAIN } else { AGAIN })
        }
        Ok(None) => Err(Halt::Later(request)),
    }
}

/// The result of a request, if it doesn't have to wait any longer. Programs are started and ended by `process`.
fn answer(m: &mut Mem, p: &mut Proc, request: &Request) -> Option<i32> {
    let result = match *request {
        Request::Read { fd, iovs, n, out } => read(m, p, fd, iovs, n).map(|n| (out, n)),
        Request::Write { fd, iovs, n, out } => write(m, p, fd, iovs, n).map(|n| (out, n)),
        Request::Poll { ref events, to, out } => match p.happened(events) {
            all if all.is_empty() => return None,
            all => {
                for (i, event) in all.iter().enumerate() {
                    let Some(place) = m.get_mut(to.wrapping_add(i as i32 * 32), 32) else { return Some(FAULT) };
                    place.copy_from_slice(event);
                }
                Ok((out, all.len()))
            }
        },
        Request::Any { ref wanted, until } => {
            let mut text = String::new();
            for &w in wanted {
                if p.ready(w >> 1, w & 1 != 0).is_some() {
                    text += &format!("{w}\n");
                }
            }
            if text.is_empty() && p.sys.host.monotonic_ns() < until {
                return None;
            }
            return Some(p.answer_with(&text));
        }
        Request::Connect { ref to } => {
            return match p.sys.net.as_mut().map_or(Some(Err(NETDOWN)), |net| net.connected(to)) {
                Some(Ok(())) => Some(p.alloc_fd(Fd::Socket(to.clone()))),
                Some(Err(e)) => Some(-e),
                None => None,
            }
        }
        Request::Find { ref of } => {
            return match p.sys.net.as_mut().map_or(Some(Err(NETDOWN)), |net| net.found(of)) {
                Some(Ok(all)) => Some(p.answer_with(&all)),
                Some(Err(e)) => Some(-e),
                None => None,
            }
        }
        Request::Ping { ref to } => {
            let result = p.sys.net.as_mut().map_or(Some(Err(NETDOWN)), |net| net.answered(to))?;
            return Some(result.map_or_else(|e| -e, |time| (time / 1000).min(i32::MAX as u64) as i32));
        }
        Request::Accept { ref at, impatient, out, .. } => match p.sys.net.as_mut()?.accept(at)? {
            Ok(connection) => {
                let fd = p.alloc_fd(Fd::Socket(connection));
                if impatient {
                    p.impatient.insert(fd);
                }
                let Some(out) = out else { return Some(fd) };
                Ok((out, fd as usize))
            }
            Err(e) if out.is_none() => return Some(-e),
            Err(e) => Err(e.into()),
        },
        Request::Admit { remote } => {
            let Some(remote) = p.sys.remotes.iter().find(|r| r.borrow().id == remote).cloned() else {
                return Some(-RESET);
            };
            remote.borrow().run.as_ref()?;
            return Some(p.alloc_pair(Fd::Remote(remote.clone(), false), Fd::Remote(remote.clone(), true)));
        }
        Request::Encrypt { ref to } => {
            let now = p.sys.host.monotonic_ns();
            let result = p.sys.net.as_mut()?.encrypted(to, now)?;
            return Some(result.map_or_else(|why| p.alloc_fd(Fd::Text(why.into(), Rc::default())), |()| 0));
        }
        _ => return None,
    };
    match result {
        Ok((out, n)) => Some(m.put_u32(out, n as u32).map_or(FAULT, |_| SUCCESS)),
        Err(Stop::Error(e)) => Some(e),
        Err(Stop::Later) => None,
    }
}

/// The same for a program that stopped before.
pub fn answer_later(memory: &mut [u8], proc: &mut Proc, request: &Request) -> Option<i32> {
    answer(&mut Mem(memory), proc, request)
}

fn write(m: &mut Mem, p: &mut Proc, fd: i32, iovs: i32, n: i32) -> Result<usize, Stop> {
    let data = m.gather(iovs, n).ok_or(FAULT)?;
    p.write_fd(fd, &data)
}

/// Fills the first buffer that has room, and leaves the others for the next time.
fn read(m: &mut Mem, p: &mut Proc, fd: i32, iovs: i32, n: i32) -> Result<usize, Stop> {
    for i in 0..n {
        let (at, len) = m.vector(iovs, i).ok_or(FAULT)?;
        if len != 0 {
            return p.read_fd(fd, m.get_mut(at, len).ok_or(FAULT)?);
        }
    }
    Ok(0)
}

fn write_strings(m: &mut Mem, list: &[String], ptrs: i32, buf: i32) -> Option<i32> {
    let mut off = 0i32;
    for (i, s) in list.iter().enumerate() {
        m.put_u32(ptrs + 4 * i as i32, (buf + off) as u32)?;
        let dst = m.get_mut(buf + off, s.len() as i32 + 1)?;
        dst[..s.len()].copy_from_slice(s.as_bytes());
        dst[s.len()] = 0;
        off += s.len() as i32 + 1;
    }
    Some(SUCCESS)
}

fn type_of(node: Node, kind: Kind) -> u8 {
    match kind {
        _ if device(node).is_some() => 2,
        Kind::Folder => 3,
        Kind::File => 4,
        Kind::Link => 7,
    }
}

fn put_filestat(m: &mut Mem, out: i32, node: Node, about: Result<Attributes, FsError>) -> Option<i32> {
    let a = match about {
        Ok(a) => a,
        Err(e) => return Some(errno(e)),
    };
    let b = m.get_mut(out, 64)?;
    // Nothing remembers when a file was read, so the first of the times is the one of the last change.
    let links = if a.kind == Kind::Folder { 1 } else { a.links as u64 };
    let words = [node.fs, node.id, type_of(node, a.kind) as u64, links, a.size, a.modified, a.modified, a.changed];
    for (to, word) in b.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    Some(SUCCESS)
}

fn set_times(p: &mut Proc, node: Result<Node, i32>, modified: i64, flags: i32) -> i32 {
    let now = p.sys.host.realtime_ns();
    let modified = match flags >> 2 & 3 {
        0 => return node.map_or_else(|e| e, |_| SUCCESS),
        1 => modified as u64,
        _ => now,
    };
    let fs = &mut p.sys.fs;
    node.and_then(|node| fs.set_modified(node, modified).map_err(errno)).map_or_else(|e| e, |_| SUCCESS)
}

fn problem(e: Problem) -> i32 {
    match e {
        Problem::NoUser => NOENT,
        Problem::Wrong => ACCES,
        Problem::Files => IO,
    }
}

fn can_write(fd: &Fd) -> bool {
    !matches!(fd, Fd::File(open) if !open.writes)
}

fn sync(p: &mut Proc, fd: i32) -> i32 {
    match p.fd(fd).cloned() {
        None => BADF,
        // The end of a stream: now it is put in place.
        Some(Fd::Receive(r)) => match r.borrow_mut().take() {
            Some(r) => p.sys.fs.finish_stream(*r).map_or_else(errno, |_| SUCCESS),
            None => BADF,
        },
        Some(_) => p.sys.fs.sync().map_or_else(errno, |_| SUCCESS),
    }
}

fn path_op(p: &mut Proc, dirfd: i32, path: &str, f: impl FnOnce(&mut Files, Node, &str) -> Result<(), FsError>) -> i32 {
    let base = match p.dir_node(dirfd) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let r = p.sys.fs.resolve_parent(base, path).and_then(|(d, n)| f(&mut p.sys.fs, d, n));
    r.map_or_else(errno, |_| SUCCESS)
}

fn path_open(
    p: &mut Proc,
    dirfd: i32,
    follow: bool,
    path: &str,
    oflags: i32,
    rights: i64,
    fdflags: i32,
) -> Result<i32, i32> {
    const READ: i64 = 1 << 1;
    const WRITE: i64 = 1 << 6;
    const CREAT: i32 = 1;
    const DIRECTORY: i32 = 2;
    const EXCL: i32 = 4;
    const TRUNC: i32 = 8;
    let base = p.dir_node(dirfd)?;
    let fs = &mut p.sys.fs;
    let mut is_new = false;
    let node = match fs.resolve(base, path, follow) {
        Ok(_) if oflags & (CREAT | EXCL) == (CREAT | EXCL) => return Err(EXIST),
        Ok(node) => node,
        Err(NOT_FOUND) if oflags & CREAT != 0 => {
            is_new = true;
            if follow && oflags & EXCL == 0 {
                let (folder, name) = fs.resolve_new(base, path).map_err(errno)?;
                fs.make(folder, &name, Kind::File).map_err(errno)?
            } else {
                let (folder, name) = fs.resolve_parent(base, path).map_err(errno)?;
                fs.make(folder, name, Kind::File).map_err(errno)?
            }
        }
        Err(e) => return Err(errno(e)),
    };
    let kind = fs.attributes(node).map_err(errno)?.kind;
    if kind == Kind::Folder {
        return Ok(p.alloc_fd(Fd::Dir { node, preopen: None }));
    }
    if oflags & DIRECTORY != 0 {
        return Err(NOTDIR);
    }
    if kind == Kind::Link {
        return Err(LOOP);
    }
    let (reads, writes) = (rights & READ != 0, rights & WRITE != 0);
    if !is_new {
        let write = if writes || oflags & TRUNC != 0 { 2 } else { 0 };
        fs.may(node, write | if reads { 4 } else { 0 }).map_err(errno)?;
    }
    if oflags & TRUNC != 0 {
        fs.set_size(node, 0).map_err(errno)?;
    }
    match device(node) {
        Some(Device::Terminal) => {
            let remote = p.remote.clone().filter(|r| r.borrow().screen.is_some());
            return Ok(p.alloc_fd(remote.map_or(Fd::Console, |r| Fd::Remote(r, false))));
        }
        Some(other) => return Ok(p.alloc_fd(Fd::Device(other))),
        None => {}
    }
    let held = fs.hold(node).map_err(errno)?;
    let open = Open { node, reads, writes, offset: Cell::new(0), append: Cell::new(fdflags & 1 != 0), _held: held };
    Ok(p.alloc_fd(Fd::File(Rc::new(open))))
}

// --- loading a module -----------------------------------------------------

/// Why a program can't start: the number to give back, and what is wrong with it.
pub struct NoProgram(pub i32, pub String);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::Machine;

    #[test]
    fn folders_for_other_languages() {
        let machine = Machine { disks: Vec::new(), memory: 64 << 20, now: 1, id: [1; 16] };
        let mut fs = Files::start(machine, &[], &mut |text| panic!("{text}"));
        for path in ["/home/a/f", "/tmp/f"] {
            fs.write_all(path, b"").unwrap();
        }
        let root = fs.root();
        let mut names = |folder: &str| {
            let mut proc = Proc::new(Vec::new(), alloc::vec![format!("PWD={folder}")], [None, None, None]);
            proc.open_folders(&mut fs);
            let mut names = Vec::new();
            for fd in proc.fds.into_iter().flatten() {
                if let Fd::Dir { node, preopen: Some(name) } = fd {
                    let path = if &*name == "." { folder } else { &name };
                    assert_eq!(fs.resolve(root, path, true), Ok(node));
                    names.push(name.to_string());
                }
            }
            names.sort();
            names.join(" ")
        };
        assert_eq!(names("/home/a"), ". / /dev /etc /home /tmp");
        assert_eq!((names("/"), names("/nope")), ("/".into(), "/".into()));
    }
}
