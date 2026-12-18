//! What the architecture-specific kernel provides to the portable core.

/// Hardware services. Everything here may block.
pub trait Host {
    /// Write bytes to the console (screen and/or serial).
    fn console_write(&mut self, data: &[u8]);
    /// Read at least one byte from the console, blocking until input arrives.
    fn console_read(&mut self, buf: &mut [u8]) -> usize;
    /// Monotonic nanoseconds since boot.
    fn monotonic_ns(&mut self) -> u64;
    /// Nanoseconds since the Unix epoch (the RTC, or monotonic time if there is none).
    fn realtime_ns(&mut self) -> u64 {
        self.monotonic_ns()
    }
    /// Sleep. The default busy-waits on the monotonic clock.
    fn sleep_ns(&mut self, ns: u64) {
        let end = self.monotonic_ns().saturating_add(ns);
        while self.monotonic_ns() < end {
            core::hint::spin_loop();
        }
    }
    /// Fill with random bytes.
    fn random(&mut self, buf: &mut [u8]);
    /// Power off or halt. Never returns.
    fn shutdown(&mut self) -> !;
}
