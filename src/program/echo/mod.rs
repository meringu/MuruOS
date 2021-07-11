use alloc::vec::Vec;

pub fn run(
    args: Vec<Vec<u8>>,
    std_in: &spin::Mutex<crate::fs::stream::Stream>,
    std_out: &spin::Mutex<crate::fs::stream::Stream>,
) -> u8 {
    let locked = std_out.lock();
    let len = args.len();
    for (i, arg) in args.iter().enumerate() {
        for c in arg {
            locked.queue.push(*c);
        }
        if i + 1 < len {
            locked.queue.push(' ' as u8);
        }
    }
    locked.queue.push('\n' as u8);
    locked.waker.wake();
    0
}
