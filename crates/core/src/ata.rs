//! Hard disks on the IDE ports of a PC, which emulators have too. Reads and writes wait for the disk.

use crate::disk::{is_ours, Disk, DiskError, SECTOR};
use core::arch::asm;

/// A place for a disk: the first port, and which of the two disks there
#[derive(Clone, Copy)]
pub struct Ata {
    port: u16,
    second: bool,
    sectors: u64,
}

const DATA: u16 = 0;
const COUNT: u16 = 2;
const PLACE: u16 = 3;
const DRIVE: u16 = 6;
const STATUS: u16 = 7;
const CONTROL: u16 = 0x206;

const BUSY: u8 = 0x80;
const FAILED: u8 = 0x21;
const READY: u8 = 8;

/// The first disk that is for MuruOS. Others are only looked at.
pub fn find() -> Option<Ata> {
    [(0x1f0, false), (0x1f0, true), (0x170, false), (0x170, true)]
        .into_iter()
        .filter_map(|(port, second)| Ata::at(port, second))
        .find_map(|mut disk| is_ours(&mut disk).then_some(disk))
}

impl Ata {
    fn at(port: u16, second: bool) -> Option<Ata> {
        let mut disk = Ata { port, second, sectors: 0 };
        // Without anything on the port, every bit reads as 1.
        if disk.status() == 0xff {
            return None;
        }
        // No interrupts: the kernel asks.
        disk.out(CONTROL, 2);
        disk.command(0xec, 0, 0);
        if disk.status() == 0 {
            return None;
        }
        let mut about = [0; SECTOR];
        disk.data(|disk| disk.take(&mut about)).ok()?;
        disk.sectors = u32::from_le_bytes(about[120..124].try_into().unwrap()) as u64;
        Some(disk)
    }

    fn out(&self, port: u16, value: u8) {
        unsafe { asm!("out dx, al", in("dx") self.port + port, in("al") value, options(nomem, nostack)) }
    }

    fn status(&self) -> u8 {
        let value: u8;
        unsafe { asm!("in al, dx", in("dx") self.port + STATUS, out("al") value, options(nomem, nostack)) }
        value
    }

    fn command(&self, command: u8, sector: u64, count: usize) {
        self.out(DRIVE, 0xe0 | (self.second as u8) << 4 | (sector >> 24) as u8 & 15);
        // A disk needs a moment to notice that it was chosen.
        (0..15).for_each(|_| _ = self.status());
        self.out(COUNT, count as u8);
        for n in 0..3 {
            self.out(PLACE + n, (sector >> (8 * n)) as u8);
        }
        self.out(STATUS, command);
        (0..15).for_each(|_| _ = self.status());
    }

    /// Waits until the disk is done with what it was told.
    fn wait(&self) -> Result<u8, DiskError> {
        for _ in 0..50_000_000 {
            let status = self.status();
            if status & BUSY == 0 {
                return if status & FAILED == 0 { Ok(status) } else { Err(DiskError::Broken) };
            }
            core::hint::spin_loop();
        }
        Err(DiskError::Broken)
    }

    /// Moves a sector once the disk is ready for it.
    fn data(&self, mut f: impl FnMut(&Self)) -> Result<(), DiskError> {
        if self.wait()? & READY == 0 {
            return Err(DiskError::Broken);
        }
        f(self);
        Ok(())
    }

    fn take(&self, sector: &mut [u8]) {
        let n = sector.len() / 2;
        unsafe {
            #[cfg(target_arch = "x86")]
            asm!("rep insw", in("dx") self.port + DATA, inout("edi") sector.as_mut_ptr() => _, inout("ecx") n => _);
            #[cfg(target_arch = "x86_64")]
            asm!("rep insw", in("dx") self.port + DATA, inout("rdi") sector.as_mut_ptr() => _, inout("rcx") n => _);
        }
    }

    fn give(&self, sector: &[u8]) {
        let n = sector.len() / 2;
        // The compiler keeps `esi` for itself.
        unsafe {
            #[cfg(target_arch = "x86")]
            asm!("xchg esi, {0}", "rep outsw", "xchg esi, {0}", inout(reg) sector.as_ptr() => _,
                in("dx") self.port + DATA, inout("ecx") n => _);
            #[cfg(target_arch = "x86_64")]
            asm!("rep outsw", inout("rsi") sector.as_ptr() => _, in("dx") self.port + DATA, inout("rcx") n => _);
        }
    }
}

/// How many sectors one command moves
const AT_ONCE: usize = 128;

impl Disk for Ata {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, mut sector: u64, data: &mut [u8]) -> Result<(), DiskError> {
        for part in data.chunks_mut(AT_ONCE * SECTOR) {
            let count = part.len() / SECTOR;
            self.command(0x20, sector, count);
            for s in part.chunks_mut(SECTOR) {
                self.data(|disk| disk.take(s))?;
            }
            sector += count as u64;
        }
        Ok(())
    }

    fn write(&mut self, mut sector: u64, data: &[u8]) -> Result<(), DiskError> {
        for part in data.chunks(AT_ONCE * SECTOR) {
            let count = part.len() / SECTOR;
            self.command(0x30, sector, count);
            for s in part.chunks(SECTOR) {
                self.data(|disk| disk.give(s))?;
            }
            self.wait()?;
            sector += count as u64;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.command(0xe7, 0, 0);
        self.wait().map(|_| ())
    }
}
