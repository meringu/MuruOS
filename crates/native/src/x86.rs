//! The instructions of 32-bit x86, from the Pentium 4 on
//!
//! Only three registers are left for values, so there are also some that are places in the block that the code shares with
//! the kernel. All those for numbers of 64 bits are such places, or slots of the frame. The block has a fixed address, which
//! is in the code. ebp is the frame and esp the stack of return addresses. eax, ecx and edx, and xmm7, are free between two
//! calls of the functions here.

use crate::asm::*;
use alloc::vec::Vec;

const EAX: u8 = 0;
const ECX: u8 = 1;
const EDX: u8 = 2;
const EBX: u8 = 3;
const ESP: u8 = 4;
const EBP: u8 = 5;
const ESI: u8 = 6;
const EDI: u8 = 7;
const X7: u8 = 7;

/// The numbers of registers: from here on they are places in the block, then of 64 bits, then slots of the frame.
const PLACES: u8 = 8;
const WIDE: u8 = 10;
const SLOTS: u8 = 16;
/// Two more places, which are free between two calls
const SPARE: u32 = shared::SAVED + 24 * 8;
/// The first place that registers for floats are saved to
const FLOATS: u32 = shared::SAVED + 16 * 8;

/// Conditions of jumps
const OVERFLOW: u8 = 0;
const BELOW: u8 = 2;
const NOT_BELOW: u8 = 3;
const EQUAL: u8 = 4;
const NOT_EQUAL: u8 = 5;
const ABOVE: u8 = 7;
const SIGN: u8 = 8;
const PARITY: u8 = 10;

/// Numbers of operations in the group of 0x81. The instruction with a register is the number * 8 + 3.
const ADD: u8 = 0;
const OR: u8 = 1;
const ADC: u8 = 2;
const SBB: u8 = 3;
const AND: u8 = 4;
const SUB: u8 = 5;
const XOR: u8 = 6;
const CMP: u8 = 7;

/// What an instruction can use in place of a register
#[derive(Debug, Clone, Copy, PartialEq)]
enum Rm {
    Reg(u8),
    /// An address
    At(u32),
    Frame(i32),
    /// At ecx + eax and so much
    Memory(i8),
}

/// One half of an operand
#[derive(Debug, Clone, Copy, PartialEq)]
enum Half {
    Rm(Rm),
    Imm(i32),
}

#[derive(Default)]
pub struct X86 {
    code: Vec<u8>,
    /// Places of the labels of this function
    labels: Vec<Option<usize>>,
    fixes: Vec<(Fix, Label)>,
    /// The address of the block that the code and the kernel share
    block: u32,
}

fn condition(cc: Cc) -> u8 {
    match cc {
        Cc::Eq => EQUAL,
        Cc::Ne => NOT_EQUAL,
        Cc::Lt => 12,
        Cc::Gt => 15,
        Cc::Le => 14,
        Cc::Ge => 13,
        Cc::Below => BELOW,
        Cc::Above => ABOVE,
        Cc::BelowEq => 6,
        Cc::AboveEq => NOT_BELOW,
    }
}

fn is_wide(r: u8) -> bool {
    r >= WIDE
}

fn slot(slot: u32) -> i32 {
    slot as i32 * 8
}

impl X86 {
    fn byte(&mut self, b: u8) {
        self.code.push(b);
    }

    fn long(&mut self, n: u32) {
        self.code.extend(n.to_le_bytes());
    }

    fn shared(&self, at: u32) -> Rm {
        Rm::At(self.block + at)
    }

    fn low(&self, r: u8) -> Rm {
        match r {
            0..PLACES => Rm::Reg(r),
            PLACES..SLOTS => self.shared(shared::SAVED + r as u32 * 8),
            _ => Rm::Frame(slot((r - SLOTS) as u32)),
        }
    }

    fn high(&self, r: u8) -> Rm {
        match self.low(r) {
            Rm::At(at) => Rm::At(at + 4),
            Rm::Frame(at) => Rm::Frame(at + 4),
            _ => unreachable!("only wide numbers have an upper half"),
        }
    }

    fn halves(&self, src: Src) -> [Half; 2] {
        match src {
            Src::Reg(r) if is_wide(r) => [Half::Rm(self.low(r)), Half::Rm(self.high(r))],
            Src::Reg(r) => [Half::Rm(self.low(r)), Half::Imm(0)],
            Src::Slot(s) => [Half::Rm(Rm::Frame(slot(s))), Half::Rm(Rm::Frame(slot(s) + 4))],
            Src::Imm(n) => [Half::Imm(n), Half::Imm(n >> 31)],
        }
    }

    /// An instruction. `prefix` 0 is none, and `op` can have 0x0f in the upper byte.
    fn ins(&mut self, prefix: u8, op: u16, reg: u8, rm: Rm) {
        if prefix != 0 {
            self.byte(prefix);
        }
        if op > 0xff {
            self.byte((op >> 8) as u8);
        }
        self.byte(op as u8);
        let reg = reg << 3;
        match rm {
            Rm::Reg(r) => self.byte(0xc0 | reg | r),
            Rm::At(at) => {
                self.byte(5 | reg);
                self.long(at);
            }
            Rm::Frame(at) => match i8::try_from(at) {
                Ok(at) => self.code.extend([0x40 | EBP | reg, at as u8]),
                Err(_) => {
                    self.byte(0x80 | EBP | reg);
                    self.long(at as u32);
                }
            },
            Rm::Memory(at) => self.code.extend([0x44 | reg, EAX << 3 | ECX, at as u8]),
        }
    }

