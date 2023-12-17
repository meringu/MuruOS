use alloc::vec::Vec;

pub fn run(
    args: Vec<Vec<u8>>,
    _std_in: &spin::Mutex<crate::fs::stream::Stream>,
    std_out: &spin::Mutex<crate::fs::stream::Stream>,
) -> Result<(), u8> {
    let locked = std_out.lock();
    let len = args.len();
    for (i, arg) in args.iter().enumerate() {
        for c in arg {
            locked.queue.push(*c)?;
        }
        if i + 1 < len {
            locked.queue.push(b' ')?;
        }
    }
    locked.queue.push(b'\n')?;
    locked.waker.wake();
    Ok(())
}
