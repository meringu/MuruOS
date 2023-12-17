use alloc::vec::Vec;

pub fn run(
    _args: Vec<Vec<u8>>,
    _std_in: &spin::Mutex<crate::fs::stream::Stream>,
    std_out: &spin::Mutex<crate::fs::stream::Stream>,
) -> Result<(), u8> {
    let locked = std_out.lock();
    for c in "root".bytes() {
        locked.queue.push(c)?;
    }
    locked.queue.push(b'\n')?;
    locked.waker.wake();
    Ok(())
}
