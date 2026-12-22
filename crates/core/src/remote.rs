//! Somebody who logged in from another computer. The protocol is `muru_crypto::ssh`. This connects it with the network,
//! asks whether the user may log in, and is the terminal of the programs that run there.

use crate::files::Files;
use crate::net::{Connection, Net};
use crate::tty::{Press, Tty};
use crate::users;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use muru_crypto::ssh::{Event, HostKey, Run, Screen, Server};

const SECOND: u64 = 1_000_000_000;
/// How long somebody may take to log in, and a client to end the connection
const PATIENCE: u64 = 60 * SECOND;
/// Wrong passwords before the connection ends. After each one it takes longer until there is an answer.
const TRIES: u32 = 5;
/// Keys that a client may ask about
const KEYS: u32 = 30;
/// Somebody who tries passwords can't use more of the processor than one of them each half second takes.
const BETWEEN_PASSWORDS: u64 = SECOND / 2;
/// How much can wait to be sent before the programs have to wait
const UNSENT: usize = 1 << 16;
/// How many keys can wait for a program
const UNREAD: usize = 1 << 16;

pub type Shared = Rc<RefCell<Remote>>;

pub struct Remote {
    pub id: u32,
    to: Arc<Connection>,
    server: Server,
    pub user: Option<String>,
    pub run: Option<Run>,
    /// Without a screen the programs read and write plain data.
    pub screen: Option<Screen>,
    pub tty: Tty,
    /// Ctrl-C was pressed, and hasn't ended anything yet.
    pub interrupting: bool,
    /// What the terminal shows by itself, until there is room for it
    shown: Vec<u8>,
    password: Option<(String, String)>,
    wrong: u32,
    keys: u32,
    /// When a wrong password gets its answer
    refuse: Option<u64>,
    /// When the connection ends if nothing has happened
    until: Option<u64>,
    finished: bool,
    /// The connection has ended.
    pub gone: bool,
}

/// What a client does to the programs, besides ctrl-C
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Suspend,
    /// A signal by its name
    Signal(String),
    Resized,
    HangUp,
}

impl Remote {
    pub fn new(id: u32, to: Arc<Connection>, key: HostKey, now: u64) -> Shared {
        Rc::new(RefCell::new(Remote {
            id,
            to,
            server: Server::new(key),
            user: None,
            run: None,
            screen: None,
            tty: Tty::default(),
            interrupting: false,
            shown: Vec::new(),
            password: None,
            wrong: 0,
            keys: 0,
            refuse: None,
            until: Some(now + PATIENCE),
            finished: false,
            gone: false,
        }))
    }

