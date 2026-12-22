//! WASI preview 1 on top of wasmi, backed by the in-memory [`Vfs`].

use crate::disk::Home;
use crate::host::{Host, NoHost};
use crate::net::{Connection, Net};
use crate::pipe::{pipe, ReadEnd, WriteEnd, Written};
use crate::tty::Tty;
use crate::vfs::{FsError, NodeId, NodeType, Vfs, ROOT};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use wasmi::{
    Caller, Engine, Extern, ExternType, Linker, Memory, MemoryType, Module, Store, StoreLimits, StoreLimitsBuilder,
    TypedFunc, Val,
};

const SUCCESS: i32 = 0;
const BADF: i32 = 8;
const EXIST: i32 = 20;
const FAULT: i32 = 21;
const INVAL: i32 = 28;
const ISDIR: i32 = 31;
const NETDOWN: i32 = 38;
const NOENT: i32 = 44;
const NOSYS: i32 = 52;
const NOTDIR: i32 = 54;
const NOTEMPTY: i32 = 55;
const NOEXEC: i32 = 45;
const PIPE: i32 = 64;
const SPIPE: i32 = 70;

/// The most memory that one program can have.
const MEMORY: usize = 64 << 20;

const MODULE: &str = "wasi_snapshot_preview1";
const MURUOS: &str = "muruos";

fn errno(e: FsError) -> i32 {
    match e {
        FsError::NotFound => NOENT,
        FsError::Exists => EXIST,
        FsError::NotDir => NOTDIR,
        FsError::IsDir => ISDIR,
        FsError::NotEmpty => NOTEMPTY,
        FsError::Invalid => INVAL,
    }
}

#[derive(Clone)]
pub enum Fd {
    Console,
    PipeRead(Rc<ReadEnd>),
    PipeWrite(Rc<WriteEnd>),
    File(Rc<Open>),
    Socket(Arc<Connection>),
    /// A directory. `preopen` carries the name WASI libc sees for it.
    Dir {
        node: NodeId,
        preopen: Option<Arc<str>>,
    },
}

/// An open file. Programs that got it from another one share the position in it.
pub struct Open {
    node: NodeId,
    offset: Cell<u64>,
    append: bool,
    _held: Rc<()>,
}

/// The parts of the machine that all programs share. The running program has it.
pub struct System {
    pub fs: Vfs,
    pub host: Box<dyn Host>,
    pub tty: Tty,
    /// Ctrl-C was pressed, and hasn't ended anything yet.
    pub interrupting: bool,
    pub net: Option<Box<Net>>,
    home: Home,
}

impl System {
    pub fn new(fs: Vfs, host: Box<dyn Host>) -> Self {
        System { fs, host, tty: Tty::default(), interrupting: false, net: None, home: Home::default() }
    }

    /// Takes `/home` from the disk, if there is one.
    pub fn open_home(&mut self) {
        self.home.open(&mut self.fs, &mut *self.host);
    }

    /// Starts the network, if there is a card.
    pub fn open_net(&mut self) {
        if let Some(card) = self.host.card() {
            let mut seed = [0; 8];
            self.host.random(&mut seed);
            self.net = Some(Box::new(Net::new(card, u64::from_le_bytes(seed))));
        }
    }

    pub fn save_home(&mut self, at_once: bool) {
        self.home.save(&self.fs, &mut *self.host, at_once);
    }

    /// What a program has while another one runs.
    pub fn absent() -> Self {
        System::new(Vfs::new(), Box::new(NoHost))
    }
}

/// Everything a running program can touch.
pub struct Proc {
    pub sys: System,
    pub fds: Vec<Option<Fd>>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub limits: StoreLimits,
}

