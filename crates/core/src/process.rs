//! The programs that run, and who goes next.
//!
//! Every program has its own interpreter. One runs until it asks for something that isn't there yet (input, room in a
//! pipe, the end of another program), or until it has had its share of time. Then it is the next one's turn.

use crate::files::{Files, Machine, SEED};
use crate::host::Host;
use crate::tty::Press;
use crate::users::ROOT;
use crate::wasi::{self, Fd, NoProgram, Proc, Request, System, Until};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::mem;
use muru_crypto::random;
use wasmi::{
    CompilationMode, Config, Engine, Error, Memory, Store, TypedFunc, TypedResumableCall, TypedResumableCallHostTrap,
    TypedResumableCallOutOfFuel, Val,
};

pub type Id = i32;

/// How many instructions, about, a program can run before the next one has a turn.
const SHARE: u64 = 2_000_000;

/// The numbers of the signals are those of Unix. A program that one ended has the status 128 and the number.
mod signal {
    pub const INTERRUPT: i32 = 2;
    pub const KILL: i32 = 9;
    pub const CHILD: i32 = 17;
    pub const CONTINUE: i32 = 18;
    pub const STOP: i32 = 19;
    pub const TERMINAL_STOP: i32 = 20;
    pub const WINDOW: i32 = 28;
    pub const LAST: i32 = 31;
}

// What `wait` gives instead of a status
const NO_CHILD: i32 = -1;
const STOPPED: i32 = -2;
const RUNS: i32 = -3;
const INTERRUPTED: i32 = -4;

const INVALID: i32 = 28;
const NO_SUCH: i32 = 71;
const NOT_YOURS: i32 = 63;

enum State {
    New(TypedFunc<(), ()>),
    Waiting(TypedResumableCallHostTrap<()>, Request),
    Paused(TypedResumableCallOutOfFuel<()>),
    /// Ended, and nobody has asked for the status yet.
    Ended(i32),
}

struct Program {
    id: Id,
    parent: Id,
    name: String,
    state: State,
    /// Ctrl-Z or a signal stopped it, until it may continue.
    stopped: bool,
    /// Ctrl-C while it waits for a program in the background
    woken: bool,
    /// How long it has run, in nanoseconds
    time: u64,
    /// None once it has ended, which closes its files and frees its memory.
    run: Option<(Store<Proc>, Memory)>,
}

impl Program {
    fn is_behind(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.0.data().behind)
    }
}

pub struct Kernel {
    sys: System,
    programs: Vec<Program>,
    next_id: Id,
    /// The result of a request about other programs, until the one that asked goes on
    answer: Option<i32>,
}

impl Kernel {
    /// `image` is an archive with the files that the system comes with.
    pub fn new(image: &[u8], mut host: Box<dyn Host>) -> Self {
        let mut numbers = [0; 64];
        if host.random(&mut numbers) {
            random::mix(&numbers);
        }
        random::mix(&host.realtime_ns().to_le_bytes());
        random::mix_time(|| host.ticks());
        let machine =
            Machine { disks: host.disks(), memory: host.memory(), now: host.realtime_ns(), id: random::bytes() };
        let mut fs = Files::start(machine, image, &mut |text| host.console_write(text.as_bytes()));
        // Without good sources at the start, there is still what the last start left.
        random::mix(&fs.read_all(SEED).unwrap_or_default());
        let _ = fs.write_secret(SEED, &random::bytes::<64>());
        let mut sys = System::new(fs, host);
        sys.open_net();
        Kernel { sys, programs: Vec::new(), next_id: 1, answer: None }
    }

    /// The files, once nothing runs any more
    pub fn into_files(self) -> Files {
        self.sys.fs
    }

    /// Runs the shell for as long as the machine is on.
    pub fn run_shell(&mut self) -> ! {
        loop {
            // It asks who is there, and goes on as that user.
            match self.start(&["/bin/mush", "-l"], ROOT) {
                Ok(id) => {
                    let status = self.finish(id);
                    if status >= 128 {
                        self.say(&format!("mush ended with status {status}. Starting it again.\n"));
                    }
                }
                Err(why) => {
                    self.say(&format!("/bin/mush can't be started: {why}\n"));
                    loop {
                        self.sys.host.idle();
                    }
                }
            }
        }
    }

    fn say(&mut self, text: &str) {
        self.sys.host.console_write(text.as_bytes());
    }

    /// Starts a program on the console.
    pub fn start(&mut self, args: &[&str], user: u32) -> Result<Id, String> {
        let (columns, rows) = self.sys.host.size();
        let env = [
            format!("COLUMNS={columns}"),
            "HOME=/home".into(),
            format!("LINES={rows}"),
            "PATH=/bin:/usr/bin".into(),
            "PWD=/home".into(),
            "TERM=ansi".into(),
            "USER=muru".into(),
        ];
        let args = args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let path = args[0].clone();
        self.spawn(0, &path, args, env.into(), [Some(Fd::Console), Some(Fd::Console), Some(Fd::Console)], (false, user))
            .map_err(|e| e.1)
    }

