//! The programs that run, and who goes next.
//!
//! Every program has its own interpreter. One runs until it asks for something that isn't there yet (input, room in a
//! pipe, the end of another program), or until it has had its share of time. Then it is the next one's turn.

use crate::files::{Files, Machine, SEED};
use crate::host::Host;
use crate::wasi::{self, Fd, NoProgram, Proc, Request, System};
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

/// The status of a program that ctrl-C ended.
const INTERRUPTED: i32 = 130;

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
    /// None once it has ended, which closes its files and frees its memory.
    run: Option<(Store<Proc>, Memory)>,
}

pub struct Kernel {
    sys: System,
    programs: Vec<Program>,
    next_id: Id,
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
        let _ = fs.write_all(SEED, &random::bytes::<64>());
        let mut sys = System::new(fs, host);
        sys.open_net();
        Kernel { sys, programs: Vec::new(), next_id: 1 }
    }

    /// The files, once nothing runs any more
    pub fn into_files(self) -> Files {
        self.sys.fs
    }

    /// Runs the shell for as long as the machine is on.
    pub fn run_shell(&mut self) -> ! {
        loop {
            match self.start(&["/bin/mush", "-l"]) {
                Ok(id) => {
                    let status = self.finish(id);
                    self.say(&format!("mush ended with status {status}. Starting it again.\n"));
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
    pub fn start(&mut self, args: &[&str]) -> Result<Id, String> {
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
        self.spawn(0, &path, args, env.into(), [Some(Fd::Console), Some(Fd::Console), Some(Fd::Console)])
            .map_err(|e| e.1)
    }

    /// Runs all programs until this one has ended, and gives its status.
    pub fn finish(&mut self, id: Id) -> i32 {
        loop {
            while let Some(key) = self.sys.host.console_poll() {
                random::mix(&self.sys.host.ticks().to_le_bytes());
                self.sys.interrupting |= self.sys.tty.feed(key, &mut *self.sys.host);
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
        let busy = |p: &Program| p.run.is_some() && !matches!(p.state, State::Waiting(_, Request::Wait { .. }));
        if self.sys.tty.single_keys() {
            self.sys.interrupting = false;
        } else if !self.programs.iter().any(|p| p.id == first && busy(p)) {
            for i in 0..self.programs.len() {
                let p = &self.programs[i];
                // In a loop of short programs, it has often just ended when the shell gets to wait for it.
                let awaited = |w: &Program| matches!(w.state, State::Waiting(_, Request::Wait { id }) if id == p.id);
                if matches!(p.state, State::Ended(_)) && self.programs.iter().any(awaited) {
                    self.programs[i].state = State::Ended(INTERRUPTED);
                    self.sys.interrupting = false;
                } else if busy(p) && !self.programs.iter().any(|child| child.parent == p.id) {
                    self.end(i, INTERRUPTED);
                    self.sys.interrupting = false;
                }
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
        let (store, start, memory) = wasi::load(&engine, &image, proc)?;
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        self.programs.push(Program { id, parent, name, state: State::New(start), run: Some((store, memory)) });
        Ok(id)
    }

    /// Lets a program go on, if it can. False if it still waits.
    fn turn(&mut self, mut i: usize) -> bool {
        let Some((mut store, memory)) = self.programs[i].run.take() else { return false };
        let state = mem::replace(&mut self.programs[i].state, State::Ended(0));
        let now = self.sys.host.realtime_ns();
        self.sys.fs.set_time(now);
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
                    Request::Wait { id } => {
                        let own = self.programs[i].id;
                        match self.programs.iter().find(|p| p.id == *id && p.parent == own) {
                            None => Some(-1),
                            Some(_) => {
                                let status = self.take_status(*id);
                                i = self.programs.iter().position(|p| p.id == own).expect("it is still there");
                                status
                            }
                        }
                    }
                    Request::Spawn { path, args, env, fds } => {
                        let fds = fds.map(|fd| store.data().fd(fd).cloned());
                        // The files are with the running program.
                        mem::swap(&mut store.data_mut().sys, &mut self.sys);
                        let result = self.spawn(self.programs[i].id, path, args.clone(), env.clone(), fds);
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
            Some(status) => status,
            None => {
                let name = self.programs[i].name.clone();
                self.say(&format!("{name} stopped: {e}\n"));
                134
            }
        }
    }
}