    /// Copies to one of the eight registers. Leaves the flags as they are.
    fn get(&mut self, d: u8, from: Half) {
        match from {
            Half::Rm(Rm::Reg(s)) if s == d => {}
            Half::Rm(rm) => self.ins(0, 0x8b, d, rm),
            Half::Imm(n) => {
                self.byte(0xb8 | d);
                self.long(n as u32);
            }
        }
    }

    fn get_low(&mut self, d: u8, r: u8) {
        self.get(d, Half::Rm(self.low(r)));
    }

    /// The other direction
    fn put(&mut self, to: Rm, s: u8) {
        if to != Rm::Reg(s) {
            self.ins(0, 0x89, s, to);
        }
    }

    fn put_low(&mut self, r: u8, s: u8) {
        self.put(self.low(r), s);
    }

    /// Writes edx and eax to a wide register.
    fn put_both(&mut self, r: u8) {
        self.put(self.low(r), EAX);
        self.put(self.high(r), EDX);
    }

    fn get_both(&mut self, r: u8) {
        self.get(EAX, Half::Rm(self.low(r)));
        self.get(EDX, Half::Rm(self.high(r)));
    }

    fn put_constant(&mut self, to: Rm, n: u32) {
        if let Rm::Reg(r) = to {
            return self.get(r, Half::Imm(n as i32));
        }
        self.ins(0, 0xc7, 0, to);
        self.long(n);
    }

    /// The register that a result can be calculated in, when `b` is still needed
    fn target(&self, d: u8, a: u8, b: Src) -> u8 {
        if d < PLACES && (b != Src::Reg(d) || a == d) {
            d
        } else {
            EAX
        }
    }

    /// An operation with a constant
    fn group(&mut self, op: u8, rm: Rm, n: i32) {
        let short = i8::try_from(n).is_ok();
        self.ins(0, if short { 0x83 } else { 0x81 }, op, rm);
        if short {
            self.byte(n as u8);
        } else {
            self.long(n as u32);
        }
    }

    fn operate(&mut self, op: u8, d: u8, with: Half) {
        match with {
            Half::Rm(rm) => self.ins(0, (op << 3 | 3) as u16, d, rm),
            Half::Imm(n) => self.group(op, Rm::Reg(d), n),
        }
    }

    fn zero(&mut self, r: u8) {
        self.ins(0, 0x33, r, Rm::Reg(r));
    }

    fn jump_on(&mut self, condition: u8, to: Label) {
        self.code.extend([0x0f, 0x80 | condition]);
        self.fix(to);
    }

    fn fix(&mut self, to: Label) {
        self.fixes.push((Fix::Jump(self.code.len()), to));
        self.long(0);
    }

    /// A jump over a few instructions
    fn short_jump(&mut self, condition: Option<u8>) -> usize {
        self.byte(condition.map_or(0xeb, |c| 0x70 | c));
        self.byte(0);
        self.code.len()
    }

    fn land(&mut self, from: usize) {
        self.code[from - 1] = (self.code.len() - from) as u8;
    }

    /// Compares, and gives the condition for a jump.
    fn compare(&mut self, c: Compare) -> u8 {
        if !c.wide {
            let a = self.low(c.a);
            let b = self.halves(c.b)[0];
            match (a, b) {
                (Rm::Reg(a), Half::Imm(0)) => self.ins(0, 0x85, a, Rm::Reg(a)),
                (_, Half::Imm(n)) => self.group(CMP, a, n),
                (Rm::Reg(a), _) => self.operate(CMP, a, b),
                (_, Half::Rm(Rm::Reg(b))) => self.ins(0, 0x39, b, a),
                _ => {
                    self.get(EAX, Half::Rm(a));
                    self.operate(CMP, EAX, b);
                }
            }
            return condition(c.cc);
        }
        let (a, b) = (self.halves(Src::Reg(c.a)), self.halves(c.b));
        if matches!(c.cc, Cc::Eq | Cc::Ne) {
            self.get(EAX, a[0]);
            if b[0] != Half::Imm(0) {
                self.operate(XOR, EAX, b[0]);
            }
            if b[1] == Half::Imm(0) {
                self.operate(OR, EAX, a[1]);
            } else {
                self.get(EDX, a[1]);
                self.operate(XOR, EDX, b[1]);
                self.operate(OR, EAX, Half::Rm(Rm::Reg(EDX)));
            }
            return condition(c.cc);
        }
        // Subtracting only tells which one is less.
        let less = matches!(c.cc, Cc::Lt | Cc::Ge | Cc::Below | Cc::AboveEq);
        let (cc, x, y) = if less { (c.cc, a, b) } else { (c.cc.swapped(), b, a) };
        self.get(EAX, x[0]);
        self.operate(CMP, EAX, y[0]);
        self.get(EAX, x[1]);
        self.operate(SBB, EAX, y[1]);
        condition(cc)
    }