    /// Runs all programs until this one has ended, and gives its status.
    pub fn finish(&mut self, id: Id) -> i32 {
        loop {
            while let Some(key) = self.sys.host.console_poll() {
                random::mix(&self.sys.host.ticks().to_le_bytes());
                match self.sys.tty.feed(key, &mut *self.sys.host) {
                    Some(Press::End) => self.sys.interrupting = true,
                    Some(Press::Stop) => self.suspend(),
                    None => {}
                }
            }
            if let Some(net) = &mut self.sys.net {
                net.poll(self.sys.host.monotonic_ns());
            }
            if self.sys.interrupting {
                self.interrupt(id);
            }
            let mut any = false;
            let mut i = 0;
            while i < self.programs.len() {
                any |= self.turn(i);
                i += 1;
            }
            let status = self.take_status(id);
            self.sys.settle(!any || status.is_some());
            if let Some(status) = status {
                return status;
            }
            // Nobody will ask how these ended.
            self.programs.retain(|p| p.parent != 0 || p.id == id || p.run.is_some());
            if !any {
                self.sys.host.idle();
            }
        }
    }

    /// The status of a program that has ended. It is forgotten after that.
    fn take_status(&mut self, id: Id) -> Option<i32> {
        let i = self.programs.iter().position(|p| p.id == id)?;
        match self.programs[i].state {
            State::Ended(status) => {
                self.programs.remove(i);
                Some(status)
            }
            _ => None,
        }
    }

    /// Ctrl-C ends what runs, but not the shells, which are the programs that started others. A shell that is still
    /// busy starting something gets to finish that first, and one that asks for the next command has nothing to end.
    fn interrupt(&mut self, first: Id) {
        let busy = |p: &Program| {
            p.run.is_some()
                && !p.is_behind()
                && !p.stopped
                && !matches!(p.state, State::Waiting(_, Request::Wait { .. }))
        };
        if self.sys.tty.single_keys() {
            self.sys.interrupting = false;
        } else if !self.programs.iter().any(|p| p.id == first && busy(p)) {
            for i in 0..self.programs.len() {
                let p = &self.programs[i];
                // In a loop of short programs, it has often just ended when the shell gets to wait for it.
                let awaited =
                    |w: &Program| matches!(w.state, State::Waiting(_, Request::Wait { id, .. }) if id == p.id);
                if matches!(p.state, State::Ended(_)) && self.programs.iter().any(awaited) {
                    self.programs[i].state = State::Ended(128 + signal::INTERRUPT);
                    self.sys.interrupting = false;
                } else if busy(p) && !self.programs.iter().any(|child| child.parent == p.id) {
                    self.send(i, signal::INTERRUPT);
                    self.sys.interrupting = false;
                }
            }
            // A shell that waits for programs in the background stops waiting.
            if self.sys.interrupting {
                let behind = |id| self.programs.iter().any(|p| p.id == id && p.is_behind());
                let waits = |p: &Program| {
                    !p.is_behind() && matches!(p.state, State::Waiting(_, Request::Wait { id, .. }) if behind(id))
                };
                if let Some(i) = self.programs.iter().position(waits) {
                    self.programs[i].woken = true;
                    self.sys.interrupting = false;
                }
            }
        }
    }

    /// Ctrl-Z stops what the shell waits for. If that is another shell, it stops what that one waits for.
    fn suspend(&mut self) {
        let shell = self.programs.iter().rposition(|p| {
            !p.is_behind() && matches!(p.state, State::Waiting(_, Request::Wait { until: Until::Stopped, .. }))
        });
        let Some(shell) = shell.map(|i| self.programs[i].id) else { return };
        let children: Vec<Id> =
            self.programs.iter().filter(|p| p.parent == shell && !p.is_behind()).map(|p| p.id).collect();
        let all: Vec<Id> = children.into_iter().flat_map(|id| self.family(id)).collect();
        for p in self.programs.iter_mut().filter(|p| all.contains(&p.id)) {
            p.stopped = p.run.is_some();
        }
    }

    /// A program and those that it has started, and that those have started
    fn family(&self, id: Id) -> Vec<Id> {
        let mut all = alloc::vec![id];
        let mut next = 0;
        while let Some(&parent) = all.get(next) {
            all.extend(self.programs.iter().filter(|p| p.parent == parent).map(|p| p.id));
            next += 1;
        }
        all
    }

