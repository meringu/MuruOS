//! The programs that run, and who goes next.
//!
//! A program runs until it asks for something that isn't there yet (input, room in a
//! pipe, the end of another program), or until it has had its share of time. Then it is the next one's turn.

use crate::engine::{Engine, Instance, Ran};
use crate::files::{Files, Machine, SEED};
use crate::host::Host;
use crate::remote::{Action, Shared};
use crate::tty::Press;
use crate::users::ROOT;
use crate::wasi::{self, Calls, Fd, NoProgram, Proc, Request, System, Until};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::mem;
use muru_crypto::random;

pub type Id = i32;

/// How many instructions, about, a program can run before the next one has a turn.
const SHARE: u64 = 2_000_000;

/// The numbers of the signals are those of Unix. A program that one ended has the status 128 and the number.
mod signal {
    pub const HANG_UP: i32 = 1;
    pub const INTERRUPT: i32 = 2;
    pub const KILL: i32 = 9;
    pub const END: i32 = 15;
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

/// Commands for the shell, which root runs at the start
const START: &str = "/etc/start";

enum State {
    Ready,
    /// For the result of what it asked for
    Waiting(Request),
    /// Ended, and nobody has asked for the status yet.
    Ended(i32),
}

struct Program {
    id: Id,
    parent: Id,
    /// Where it reads keys: 0 for this computer, or the number of somebody at another one
    terminal: u32,
    name: String,
    state: State,
    /// Ctrl-Z or a signal stopped it, until it may continue.
    stopped: bool,
    /// Ctrl-C while it waits for a program in the background
    woken: bool,
    /// How long it has run, in nanoseconds
    time: u64,
    /// When it went to another core, if it is there
    away: Option<u64>,
    /// None once it has ended, which closes its files and frees its memory.
    run: Option<Running>,
}

/// The program itself, and what it can use
struct Running {
    code: Box<dyn Instance>,
    proc: Proc,
}

impl Program {
    fn is_behind(&self) -> bool {
        self.run.as_ref().is_some_and(|r| r.proc.behind)
    }
}

pub struct Kernel {
    sys: System,
    /// They end before the engine, whose cores may still run them.
    programs: Vec<Program>,
    engine: Box<dyn Engine>,
    calls: Calls,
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
        let engine = sys.host.engine();
        sys.cores = engine.cores();
        Kernel { sys, engine, calls: Calls::new(), programs: Vec::new(), next_id: 1, answer: None }
    }

    /// The files, once nothing runs any more
    pub fn into_files(self) -> Files {
        self.sys.fs
    }

    /// Runs the shell for as long as the machine is on, and before that the commands in `/etc/start`.
    pub fn run_shell(&mut self) -> ! {
        if self.sys.fs.read_all(START).is_ok() {
            if let Err(why) = self.start_program(&["/bin/mush", START], ROOT, true) {
                self.say(&format!("{START} can't be run: {why}\n"));
            }
        }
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
        self.start_program(args, user, false)
    }

    fn start_program(&mut self, args: &[&str], user: u32, behind: bool) -> Result<Id, String> {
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
        self.spawn(
            0,
            &path,
            args,
            env.into(),
            [Some(Fd::Console), Some(Fd::Console), Some(Fd::Console)],
            (behind, user, None),
        )
        .map_err(|e| e.1)
    }