    /// Checks that a part of the memory is there, which then ends at ecx + eax.
    fn place(&mut self, at: u8, offset: u64, bytes: u8, outside: Label) {
        let end = offset + bytes as u64;
        if end > u32::MAX as u64 {
            self.jump(outside);
        }
        self.get_low(EAX, at);
        self.group(ADD, Rm::Reg(EAX), end as u32 as i32);
        // If that was more than 32 bits, all of ecx is set.
        self.ins(0, 0x1b, ECX, Rm::Reg(ECX));
        self.operate(OR, ECX, Half::Rm(Rm::Reg(EAX)));
        self.operate(CMP, ECX, Half::Rm(self.shared(shared::LENGTH)));
        self.jump_on(ABOVE, outside);
        self.get(ECX, Half::Rm(self.shared(shared::MEMORY)));
    }

    fn float_prefix(wide: bool) -> u8 {
        if wide {
            0xf2
        } else {
            0xf3
        }
    }

    /// Compares floats. Flags: carry if less, zero if equal, and all with parity if one isn't a number.
    fn float_compare(&mut self, wide: bool, a: u8, b: u8) {
        self.ins(if wide { 0x66 } else { 0 }, 0x0f2e, a, Rm::Reg(b));
    }

    fn set_byte(&mut self, condition: u8, d: u8) {
        self.ins(0, 0x0f90 | condition as u16, 0, Rm::Reg(d));
    }

    /// Writes al to a register.
    fn put_byte(&mut self, d: u8) {
        let to = if d < PLACES { d } else { EAX };
        self.ins(0, 0x0fb6, to, Rm::Reg(EAX));
        self.put_low(d, to);
    }

    fn save_all(&mut self, load: bool) {
        for (i, &r) in Self::PINNED.iter().enumerate() {
            let at = self.shared(shared::SAVED + i as u32 * 8);
            self.ins(0, if load { 0x8b } else { 0x89 }, r, at);
        }
        for (i, &r) in Self::FLOAT_PINNED.iter().enumerate() {
            let at = self.shared(FLOATS + i as u32 * 8);
            self.ins(0xf2, if load { 0x0f10 } else { 0x0f11 }, r, at);
        }
    }

    /// Shifts edx and eax together by a constant below 32, or by cl.
    fn shift_both(&mut self, op: Shift, by: Option<u8>) {
        let (double, d, s, which, rest) = match op {
            Shift::Left => (0x0fa4, EDX, EAX, 4, EAX),
            Shift::Right => (0x0fac, EAX, EDX, 5, EDX),
            _ => (0x0fac, EAX, EDX, 7, EDX),
        };
        match by {
            Some(n) => {
                self.ins(0, double, s, Rm::Reg(d));
                self.byte(n);
                self.ins(0, 0xc1, which, Rm::Reg(rest));
                self.byte(n);
            }
            None => {
                self.ins(0, double + 1, s, Rm::Reg(d));
                self.ins(0, 0xd3, which, Rm::Reg(rest));
            }
        }
    }

    /// The rest of a shift by 32 or more
    fn shift_half(&mut self, op: Shift) {
        if op == Shift::Left {
            self.put(Rm::Reg(EDX), EAX);
            return self.zero(EAX);
        }
        self.put(Rm::Reg(EAX), EDX);
        if op == Shift::Right {
            return self.zero(EDX);
        }
        self.ins(0, 0xc1, 7, Rm::Reg(EDX));
        self.byte(31);
    }

    fn shift_wide(&mut self, op: Shift, d: u8, a: u8, by: Src) {
        let rotates = matches!(op, Shift::RotateLeft | Shift::RotateRight);
        let left = op == Shift::RotateLeft;
        self.get_both(a);
        if let Src::Imm(n) = by {
            let (half, n) = (n & 32 != 0, n as u8 & 31);
            if half && rotates {
                self.byte(0x92);
            } else if half {
                self.shift_half(op);
                // Now the numbers are in one half, or the other one has only the sign.
            }
            if n > 0 && rotates {
                let (d1, d2) = if left { (EDX, EAX) } else { (EAX, EDX) };
                self.put(Rm::Reg(ECX), d1);
                let double = if left { 0x0fa4 } else { 0x0fac };
                self.ins(0, double, d2, Rm::Reg(d1));
                self.byte(n);
                self.ins(0, double, ECX, Rm::Reg(d2));
                self.byte(n);
            } else if n > 0 {
                self.shift_both(op, Some(n));
            }
            return self.put_both(d);
        }
        self.get(ECX, self.halves(by)[0]);
        if !rotates {
            self.shift_both(op, None);
        }
        // test cl, 32
        self.code.extend([0xf6, 0xc1, 32]);
        let small = self.short_jump(Some(EQUAL));
        if rotates {
            // xchg eax, edx
            self.byte(0x92);
        } else {
            self.shift_half(op);
        }
        self.land(small);
        if rotates {
            let spare = self.shared(SPARE);
            self.put(spare, EBX);
            let (d1, d2) = if left { (EDX, EAX) } else { (EAX, EDX) };
            self.put(Rm::Reg(EBX), d1);
            let double = if left { 0x0fa5 } else { 0x0fad };
            self.ins(0, double, d2, Rm::Reg(d1));
            self.ins(0, double, EBX, Rm::Reg(d2));
            self.get(EBX, Half::Rm(spare));
        }
        self.put_both(d);
    }