    /// Gives a program a signal. One that hasn't asked for signals is ended by most of them.
    fn send(&mut self, i: usize, number: i32) {
        let p = &mut self.programs[i];
        let Some((store, _)) = &p.run else { return };
        match (number, &store.data().signals) {
            (signal::CONTINUE, _) => p.stopped = false,
            (signal::STOP | signal::TERMINAL_STOP, _) => p.stopped = true,
            (signal::KILL, _) => self.end(i, 128 + number),
            (_, Some(signals)) => signals.borrow_mut().push_back(number as u8),
            (0 | signal::CHILD | signal::WINDOW, None) => {}
            (_, None) => self.end(i, 128 + number),
        }
    }

    /// A program can control those of the same user, and those it started. Root can control all.
    fn may_control(&self, own: Id, id: Id) -> bool {
        let find = |id| self.programs.iter().find(|p| p.id == id);
        let user = |p: &Program| p.run.as_ref().map(|r| r.0.data().user);
        let (Some(asks), Some(other)) = (find(own), find(id)) else { return false };
        user(asks) == Some(ROOT) || user(asks) == user(other) || other.parent == own
    }

    /// What a program asks about others. Its own `run` is in its place meanwhile.
    fn control(&mut self, own: Id, request: &Request) -> i32 {
        match *request {
            Request::Signal { number, .. } if !(0..=signal::LAST).contains(&number) => -INVALID,
            Request::Signal { id, .. } | Request::Front { id, .. }
                if !self.programs.iter().any(|p| p.id == id && p.run.is_some()) =>
            {
                -NO_SUCH
            }
            Request::Signal { id, .. } | Request::Front { id, .. } if !self.may_control(own, id) => -NOT_YOURS,
            Request::Signal { id, number } => {
                for id in self.family(id) {
                    if let Some(i) = self.programs.iter().position(|p| p.id == id) {
                        self.send(i, number);
                    }
                }
                0
            }
            Request::Front { id, front } => {
                let family = self.family(id);
                for p in self.programs.iter_mut().filter(|p| family.contains(&p.id)) {
                    if let Some((store, _)) = &mut p.run {
                        store.data_mut().behind = !front;
                    }
                }
                0
            }
            _ => {
                let mut text = String::new();
                for p in &self.programs {
                    let Some((store, memory)) = &p.run else { continue };
                    let state = match &p.state {
                        _ if p.stopped => 'T',
                        State::Waiting(..) if p.id != own => 'S',
                        _ => 'R',
                    };
                    let kilobytes = memory.data_size(store) / 1024;
                    let (time, behind) = (p.time / 1_000_000, store.data().behind as u8);
                    let args = store.data().args.join(" ").replace(['\t', '\n'], " ");
                    let user = store.data().user as u64;
                    let line = [p.id as u64, p.parent as u64, user, behind as u64, time, kilobytes as u64];
                    line.iter().for_each(|n| text += &format!("{n}\t"));
                    text += &format!("{state}\t{args}\n");
                }
                let i = self.programs.iter().position(|p| p.id == own).expect("it asks");
                self.programs[i].run.as_mut().expect("it runs").0.data_mut().answer_with(&text)
            }
        }
    }

    fn end(&mut self, i: usize, status: i32) {
        let id = self.programs[i].id;
        self.programs[i].run = None;
        self.programs[i].state = State::Ended(status);
        // Nobody will ask for these any more.
        self.programs.iter_mut().filter(|p| p.parent == id).for_each(|p| p.parent = 0);
    }

    fn spawn(
        &mut self,
        parent: Id,
        path: &str,
        mut args: Vec<String>,
        env: Vec<String>,
        fds: [Option<Fd>; 3],
        (behind, user): (bool, u32),
    ) -> Result<Id, NoProgram> {
        let read = |fs: &mut Files, path: &str| {
            fs.read_all(path).map_err(|e| NoProgram(wasi::errno(e), format!("{path} can't be read")))
        };
        let name = args.first().cloned().unwrap_or_default();
        let mut image = read(&mut self.sys.fs, path)?;
        // `#!/bin/mush` on the first line: that program runs this file.
        if let Some(rest) = image.strip_prefix(b"#!") {
            let line = rest.split(|&b| b == b'\n').next().unwrap_or(&[]);
            let interpreter = String::from_utf8_lossy(line).trim().to_string();
            image = read(&mut self.sys.fs, &interpreter)?;
            if !args.is_empty() {
                args.remove(0);
            }
            args.splice(0..0, [interpreter, path.to_string()]);
        }
        // What an engine has compiled is only freed with the engine, so each program has its own.
        // A function is checked and translated when it is first called, which skips the ones that aren't.
        let engine = Engine::new(Config::default().compilation_mode(CompilationMode::Lazy).consume_fuel(true));
        let mut proc = Proc::new(args, env, fds);
        proc.open_folders(&mut self.sys.fs);
        proc.behind = behind;
        proc.user = user;
        proc.id = self.next_id;
        let (store, start, memory) = wasi::load(&engine, &image, proc)?;
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        self.programs.push(Program {
            id,
            parent,
            name,
            state: State::New(start),
            stopped: false,
            woken: false,
            time: 0,
            run: Some((store, memory)),
        });
        Ok(id)
    }

