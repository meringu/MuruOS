//! The instructions of aarch64
//!
//! x29 is the frame, x28 the shared block, x27 the memory of the program, x26 its size, and sp the stack of return addresses.
//! x14 to x17 and v31 are free between two calls of the functions here.

use crate::asm::*;
use alloc::vec::Vec;

const FRAME: u8 = 29;
const SHARED: u8 = 28;
const MEMORY: u8 = 27;
const LENGTH: u8 = 26;
const LINK: u8 = 30;
const ZERO: u8 = 31;
const X14: u8 = 14;
const X15: u8 = 15;
const X16: u8 = 16;
const X17: u8 = 17;

/// Conditions of jumps
const EQUAL: u32 = 0;
const NOT_EQUAL: u32 = 1;
const ABOVE_EQUAL: u32 = 2;
const NEGATIVE: u32 = 4;
const OVERFLOW: u32 = 6;
const ABOVE: u32 = 8;
const BELOW_EQUAL: u32 = 9;

#[derive(Default)]
pub struct A64 {
    code: Vec<u8>,
    /// Places of the labels of this function
    labels: Vec<Option<usize>>,
    fixes: Vec<(Fix, Label)>,
}

fn condition(cc: Cc) -> u32 {
    match cc {
        Cc::Eq => EQUAL,
        Cc::Ne => NOT_EQUAL,
        Cc::Lt => 11,
        Cc::Gt => 12,
        Cc::Le => 13,
        Cc::Ge => 10,
        Cc::Below => 3,
        Cc::Above => ABOVE,
        Cc::BelowEq => BELOW_EQUAL,
        Cc::AboveEq => ABOVE_EQUAL,
    }
}

fn wide_bit(wide: bool) -> u32 {
    (wide as u32) << 31
}

fn double_bit(wide: bool) -> u32 {
    (wide as u32) << 22
}

impl A64 {
    fn word(&mut self, w: u32) {
        self.code.extend(w.to_le_bytes());
    }

    /// An instruction with three registers
    fn rrr(&mut self, op: u32, d: u8, n: u8, m: u8) {
        self.word(op | (m as u32) << 16 | (n as u32) << 5 | d as u32);
    }

    fn rr(&mut self, op: u32, d: u8, n: u8) {
        self.word(op | (n as u32) << 5 | d as u32);
    }

    /// Moves a constant with always two instructions, so that it can be changed later.
    fn long_constant(&mut self, d: u8) -> usize {
        let at = self.code.len();
        self.word(0xd280_0000 | d as u32);
        self.word(0xf2a0_0000 | d as u32);
        at
    }

    /// `d = n + value`. Uses x17 if the value is large.
    fn add(&mut self, d: u8, n: u8, value: i64) {
        let (op, size) = if value < 0 { (0xd100_0000, -value) } else { (0x9100_0000, value) };
        if size < 4096 {
            if size > 0 || d != n {
                self.rr(op | (size as u32) << 10, d, n);
            }
        } else if size < 1 << 24 && size & 4095 == 0 {
            self.rr(op | 1 << 22 | (size as u32 >> 12) << 10, d, n);
        } else {
            self.constant(X17, value as u64);
            self.rrr(0x8b00_0000, d, n, X17);
        }
    }

    /// Loads or stores 8 bytes, or 4 if `op` is for them, at a place that is a multiple of the size.
    fn at(&mut self, op: u32, size: u32, r: u8, base: u8, at: u32) {
        if at / size < 4096 {
            self.rr(op | (at / size) << 10, r, base);
        } else {
            self.constant(X17, at as u64);
            // The form with a register for the distance has the same bits for the size, the kind and the direction.
            let kind = op & 0xc4c0_0000;
            self.rrr(kind | 0x3820_6800, r, base, X17);
        }
    }

    fn jump_on(&mut self, condition: u32, to: Label) {
        self.fixes.push((Fix::Jump(self.code.len()), to));
        self.word(0x5400_0000 | condition);
    }

    /// The operand in a register, which is x17 if it isn't in one
    fn operand(&mut self, b: Src, wide: bool) -> u8 {
        match b {
            Src::Reg(r) => return r,
            Src::Slot(s) => self.load_slot(X17, s, wide),
            Src::Imm(n) => self.constant(X17, if wide { n as i64 as u64 } else { n as u32 as u64 }),
        }
        X17
    }

