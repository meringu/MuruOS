use alloc::vec::Vec;

pub fn run(
    args: Vec<Vec<u8>>,
    std_in: &spin::Mutex<crate::fs::stream::Stream>,
    std_out: &spin::Mutex<crate::fs::stream::Stream>,
) -> u8 {
    let locked = std_out.lock();
    for c in "root".bytes() {
        locked.queue.push(c);
    }
    locked.queue.push('\n' as u8);
    locked.waker.wake();
    0
}
