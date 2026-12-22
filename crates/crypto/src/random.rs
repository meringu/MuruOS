//! Random numbers that can't be guessed
//!
//! There is one state for the whole machine. `mix` adds something to it that an outsider doesn't know, and it can only get
//! better by that. `fill` makes numbers from the state with ChaCha20, and replaces the state at the same time, so numbers
//! that were given out can't be found from what is in memory later.

use chacha20::cipher::{KeyIvInit, StreamCipher};
use chacha20::ChaCha20;
use sha2::{Digest, Sha256};
use spin::Mutex;

static STATE: Mutex<[u8; 32]> = Mutex::new([0; 32]);

pub fn mix(data: &[u8]) {
    let mut state = STATE.lock();
    let new = Sha256::new().chain_update(*state).chain_update(data).finalize();
    state.copy_from_slice(&new);
}

pub fn fill(out: &mut [u8]) {
    let mut state = STATE.lock();
    let mut numbers = ChaCha20::new(&(*state).into(), &[0; 12].into());
    *state = [0; 32];
    numbers.apply_keystream(&mut *state);
    // One key is good for 256 GB, more than there is memory.
    out.fill(0);
    numbers.apply_keystream(out);
}

pub fn bytes<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    fill(&mut out);
    out
}

/// Collects randomness from a clock that is fast enough to show how long the memory and the processor took, which is never
/// quite the same. Each number adds less than a bit of it, so there are many.
pub fn mix_time(mut clock: impl FnMut() -> u64) {
    let mut memory = [0u8; 4096];
    for round in 0..64 {
        let mut times = [0; 512];
        for time in times.as_chunks_mut::<8>().0 {
            let now = clock();
            // Goes to places in memory that depend on the time.
            let mut at = now as usize;
            for _ in 0..32 {
                at = at.wrapping_mul(25173).wrapping_add(13849 + round);
                let place = &mut memory[at % 4096];
                *place = core::hint::black_box(place.wrapping_add(at as u8));
            }
            *time = now.to_le_bytes();
        }
        mix(&times);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn numbers_differ() {
        super::mix(b"a");
        let a: [u8; 40] = super::bytes();
        let b: [u8; 40] = super::bytes();
        assert_ne!(a, b);
        assert!(a.iter().any(|&x| x != 0) && b.iter().any(|&x| x != 0));
    }
}