    fn compare(&mut self, c: Compare) {
        let bit = wide_bit(c.wide);
        match c.b {
            Src::Imm(n @ 0..=4095) => self.rr(0x7100_0000 | bit | (n as u32) << 10, ZERO, c.a),
            Src::Imm(n @ -4095..=-1) => self.rr(0x3100_0000 | bit | (-n as u32) << 10, ZERO, c.a),
            b => {
                let b = self.operand(b, c.wide);
                self.rrr(0x6b00_0000 | bit, ZERO, c.a, b);
            }
        }
    }

    /// 1 if the condition is met, otherwise 0
    fn set_if(&mut self, condition: u32, d: u8) {
        self.word(0x1a9f_07e0 | (condition ^ 1) << 12 | d as u32);
    }

    /// Checks that a part of the memory is there. Gives the register with its place.
    fn place(&mut self, at: u8, offset: u64, bytes: u8, outside: Label) -> u8 {
        let mut place = at;
        if offset > 0 {
            self.add(X16, at, offset as i64);
            place = X16;
        }
        self.add(X15, place, bytes as i64);
        self.rrr(0xeb00_0000, ZERO, X15, LENGTH);
        self.jump_on(ABOVE, outside);
        place
    }

    /// Takes a part of the bits, and moves it to the start or away from it.
    fn bits(&mut self, signed: bool, wide: bool, d: u8, n: u8, (rotate, last): (u32, u32)) {
        let op = if wide { 0xd340_0000 } else { 0x5300_0000 };
        let op = if signed { op & !0x4000_0000 } else { op };
        self.rr(op | rotate << 16 | last << 10, d, n);
    }

    fn save_all(&mut self, load: bool) {
        let (op, float) = if load { (0xf940_0000, 0xfd40_0000) } else { (0xf900_0000, 0xfd00_0000) };
        for (i, &r) in Self::PINNED.iter().enumerate() {
            self.at(op, 8, r, SHARED, shared::SAVED + i as u32 * 8);
        }
        for (i, &r) in Self::FLOAT_PINNED.iter().enumerate() {
            self.at(float, 8, r, SHARED, shared::SAVED + (16 + i as u32) * 8);
        }
    }

    /// Keeps the registers of the kernel on its stack, or gives them back.
    fn save_kernel(&mut self, load: bool) {
        let (op, float) = if load { (0xf940_0000, 0xfd40_0000) } else { (0xf900_0000, 0xfd00_0000) };
        for i in 0..12 {
            self.at(op, 8, 19 + i as u8, ZERO, i * 8);
        }
        for i in 0..8 {
            self.at(float, 8, 8 + i as u8, ZERO, (12 + i) * 8);
        }
    }

    fn call_register(&mut self, r: u8, link: bool) {
        self.rr(if link { 0xd63f_0000 } else { 0xd61f_0000 }, 0, r);
    }
}

impl Asm for A64 {
    const POOL: &'static [u8] = &[0, 1, 2, 3, 4, 5, 6, 7];
    const PINNED: &'static [u8] = &[19, 20, 21, 22, 23, 24, 25, 9, 10, 11];
    const FLOAT_POOL: &'static [u8] = &[0, 1, 2, 3, 4, 5, 6, 7];
    const FLOAT_PINNED: &'static [u8] = &[8, 9, 10, 11, 12, 13, 14, 15, 16, 17];
    const RETURN: usize = 16;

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
        const TOO_LONG: &str = "a function is too long";
        for (fix, label) in self.fixes.drain(..) {
            let to = self.labels[label.0 as usize].ok_or("a label has no place")? as i64;
            let (at, value) = match fix {
                Fix::Entry(at, start) => (at, (to - start as i64) as u32),
                Fix::Jump(at) => {
                    let far = (to - at as i64) >> 2;
                    let word = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
                    let bits = if word >> 26 == 5 { 26 } else { 19 };
                    if far >= 1 << (bits - 1) || far < -(1 << (bits - 1)) {
                        return Err(TOO_LONG);
                    }
                    let far = far as u32 & ((1 << bits) - 1);
                    (at, word | if bits == 26 { far } else { far << 5 })
                }
            };
            self.code[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        self.labels.clear();
        Ok(())
    }

    fn patch_call(&mut self, at: usize, to: usize) {
        let word = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap()) & 0xfc00_0000;
        let far = ((to as i64 - at as i64) >> 2) as u32 & 0x03ff_ffff;
        self.code[at..at + 4].copy_from_slice(&(word | far).to_le_bytes());
    }

