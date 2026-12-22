//! The other cores of the processor
//!
//! The kernel and its data stay on the first core. The others only run programs: the first one gives them a job, and looks
//! whether it is done when it comes by. They use nothing of the kernel but the allocator, so that alone needs a lock.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};
use muru_native::Job;

/// More cores than this aren't used.
pub const MOST: usize = 16;

/// What a seat is doing
const EMPTY: u32 = 0;
const FREE: u32 = 1;
const GIVEN: u32 = 2;
const DONE: u32 = 3;

/// The place where one core gets its jobs
struct Seat {
    state: AtomicU32,
    job: UnsafeCell<Option<Job>>,
}

pub struct Cores {
    seats: [Seat; MOST],
    /// Wakes cores that wait. All of them can be woken.
    wake: fn(),
}

// Safety: the state says which side can use the job.
unsafe impl Sync for Cores {}

impl Cores {
    pub const fn new(wake: fn()) -> Cores {
        Cores { seats: [const { Seat { state: AtomicU32::new(EMPTY), job: UnsafeCell::new(None) } }; MOST], wake }
    }

    /// How many cores there are apart from the first one
    pub fn count(&self) -> usize {
        self.seats.iter().filter(|s| s.state.load(Ordering::Relaxed) != EMPTY).count()
    }

    /// The number of all cores in words, for the first line on the screen
    pub fn describe(&self) -> alloc::string::String {
        match self.count() {
            0 => "1 core".into(),
            others => alloc::format!("{} cores", others + 1),
        }
    }

    /// Does jobs forever. Another core than the first one calls this, once. `wait` returns when `wake` was called since the
    /// last time that it looked for a job, or earlier.
    pub fn serve(&self, mut wait: impl FnMut()) {
        let take = |s: &&Seat| s.state.compare_exchange(EMPTY, FREE, Ordering::Relaxed, Ordering::Relaxed).is_ok();
        let Some(seat) = self.seats.iter().find(take) else { return };
        loop {
            if seat.state.load(Ordering::Acquire) != GIVEN {
                wait();
                continue;
            }
            // Safety: the job belongs to this side until it is done, and whoever gave it keeps the program until then.
            unsafe {
                if let Some(job) = (*seat.job.get()).take() {
                    job.run();
                }
            }
            seat.state.store(DONE, Ordering::Release);
        }
    }

    /// A core that has nothing to do. The first core has to give it a job, or `free` it.
    pub fn find(&self) -> Option<usize> {
        self.seats.iter().position(|s| s.state.load(Ordering::Relaxed) == FREE)
    }

    pub fn give(&self, core: usize, job: Job) {
        let seat = &self.seats[core];
        debug_assert!(matches!(seat.state.load(Ordering::Relaxed), FREE | DONE));
        // Safety: the core doesn't look at it before the state changes.
        unsafe { *seat.job.get() = Some(job) };
        seat.state.store(GIVEN, Ordering::Release);
        (self.wake)();
    }

    pub fn is_done(&self, core: usize) -> bool {
        self.seats[core].state.load(Ordering::Acquire) == DONE
    }

    /// The core can get a job of another program.
    pub fn free(&self, core: usize) {
        self.seats[core].state.store(FREE, Ordering::Relaxed);
    }
}
