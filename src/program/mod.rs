use alloc::vec::Vec;

pub mod echo;
pub mod whoami;

pub type Program = fn(
    Vec<Vec<u8>>,
    &spin::Mutex<crate::fs::stream::Stream>,
    &spin::Mutex<crate::fs::stream::Stream>,
) -> Result<(), u8>;