/// What a program asked for that can take a while. The host function fails with this, and the program goes on with an
/// answer once there is one.
#[derive(Debug, Clone)]
pub enum Request {
    Read { fd: i32, iovs: i32, n: i32, out: i32 },
    Write { fd: i32, iovs: i32, n: i32, out: i32 },
    Sleep { until: u64, events: i32, out: i32 },
    Wait { id: i32 },
    Connect { to: Arc<Connection> },
    Spawn { path: String, args: Vec<String>, env: Vec<String>, fds: [i32; 3] },
}

impl core::fmt::Display for Request {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "waiting: {self:?}")
    }
}

impl wasmi::errors::HostError for Request {}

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
            fds: alloc::vec![stdin, stdout, stderr, Some(Fd::Dir { node: ROOT, preopen: Some("/".into()) })],
            args,
            env,
            limits: StoreLimitsBuilder::new().memory_size(MEMORY).build(),
        }
    }

    /// Opens the current folder for programs in other languages, whose WASI library knows only the folders that are open at
    /// the start. It removes the `/` from a path, and looks for a folder whose name the path starts with, from the last
    /// one to the first. So the folders at the top need their names here, and any other path is in the current folder.
    pub fn open_folders(&mut self, fs: &Vfs) {
        let current = self.env.iter().find_map(|e| e.strip_prefix("PWD=")).unwrap_or("/");
        let Ok(current) = fs.resolve(ROOT, current) else { return };
        if current == ROOT || fs.node_type(current) != NodeType::Dir {
            return;
        }
        for (name, node) in fs.list(ROOT).unwrap_or_default() {
            if fs.node_type(node) == NodeType::Dir {
                self.fds.push(Some(Fd::Dir { node, preopen: Some(format!("/{name}").into()) }));
            }
        }
        self.fds.push(Some(Fd::Dir { node: current, preopen: Some(".".into()) }));
    }

    pub fn fd(&self, fd: i32) -> Option<&Fd> {
        self.fds.get(usize::try_from(fd).ok()?)?.as_ref()
    }

    fn alloc_fd(&mut self, f: Fd) -> i32 {
        if let Some(i) = self.fds.iter().skip(4).position(|s| s.is_none()) {
            self.fds[i + 4] = Some(f);
            return (i + 4) as i32;
        }
        self.fds.push(Some(f));
        (self.fds.len() - 1) as i32
    }

    fn write_fd(&mut self, fd: i32, data: &[u8]) -> Result<usize, Stop> {
        match self.fd(fd).ok_or(BADF)?.clone() {
            Fd::Console => {
                self.sys.host.console_write(data);
                Ok(data.len())
            }
            Fd::PipeWrite(end) => match end.write(data) {
                Written::Bytes(n) => Ok(n),
                Written::Full => Err(Stop::Later),
                Written::Broken => Err(PIPE.into()),
            },
            Fd::Socket(c) => match &mut self.sys.net {
                Some(net) => net.write(&c, data).map_or(Err(Stop::Later), |r| r.map_err(Stop::Error)),
                None => Err(NETDOWN.into()),
            },
            Fd::File(open) => {
                let at = if open.append { self.sys.fs.size(open.node) } else { open.offset.get() };
                let n = self.sys.fs.write(open.node, at, data).map_err(errno)?;
                open.offset.set(at + n as u64);
                Ok(n)
            }
            Fd::PipeRead(_) => Err(BADF.into()),
            Fd::Dir { .. } => Err(ISDIR.into()),
        }
    }

    fn read_fd(&mut self, fd: i32, buf: &mut [u8]) -> Result<usize, Stop> {
        match self.fd(fd).ok_or(BADF)?.clone() {
            Fd::Console => self.sys.tty.read(buf).ok_or(Stop::Later),
            Fd::PipeRead(end) => end.read(buf).ok_or(Stop::Later),
            Fd::Socket(c) => match &mut self.sys.net {
                Some(net) => net.read(&c, buf).map_or(Err(Stop::Later), |r| r.map_err(Stop::Error)),
                None => Err(NETDOWN.into()),
            },
            Fd::File(open) => {
                let n = self.sys.fs.read(open.node, open.offset.get(), buf).map_err(errno)?;
                open.offset.set(open.offset.get() + n as u64);
                Ok(n)
            }
            Fd::PipeWrite(_) => Err(BADF.into()),
            Fd::Dir { .. } => Err(ISDIR.into()),
        }
    }

    fn dir_node(&self, fd: i32) -> Result<NodeId, i32> {
        match self.fd(fd).ok_or(BADF)? {
            Fd::Dir { node, .. } => Ok(*node),
            _ => Err(NOTDIR),
        }
    }
}