    /// Runs all programs until this one has ended, and gives its status.
    pub fn finish(&mut self, id: Id) -> i32 {
        loop {
            while let Some(key) = self.sys.host.console_poll() {
                random::mix(&self.sys.host.ticks().to_le_bytes());
                let mut shown = Vec::new();
                let press = self.sys.tty.feed(key, &mut shown);
                self.sys.host.console_write(&shown);
                match press {
                    Some(Press::End) => self.sys.interrupting = true,
                    Some(Press::Stop) => self.suspend(0),
                    None => {}
                }
            }
            if let Some(net) = &mut self.sys.net {
                net.poll(self.sys.host.monotonic_ns());
            }
            if self.sys.interrupting {
                self.sys.interrupting = !self.sys.tty.single_keys() && !self.interrupt(0);
            }
            self.look_after_remotes();
            let mut any = false;
            let mut i = 0;
            while i < self.programs.len() {
                any |= self.turn(i);
                i += 1;
            }
            let status = self.take_status(id);
            let away = self.programs.iter().any(|p| p.away.is_some());
            self.sys.settle(!any && !away || status.is_some());
            if let Some(status) = status {
                return status;
            }
            // Nobody will ask how these ended.
            self.programs.retain(|p| p.parent != 0 || p.id == id || p.run.is_some());
            if away && !any {
                core::hint::spin_loop();
            } else if !any {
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

    fn look_after_remotes(&mut self) {
        for (terminal, action) in self.sys.poll_remotes() {
            let number = match action {
                Action::Suspend => {
                    self.suspend(terminal);
                    continue;
                }
                Action::Resized => signal::WINDOW,
                Action::HangUp => signal::HANG_UP,
                Action::Signal(name) => match &*name {
                    "HUP" => signal::HANG_UP,
                    "INT" => signal::INTERRUPT,
                    "KILL" => signal::KILL,
                    "TERM" => signal::END,
                    _ => continue,
                },
            };
            for i in 0..self.programs.len() {
                if self.programs[i].terminal == terminal && !self.programs[i].is_behind() {
                    self.send(i, number);
                }
            }
        }
        for i in 0..self.sys.remotes.len() {
            let remote = self.sys.remotes[i].clone();
            let (id, pressed, single) = {
                let r = remote.borrow();
                (r.id, r.interrupting, r.tty.single_keys())
            };
            if pressed && (single || self.interrupt(id)) {
                remote.borrow_mut().interrupting = false;
            }
        }
    }

    /// Ctrl-C ends what runs, but not the shells, which are the programs that started others. A shell that is still
    /// busy starting something gets to finish that first, and one that asks for the next command has nothing to end.
    /// True if something was ended.
    fn interrupt(&mut self, terminal: u32) -> bool {
        let here: Vec<usize> = (0..self.programs.len()).filter(|&i| self.programs[i].terminal == terminal).collect();
        let busy = |p: &Program| {
            p.run.is_some() && !p.is_behind() && !p.stopped && !matches!(p.state, State::Waiting(Request::Wait { .. }))
        };
        let first = here.iter().find(|&&i| !self.programs[i].is_behind());
        if first.is_some_and(|&i| busy(&self.programs[i])) {
            return false;
        }
        let mut done = false;
        for &i in &here {
            let p = &self.programs[i];
            // In a loop of short programs, it has often just ended when the shell gets to wait for it.
            let awaited = |w: &Program| matches!(w.state, State::Waiting(Request::Wait { id, .. }) if id == p.id);
            if matches!(p.state, State::Ended(_)) && self.programs.iter().any(awaited) {
                self.programs[i].state = State::Ended(128 + signal::INTERRUPT);
                done = true;
            } else if busy(p) && !self.programs.iter().any(|child| child.parent == p.id) {
                self.send(i, signal::INTERRUPT);
                done = true;
            }
        }
        // A shell that waits for programs in the background stops waiting.
        if !done {
            let behind = |id| self.programs.iter().any(|p| p.id == id && p.is_behind());
            let waits = |p: &Program| {
                !p.is_behind() && matches!(p.state, State::Waiting(Request::Wait { id, .. }) if behind(id))
            };
            if let Some(&i) = here.iter().find(|&&i| waits(&self.programs[i])) {
                self.programs[i].woken = true;
                done = true;
            }
        }
        done
    }

    /// Ctrl-Z stops what the shell waits for. If that is another shell, it stops what that one waits for.
    fn suspend(&mut self, terminal: u32) {
        let shell = self.programs.iter().rposition(|p| {
            let waits = matches!(p.state, State::Waiting(Request::Wait { until: Until::Stopped, .. }));
            p.terminal == terminal && !p.is_behind() && waits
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
        let Some(run) = &p.run else { return };
        match (number, &run.proc.signals) {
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
        let user = |p: &Program| p.run.as_ref().map(|r| r.proc.user);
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
                    if let Some(run) = &mut p.run {
                        run.proc.behind = !front;
                    }
                }
                0
            }
            _ => {
                let mut text = String::new();
                for p in &mut self.programs {
                    let Some(Running { code, proc }) = &mut p.run else { continue };
                    let state = match &p.state {
                        _ if p.stopped => 'T',
                        State::Waiting(_) if p.id != own => 'S',
                        _ => 'R',
                    };
                    let kilobytes = code.size() / 1024;
                    let (time, behind) = (p.time / 1_000_000, proc.behind as u8);
                    let args = proc.args.join(" ").replace(['\t', '\n'], " ");
                    let user = proc.user as u64;
                    let line = [p.id as u64, p.parent as u64, user, behind as u64, time, kilobytes as u64];
                    line.iter().for_each(|n| text += &format!("{n}\t"));
                    text += &format!("{state}\t{args}\n");
                }
                let i = self.programs.iter().position(|p| p.id == own).expect("it asks");
                self.programs[i].run.as_mut().expect("it runs").proc.answer_with(&text)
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
        (behind, user, remote): (bool, u32, Option<Shared>),
    ) -> Result<Id, NoProgram> {
        let read = |fs: &mut Files, path: &str| {
            fs.read_all(path).map_err(|e| NoProgram(wasi::errno(e), format!("{path} can't be read")))
        };
        let name = args.first().cloned().unwrap_or_default();
        let mut image = read(&mut self.sys.fs, path)?;
        // `#!/bin/mush` on the first line: that program runs this file. After a space there can be one argument for it, as in
        // `#!/usr/bin/env muru`.
        if let Some(rest) = image.strip_prefix(b"#!") {
            let line = rest.split(|&b| b == b'\n').next().unwrap_or(&[]);
            let line = String::from_utf8_lossy(line).trim().to_string();
            let (interpreter, argument) = line.split_once([' ', '\t']).unwrap_or((&line, ""));
            image = read(&mut self.sys.fs, interpreter)?;
            if !args.is_empty() {
                args.remove(0);
            }
            let argument = Some(argument.trim()).filter(|a| !a.is_empty());
            args.splice(0..0, [Some(interpreter), argument, Some(path)].into_iter().flatten().map(String::from));
        }
        let mut proc = Proc::new(args, env, fds);
        proc.open_folders(&mut self.sys.fs);
        // What somebody at another computer runs is in the foreground there, although what started it isn't here.
        let given = proc.fds.iter().find_map(|fd| match fd {
            Some(Fd::Remote(r, _)) => Some(r.clone()),
            _ => None,
        });
        let is_new = given.as_ref().is_some_and(|g| !remote.as_ref().is_some_and(|r| Rc::ptr_eq(g, r)));
        proc.behind = behind && !is_new;
        proc.remote = given.or(remote);
        let terminal = proc.remote.as_ref().map_or(0, |r| r.borrow().id);
        proc.user = user;
        proc.id = self.next_id;
        let number = |module: &str, name: &str| self.calls.number(module, name);
        let code = self.engine.load(&image, &number, wasi::MEMORY).map_err(|why| NoProgram(wasi::NOEXEC, why))?;
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        self.programs.push(Program {
            id,
            parent,
            terminal,
            name,
            state: State::Ready,
            stopped: false,
            woken: false,
            time: 0,
            away: None,
            run: Some(Running { code, proc }),
        });
        Ok(id)
    }

    /// Lets a program go on, if it can. False if it still waits.
    fn turn(&mut self, mut i: usize) -> bool {
        if self.programs[i].stopped {
            return false;
        }
        // Requests about other programs, which can be about this one too
        if let State::Waiting(request @ (Request::Signal { .. } | Request::Front { .. } | Request::Programs)) =
            &self.programs[i].state
        {
            let (request, own) = (request.clone(), self.programs[i].id);
            let result = self.control(own, &request);
            i = self.programs.iter().position(|p| p.id == own).expect("it is still there");
            self.answer = Some(result);
        }
        let Some(mut run) = self.programs[i].run.take() else { return true };
        let Running { code, proc } = &mut run;
        let began = self.sys.host.monotonic_ns();
        let state = mem::replace(&mut self.programs[i].state, State::Ended(0));
        let now = self.sys.host.realtime_ns();
        self.sys.fs.set_time(now);
        self.sys.fs.set_user(proc.user);
        if let State::Waiting(request) = state {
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
                    let fds = fds.map(|fd| proc.fd(fd).cloned());
                    let whose = (*behind || proc.behind, proc.user, proc.remote.clone());
                    let result = self.spawn(self.programs[i].id, path, args.clone(), env.clone(), fds, whose);
                    Some(result.unwrap_or_else(|e| -e.0))
                }
                other => {
                    mem::swap(&mut proc.sys, &mut self.sys);
                    let result = wasi::answer_later(code.memory(), proc, other);
                    mem::swap(&mut proc.sys, &mut self.sys);
                    result
                }
            };
            let Some(value) = result else {
                self.programs[i].state = State::Waiting(request);
                self.programs[i].run = Some(run);
                return false;
            };
            code.answer(value as i64 as u64);
        }
        mem::swap(&mut proc.sys, &mut self.sys);
        let mut later = None;
        let calls = &self.calls;
        let ran = code.run(SHARE, &mut |number, args, memory| calls.call(number, args, memory, proc, &mut later));
        mem::swap(&mut proc.sys, &mut self.sys);
        self.sys.fs.set_user(ROOT);
        let now = self.sys.host.monotonic_ns();
        let was_away = self.programs[i].away.take();
        if ran == Ran::Away {
            // Until it comes back, every turn ends here.
            self.programs[i].away = was_away.or(Some(began));
            self.programs[i].state = State::Ready;
            self.programs[i].run = Some(run);
            return was_away.is_none();
        }
        self.programs[i].time += now.saturating_sub(was_away.unwrap_or(began));
        let next = match (ran, later) {
            (Ran::Share | Ran::Away, _) => Ok(State::Ready),
            (Ran::Later, Some(request)) => Ok(State::Waiting(request)),
            (Ran::Later, None) => unreachable!("a call says what it waits for"),
            (Ran::Ended(status), _) => Err(status & 0xff),
            (Ran::Failed(why), _) => Err(self.failed(i, proc, &why)),
        };
        match next {
            Ok(state) => {
                self.programs[i].state = state;
                self.programs[i].run = Some(run);
            }
            Err(status) => {
                drop(run);
                self.end(i, status);
            }
        }
        true
    }

    /// Says why a program crashed, and gives its status.
    fn failed(&mut self, i: usize, proc: &Proc, why: &str) -> i32 {
        let text = format!("{} stopped: {why}\n", self.programs[i].name);
        match &proc.remote {
            Some(remote) => drop(remote.borrow_mut().write(text.as_bytes(), true)),
            None => self.say(&text),
        }
        134
    }
}
