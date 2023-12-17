// mush is the MuruOS shell.

use crate::fs;
use alloc::vec::Vec;
use core::{
    pin::Pin,
    task::{Context, Poll},
};
use futures_util::stream::Stream;
use futures_util::stream::StreamExt;
use hashbrown::HashMap;

pub struct Mush {
    std_in: &'static spin::Mutex<fs::stream::Stream>,
    std_out: &'static spin::Mutex<fs::stream::Stream>,
    next_cmd: Vec<u8>,
}

impl Mush {
    pub fn new(
        std_in: &'static spin::Mutex<fs::stream::Stream>,
        std_out: &'static spin::Mutex<fs::stream::Stream>,
    ) -> Self {
        Self {
            std_in,
            std_out,
            next_cmd: Vec::new(),
        }
    }
}

impl Stream for Mush {
    type Item = u8;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<u8>> {
        let locked = self.get_mut().std_in.lock();

        if let Some(b) = locked.queue.pop() {
            return Poll::Ready(Some(b));
        }

        locked.waker.register(cx.waker());
        match locked.queue.pop() {
            Some(b) => {
                locked.waker.take();
                Poll::Ready(Some(b))
            }
            None => Poll::Pending,
        }
    }
}

pub async fn run(
    std_in: &'static spin::Mutex<fs::stream::Stream>,
    std_out: &'static spin::Mutex<fs::stream::Stream>,
) {
    let mut mush = Mush::new(std_in, std_out);

    let mut programs = HashMap::<&str, crate::program::Program>::new();
    programs.insert("echo", crate::program::echo::run);
    programs.insert("whoami", crate::program::whoami::run);

    {
        let locked = mush.std_out.lock();
        locked.queue.push(b'>').unwrap();
        locked.queue.push(b' ').unwrap();
        locked.waker.wake();
    }

    while let Some(b) = mush.next().await {
        match b as char {
            '\n' => {
                mush.std_out.lock().queue.push(b).unwrap();

                mush.next_cmd.reverse();

                let mut prog_name = None;
                let mut args = Vec::<Vec<u8>>::new();
                let mut next_arg = Vec::<u8>::new();
                while let Some(s) = mush.next_cmd.pop() {
                    if s as char == ' ' {
                        if !next_arg.is_empty() {
                            if prog_name.is_none() {
                                prog_name = Some(next_arg.clone());
                            } else {
                                args.push(next_arg.clone());
                            }
                            next_arg.clear();
                        }
                    } else {
                        next_arg.push(s);
                    }
                }
                if !next_arg.is_empty() && !next_arg.is_empty() {
                    if prog_name.is_none() {
                        prog_name = Some(next_arg.clone());
                    } else {
                        args.push(next_arg.clone());
                    }
                }

                if let Some(pname) = prog_name {
                    if let Some(prog) = programs.get(core::str::from_utf8(&pname).unwrap()) {
                        prog(args, std_in, std_out).unwrap();
                    } else {
                        let locked = mush.std_out.lock();
                        for c in "command not found: ".bytes() {
                            locked.queue.push(c).unwrap();
                        }
                        for c in pname {
                            locked.queue.push(c).unwrap();
                        }
                        locked.queue.push(b'\n').unwrap();
                    }
                }

                let locked = mush.std_out.lock();
                locked.queue.push(b'>').unwrap();
                locked.queue.push(b' ').unwrap();
            }
            '\x08' => {
                mush.next_cmd.pop();
                mush.std_out.lock().queue.push(b).unwrap();
            }
            _ => {
                mush.next_cmd.push(b);
                mush.std_out.lock().queue.push(b).unwrap();
            }
        }
        mush.std_out.lock().waker.wake();
    }
}