    fn multiply_wide(&mut self, d: u8, a: u8, b: Src) {
        let (a, b) = (self.halves(Src::Reg(a)), self.halves(b));
        let Half::Rm(low) = a[0] else { unreachable!() };
        let (Half::Rm(a_high), high) = (a[1], b[1]) else { unreachable!() };
        match (b[0], high) {
            (Half::Imm(n), _) => {
                self.ins(0, 0x69, ECX, a_high);
                self.long(n as u32);
                if n < 0 {
                    self.operate(SUB, ECX, a[0]);
                }
                self.get(EAX, b[0]);
            }
            (Half::Rm(b_low), Half::Rm(b_high)) => {
                self.get(ECX, a[1]);
                self.ins(0, 0x0faf, ECX, b_low);
                self.get(EDX, Half::Rm(low));
                self.ins(0, 0x0faf, EDX, b_high);
                self.operate(ADD, ECX, Half::Rm(Rm::Reg(EDX)));
                self.get(EAX, b[0]);
            }
            _ => unreachable!("both numbers are wide"),
        }
        self.ins(0, 0xf7, 4, low);
        self.operate(ADD, EDX, Half::Rm(Rm::Reg(ECX)));
        self.put_both(d);
    }

    fn alu_wide(&mut self, op: Alu, d: u8, a: u8, b: Src) {
        let (first, second) = match op {
            Alu::Add => (ADD, ADC),
            Alu::Sub => (SUB, SBB),
            Alu::And => (AND, AND),
            Alu::Or => (OR, OR),
            Alu::Xor => (XOR, XOR),
            Alu::Mul => return self.multiply_wide(d, a, b),
        };
        let (from, with) = (self.halves(Src::Reg(a)), self.halves(b));
        let to = [self.low(d), self.high(d)];
        for (i, code) in [first, second].into_iter().enumerate() {
            match (op, with[i]) {
                (Alu::And, Half::Imm(0)) => {
                    self.put_constant(to[i], 0);
                    continue;
                }
                (Alu::And, Half::Imm(-1)) | (Alu::Or | Alu::Xor, Half::Imm(0)) => {
                    if d == a {
                        continue;
                    }
                    self.get(EAX, from[i]);
                }
                // One instruction instead of three
                (_, Half::Imm(n)) if d == a => {
                    self.group(code, to[i], n);
                    continue;
                }
                _ => {
                    self.get(EAX, from[i]);
                    self.operate(code, EAX, with[i]);
                }
            }
            self.put(to[i], EAX);
        }
    }
}

impl Asm for X86 {
    const PAIRS: bool = true;
    const NARROW: usize = 4;
    const POOL: &'static [u8] = &[EBX, ESI, PLACES, PLACES + 1, WIDE, 11, 12, 13, 14, 15];
    const PINNED: &'static [u8] = &[EDI];
    const FLOAT_POOL: &'static [u8] = &[0, 1, 2, 3];
    const FLOAT_PINNED: &'static [u8] = &[4, 5, 6];

    const RETURN: usize = 4;

    fn begin(&mut self, block: usize) {
        self.block = block as u32;
    }

    fn slot_register(slot: u32) -> Option<u8> {
        u8::try_from(slot + SLOTS as u32).ok()
    }

    fn code(&mut self) -> &mut Vec<u8> {
        &mut self.code
    }

    fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() as u32 - 1)
    }

    fn bind(&mut self, label: Label) {
        self.labels[label.0 as usize] = Some(self.code.len());
    }

    fn finish(&mut self) -> Result<(), &'static str> {
        for (fix, label) in self.fixes.drain(..) {
            let to = self.labels[label.0 as usize].ok_or("a label has no place")?;
            let (at, from) = match fix {
                Fix::Jump(at) => (at, at + 4),
                Fix::Entry(at, start) => (at, start),
            };
            self.code[at..at + 4].copy_from_slice(&(to as i32 - from as i32).to_le_bytes());
        }
        self.labels.clear();
        Ok(())
    }

    fn patch_call(&mut self, at: usize, to: usize) {
        let far = to as i32 - at as i32 - 4;
        self.code[at..at + 4].copy_from_slice(&far.to_le_bytes());
    }

    fn patch_number(&mut self, at: usize, to: u32) {
        self.code[at..at + 4].copy_from_slice(&to.to_le_bytes());
    }

    fn stubs(&mut self) -> Stubs {
        const KEPT: [u8; 4] = [EBX, EBP, ESI, EDI];
        let enter = self.here();
        KEPT.iter().for_each(|&r| self.byte(0x50 | r));
        self.put(self.shared(shared::KERNEL), ESP);
        self.get(ESP, Half::Rm(self.shared(shared::RETURNS)));
        self.get(EBP, Half::Rm(self.shared(shared::FRAME)));
        self.save_all(true);
        self.ins(0, 0xff, 4, self.shared(shared::NEXT));
        // Programs call this one. It takes the return address from the stack.
        let exit = self.here();
        self.byte(0x58 | EAX);
        self.put(self.shared(shared::NEXT), EAX);
        self.save_all(false);
        self.put(self.shared(shared::RETURNS), ESP);
        self.put(self.shared(shared::FRAME), EBP);
        self.get(ESP, Half::Rm(self.shared(shared::KERNEL)));
        KEPT.iter().rev().for_each(|&r| self.byte(0x58 | r));
        self.byte(0xc3);
        let done = self.here();
        self.exit(exit, 0, 0);
        self.byte(0xcc);
        Stubs { enter, exit, done }
    }

    fn copy(&mut self, d: u8, s: u8) {
        if d == s {
            return;
        }
        if is_wide(d) {
            self.get_both(s);
            return self.put_both(d);
        }
        let through = if s < PLACES { s } else { self.target(d, d, Src::Imm(0)) };
        self.get_low(through, s);
        self.put_low(d, through);
    }

    fn constant(&mut self, d: u8, value: u64) {
        if d < PLACES && value == 0 {
            return self.zero(d);
        }
        self.put_constant(self.low(d), value as u32);
        if is_wide(d) {
            self.put_constant(self.high(d), (value >> 32) as u32);
        }
    }

    fn load_slot(&mut self, d: u8, from: u32, _: bool) {
        let [low, high] = self.halves(Src::Slot(from));
        if d < PLACES {
            return self.get(d, low);
        }
        self.get(EAX, low);
        self.put_low(d, EAX);
        if is_wide(d) {
            self.get(EAX, high);
            self.put(self.high(d), EAX);
        }
    }

    fn store_slot(&mut self, to: u32, s: u8) {
        let to = slot(to);
        if s < PLACES {
            return self.put(Rm::Frame(to), s);
        }
        self.get_low(EAX, s);
        self.put(Rm::Frame(to), EAX);
        if is_wide(s) {
            self.get(EAX, Half::Rm(self.high(s)));
            self.put(Rm::Frame(to + 4), EAX);
        }
    }

    fn store_constant(&mut self, to: u32, value: u64, wide: bool) {
        self.put_constant(Rm::Frame(slot(to)), value as u32);
        if wide {
            self.put_constant(Rm::Frame(slot(to) + 4), (value >> 32) as u32);
        }
    }

    fn copy_slot(&mut self, to: u32, from: u32, wide: bool) {
        if to != from {
            for part in 0..1 + wide as i32 {
                self.get(EAX, Half::Rm(Rm::Frame(slot(from) + part * 4)));
                self.put(Rm::Frame(slot(to) + part * 4), EAX);
            }
        }
    }

    fn float_copy(&mut self, d: u8, s: u8) {
        if d != s {
            self.ins(0, 0x0f28, d, Rm::Reg(s));
        }
    }

    fn load_float(&mut self, d: u8, from: u32) {
        self.ins(0xf2, 0x0f10, d, Rm::Frame(slot(from)));
    }

    fn store_float(&mut self, to: u32, s: u8) {
        self.ins(0xf2, 0x0f11, s, Rm::Frame(slot(to)));
    }

    fn bits_to_float(&mut self, d: u8, s: u8) {
        if is_wide(s) {
            self.ins(0xf2, 0x0f10, d, self.low(s));
        } else {
            self.ins(0x66, 0x0f6e, d, self.low(s));
        }
    }

    fn float_bits(&mut self, d: u8, s: u8, wide: bool) {
        if wide {
            self.ins(0xf2, 0x0f11, s, self.low(d));
        } else {
            self.ins(0x66, 0x0f7e, s, self.low(d));
        }
    }

    fn alu(&mut self, op: Alu, wide: bool, d: u8, a: u8, b: Src) {
        if wide {
            return self.alu_wide(op, d, a, b);
        }
        let with = self.halves(b)[0];
        let code = match op {
            Alu::Add => ADD,
            Alu::Or => OR,
            Alu::And => AND,
            Alu::Sub => SUB,
            Alu::Xor => XOR,
            Alu::Mul => {
                let to = self.target(d, a, b);
                match with {
                    Half::Imm(n) => {
                        self.ins(0, 0x69, to, self.low(a));
                        self.long(n as u32);
                    }
                    Half::Rm(rm) => {
                        self.get_low(to, a);
                        self.ins(0, 0x0faf, to, rm);
                    }
                }
                return self.put_low(d, to);
            }
        };
        // The other way round it needs no other register.
        let (a, b) = if b == Src::Reg(d) && d != a && op != Alu::Sub { (d, Src::Reg(a)) } else { (a, b) };
        let with = self.halves(b)[0];
        let to = self.target(d, a, b);
        self.get_low(to, a);
        self.operate(code, to, with);
        self.put_low(d, to);
    }

    fn shift(&mut self, op: Shift, wide: bool, d: u8, a: u8, by: Src) {
        if wide {
            return self.shift_wide(op, d, a, by);
        }
        let which = match op {
            Shift::Left => 4,
            Shift::Right => 5,
            Shift::Signed => 7,
            Shift::RotateLeft => 0,
            Shift::RotateRight => 1,
        };
        let to = if d < PLACES { d } else { EAX };
        if let Src::Imm(n) = by {
            self.get_low(to, a);
            self.ins(0, 0xc1, which, Rm::Reg(to));
            self.byte(n as u8);
        } else {
            self.get(ECX, self.halves(by)[0]);
            self.get_low(to, a);
            self.ins(0, 0xd3, which, Rm::Reg(to));
        }
        self.put_low(d, to);
    }

    fn divide(&mut self, op: Divide, _: bool, d: u8, a: u8, b: u8, traps: [Label; 2]) {
        let by = self.low(b);
        self.group(CMP, by, 0);
        self.jump_on(EQUAL, traps[0]);
        self.get_low(EAX, a);
        if matches!(op, Divide::Signed | Divide::SignedRest) {
            // The smallest number divided by -1 is too large, which would be an exception of the processor.
            self.group(CMP, by, -1);
            let other = self.short_jump(Some(NOT_EQUAL));
            if op == Divide::Signed {
                // Negates it, and notices if that isn't possible.
                self.ins(0, 0xf7, 3, Rm::Reg(EAX));
                self.jump_on(OVERFLOW, traps[1]);
            } else {
                self.zero(EDX);
            }
            let end = self.short_jump(None);
            self.land(other);
            self.byte(0x99);
            self.ins(0, 0xf7, 7, by);
            self.land(end);
        } else {
            self.zero(EDX);
            self.ins(0, 0xf7, 6, by);
        }
        self.put_low(d, if matches!(op, Divide::Signed | Divide::Unsigned) { EAX } else { EDX });
    }

    fn divide_slots(&mut self, op: Divide, a: u32, b: u32, other: Label) {
        let ([low, high], [by, by_high]) = ([0, 4].map(|n| Rm::Frame(slot(a) + n)), self.halves(Src::Slot(b)));
        self.get(ECX, by);
        self.get(EAX, by_high);
        self.operate(OR, EAX, Half::Rm(Rm::Reg(EAX)));
        self.jump_on(NOT_EQUAL, other);
        self.operate(OR, ECX, Half::Rm(Rm::Reg(ECX)));
        self.jump_on(EQUAL, other);
        self.get(EDX, Half::Rm(high));
        if matches!(op, Divide::Signed | Divide::SignedRest) {
            self.operate(OR, EDX, Half::Rm(Rm::Reg(EDX)));
            self.jump_on(SIGN, other);
        }
        // First the upper half, whose rest belongs to the lower one. eax is 0 here.
        self.operate(CMP, EDX, Half::Rm(Rm::Reg(ECX)));
        let small = self.short_jump(Some(BELOW));
        self.byte(0x92);
        self.ins(0, 0xf7, 6, Rm::Reg(ECX));
        self.land(small);
        let rest = matches!(op, Divide::SignedRest | Divide::UnsignedRest);
        if !rest {
            self.put(high, EAX);
        }
        self.get(EAX, Half::Rm(low));
        self.ins(0, 0xf7, 6, Rm::Reg(ECX));
        self.put(low, if rest { EDX } else { EAX });
        if rest {
            self.put_constant(high, 0);
        }
    }

    fn unary(&mut self, op: Unary, wide: bool, d: u8, a: u8) {
        match op {
            Unary::Extend(bits) => {
                self.get_low(EAX, a);
                if bits < 32 {
                    self.ins(0, if bits == 8 { 0x0fbe } else { 0x0fbf }, EAX, Rm::Reg(EAX));
                }
                if is_wide(d) {
                    // The sign of eax to all of edx
                    self.byte(0x99);
                    self.put(self.high(d), EDX);
                }
            }
            Unary::Low => {
                if d < PLACES {
                    return self.get_low(d, a);
                }
                self.get_low(EAX, a);
                if is_wide(d) {
                    self.put_constant(self.high(d), 0);
                }
            }
            Unary::LeadingZeros | Unary::TrailingZeros => {
                let leading = op == Unary::LeadingZeros;
                let find = if leading { 0x0fbd } else { 0x0fbc };
                let mut end = None;
                let mut from = self.low(a);
                if wide {
                    let first = if leading { self.high(a) } else { from };
                    if !leading {
                        from = self.high(a);
                    }
                    self.ins(0, find, EAX, first);
                    let none = self.short_jump(Some(EQUAL));
                    if leading {
                        self.group(XOR, Rm::Reg(EAX), 31);
                    }
                    end = Some(self.short_jump(None));
                    self.land(none);
                }
                // Gives the place of a bit, or sets the flag if there is none.
                self.get(ECX, Half::Imm(if leading { 63 } else { 32 }));
                self.ins(0, find, EAX, from);
                self.ins(0, 0x0f40 | EQUAL as u16, EAX, Rm::Reg(ECX));
                if leading {
                    self.group(XOR, Rm::Reg(EAX), 31);
                }
                if let Some(end) = end {
                    self.group(ADD, Rm::Reg(EAX), 32);
                    self.land(end);
                }
                if is_wide(d) {
                    self.put_constant(self.high(d), 0);
                }
            }
        }
        self.put_low(d, EAX);
    }

    fn set(&mut self, compare: Compare, d: u8) {
        let condition = self.compare(compare);
        self.set_byte(condition, EAX);
        self.put_byte(d);
    }

    fn copy_if(&mut self, compare: Compare, d: u8, s: u8) {
        let condition = self.compare(compare);
        if d < PLACES {
            return self.ins(0, 0x0f40 | condition as u16, d, self.low(s));
        }
        let over = self.short_jump(Some(condition ^ 1));
        self.copy(d, s);
        self.land(over);
    }

    fn jump(&mut self, to: Label) {
        self.byte(0xe9);
        self.fix(to);
    }

    fn jump_if(&mut self, compare: Compare, to: Label) {
        let condition = self.compare(compare);
        self.jump_on(condition, to);
    }

    fn jump_table(&mut self, number: u8, to: &[Label]) {
        let (last, table) = to.split_last().unwrap();
        self.get_low(EAX, number);
        self.group(CMP, Rm::Reg(EAX), table.len() as i32);
        self.jump_on(NOT_BELOW, *last);
        // A call of the next instruction, which then takes the address from the stack
        self.byte(0xe8);
        self.long(0);
        let start = self.code.len();
        self.byte(0x58 | ECX);
        // add ecx, [ecx + eax * 4 + the table]
        self.code.extend([0x03, 0x84 | ECX << 3, 0x80 | EAX << 3 | ECX]);
        let place = self.code.len();
        self.long(0);
        self.ins(0, 0xff, 4, Rm::Reg(ECX));
        self.patch_number(place, (self.code.len() - start) as u32);
        for &label in table {
            self.fixes.push((Fix::Entry(self.code.len(), start), label));
            self.long(0);
        }
    }

    fn float(&mut self, op: Float, wide: bool, d: u8, a: u8, b: u8) {
        let prefix = X86::float_prefix(wide);
        let code = match op {
            Float::Add => 0x0f58,
            Float::Mul => 0x0f59,
            Float::Sub => 0x0f5c,
            Float::Div => 0x0f5e,
            Float::Min | Float::Max => {
                // The instructions treat zeros and what isn't a number in their own way.
                self.float_copy(X7, a);
                self.float_compare(wide, X7, b);
                let nan = self.short_jump(Some(PARITY));
                let different = self.short_jump(Some(NOT_EQUAL));
                // Equal: -0 is less than 0.
                self.ins(0, if op == Float::Min { 0x0f56 } else { 0x0f54 }, X7, Rm::Reg(b));
                let end1 = self.short_jump(None);
                self.land(nan);
                self.ins(prefix, 0x0f58, X7, Rm::Reg(b));
                let end2 = self.short_jump(None);
                self.land(different);
                self.ins(prefix, if op == Float::Min { 0x0f5d } else { 0x0f5f }, X7, Rm::Reg(b));
                self.land(end1);
                self.land(end2);
                return self.float_copy(d, X7);
            }
        };
        if d == b && d != a {
            self.float_copy(X7, a);
            self.ins(prefix, code, X7, Rm::Reg(b));
            self.float_copy(d, X7);
        } else {
            self.float_copy(d, a);
            self.ins(prefix, code, d, Rm::Reg(b));
        }
    }

    fn root(&mut self, wide: bool, d: u8, a: u8) {
        self.ins(X86::float_prefix(wide), 0x0f51, d, Rm::Reg(a));
    }

    fn float_set(&mut self, cc: Cc, wide: bool, d: u8, a: u8, b: u8) {
        match cc {
            Cc::Eq | Cc::Ne => {
                self.float_compare(wide, a, b);
                self.set_byte(condition(cc), EAX);
                self.set_byte(if cc == Cc::Eq { PARITY | 1 } else { PARITY }, ECX);
                self.operate(if cc == Cc::Eq { AND } else { OR }, EAX, Half::Rm(Rm::Reg(ECX)));
            }
            _ => {
                // "Above" is also false if one isn't a number.
                let (a, b) = if matches!(cc, Cc::Lt | Cc::Le) { (b, a) } else { (a, b) };
                self.float_compare(wide, a, b);
                self.set_byte(if matches!(cc, Cc::Lt | Cc::Gt) { ABOVE } else { NOT_BELOW }, EAX);
            }
        }
        self.put_byte(d);
    }

    fn int_to_float(&mut self, wide_from: bool, wide: bool, d: u8, a: u8) {
        if !wide_from {
            // Otherwise it would wait for the old value of the register.
            self.ins(0, 0x0f57, d, Rm::Reg(d));
            return self.ins(X86::float_prefix(wide), 0x0f2a, d, self.low(a));
        }
        // Only the older instructions for floats know numbers of 64 bits. They round once, when they write the result.
        let spare = self.shared(SPARE);
        let from = if is_wide(a) {
            self.low(a)
        } else {
            self.get_low(EAX, a);
            self.put(spare, EAX);
            self.put_constant(self.shared(SPARE + 4), 0);
            spare
        };
        self.ins(0, 0xdf, 5, from);
        self.ins(0, if wide { 0xdd } else { 0xd9 }, 3, spare);
        self.ins(X86::float_prefix(wide), 0x0f10, d, spare);
    }

    fn resize_float(&mut self, to_wide: bool, d: u8, a: u8) {
        self.ins(X86::float_prefix(!to_wide), 0x0f5a, d, Rm::Reg(a));
    }

    fn load(&mut self, d: u8, at: u8, offset: u64, bytes: u8, sign: u8, outside: Label) {
        self.place(at, offset, bytes, outside);
        let from = Rm::Memory(-(bytes as i8));
        let op = match (bytes, sign) {
            (1, 0) => 0x0fb6,
            (2, 0) => 0x0fb7,
            (1, _) => 0x0fbe,
            (2, _) => 0x0fbf,
            _ => 0x8b,
        };
        let to = if d < PLACES { d } else { EDX };
        self.ins(0, op, to, from);
        self.put_low(d, to);
        if !is_wide(d) {
            return;
        }
        if bytes == 8 {
            self.ins(0, 0x8b, EDX, Rm::Memory(-4));
        } else if sign > 0 {
            self.ins(0, 0xc1, 7, Rm::Reg(EDX));
            self.byte(31);
        } else {
            return self.put_constant(self.high(d), 0);
        }
        self.put(self.high(d), EDX);
    }

    fn store(&mut self, s: u8, at: u8, offset: u64, bytes: u8, outside: Label) {
        self.place(at, offset, bytes, outside);
        let to = Rm::Memory(-(bytes as i8));
        // The others have no name for their lowest byte.
        let from = if s < PLACES && (bytes > 1 || s == EBX) { s } else { EDX };
        self.get_low(from, s);
        match bytes {
            1 => self.ins(0, 0x88, from, to),
            2 => self.ins(0x66, 0x89, from, to),
            _ => self.ins(0, 0x89, from, to),
        }
        if bytes == 8 {
            self.get(EDX, Half::Rm(self.high(s)));
            self.ins(0, 0x89, EDX, Rm::Memory(-4));
        }
    }

    fn float_load(&mut self, d: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let bytes = if wide { 8 } else { 4 };
        self.place(at, offset, bytes, outside);
        self.ins(X86::float_prefix(wide), 0x0f10, d, Rm::Memory(-(bytes as i8)));
    }

    fn float_store(&mut self, s: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let bytes = if wide { 8 } else { 4 };
        self.place(at, offset, bytes, outside);
        self.ins(X86::float_prefix(wide), 0x0f11, s, Rm::Memory(-(bytes as i8)));
    }

    fn load_shared(&mut self, d: u8, at: u32) {
        let to = if d < PLACES { d } else { EAX };
        self.get(to, Half::Rm(self.shared(at)));
        self.put_low(d, to);
        if is_wide(d) {
            self.get(EAX, Half::Rm(self.shared(at + 4)));
            self.put(self.high(d), EAX);
        }
    }

    fn store_shared(&mut self, at: u32, s: u8) {
        let from = if s < PLACES { s } else { EAX };
        self.get_low(from, s);
        self.put(self.shared(at), from);
        if is_wide(s) {
            self.get(EAX, Half::Rm(self.high(s)));
            self.put(self.shared(at + 4), EAX);
        }
    }

    fn load_shared_float(&mut self, d: u8, at: u32) {
        self.ins(0xf2, 0x0f10, d, self.shared(at));
    }

    fn store_shared_float(&mut self, at: u32, s: u8) {
        self.ins(0xf2, 0x0f11, s, self.shared(at));
    }

    fn enter(&mut self) {}

    fn leave(&mut self) {
        self.byte(0xc3);
    }

    fn leave_for(&mut self) {}

    fn check_stack(&mut self, full: Label) -> usize {
        // lea eax, [ebp + the size]
        self.code.extend([0x8d, 0x80 | EAX << 3 | EBP]);
        let at = self.code.len();
        self.long(0);
        self.operate(CMP, EAX, Half::Rm(self.shared(shared::LIMIT)));
        self.jump_on(ABOVE, full);
        at
    }

    fn spend(&mut self, over: Label) -> usize {
        self.ins(0, 0x81, SUB, self.shared(shared::FUEL));
        let at = self.code.len();
        self.long(0);
        self.jump_on(SIGN, over);
        at
    }

    fn call(&mut self, slots: u32) -> usize {
        self.group(ADD, Rm::Reg(EBP), slot(slots));
        self.byte(0xe8);
        let at = self.code.len();
        self.long(0);
        self.group(SUB, Rm::Reg(EBP), slot(slots));
        at
    }

    fn jump_to_function(&mut self) -> usize {
        self.byte(0xe9);
        let at = self.code.len();
        self.long(0);
        at
    }

    fn call_table(&mut self, number: u8, kind: u32, slots: Option<u32>, outside: Label, wrong: Label) {
        self.get_low(EAX, number);
        self.operate(CMP, EAX, Half::Rm(self.shared(shared::TABLE_LENGTH)));
        self.jump_on(NOT_BELOW, outside);
        // Each entry has 16 bytes: the place of the function, and its type.
        self.ins(0, 0xc1, 4, Rm::Reg(EAX));
        self.byte(4);
        self.operate(ADD, EAX, Half::Rm(self.shared(shared::TABLE)));
        // cmp dword [eax + 8], the type
        self.code.extend([0x81, 0x40 | CMP << 3 | EAX, 8]);
        self.long(kind);
        self.jump_on(NOT_EQUAL, wrong);
        match slots {
            Some(slots) => {
                self.group(ADD, Rm::Reg(EBP), slot(slots));
                self.code.extend([0xff, 2 << 3 | EAX]);
                self.group(SUB, Rm::Reg(EBP), slot(slots));
            }
            None => self.code.extend([0xff, 4 << 3 | EAX]),
        }
    }

    fn exit(&mut self, stub: usize, cause: u32, operands: u32) {
        self.put_constant(self.shared(shared::CAUSE), cause);
        self.ins(0, 0x8d, EAX, Rm::Frame(slot(operands)));
        self.put(self.shared(shared::OPERANDS), EAX);
        self.byte(0xe8);
        let at = self.code.len();
        self.long(0);
        self.patch_call(at, stub);
    }
}
