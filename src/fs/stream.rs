// use async_trait::async_trait;
use crossbeam_queue::ArrayQueue;
use futures_util::{task::AtomicWaker};

pub struct Stream {
    pub queue: ArrayQueue<u8>,
    pub waker: AtomicWaker,
}

impl Stream {
    pub fn new() -> Self {
        Stream {
            queue: ArrayQueue::<u8>::new(4096), // 4KiB to match x86 page size.
            waker: AtomicWaker::new(), // Call waker.wake() after pushing to the queue.
        }
    }
}