    fn patch_number(&mut self, at: usize, to: u32) {
        for (at, half) in [(at, to & 0xffff), (at + 4, to >> 16)] {
            let word = u32::from_le_bytes(self.code[at..at + 4].try_into().unwrap());
            let word = word & !(0xffff << 5) | half << 5;
            self.code[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    fn stubs(&mut self) -> Stubs {
        const KEPT: i64 = 20 * 8;
        // The kernel calls this with the block in x0.
        let enter = self.here();
        self.add(ZERO, ZERO, -KEPT);
        self.save_kernel(false);
        self.copy(SHARED, 0);
        self.add(X16, ZERO, 0);
        self.store_shared(shared::KERNEL, X16);
        self.load_shared(X16, shared::RETURNS);
        self.add(ZERO, X16, 0);
        self.load_shared(FRAME, shared::FRAME);
        self.load_shared(MEMORY, shared::MEMORY);
        self.load_shared(LENGTH, shared::LENGTH);
        self.save_all(true);
        self.load_shared(X16, shared::NEXT);
        // The first function returns to the last part here. For all others this register has no meaning now.
        let back = self.here();
        self.word(0);
        self.call_register(X16, false);
        // Programs call this one.
        let exit = self.here();
        self.store_shared(shared::NEXT, LINK);
        self.save_all(false);
        self.add(X16, ZERO, 0);
        self.store_shared(shared::RETURNS, X16);
        self.store_shared(shared::FRAME, FRAME);
        self.load_shared(X16, shared::KERNEL);
        self.add(ZERO, X16, 0);
        self.save_kernel(true);
        self.add(ZERO, ZERO, KEPT);
        self.word(0xd65f_03c0);
        let done = self.here();
        // adr x30, [the last part]
        let far = (done - back) as u32;
        self.code[back..back + 4].copy_from_slice(&(0x1000_0000 | (far >> 2) << 5 | LINK as u32).to_le_bytes());
        self.exit(exit, 0, 0);
        self.word(0xd420_0000);
        Stubs { enter, exit, done }
    }

    fn copy(&mut self, d: u8, s: u8) {
        if d != s {
            self.rrr(0xaa00_0000, d, ZERO, s);
        }
    }

    fn constant(&mut self, d: u8, value: u64) {
        let halves = [value as u16, (value >> 16) as u16, (value >> 32) as u16, (value >> 48) as u16];
        // Starts with zeros or ones, whichever leaves less to change.
        let ones = halves.iter().filter(|&&h| h == 0xffff).count() > halves.iter().filter(|&&h| h == 0).count();
        let rest = if ones { 0xffff } else { 0 };
        let mut first = true;
        for (i, &half) in halves.iter().enumerate() {
            if half == rest && !(first && i == 3) {
                continue;
            }
            let (op, half) = match (first, ones) {
                (true, true) => (0x9280_0000, !half),
                (true, false) => (0xd280_0000, half),
                _ => (0xf280_0000, half),
            };
            self.word(op | (i as u32) << 21 | (half as u32) << 5 | d as u32);
            first = false;
        }
    }

    fn load_slot(&mut self, d: u8, slot: u32, wide: bool) {
        if wide {
            self.at(0xf940_0000, 8, d, FRAME, slot * 8);
        } else {
            self.at(0xb940_0000, 4, d, FRAME, slot * 8);
        }
    }

    fn store_slot(&mut self, slot: u32, s: u8) {
        self.at(0xf900_0000, 8, s, FRAME, slot * 8);
    }

    fn store_constant(&mut self, slot: u32, value: u64, _: bool) {
        if value == 0 {
            return self.store_slot(slot, ZERO);
        }
        self.constant(X16, value);
        self.store_slot(slot, X16);
    }

    fn copy_slot(&mut self, to: u32, from: u32, _: bool) {
        if to != from {
            self.load_slot(X16, from, true);
            self.store_slot(to, X16);
        }
    }

    fn float_copy(&mut self, d: u8, s: u8) {
        if d != s {
            self.rr(0x1e60_4000, d, s);
        }
    }

    fn load_float(&mut self, d: u8, slot: u32) {
        self.at(0xfd40_0000, 8, d, FRAME, slot * 8);
    }

    fn store_float(&mut self, slot: u32, s: u8) {
        self.at(0xfd00_0000, 8, s, FRAME, slot * 8);
    }

    fn bits_to_float(&mut self, d: u8, s: u8) {
        self.rr(0x9e67_0000, d, s);
    }

    fn float_bits(&mut self, d: u8, s: u8, wide: bool) {
        self.rr(if wide { 0x9e66_0000 } else { 0x1e26_0000 }, d, s);
    }

    fn alu(&mut self, op: Alu, wide: bool, d: u8, a: u8, b: Src) {
        let bit = wide_bit(wide);
        if let (Alu::Add | Alu::Sub, Src::Imm(n @ -4095..=4095)) = (op, b) {
            let add = (op == Alu::Add) == (n >= 0);
            let op = if add { 0x1100_0000 } else { 0x5100_0000 };
            return self.rr(op | bit | n.unsigned_abs() << 10, d, a);
        }
        let b = self.operand(b, wide);
        let op = match op {
            Alu::Add => 0x0b00_0000,
            Alu::Sub => 0x4b00_0000,
            Alu::And => 0x0a00_0000,
            Alu::Or => 0x2a00_0000,
            Alu::Xor => 0x4a00_0000,
            Alu::Mul => 0x1b00_7c00,
        };
        self.rrr(op | bit, d, a, b);
    }

    fn shift(&mut self, op: Shift, wide: bool, d: u8, a: u8, by: Src) {
        let size = if wide { 64 } else { 32 };
        if let Src::Imm(n) = by {
            let n = n as u32 & (size - 1);
            match op {
                Shift::Left => self.bits(false, wide, d, a, ((size - n) & (size - 1), size - 1 - n)),
                Shift::Right => self.bits(false, wide, d, a, (n, size - 1)),
                Shift::Signed => self.bits(true, wide, d, a, (n, size - 1)),
                Shift::RotateLeft | Shift::RotateRight => {
                    let n = if op == Shift::RotateLeft { (size - n) & (size - 1) } else { n };
                    self.rrr(if wide { 0x93c0_0000 } else { 0x1380_0000 } | n << 10, d, a, a);
                }
            }
            return;
        }
        let mut by = self.operand(by, false);
        let op = match op {
            Shift::Left => 0x1ac0_2000,
            Shift::Right => 0x1ac0_2400,
            Shift::Signed => 0x1ac0_2800,
            Shift::RotateRight => 0x1ac0_2c00,
            Shift::RotateLeft => {
                self.rrr(0x4b00_0000, X17, ZERO, by);
                by = X17;
                0x1ac0_2c00
            }
        };
        self.rrr(op | wide_bit(wide), d, a, by);
    }

    fn divide(&mut self, op: Divide, wide: bool, d: u8, a: u8, b: u8, traps: [Label; 2]) {
        let bit = wide_bit(wide);
        self.compare(Compare { cc: Cc::Eq, wide, a: b, b: Src::Imm(0) });
        self.jump_on(EQUAL, traps[0]);
        if op == Divide::Signed {
            // The smallest number divided by -1 is too large. It is the only one from which 1 can't be subtracted.
            self.compare(Compare { cc: Cc::Eq, wide, a: b, b: Src::Imm(-1) });
            let over = self.label();
            self.jump_on(NOT_EQUAL, over);
            self.compare(Compare { cc: Cc::Eq, wide, a, b: Src::Imm(1) });
            self.jump_on(OVERFLOW, traps[1]);
            self.bind(over);
        }
        let signed = matches!(op, Divide::Signed | Divide::SignedRest);
        let divide = if signed { 0x1ac0_0c00 } else { 0x1ac0_0800 };
        if matches!(op, Divide::Signed | Divide::Unsigned) {
            self.rrr(divide | bit, d, a, b);
        } else {
            self.rrr(divide | bit, X17, a, b);
            // d = a - x17 * b
            self.rrr(0x1b00_8000 | bit | (a as u32) << 10, d, X17, b);
        }
    }

    fn unary(&mut self, op: Unary, wide: bool, d: u8, a: u8) {
        let size = if wide { 0xc000_0000 } else { 0x4000_0000 };
        match op {
            Unary::Extend(bits) => self.bits(true, wide, d, a, (0, bits as u32 - 1)),
            Unary::Low => self.rrr(0x2a00_0000, d, ZERO, a),
            Unary::LeadingZeros => self.rr(0x1ac0_1000 | size, d, a),
            Unary::TrailingZeros => {
                // Reverses the bits first.
                self.rr(0x1ac0_0000 | size, X16, a);
                self.rr(0x1ac0_1000 | size, d, X16);
            }
        }
    }

    fn set(&mut self, compare: Compare, d: u8) {
        self.compare(compare);
        self.set_if(condition(compare.cc), d);
    }

    fn copy_if(&mut self, compare: Compare, d: u8, s: u8) {
        self.compare(compare);
        self.rrr(0x9a80_0000 | condition(compare.cc) << 12, d, s, d);
    }

    fn jump(&mut self, to: Label) {
        self.fixes.push((Fix::Jump(self.code.len()), to));
        self.word(0x1400_0000);
    }

    fn jump_if(&mut self, compare: Compare, to: Label) {
        self.compare(compare);
        self.jump_on(condition(compare.cc), to);
    }

    fn jump_table(&mut self, number: u8, to: &[Label]) {
        let (last, table) = to.split_last().unwrap();
        self.constant(X17, table.len() as u64);
        self.rrr(0xeb00_0000, ZERO, number, X17);
        self.jump_on(ABOVE_EQUAL, *last);
        // adr x16, [the table, which starts 4 instructions further]
        self.word(0x1000_0000 | 4 << 5 | X16 as u32);
        // ldrsw x17, [x16, number * 4]
        self.rrr(0xb8a0_7800, X17, X16, number);
        self.rrr(0x8b00_0000, X16, X16, X17);
        self.call_register(X16, false);
        let start = self.code.len();
        for &label in table {
            self.fixes.push((Fix::Entry(self.code.len(), start), label));
            self.word(0);
        }
    }

    fn float(&mut self, op: Float, wide: bool, d: u8, a: u8, b: u8) {
        let op = match op {
            Float::Add => 0x1e20_2800,
            Float::Sub => 0x1e20_3800,
            Float::Mul => 0x1e20_0800,
            Float::Div => 0x1e20_1800,
            Float::Min => 0x1e20_5800,
            Float::Max => 0x1e20_4800,
        };
        self.rrr(op | double_bit(wide), d, a, b);
    }

    fn root(&mut self, wide: bool, d: u8, a: u8) {
        self.rr(0x1e21_c000 | double_bit(wide), d, a);
    }

    fn float_set(&mut self, cc: Cc, wide: bool, d: u8, a: u8, b: u8) {
        self.rrr(0x1e20_2000 | double_bit(wide), 0, a, b);
        // None of these is met if one isn't a number, except "not equal".
        let condition = match cc {
            Cc::Lt => NEGATIVE,
            Cc::Le => BELOW_EQUAL,
            other => condition(other),
        };
        self.set_if(condition, d);
    }

    fn int_to_float(&mut self, wide_from: bool, wide: bool, d: u8, a: u8) {
        self.rr(0x1e22_0000 | wide_bit(wide_from) | double_bit(wide), d, a);
    }

    fn resize_float(&mut self, to_wide: bool, d: u8, a: u8) {
        self.rr(if to_wide { 0x1e22_c000 } else { 0x1e62_4000 }, d, a);
    }

    fn load(&mut self, d: u8, at: u8, offset: u64, bytes: u8, sign: u8, outside: Label) {
        let place = self.place(at, offset, bytes, outside);
        let kind = match sign {
            64 if bytes < 8 => 0x3880_0000,
            32 if bytes < 4 => 0x38c0_0000,
            _ => 0x3840_0000,
        };
        self.rrr(kind | 0x0020_6800 | bytes.trailing_zeros() << 30, d, MEMORY, place);
    }

    fn store(&mut self, s: u8, at: u8, offset: u64, bytes: u8, outside: Label) {
        let place = self.place(at, offset, bytes, outside);
        self.rrr(0x3820_6800 | bytes.trailing_zeros() << 30, s, MEMORY, place);
    }

    fn float_load(&mut self, d: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let place = self.place(at, offset, if wide { 8 } else { 4 }, outside);
        self.rrr(0xbc60_6800 | (wide as u32) << 30, d, MEMORY, place);
    }

    fn float_store(&mut self, s: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let place = self.place(at, offset, if wide { 8 } else { 4 }, outside);
        self.rrr(0xbc20_6800 | (wide as u32) << 30, s, MEMORY, place);
    }

    fn load_shared(&mut self, d: u8, at: u32) {
        self.at(0xf940_0000, 8, d, SHARED, at);
    }

    fn store_shared(&mut self, at: u32, s: u8) {
        self.at(0xf900_0000, 8, s, SHARED, at);
    }

    fn load_shared_float(&mut self, d: u8, at: u32) {
        self.at(0xfd40_0000, 8, d, SHARED, at);
    }

    fn store_shared_float(&mut self, at: u32, s: u8) {
        self.at(0xfd00_0000, 8, s, SHARED, at);
    }

    fn enter(&mut self) {
        // str x30, [sp, -16]!
        self.word(0xf81f_0ffe);
    }

    fn leave(&mut self) {
        self.leave_for();
        self.word(0xd65f_03c0);
    }

    fn leave_for(&mut self) {
        // ldr x30, [sp], 16
        self.word(0xf841_07fe);
    }

    fn check_stack(&mut self, full: Label) -> usize {
        let at = self.long_constant(X17);
        self.rrr(0x8b00_0000, X17, FRAME, X17);
        self.load_shared(X16, shared::LIMIT);
        self.rrr(0xeb00_0000, ZERO, X17, X16);
        self.jump_on(ABOVE, full);
        at
    }

    fn spend(&mut self, over: Label) -> usize {
        self.load_shared(X16, shared::FUEL);
        let at = self.long_constant(X17);
        self.rrr(0xeb00_0000, X16, X16, X17);
        self.store_shared(shared::FUEL, X16);
        self.jump_on(NEGATIVE, over);
        at
    }

    fn call(&mut self, slots: u32) -> usize {
        self.add(FRAME, FRAME, slots as i64 * 8);
        let at = self.code.len();
        self.word(0x9400_0000);
        self.add(FRAME, FRAME, slots as i64 * -8);
        at
    }

    fn jump_to_function(&mut self) -> usize {
        self.word(0x1400_0000);
        self.code.len() - 4
    }

    fn call_table(&mut self, number: u8, kind: u32, slots: Option<u32>, outside: Label, wrong: Label) {
        self.load_shared(X16, shared::TABLE_LENGTH);
        self.rrr(0xeb00_0000, ZERO, number, X16);
        self.jump_on(ABOVE_EQUAL, outside);
        // Each entry has 16 bytes: the place of the function, and its type.
        self.load_shared(X16, shared::TABLE);
        self.rrr(0x8b00_0000 | 4 << 10, X16, X16, number);
        self.at(0xf940_0000, 8, X14, X16, 8);
        self.constant(X17, kind as u64);
        self.rrr(0xeb00_0000, ZERO, X14, X17);
        self.jump_on(NOT_EQUAL, wrong);
        self.at(0xf940_0000, 8, X16, X16, 0);
        match slots {
            Some(slots) => {
                self.add(FRAME, FRAME, slots as i64 * 8);
                self.call_register(X16, true);
                self.add(FRAME, FRAME, slots as i64 * -8);
            }
            None => self.call_register(X16, false),
        }
    }

    fn exit(&mut self, stub: usize, cause: u32, slot: u32) {
        self.constant(X16, cause as u64);
        self.store_shared(shared::CAUSE, X16);
        self.add(X16, FRAME, slot as i64 * 8);
        self.store_shared(shared::OPERANDS, X16);
        let at = self.code.len();
        self.word(0x9400_0000);
        self.patch_call(at, stub);
    }
}
