use core::{pin::Pin, task::{Poll, Context}};
use futures_util::{stream::StreamExt};
use futures_util::stream::Stream;
use crate::print;
use crate::fs;

pub struct Console {
    stream: &'static spin::Mutex<fs::stream::Stream>,
}

impl Console {
    pub fn new(stream: &'static spin::Mutex<fs::stream::Stream>) -> Self {
        Self {
            stream: stream,
        }
    }
}

impl Stream for Console {
    type Item = u8;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<u8>> {
        let locked = self.get_mut().stream.lock();

        if let Ok(b) = locked.queue.pop() {
            return Poll::Ready(Some(b));
        }

        locked.waker.register(&cx.waker());
        match locked.queue.pop() {
            Ok(b) => {
                locked.waker.take();
                Poll::Ready(Some(b))
            }
            Err(crossbeam_queue::PopError) => Poll::Pending,
        }
    }
}

pub async fn print_tty(stream: &'static spin::Mutex<fs::stream::Stream>) {
    let mut console = Console::new(stream);

    while let Some(b) = console.next().await {
        print!("{}", b as char);
    }
}