/// What `fd_fdstat_get` calls each kind: programs ask it whether they write to a terminal.
fn filetype(fd: &Fd) -> u8 {
    match fd {
        Fd::Console => 2,
        Fd::Dir { .. } => 3,
        Fd::File(_) => 4,
        Fd::Socket(_) => 6,
        Fd::PipeRead(_) | Fd::PipeWrite(_) => 0,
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
    /// Texts with a 0 after each
    fn strings(&self, ptr: i32, len: i32) -> Option<Vec<String>> {
        let all = self.str(ptr, len)?;
        Some(all.split_terminator('\0').map(|s| s.to_string()).collect())
    }
    fn str(&self, ptr: i32, len: i32) -> Option<String> {
        core::str::from_utf8(self.get(ptr, len)?).ok().map(|s| s.to_string())
    }
}

type C<'a> = Caller<'a, Proc>;

/// Run `f` with the guest's linear memory and the process; maps any panic-free failure to FAULT.
fn with<R>(c: &mut C, f: impl FnOnce(Mem, &mut Proc) -> Option<R>) -> Result<R, i32> {
    let mem = match c.get_export("memory") {
        Some(Extern::Memory(m)) => m,
        _ => return Err(FAULT),
    };
    let (data, p) = mem.data_and_store_mut(&mut *c);
    f(Mem(data), p).ok_or(FAULT)
}

fn ret(r: Result<i32, i32>) -> i32 {
    match r {
        Ok(v) | Err(v) => v,
    }
}

// --- the preview1 surface -------------------------------------------------

fn define(l: &mut Linker<Proc>) -> Result<(), wasmi::errors::LinkerError> {
    l.func_wrap(MODULE, "args_sizes_get", |mut c: C, argc: i32, size: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let total: usize = p.args.iter().map(|a| a.len() + 1).sum();
            m.put_u32(argc, p.args.len() as u32)?;
            m.put_u32(size, total as u32)?;
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "args_get", |mut c: C, argv: i32, buf: i32| -> i32 {
        ret(with(&mut c, |mut m, p| write_strings(&mut m, &p.args, argv, buf)))
    })?;
    l.func_wrap(MODULE, "environ_sizes_get", |mut c: C, n: i32, size: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let total: usize = p.env.iter().map(|a| a.len() + 1).sum();
            m.put_u32(n, p.env.len() as u32)?;
            m.put_u32(size, total as u32)?;
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "environ_get", |mut c: C, envp: i32, buf: i32| -> i32 {
        ret(with(&mut c, |mut m, p| write_strings(&mut m, &p.env, envp, buf)))
    })?;
    l.func_wrap(MODULE, "clock_res_get", |mut c: C, _id: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, _| {
            m.put_u64(out, 1000)?;
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "clock_time_get", |mut c: C, id: i32, _prec: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let t = if id == 0 { p.sys.host.realtime_ns() } else { p.sys.host.monotonic_ns() };
            m.put_u64(out, t)?;
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "random_get", |mut c: C, buf: i32, len: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            p.sys.host.random(m.get_mut(buf, len)?);
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "sched_yield", |_c: C| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "proc_exit", |_c: C, code: i32| -> Result<(), wasmi::Error> {
        Err(wasmi::Error::i32_exit(code))
    })?;

    l.func_wrap(MODULE, "fd_write", |c: C, fd: i32, iovs: i32, n: i32, out: i32| {
        ask(c, Request::Write { fd, iovs, n, out })
    })?;
    l.func_wrap(MODULE, "fd_read", |c: C, fd: i32, iovs: i32, n: i32, out: i32| {
        ask(c, Request::Read { fd, iovs, n, out })
    })?;
    l.func_wrap(MODULE, "fd_close", |mut c: C, fd: i32| -> i32 {
        let p = c.data_mut();
        match usize::try_from(fd).ok().and_then(|i| p.fds.get_mut(i)) {
            Some(slot) if slot.is_some() => {
                *slot = None;
                SUCCESS
            }
            _ => BADF,
        }
    })?;
    l.func_wrap(MODULE, "fd_seek", |mut c: C, fd: i32, off: i64, whence: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd) {
                Some(Fd::File(open)) => {
                    let base = match whence {
                        0 => 0i64,
                        1 => open.offset.get() as i64,
                        2 => p.sys.fs.size(open.node) as i64,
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
    })?;
    l.func_wrap(MODULE, "fd_tell", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            Some(match p.fd(fd) {
                Some(Fd::File(open)) => {
                    m.put_u64(out, open.offset.get())?;
                    SUCCESS
                }
                Some(_) => SPIPE,
                None => BADF,
            })
        }))
    })?;
    l.func_wrap(MODULE, "fd_fdstat_get", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(f) = p.fd(fd).cloned() else { return Some(BADF) };
            let ft = filetype(&f);
            let b = m.get_mut(out, 24)?;
            b.fill(0);
            b[0] = ft;
            if matches!(&f, Fd::File(open) if open.append) {
                b[2] = 1;
            }
            // wasi-libc's isatty() wants a character device without seek/tell rights.
            let rights = if ft == 2 { !((1u64 << 2) | (1 << 5)) } else { u64::MAX };
            b[8..16].copy_from_slice(&rights.to_le_bytes());
            b[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "fd_fdstat_set_flags", |_c: C, _fd: i32, _f: i32| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_fdstat_set_rights", |_c: C, _fd: i32, _a: i64, _b: i64| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_sync", |_c: C, _fd: i32| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_datasync", |_c: C, _fd: i32| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_advise", |_c: C, _fd: i32, _o: i64, _l: i64, _a: i32| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_allocate", |_c: C, _fd: i32, _o: i64, _l: i64| -> i32 { SUCCESS })?;
    l.func_wrap(MODULE, "fd_prestat_get", |mut c: C, fd: i32, out: i32| -> i32 {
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
    })?;
    l.func_wrap(MODULE, "fd_prestat_dir_name", |mut c: C, fd: i32, buf: i32, len: i32| -> i32 {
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
    })?;
    l.func_wrap(MODULE, "fd_filestat_get", |mut c: C, fd: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let Some(f) = p.fd(fd).cloned() else { return Some(BADF) };
            let (ft, size, ino) = match &f {
                Fd::File(open) => (4, p.sys.fs.size(open.node), open.node),
                Fd::Dir { node, .. } => (3, 0, *node),
                other => (filetype(other), 0, 0),
            };
            put_filestat(&mut m, out, ft, size, ino)?;
            Some(SUCCESS)
        }))
    })?;
    l.func_wrap(MODULE, "fd_filestat_set_size", |mut c: C, fd: i32, size: i64| -> i32 {
        let p = c.data_mut();
        match p.fd(fd).cloned() {
            Some(Fd::File(open)) => p.sys.fs.set_len(open.node, size as u64).map_or_else(errno, |_| SUCCESS),
            Some(_) => INVAL,
            None => BADF,
        }
    })?;
    l.func_wrap(MODULE, "fd_filestat_set_times", |_c: C, _fd: i32, _a: i64, _b: i64, _f: i32| -> i32 { SUCCESS })?;
    l.func_wrap(
        MODULE,
        "path_filestat_set_times",
        |_c: C, _fd: i32, _fl: i32, _p: i32, _l: i32, _a: i64, _b: i64, _f: i32| -> i32 { SUCCESS },
    )?;
    l.func_wrap(MODULE, "fd_renumber", |mut c: C, from: i32, to: i32| -> i32 {
        let p = c.data_mut();
        let Some(f) = p.fd(from).cloned() else { return BADF };
        if p.fd(to).is_none() {
            return BADF;
        }
        p.fds[to as usize] = Some(f);
        p.fds[from as usize] = None;
        SUCCESS
    })?;
    l.func_wrap(MODULE, "fd_readdir", |mut c: C, fd: i32, buf: i32, len: i32, cookie: i64, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let node = match p.dir_node(fd) {
                Ok(n) => n,
                Err(e) => return Some(e),
            };
            let mut entries: Vec<(String, NodeId)> =
                alloc::vec![(".".to_string(), node), ("..".to_string(), p.sys.fs.parent(node)),];
            match p.sys.fs.list(node) {
                Ok(l) => entries.extend(l),
                Err(e) => return Some(errno(e)),
            }
            let dst = m.get_mut(buf, len)?;
            let mut used = 0usize;
            for (i, (name, id)) in entries.iter().enumerate().skip(cookie as usize) {
                let mut rec = Vec::with_capacity(24 + name.len());
                rec.extend_from_slice(&((i + 1) as u64).to_le_bytes());
                rec.extend_from_slice(&(*id as u64).to_le_bytes());
                rec.extend_from_slice(&(name.len() as u32).to_le_bytes());
                let ft = if p.sys.fs.node_type(*id) == NodeType::Dir { 3u8 } else { 4 };
                rec.extend_from_slice(&[ft, 0, 0, 0]);
                rec.extend_from_slice(name.as_bytes());
                let n = rec.len().min(dst.len() - used);
                dst[used..used + n].copy_from_slice(&rec[..n]);
                used += n;
                if n < rec.len() {
                    break;
                }
            }
            m.put_u32(out, used as u32)?;
            Some(SUCCESS)
        }))
    })?;

    l.func_wrap(
        MODULE,
        "path_open",
        |mut c: C,
         dirfd: i32,
         _df: i32,
         pp: i32,
         pl: i32,
         oflags: i32,
         _rb: i64,
         _ri: i64,
         fdflags: i32,
         out: i32|
         -> i32 {
            ret(with(&mut c, |mut m, p| {
                let path = m.str(pp, pl)?;
                Some(match path_open(p, dirfd, &path, oflags, fdflags) {
                    Ok(fd) => {
                        m.put_u32(out, fd as u32)?;
                        SUCCESS
                    }
                    Err(e) => e,
                })
            }))
        },
    )?;
    l.func_wrap(MODULE, "path_filestat_get", |mut c: C, dirfd: i32, _fl: i32, pp: i32, pl: i32, out: i32| -> i32 {
        ret(with(&mut c, |mut m, p| {
            let path = m.str(pp, pl)?;
            let base = match p.dir_node(dirfd) {
                Ok(b) => b,
                Err(e) => return Some(e),
            };
            Some(match p.sys.fs.resolve(base, &path) {
                Ok(id) => {
                    let ft = if p.sys.fs.node_type(id) == NodeType::Dir { 3 } else { 4 };
                    put_filestat(&mut m, out, ft, p.sys.fs.size(id), id)?;
                    SUCCESS
                }
                Err(e) => errno(e),
            })
        }))
    })?;
    l.func_wrap(MODULE, "path_create_directory", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.create_dir(d, n).map(|_| ())))
        }))
    })?;
    l.func_wrap(MODULE, "path_remove_directory", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.remove(d, n, true)))
        }))
    })?;
    l.func_wrap(MODULE, "path_unlink_file", |mut c: C, dirfd: i32, pp: i32, pl: i32| -> i32 {
        ret(with(&mut c, |m, p| {
            let path = m.str(pp, pl)?;
            Some(path_op(p, dirfd, &path, |fs, d, n| fs.remove(d, n, false)))
        }))
    })?;
    l.func_wrap(MODULE, "path_rename", |mut c: C, fd1: i32, p1: i32, l1: i32, fd2: i32, p2: i32, l2: i32| -> i32 {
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
    })?;
    l.func_wrap(MODULE, "path_readlink", |_c: C, _fd: i32, _p: i32, _l: i32, _b: i32, _bl: i32, _o: i32| -> i32 {
        NOSYS
    })?;
    l.func_wrap(MODULE, "path_symlink", |_c: C, _a: i32, _b: i32, _fd: i32, _c2: i32, _d: i32| -> i32 { NOSYS })?;
    l.func_wrap(MODULE, "path_link", |_c: C, _a: i32, _b: i32, _c2: i32, _d: i32, _e: i32, _f: i32, _g: i32| -> i32 {
        NOSYS
    })?;

    l.func_wrap(
        MODULE,
        "poll_oneoff",
        |mut c: C, input: i32, output: i32, nsubs: i32, out: i32| -> Result<i32, wasmi::Error> {
            let asked = with(&mut c, |mut m, p| {
                let now = p.sys.host.monotonic_ns();
                let mut until: Option<u64> = None;
                for i in 0..nsubs {
                    let sub = m.get(input.wrapping_add(i * 48), 48)?.to_vec();
                    let userdata = &sub[0..8];
                    let tag = sub[8];
                    if tag == 0 {
                        let timeout = u64::from_le_bytes(sub[24..32].try_into().ok()?);
                        let abs = u16::from_le_bytes(sub[40..42].try_into().ok()?) & 1 != 0;
                        let end = if abs { timeout } else { now.saturating_add(timeout) };
                        until = Some(until.map_or(end, |s| s.min(end)));
                    }
                    let ev = m.get_mut(output.wrapping_add(i * 32), 32)?;
                    ev.fill(0);
                    ev[0..8].copy_from_slice(userdata);
                    ev[10] = tag;
                }
                Some(until.unwrap_or(0))
            });
            match asked {
                Ok(until) => ask(c, Request::Sleep { until, events: nsubs, out }),
                Err(e) => Ok(e),
            }
        },
    )?;

    // What MuruOS has besides WASI, for its shell.
    l.func_wrap(MURUOS, "pipe", |mut c: C| -> i32 {
        let p = c.data_mut();
        let (from, to) = pipe();
        // The two ends are next to each other, after the last one that is open.
        while p.fds.last().is_some_and(|f| f.is_none()) {
            p.fds.pop();
        }
        let at = p.fds.len() as i32;
        p.fds.push(Some(Fd::PipeRead(from)));
        p.fds.push(Some(Fd::PipeWrite(to)));
        at
    })?;
    l.func_wrap(MURUOS, "dial", |mut c: C, name: i32, n: i32, port: i32| {
        let asked = with(&mut c, |m, p| {
            let name = m.str(name, n)?;
            let now = p.sys.host.monotonic_ns();
            Some(p.sys.net.as_mut().map(|net| Request::Connect { to: net.connect(name, port as u16, now) }))
        });
        match asked {
            Ok(Some(request)) => ask(c, request),
            Ok(None) => Ok(-NETDOWN),
            Err(e) => Ok(-e),
        }
    })?;
    l.func_wrap(MURUOS, "raw", |mut c: C, on: i32| {
        let sys = &mut c.data_mut().sys;
        // The shell asks for the next command, so what an earlier Ctrl-C was for has ended.
        sys.interrupting &= on == 0;
        sys.interrupting |= sys.tty.set_single_keys(on != 0, &mut *sys.host);
    })?;
    l.func_wrap(MURUOS, "poweroff", |mut c: C| -> () {
        let sys = &mut c.data_mut().sys;
        sys.save_home(true);
        sys.host.console_write(b"Powering off.\n");
        sys.host.shutdown()
    })?;
    l.func_wrap(MURUOS, "wait", |c: C, id: i32| ask(c, Request::Wait { id }))?;
    l.func_wrap(
        MURUOS,
        "spawn",
        |mut c: C, path: i32, pn: i32, args: i32, an: i32, env: i32, en: i32, i: i32, o: i32, e: i32| {
            let asked = with(&mut c, |m, _| {
                Some(Request::Spawn {
                    path: m.str(path, pn)?,
                    args: m.strings(args, an)?,
                    env: m.strings(env, en)?,
                    fds: [i, o, e],
                })
            });
            match asked {
                Ok(request) => ask(c, request),
                Err(e) => Ok(-e),
            }
        },
    )?;
    Ok(())
}

