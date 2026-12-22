//! Addresses that differ between boards. No kernel uses all of them.
#![allow(dead_code)]

#[cfg(feature = "virt")]
pub mod p {
    pub const NAME: &str = "QEMU virt";
    pub const UART_BASE: usize = 0x0900_0000;
    /// A clock that knows the date (PL031), or 0
    pub const DATE_BASE: usize = 0x0901_0000;
    /// Is this 2 MiB block device memory (everything that is not RAM)?
    pub fn is_device(addr: usize) -> bool {
        !(0x4000_0000..0x1_0000_0000).contains(&addr)
    }
    pub const HAS_MAILBOX: bool = false;
    pub const MAILBOX_BASE: usize = 0;
    pub const GPIO_BASE: usize = 0;
    pub const PM_BASE: usize = 0;
    pub const PSCI: bool = true;
}

#[cfg(feature = "rpi3")]
pub mod p {
    pub const NAME: &str = "Raspberry Pi 3";
    pub const PERI: usize = 0x3F00_0000;
    pub const UART_BASE: usize = PERI + 0x20_1000;
    pub const DATE_BASE: usize = 0;
    pub fn is_device(addr: usize) -> bool {
        addr >= PERI
    }
    pub const HAS_MAILBOX: bool = true;
    pub const MAILBOX_BASE: usize = PERI + 0xB880;
    pub const GPIO_BASE: usize = PERI + 0x20_0000;
    pub const PM_BASE: usize = PERI + 0x10_0000;
    pub const PSCI: bool = false;
}

#[cfg(feature = "rpi4")]
pub mod p {
    pub const NAME: &str = "Raspberry Pi 4";
    pub const PERI: usize = 0xFE00_0000;
    pub const UART_BASE: usize = PERI + 0x20_1000;
    pub const DATE_BASE: usize = 0;
    pub fn is_device(addr: usize) -> bool {
        addr >= PERI
    }
    pub const HAS_MAILBOX: bool = true;
    pub const MAILBOX_BASE: usize = PERI + 0xB880;
    pub const GPIO_BASE: usize = PERI + 0x20_0000;
    pub const PM_BASE: usize = PERI + 0x10_0000;
    pub const PSCI: bool = false;
}