    /// Moves what there is in both directions, and says what the programs have to know. `next_password` is when the next
    /// password can be compared, for all that log in.
    pub fn poll(&mut self, net: &mut Net, fs: &mut Files, now: u64, next_password: &mut u64) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.gone {
            return actions;
        }
        let mut data = [0; 4096];
        while !self.server.has_ended() && self.server.to_send().len() < UNSENT {
            match net.read(&self.to, &mut data) {
                None => break,
                Some(Ok(n)) if n > 0 => self.server.receive(&data[..n]),
                _ => {
                    self.gone = true;
                    break;
                }
            }
        }
        while let Some(event) = self.server.event() {
            self.handle(event, fs, &mut actions);
        }
        if self.password.is_some() && now >= *next_password {
            let (user, password) = self.password.take().expect("there is one");
            *next_password = now + BETWEEN_PASSWORDS;
            // Without a password only a key will do, and root always needs one.
            let right = users::find(fs, &user) != Some(users::ROOT) && users::check_strictly(fs, &user, &password);
            if right {
                self.let_in(user);
            } else {
                self.wrong += 1;
                self.refuse = Some(now + self.wrong as u64 * SECOND);
            }
        }
        if self.refuse.is_some_and(|at| now >= at) {
            self.refuse = None;
            self.server.answer(false);
        }
        if self.wrong >= TRIES || self.keys > KEYS {
            self.server.disconnect("Too many tries");
        }
        if self.until.is_some_and(|until| now > until) {
            self.server.disconnect("It took too long");
        }
        if self.screen.is_some() {
            self.take_keys(&mut actions);
        }
        self.show();
        while !self.server.to_send().is_empty() {
            match net.write(&self.to, self.server.to_send()) {
                None => break,
                Some(Ok(n)) => drop(self.server.to_send().drain(..n)),
                Some(Err(_)) => {
                    self.gone = true;
                    break;
                }
            }
        }
        if self.server.has_ended() && self.server.to_send().is_empty() {
            net.finish(&self.to);
            self.gone = true;
        }
        if self.gone && !self.finished {
            actions.push(Action::HangUp);
        }
        actions
    }

    fn handle(&mut self, event: Event, fs: &mut Files, actions: &mut Vec<Action>) {
        match event {
            Event::Password { user, password } => self.password = Some((user, password)),
            Event::Key { user, key, proven } => {
                self.keys += 1;
                let known = users::has_key(fs, &user, &key);
                if known && proven {
                    self.let_in(user);
                } else {
                    self.server.answer(known);
                }
            }
            Event::Start { run, screen } => {
                self.until = None;
                self.run = Some(run);
                self.screen = screen;
            }
            Event::Size { columns, rows } => {
                if let Some(screen) = &mut self.screen {
                    (screen.columns, screen.rows) = (columns, rows);
                    actions.push(Action::Resized);
                }
            }
            Event::Signal(name) => actions.push(Action::Signal(name)),
        }
    }

    fn let_in(&mut self, user: String) {
        self.user = Some(user);
        self.server.answer(true);
    }

    fn take_keys(&mut self, actions: &mut Vec<Action>) {
        while self.server.unread() > 0 && self.tty.ready().unwrap_or(0) < UNREAD {
            let mut key = [0];
            self.server.read(&mut key);
            match self.tty.feed(key[0], &mut self.shown) {
                Some(Press::End) => self.interrupting = true,
                Some(Press::Stop) => actions.push(Action::Suspend),
                None => {}
            }
        }
    }

    fn show(&mut self) {
        let data = core::mem::take(&mut self.shown);
        let n = self.send(&data, false);
        self.shown = data[n..].to_vec();
    }

    /// Sends as much as there is room for. A terminal needs a carriage return at the end of a line.
    fn send(&mut self, data: &[u8], error: bool) -> usize {
        let room = self.server.room();
        if self.screen.is_none() {
            return self.server.write(data, error);
        }
        let (mut out, mut n) = (Vec::new(), 0);
        for &b in data {
            if out.len() + 2 > room {
                break;
            }
            if b == b'\n' {
                out.push(b'\r');
            }
            out.push(b);
            n += 1;
        }
        self.server.write(&out, false);
        n
    }

    /// What a program writes. `None` if there is no room, and an error if nobody is there any more.
    pub fn write(&mut self, data: &[u8], error: bool) -> Option<Result<usize, ()>> {
        if self.gone || self.finished {
            return Some(Err(()));
        }
        self.show();
        if data.is_empty() {
            return Some(Ok(0));
        }
        if !self.can_write() {
            return None;
        }
        Some(self.send(data, error)).filter(|&n| n > 0).map(Ok)
    }

    pub fn can_write(&mut self) -> bool {
        self.gone
            || self.finished
            || self.shown.is_empty() && self.server.room() > 1 && self.server.to_send().len() < UNSENT
    }

    /// What a program reads. `Some(0)` is the end.
    pub fn read(&mut self, buf: &mut [u8]) -> Option<usize> {
        let there = match self.screen {
            Some(_) => self.tty.read(buf),
            None => Some(self.server.read(buf)).filter(|&n| n > 0 || buf.is_empty()),
        };
        there.or(self.is_over().then_some(0))
    }

    pub fn ready(&self) -> Option<usize> {
        let there = match self.screen {
            Some(_) => self.tty.ready(),
            None => Some(self.server.unread()).filter(|&n| n > 0),
        };
        there.or(self.is_over().then_some(0))
    }

    fn is_over(&self) -> bool {
        self.gone || self.server.input_has_ended()
    }

    /// The program that somebody logged in for has ended.
    pub fn finish(&mut self, status: i32, now: u64) {
        if !self.finished {
            self.finished = true;
            self.until = Some(now + PATIENCE);
            self.server.finish(status as u32);
        }
    }

    /// From now on keys come one at a time or in lines.
    pub fn set_single_keys(&mut self, on: bool) {
        self.interrupting &= !on;
        self.interrupting |= self.tty.set_single_keys(on, &mut self.shown);
    }
}