/// Answers a request, or stops the program until there is an answer.
fn ask(mut c: C, request: Request) -> Result<i32, wasmi::Error> {
    match with(&mut c, |mut m, p| Some(answer(&mut m, p, &request))) {
        Ok(Some(result)) | Err(result) => Ok(result),
        Ok(None) => Err(wasmi::Error::host(request)),
    }
}

/// The result of a request, if it doesn't have to wait any longer. Programs are started and ended by `process`.
fn answer(m: &mut Mem, p: &mut Proc, request: &Request) -> Option<i32> {
    let result = match *request {
        Request::Read { fd, iovs, n, out } => read(m, p, fd, iovs, n).map(|n| (out, n)),
        Request::Write { fd, iovs, n, out } => write(m, p, fd, iovs, n).map(|n| (out, n)),
        Request::Sleep { until, events, out } if p.sys.host.monotonic_ns() >= until => Ok((out, events as usize)),
        Request::Connect { ref to } => {
            return match p.sys.net.as_mut().map_or(Some(Err(NETDOWN)), |net| net.connected(to)) {
                Some(Ok(())) => Some(p.alloc_fd(Fd::Socket(to.clone()))),
                Some(Err(e)) => Some(-e),
                None => None,
            }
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
pub fn answer_later(store: &mut Store<Proc>, memory: Memory, request: &Request) -> Option<i32> {
    let (data, p) = memory.data_and_store_mut(store);
    answer(&mut Mem(data), p, request)
}

fn write(m: &mut Mem, p: &mut Proc, fd: i32, iovs: i32, n: i32) -> Result<usize, Stop> {
    let mut data = Vec::new();
    for i in 0..n {
        data.extend_from_slice(m.vector(iovs, i).and_then(|(at, len)| m.get(at, len)).ok_or(FAULT)?);
    }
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

fn put_filestat(m: &mut Mem, out: i32, ft: u8, size: u64, ino: usize) -> Option<()> {
    let b = m.get_mut(out, 64)?;
    b.fill(0);
    b[8..16].copy_from_slice(&(ino as u64).to_le_bytes());
    b[16] = ft;
    b[24..32].copy_from_slice(&1u64.to_le_bytes());
    b[32..40].copy_from_slice(&size.to_le_bytes());
    Some(())
}

fn path_op(p: &mut Proc, dirfd: i32, path: &str, f: impl FnOnce(&mut Vfs, NodeId, &str) -> Result<(), FsError>) -> i32 {
    let base = match p.dir_node(dirfd) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let r = p.sys.fs.resolve_parent(base, path).and_then(|(d, n)| f(&mut p.sys.fs, d, n));
    r.map_or_else(errno, |_| SUCCESS)
}

fn path_open(p: &mut Proc, dirfd: i32, path: &str, oflags: i32, fdflags: i32) -> Result<i32, i32> {
    const CREAT: i32 = 1;
    const DIRECTORY: i32 = 2;
    const EXCL: i32 = 4;
    const TRUNC: i32 = 8;
    let base = p.dir_node(dirfd)?;
    let node = match p.sys.fs.resolve(base, path) {
        Ok(id) => {
            if oflags & (CREAT | EXCL) == (CREAT | EXCL) {
                return Err(EXIST);
            }
            id
        }
        Err(FsError::NotFound) if oflags & CREAT != 0 => {
            let (d, n) = p.sys.fs.resolve_parent(base, path).map_err(errno)?;
            p.sys.fs.create_file(d, n).map_err(errno)?
        }
        Err(e) => return Err(errno(e)),
    };
    let is_dir = p.sys.fs.node_type(node) == NodeType::Dir;
    if oflags & DIRECTORY != 0 && !is_dir {
        return Err(NOTDIR);
    }
    if is_dir {
        return Ok(p.alloc_fd(Fd::Dir { node, preopen: None }));
    }
    if oflags & TRUNC != 0 {
        p.sys.fs.set_len(node, 0).map_err(errno)?;
    }
    let open = Open { node, offset: Cell::new(0), append: fdflags & 1 != 0, _held: p.sys.fs.hold(node) };
    Ok(p.alloc_fd(Fd::File(Rc::new(open))))
}

// --- loading a module -----------------------------------------------------

/// Why a program can't start: the number to give back, and what is wrong with it.
pub struct NoProgram(pub i32, pub String);

/// A program that can start: what it owns, its first function and its memory.
pub type Loaded = (Store<Proc>, TypedFunc<(), ()>, Memory);

/// Makes a program ready to run from its first instruction.
pub fn load(engine: &Engine, wasm: &[u8], proc: Proc) -> Result<Loaded, NoProgram> {
    let problem = |e: &dyn ToString| NoProgram(NOEXEC, e.to_string());
    let mut store = Store::new(engine, proc);
    store.limiter(|p| &mut p.limits);
    let module = Module::new(engine, wasm).map_err(|e| problem(&e))?;
    let mut linker = <Linker<Proc>>::new(engine);
    define(&mut linker).map_err(|e| problem(&e))?;

    // Anything else the module imports gets a stub that returns ENOSYS, so a program that only
    // mentions a feature (sockets, say) still loads.
    for imp in module.imports() {
        if let ExternType::Func(ty) = imp.ty() {
            let ty = ty.clone();
            // Fails with "duplicate definition" for the functions we do implement; that is fine.
            let _ = linker.func_new(imp.module(), imp.name(), ty, |_c, _params, results| {
                for r in results.iter_mut() {
                    *r = match r {
                        Val::I64(_) => Val::I64(NOSYS as i64),
                        _ => Val::I32(NOSYS),
                    };
                }
                Ok(())
            });
        }
    }

    let instance = linker.instantiate_and_start(&mut store, &module).map_err(|e| problem(&e))?;
    let start = instance.get_typed_func::<(), ()>(&store, "_start").map_err(|_| problem(&"it has no `_start`"))?;
    let memory = match instance.get_memory(&store, "memory") {
        Some(m) => m,
        None => Memory::new(&mut store, MemoryType::new(0, Some(0))).map_err(|e| problem(&e))?,
    };
    Ok((store, start, memory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_for_other_languages() {
        let mut fs = Vfs::new();
        fs.mkdir_p(ROOT, "/home/a").unwrap();
        fs.mkdir_p(ROOT, "/tmp").unwrap();
        let names = |folder: &str| {
            let mut proc = Proc::new(Vec::new(), alloc::vec![format!("PWD={folder}")], [None, None, None]);
            proc.open_folders(&fs);
            let folders = proc.fds.into_iter().flatten().filter_map(|fd| match fd {
                Fd::Dir { node, preopen: Some(name) } => Some(format!("{name}={}", fs.path_of(node))),
                _ => None,
            });
            folders.collect::<Vec<_>>().join(" ")
        };
        assert_eq!(names("/home/a"), "/=/ /home=/home /tmp=/tmp .=/home/a");
        assert_eq!((names("/"), names("/nope")), ("/=/".into(), "/=/".into()));
    }
}