    /// Lets a program go on, if it can. False if it still waits.
    fn turn(&mut self, mut i: usize) -> bool {
        if self.programs[i].stopped {
            return false;
        }
        // Requests about other programs, which can be about this one too
        if let State::Waiting(_, request @ (Request::Signal { .. } | Request::Front { .. } | Request::Programs)) =
            &self.programs[i].state
        {
            let (request, own) = (request.clone(), self.programs[i].id);
            let result = self.control(own, &request);
            i = self.programs.iter().position(|p| p.id == own).expect("it is still there");
            self.answer = Some(result);
        }
        let Some((mut store, memory)) = self.programs[i].run.take() else { return true };
        let began = self.sys.host.monotonic_ns();
        let state = mem::replace(&mut self.programs[i].state, State::Ended(0));
        let now = self.sys.host.realtime_ns();
        self.sys.fs.set_time(now);
        self.sys.fs.set_user(store.data().user);
        mem::swap(&mut store.data_mut().sys, &mut self.sys);
        let result = match state {
            State::New(start) => {
                let _ = store.set_fuel(SHARE);
                start.call_resumable(&mut store, ())
            }
            State::Paused(call) => {
                let _ = store.set_fuel(SHARE.max(call.required_fuel()));
                call.resume(&mut store)
            }
            State::Waiting(call, request) => {
                let result = match &request {
                    Request::Signal { .. } | Request::Front { .. } | Request::Programs => self.answer.take(),
                    Request::Wait { id, until } => {
                        let own = self.programs[i].id;
                        let woken = mem::take(&mut self.programs[i].woken);
                        match self.programs.iter().find(|p| p.id == *id && p.parent == own) {
                            None => Some(NO_CHILD),
                            Some(p) if p.stopped && *until != Until::Ended => Some(STOPPED),
                            Some(_) => {
                                let status = self.take_status(*id);
                                i = self.programs.iter().position(|p| p.id == own).expect("it is still there");
                                let otherwise = match until {
                                    _ if woken => Some(INTERRUPTED),
                                    Until::Now => Some(RUNS),
                                    _ => None,
                                };
                                status.or(otherwise)
                            }
                        }
                    }
                    Request::Spawn { path, args, env, fds, behind } => {
                        let fds = fds.map(|fd| store.data().fd(fd).cloned());
                        let whose = (*behind || store.data().behind, store.data().user);
                        // The files are with the running program.
                        mem::swap(&mut store.data_mut().sys, &mut self.sys);
                        let result = self.spawn(self.programs[i].id, path, args.clone(), env.clone(), fds, whose);
                        mem::swap(&mut store.data_mut().sys, &mut self.sys);
                        Some(result.unwrap_or_else(|e| -e.0))
                    }
                    other => wasi::answer_later(&mut store, memory, other),
                };
                match result {
                    None => {
                        mem::swap(&mut store.data_mut().sys, &mut self.sys);
                        self.programs[i].state = State::Waiting(call, request);
                        self.programs[i].run = Some((store, memory));
                        return false;
                    }
                    Some(value) => {
                        let _ = store.set_fuel(SHARE);
                        call.resume(&mut store, &[Val::I32(value)])
                    }
                }
            }
            State::Ended(_) => unreachable!("it has nothing left to run"),
        };
        mem::swap(&mut store.data_mut().sys, &mut self.sys);
        self.sys.fs.set_user(ROOT);
        self.programs[i].time += self.sys.host.monotonic_ns().saturating_sub(began);
        let next = match result {
            Ok(TypedResumableCall::Finished(())) => Err(0),
            Ok(TypedResumableCall::OutOfFuel(call)) => Ok(State::Paused(call)),
            Ok(TypedResumableCall::HostTrap(call)) => match call.host_error().downcast_ref::<Request>().cloned() {
                Some(request) => Ok(State::Waiting(call, request)),
                None => Err(self.status(i, call.host_error())),
            },
            Err(e) => Err(self.status(i, &e)),
        };
        match next {
            Ok(state) => {
                self.programs[i].state = state;
                self.programs[i].run = Some((store, memory));
            }
            Err(status) => {
                drop(store);
                self.end(i, status);
            }
        }
        true
    }

    /// The status of a program that ended with an error, which is also how it exits.
    fn status(&mut self, i: usize, e: &Error) -> i32 {
        match e.i32_exit_status() {
            Some(status) => status & 0xff,
            None => {
                let name = self.programs[i].name.clone();
                self.say(&format!("{name} stopped: {e}\n"));
                134
            }
        }
    }
}
