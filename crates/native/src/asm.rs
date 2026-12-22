//! What the compiler needs from a processor. Registers are numbers. `wide` means 64 bits, otherwise it is 32, and then the
//! upper half of the result is zero.

use alloc::vec::Vec;

/// The second operand of an instruction
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Src {
    Reg(u8),
    /// A place of the frame
    Slot(u32),
    /// Sign-extended if the operation is wide
    Imm(i32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alu {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Mul,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shift {
    Left,
    Right,
    /// Keeps the sign
    Signed,
    RotateLeft,
    RotateRight,
}

/// How two numbers are compared
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cc {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    /// The rest is without a sign.
    Below,
    Above,
    BelowEq,
    AboveEq,
}

impl Cc {
    pub fn opposite(self) -> Cc {
        match self {
            Cc::Eq => Cc::Ne,
            Cc::Ne => Cc::Eq,
            Cc::Lt => Cc::Ge,
            Cc::Ge => Cc::Lt,
            Cc::Gt => Cc::Le,
            Cc::Le => Cc::Gt,
            Cc::Below => Cc::AboveEq,
            Cc::AboveEq => Cc::Below,
            Cc::Above => Cc::BelowEq,
            Cc::BelowEq => Cc::Above,
        }
    }

    /// The same for the operands the other way round
    pub fn swapped(self) -> Cc {
        match self {
            Cc::Lt => Cc::Gt,
            Cc::Gt => Cc::Lt,
            Cc::Le => Cc::Ge,
            Cc::Ge => Cc::Le,
            Cc::Below => Cc::Above,
            Cc::Above => Cc::Below,
            Cc::BelowEq => Cc::AboveEq,
            Cc::AboveEq => Cc::BelowEq,
            same => same,
        }
    }
}

/// A comparison that isn't made yet
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Compare {
    pub cc: Cc,
    pub wide: bool,
    pub a: u8,
    pub b: Src,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Divide {
    Signed,
    Unsigned,
    SignedRest,
    UnsignedRest,
}

/// Instructions with one operand
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unary {
    LeadingZeros,
    TrailingZeros,
    /// Extends the sign of so many bits.
    Extend(u8),
    /// The lower 32 bits
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Float {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

/// A place in the code that jumps lead to
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Label(pub u32);

/// Something in the code that needs the place of a label
#[derive(Debug, Clone, Copy)]
pub enum Fix {
    Jump(usize),
    /// An entry of a table of jumps, and where the table starts
    Entry(usize, usize),
}

/// Places in the block that the code and the kernel share, in bytes
pub mod shared {
    pub const MEMORY: u32 = 0;
    pub const LENGTH: u32 = 8;
    pub const FUEL: u32 = 16;
    /// The value stack: where the frame is, and where it has to end
    pub const FRAME: u32 = 24;
    pub const LIMIT: u32 = 32;
    /// The stack of return addresses
    pub const RETURNS: u32 = 40;
    pub const KERNEL: u32 = 48;
    /// Where the code goes on
    pub const NEXT: u32 = 56;
    /// Why it stopped, and where the operands are
    pub const CAUSE: u32 = 64;
    pub const OPERANDS: u32 = 72;
    pub const TABLE: u32 = 80;
    pub const TABLE_LENGTH: u32 = 88;
    /// Registers that belong to variables
    pub const SAVED: u32 = 96;
    pub const GLOBALS: u32 = SAVED + 8 * 32;
}

pub trait Asm: Default {
    /// Registers for values, and registers for variables. The code here can use others in between.
    const POOL: &'static [u8];
    /// Whether registers are too small for 64 bits. Then only those of the pool from `NARROW` on have a place for them, in
    /// memory.
    const PAIRS: bool = false;
    const NARROW: usize = Self::POOL.len();
    const PINNED: &'static [u8];
    const FLOAT_POOL: &'static [u8];
    const FLOAT_PINNED: &'static [u8];
    /// How many bytes a call puts on the stack of return addresses
    const RETURN: usize;

    /// Tells where the block is that the code and the kernel share, if the code has to know it.
    fn begin(&mut self, _block: usize) {}
    /// With `PAIRS`, a slot as a register of 64 bits
    fn slot_register(_slot: u32) -> Option<u8> {
        None
    }

    fn code(&mut self) -> &mut Vec<u8>;
    fn here(&mut self) -> usize {
        self.code().len()
    }
    /// The next new label
    fn label(&mut self) -> Label;
    fn bind(&mut self, label: Label);
    /// Fills in the places of the labels of a function. An error if one is too far away.
    fn finish(&mut self) -> Result<(), &'static str>;
    /// Makes a call lead to a place in the code.
    fn patch_call(&mut self, at: usize, to: usize);
    /// Changes the number of an instruction of `spend` or `check_stack`.
    fn patch_number(&mut self, at: usize, to: u32);

    /// The code that enters a program from the kernel and leaves it. Gives where they are.
    fn stubs(&mut self) -> Stubs;

    fn copy(&mut self, d: u8, s: u8);
    fn constant(&mut self, d: u8, value: u64);
    fn load_slot(&mut self, d: u8, slot: u32, wide: bool);
    fn store_slot(&mut self, slot: u32, s: u8);
    fn store_constant(&mut self, slot: u32, value: u64, wide: bool);
    fn copy_slot(&mut self, to: u32, from: u32, wide: bool);
    fn float_copy(&mut self, d: u8, s: u8);
    fn load_float(&mut self, d: u8, slot: u32);
    fn store_float(&mut self, slot: u32, s: u8);
    fn bits_to_float(&mut self, d: u8, s: u8);
    fn float_bits(&mut self, d: u8, s: u8, wide: bool);

    fn alu(&mut self, op: Alu, wide: bool, d: u8, a: u8, b: Src);
    fn shift(&mut self, op: Shift, wide: bool, d: u8, a: u8, by: Src);
    /// Jumps to the first label if `b` is 0, and to the second one if the result is too large.
    fn divide(&mut self, op: Divide, wide: bool, d: u8, a: u8, b: u8, traps: [Label; 2]);
    /// With `PAIRS`, divides numbers of 64 bits in slots and puts the result into the first one. Jumps before it changes
    /// anything if that takes more than a few instructions.
    fn divide_slots(&mut self, _op: Divide, _a: u32, _b: u32, _other: Label) {
        unreachable!("this processor has an instruction for it")
    }
    fn unary(&mut self, op: Unary, wide: bool, d: u8, a: u8);
    /// 1 or 0
    fn set(&mut self, compare: Compare, d: u8);
    /// Copies `s` to `d` if it is so.
    fn copy_if(&mut self, compare: Compare, d: u8, s: u8);
    fn jump(&mut self, to: Label);
    fn jump_if(&mut self, compare: Compare, to: Label);
    /// Jumps to one of the labels, or to the last one if the number is larger.
    fn jump_table(&mut self, number: u8, to: &[Label]);

    fn float(&mut self, op: Float, wide: bool, d: u8, a: u8, b: u8);
    fn root(&mut self, wide: bool, d: u8, a: u8);
    fn float_set(&mut self, cc: Cc, wide: bool, d: u8, a: u8, b: u8);
    /// From a number with a sign
    fn int_to_float(&mut self, wide_from: bool, wide: bool, d: u8, a: u8);
    /// Between the two sizes
    fn resize_float(&mut self, to_wide: bool, d: u8, a: u8);

    /// Reads from the memory of the program at `at + offset`. `sign` is the size to extend it to, if it isn't 0.
    fn load(&mut self, d: u8, at: u8, offset: u64, bytes: u8, sign: u8, outside: Label);
    fn store(&mut self, s: u8, at: u8, offset: u64, bytes: u8, outside: Label);
    fn float_load(&mut self, d: u8, at: u8, offset: u64, wide: bool, outside: Label);
    fn float_store(&mut self, s: u8, at: u8, offset: u64, wide: bool, outside: Label);
    /// From and to the block that the code and the kernel share
    fn load_shared(&mut self, d: u8, at: u32);
    fn store_shared(&mut self, at: u32, s: u8);
    fn load_shared_float(&mut self, d: u8, at: u32);
    fn store_shared_float(&mut self, at: u32, s: u8);

    /// The start of a function, after a call, and the end of one
    fn enter(&mut self);
    fn leave(&mut self);
    /// Before a jump to another function in place of the end
    fn leave_for(&mut self);
    /// Jumps if the frame doesn't fit. Gives what `patch_number` needs for its size in bytes.
    fn check_stack(&mut self, full: Label) -> usize;
    /// Takes from the share of the program, and jumps if it is used up.
    fn spend(&mut self, over: Label) -> usize;
    /// Calls a function with the frame so many slots further. Gives what `patch_call` needs.
    fn call(&mut self, slots: u32) -> usize;
    /// Jumps to a function. Gives what `patch_call` needs.
    fn jump_to_function(&mut self) -> usize;
    /// Calls the function with a number in the table. With `None` for `slots` it jumps there, after `leave_for`.
    fn call_table(&mut self, number: u8, kind: u32, slots: Option<u32>, outside: Label, wrong: Label);
    /// Stops the program and goes on after it later. The operands are at a slot.
    fn exit(&mut self, stub: usize, cause: u32, slot: u32);
}

/// Where the code is that connects programs with the kernel
#[derive(Debug, Clone, Copy, Default)]
pub struct Stubs {
    /// `extern "C" fn(shared: *mut u64)`, which returns when the program stops
    pub enter: usize,
    pub exit: usize,
    /// Where the first function returns to
    pub done: usize,
}
