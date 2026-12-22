//! The instructions of x86_64
//!
//! rbp is the frame, r15 the shared block, r14 the memory of the program, and rsp the stack of return addresses. rax, rcx and
//! rdx, and xmm14, are free between two calls of the functions here. Only what every processor of the kind has is
//! used, up to SSE2.

use crate::asm::*;
use alloc::vec::Vec;

const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;
const RBX: u8 = 3;
const RSP: u8 = 4;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const FRAME: u8 = RBP;
const MEMORY: u8 = 14;
const SHARED: u8 = 15;
const X14: u8 = 14;

/// Conditions of jumps
const OVERFLOW: u8 = 0;
const BELOW: u8 = 2;
const EQUAL: u8 = 4;
const NOT_EQUAL: u8 = 5;
const ABOVE: u8 = 7;
const SIGN: u8 = 8;
const PARITY: u8 = 10;

#[derive(Default)]
pub struct X64 {
    code: Vec<u8>,
    /// Places of the labels of this function
    labels: Vec<Option<usize>>,
    fixes: Vec<(Fix, Label)>,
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
        Cc::AboveEq => 3,
    }
}

impl X64 {
    fn byte(&mut self, b: u8) {
        self.code.push(b);
    }

    fn long(&mut self, n: u32) {
        self.code.extend(n.to_le_bytes());
    }

    /// The part before an instruction that makes it wide or reaches the registers from 8 on
    fn rex(&mut self, wide: bool, reg: u8, index: u8, base: u8, always: bool) {
        let b = 0x40 | (wide as u8) << 3 | (reg >> 3) << 2 | (index >> 3) << 1 | base >> 3;
        if b != 0x40 || always {
            self.byte(b);
        }
    }

    /// An instruction with two registers. `prefix` 0 is none, and `op` can have 0x0f in the upper byte.
    fn rr(&mut self, prefix: u8, op: u16, wide: bool, reg: u8, rm: u8) {
        self.rr_byte(prefix, op, wide, reg, rm, false);
    }

    fn rr_byte(&mut self, prefix: u8, op: u16, wide: bool, reg: u8, rm: u8, always: bool) {
        if prefix != 0 {
            self.byte(prefix);
        }
        self.rex(wide, reg, 0, rm, always);
        self.op(op);
        self.byte(0xc0 | (reg & 7) << 3 | rm & 7);
    }

    fn op(&mut self, op: u16) {
        if op > 0xff {
            self.byte((op >> 8) as u8);
        }
        self.byte(op as u8);
    }

    /// An instruction with a register and a place in memory
    fn rm(&mut self, prefix: u8, op: u16, wide: bool, reg: u8, base: u8, at: i32) {
        if prefix != 0 {
            self.byte(prefix);
        }
        self.rex(wide, reg, 0, base, false);
        self.op(op);
        let short = i8::try_from(at).is_ok();
        self.byte(if short { 0x40 } else { 0x80 } | (reg & 7) << 3 | base & 7);
        if base & 7 == RSP {
            self.byte(0x24);
        }
        if short {
            self.byte(at as u8);
        } else {
            self.long(at as u32);
        }
    }

    /// The same with a second register that is added to the place
    fn rmi(&mut self, prefix: u8, op: u16, wide: bool, reg: u8, (base, index, at): (u8, u8, i32), always: bool) {
        if prefix != 0 {
            self.byte(prefix);
        }
        self.rex(wide, reg, index, base, always);
        self.op(op);
        let short = i8::try_from(at).is_ok();
        self.byte(if short { 0x44 } else { 0x84 } | (reg & 7) << 3);
        self.byte((index & 7) << 3 | base & 7);
        if short {
            self.byte(at as u8);
        } else {
            self.long(at as u32);
        }
    }

    fn slot(slot: u32) -> i32 {
        slot as i32 * 8
    }

    fn jump_on(&mut self, condition: u8, to: Label) {
        self.op(0x0f80 | condition as u16);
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

    /// `op` is the number of the operation in the group of 0x81.
    fn group(&mut self, op: u8, wide: bool, a: u8, b: Src) {
        match b {
            Src::Reg(b) => self.rr(0, (op << 3 | 3) as u16, wide, a, b),
            Src::Slot(s) => self.rm(0, (op << 3 | 3) as u16, wide, a, FRAME, X64::slot(s)),
            Src::Imm(n) => {
                self.rex(wide, 0, 0, a, false);
                let short = i8::try_from(n).is_ok();
                self.byte(if short { 0x83 } else { 0x81 });
                self.byte(0xc0 | op << 3 | a & 7);
                if short {
                    self.byte(n as u8);
                } else {
                    self.long(n as u32);
                }
            }
        }
    }

    fn compare(&mut self, c: Compare) {
        if c.b == Src::Imm(0) {
            self.rr(0, 0x85, c.wide, c.a, c.a);
        } else {
            self.group(7, c.wide, c.a, c.b);
        }
    }

    fn set_byte(&mut self, condition: u8, d: u8) {
        self.rr_byte(0, 0x0f90 | condition as u16, false, 0, d, true);
    }

    /// Checks that a part of the memory is there. Gives the place of it.
    fn place(&mut self, at: u8, offset: u64, bytes: u8, outside: Label) -> (u8, u8, i32) {
        let end = offset + bytes as u64;
        let near = i32::try_from(end).is_ok();
        if near {
            self.rm(0, 0x8d, true, RAX, at, end as i32);
        } else {
            self.constant(RAX, end);
            self.rr(0, 0x03, true, RAX, at);
        }
        self.rm(0, 0x3b, true, RAX, SHARED, shared::LENGTH as i32);
        self.jump_on(ABOVE, outside);
        if near {
            (MEMORY, at, offset as i32)
        } else {
            (MEMORY, RAX, -(bytes as i32))
        }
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
        self.rr(if wide { 0x66 } else { 0 }, 0x0f2e, false, a, b);
    }

    fn move_frame(&mut self, bytes: i32) {
        self.group(0, true, FRAME, Src::Imm(bytes));
    }

    fn save_all(&mut self, load: bool) {
        for (i, &r) in Self::PINNED.iter().enumerate() {
            let at = shared::SAVED + i as u32 * 8;
            if load {
                self.load_shared(r, at)
            } else {
                self.store_shared(at, r)
            }
        }
        for (i, &r) in Self::FLOAT_PINNED.iter().enumerate() {
            let at = shared::SAVED + (16 + i as u32) * 8;
            if load {
                self.load_shared_float(r, at)
            } else {
                self.store_shared_float(at, r)
            }
        }
    }

    fn push(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0x50 | r & 7);
    }

    fn pop(&mut self, r: u8) {
        self.rex(false, 0, 0, r, false);
        self.byte(0x58 | r & 7);
    }

    /// Writes 32 bits to the shared block.
    fn shared_constant(&mut self, at: u32, n: u32) {
        self.rm(0, 0xc7, false, 0, SHARED, at as i32);
        self.long(n);
    }
}

impl Asm for X64 {
    const POOL: &'static [u8] = &[RSI, RDI, 8, 9];
    const PINNED: &'static [u8] = &[RBX, 12, 13, 10, 11];
    const FLOAT_POOL: &'static [u8] = &[0, 1, 2, 3, 4, 5, 6];
    const FLOAT_PINNED: &'static [u8] = &[7, 8, 9, 10, 11, 12, 13];

    const RETURN: usize = 8;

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
            let to = self.labels[label.0 as usize].ok_or("a label has no place")? as i64;
            let (at, from) = match fix {
                Fix::Jump(at) => (at, at + 4),
                Fix::Entry(at, start) => (at, start),
            };
            let far = i32::try_from(to - from as i64).map_err(|_| "a function is too long")?;
            self.code[at..at + 4].copy_from_slice(&far.to_le_bytes());
        }
        self.labels.clear();
        Ok(())
    }

    fn patch_call(&mut self, at: usize, to: usize) {
        let far = (to as i64 - at as i64 - 4) as i32;
        self.code[at..at + 4].copy_from_slice(&far.to_le_bytes());
    }

    fn patch_number(&mut self, at: usize, to: u32) {
        self.code[at..at + 4].copy_from_slice(&to.to_le_bytes());
    }

    fn stubs(&mut self) -> Stubs {
        const KEPT: [u8; 6] = [RBX, RBP, 12, 13, 14, 15];
        // The kernel calls this with the block in rdi.
        let enter = self.here();
        KEPT.iter().for_each(|&r| self.push(r));
        self.copy(SHARED, RDI);
        self.store_shared(shared::KERNEL, RSP);
        self.load_shared(RSP, shared::RETURNS);
        self.load_shared(FRAME, shared::FRAME);
        self.load_shared(MEMORY, shared::MEMORY);
        self.save_all(true);
        self.rm(0, 0xff, false, 4, SHARED, shared::NEXT as i32);
        // Programs call this one. It takes the return address from the stack.
        let exit = self.here();
        self.pop(RAX);
        self.store_shared(shared::NEXT, RAX);
        self.save_all(false);
        self.store_shared(shared::RETURNS, RSP);
        self.store_shared(shared::FRAME, FRAME);
        self.load_shared(RSP, shared::KERNEL);
        KEPT.iter().rev().for_each(|&r| self.pop(r));
        self.byte(0xc3);
        let done = self.here();
        self.exit(exit, 0, 0);
        self.byte(0xcc);
        Stubs { enter, exit, done }
    }

    fn copy(&mut self, d: u8, s: u8) {
        if d != s {
            self.rr(0, 0x8b, true, d, s);
        }
    }

    fn constant(&mut self, d: u8, value: u64) {
        if value == 0 {
            self.rr(0, 0x33, false, d, d);
        } else if value >> 32 == 0 {
            self.rex(false, 0, 0, d, false);
            self.byte(0xb8 | d & 7);
            self.long(value as u32);
        } else if value as i64 >> 31 == -1 {
            self.rex(true, 0, 0, d, false);
            self.byte(0xc7);
            self.byte(0xc0 | d & 7);
            self.long(value as u32);
        } else {
            self.rex(true, 0, 0, d, false);
            self.byte(0xb8 | d & 7);
            self.code.extend(value.to_le_bytes());
        }
    }

    fn load_slot(&mut self, d: u8, slot: u32, wide: bool) {
        self.rm(0, 0x8b, wide, d, FRAME, X64::slot(slot));
    }

    fn store_slot(&mut self, slot: u32, s: u8) {
        self.rm(0, 0x89, true, s, FRAME, X64::slot(slot));
    }

    fn store_constant(&mut self, slot: u32, value: u64, _: bool) {
        if value as i64 as i32 as i64 == value as i64 {
            self.rm(0, 0xc7, true, 0, FRAME, X64::slot(slot));
            self.long(value as u32);
        } else {
            self.constant(RAX, value);
            self.store_slot(slot, RAX);
        }
    }

    fn copy_slot(&mut self, to: u32, from: u32, _: bool) {
        if to != from {
            self.load_slot(RAX, from, true);
            self.store_slot(to, RAX);
        }
    }

    fn float_copy(&mut self, d: u8, s: u8) {
        if d != s {
            self.rr(0, 0x0f28, false, d, s);
        }
    }

    fn load_float(&mut self, d: u8, slot: u32) {
        self.rm(0xf2, 0x0f10, false, d, FRAME, X64::slot(slot));
    }

    fn store_float(&mut self, slot: u32, s: u8) {
        self.rm(0xf2, 0x0f11, false, s, FRAME, X64::slot(slot));
    }

    fn bits_to_float(&mut self, d: u8, s: u8) {
        self.rr(0x66, 0x0f6e, true, d, s);
    }

    fn float_bits(&mut self, d: u8, s: u8, wide: bool) {
        self.rr(0x66, 0x0f7e, wide, s, d);
    }

    fn alu(&mut self, op: Alu, wide: bool, d: u8, a: u8, b: Src) {
        let group = match op {
            Alu::Add => 0,
            Alu::Or => 1,
            Alu::And => 4,
            Alu::Sub => 5,
            Alu::Xor => 6,
            Alu::Mul => {
                match b {
                    Src::Imm(n) => {
                        self.rr(0, 0x69, wide, d, a);
                        self.long(n as u32);
                    }
                    Src::Reg(b) if b == d => self.rr(0, 0x0faf, wide, d, a),
                    Src::Reg(b) => {
                        self.copy(d, a);
                        self.rr(0, 0x0faf, wide, d, b);
                    }
                    Src::Slot(s) => {
                        self.copy(d, a);
                        self.rm(0, 0x0faf, wide, d, FRAME, X64::slot(s));
                    }
                }
                return;
            }
        };
        match (op, b) {
            // Sums can go to a third register.
            (Alu::Add, Src::Reg(b)) if d != a && d != b => {
                self.rex(wide, d, b, a, false);
                self.byte(0x8d);
                // With this form the base can be any register.
                self.byte(0x44 | (d & 7) << 3);
                self.byte((b & 7) << 3 | a & 7);
                self.byte(0);
            }
            (Alu::Add, Src::Imm(n)) if d != a => self.rm(0, 0x8d, wide, d, a, n),
            (Alu::Sub, Src::Reg(b)) if d == b && d != a => {
                self.copy(RAX, a);
                self.group(group, wide, RAX, Src::Reg(b));
                self.copy(d, RAX);
            }
            (_, Src::Reg(b)) if d == b => self.group(group, wide, d, Src::Reg(a)),
            _ => {
                self.copy(d, a);
                self.group(group, wide, d, b);
            }
        }
    }

    fn shift(&mut self, op: Shift, wide: bool, d: u8, a: u8, by: Src) {
        let which = match op {
            Shift::Left => 4,
            Shift::Right => 5,
            Shift::Signed => 7,
            Shift::RotateLeft => 0,
            Shift::RotateRight => 1,
        };
        match by {
            Src::Imm(n) => {
                self.copy(d, a);
                self.rr(0, 0xc1, wide, which, d);
                self.byte(n as u8);
                if !wide && n & 31 == 0 {
                    // Then the processor may leave the upper half as it is.
                    self.rr(0, 0x8b, false, d, d);
                }
                return;
            }
            Src::Reg(b) => self.rr(0, 0x8b, false, RCX, b),
            Src::Slot(s) => self.load_slot(RCX, s, false),
        }
        self.copy(d, a);
        self.rr(0, 0xd3, wide, which, d);
    }

    fn divide(&mut self, op: Divide, wide: bool, d: u8, a: u8, b: u8, traps: [Label; 2]) {
        self.rr(0, 0x85, wide, b, b);
        self.jump_on(EQUAL, traps[0]);
        let signed = matches!(op, Divide::Signed | Divide::SignedRest);
        self.copy(RAX, a);
        let mut end = None;
        if signed {
            // The smallest number divided by -1 is too large, which would be an exception of the processor.
            self.group(7, wide, b, Src::Imm(-1));
            let other = self.short_jump(Some(NOT_EQUAL));
            if op == Divide::Signed {
                // Negates it, and notices if that isn't possible.
                self.rr(0, 0xf7, wide, 3, RAX);
                self.jump_on(OVERFLOW, traps[1]);
            } else {
                self.constant(RDX, 0);
            }
            end = Some(self.short_jump(None));
            self.land(other);
            self.rex(wide, 0, 0, 0, false);
            self.byte(0x99);
            self.rr(0, 0xf7, wide, 7, b);
        } else {
            self.constant(RDX, 0);
            self.rr(0, 0xf7, wide, 6, b);
        }
        if let Some(end) = end {
            self.land(end);
        }
        self.copy(d, if matches!(op, Divide::Signed | Divide::Unsigned) { RAX } else { RDX });
    }

    fn unary(&mut self, op: Unary, wide: bool, d: u8, a: u8) {
        let bits = if wide { 64 } else { 32 };
        match op {
            Unary::Extend(8) => self.rr_byte(0, 0x0fbe, wide, d, a, true),
            Unary::Extend(16) => self.rr(0, 0x0fbf, wide, d, a),
            Unary::Extend(_) => self.rr(0, 0x63, true, d, a),
            Unary::Low => self.rr(0, 0x8b, false, d, a),
            Unary::LeadingZeros | Unary::TrailingZeros => {
                let leading = op == Unary::LeadingZeros;
                // Gives the place of a bit, or sets the flag if there is none.
                self.constant(RCX, if leading { bits * 2 - 1 } else { bits });
                self.rr(0, if leading { 0x0fbd } else { 0x0fbc }, wide, RAX, a);
                self.rr(0, 0x0f40 | EQUAL as u16, wide, RAX, RCX);
                if leading {
                    self.group(6, false, RAX, Src::Imm(bits as i32 - 1));
                }
                self.copy(d, RAX);
            }
        }
    }

    fn set(&mut self, compare: Compare, d: u8) {
        self.compare(compare);
        self.set_byte(condition(compare.cc), RAX);
        self.rr(0, 0x0fb6, false, d, RAX);
    }

    fn copy_if(&mut self, compare: Compare, d: u8, s: u8) {
        self.compare(compare);
        self.rr(0, 0x0f40 | condition(compare.cc) as u16, true, d, s);
    }

    fn jump(&mut self, to: Label) {
        self.byte(0xe9);
        self.fix(to);
    }

    fn jump_if(&mut self, compare: Compare, to: Label) {
        self.compare(compare);
        self.jump_on(condition(compare.cc), to);
    }

    fn jump_table(&mut self, number: u8, to: &[Label]) {
        let (last, table) = to.split_last().unwrap();
        self.group(7, false, number, Src::Imm(table.len() as i32));
        self.jump_on(3, *last);
        // lea rax, [the table]
        self.code.extend([0x48, 0x8d, 0x05]);
        let place = self.code.len();
        self.long(0);
        // movsxd rcx, [rax + number * 4]
        self.rex(true, RCX, number, RAX, false);
        self.code.extend([0x63, 0x0c, 0x80 | (number & 7) << 3]);
        self.rr(0, 0x03, true, RAX, RCX);
        self.rr(0, 0xff, false, 4, RAX);
        let start = self.code.len();
        self.patch_number(place, (start - place - 4) as u32);
        for &label in table {
            self.fixes.push((Fix::Entry(self.code.len(), start), label));
            self.long(0);
        }
    }

    fn float(&mut self, op: Float, wide: bool, d: u8, a: u8, b: u8) {
        let prefix = X64::float_prefix(wide);
        let code = match op {
            Float::Add => 0x0f58,
            Float::Mul => 0x0f59,
            Float::Sub => 0x0f5c,
            Float::Div => 0x0f5e,
            Float::Min | Float::Max => {
                // The instructions treat zeros and what isn't a number in their own way.
                self.float_copy(X14, a);
                self.float_compare(wide, X14, b);
                let nan = self.short_jump(Some(PARITY));
                let different = self.short_jump(Some(NOT_EQUAL));
                // Equal: -0 is less than 0.
                self.rr(0, if op == Float::Min { 0x0f56 } else { 0x0f54 }, false, X14, b);
                let end1 = self.short_jump(None);
                self.land(nan);
                self.rr(prefix, 0x0f58, false, X14, b);
                let end2 = self.short_jump(None);
                self.land(different);
                self.rr(prefix, if op == Float::Min { 0x0f5d } else { 0x0f5f }, false, X14, b);
                self.land(end1);
                self.land(end2);
                self.float_copy(d, X14);
                return;
            }
        };
        if d == b && d != a {
            self.float_copy(X14, a);
            self.rr(prefix, code, false, X14, b);
            self.float_copy(d, X14);
        } else {
            self.float_copy(d, a);
            self.rr(prefix, code, false, d, b);
        }
    }

    fn root(&mut self, wide: bool, d: u8, a: u8) {
        self.rr(X64::float_prefix(wide), 0x0f51, false, d, a);
    }

    fn float_set(&mut self, cc: Cc, wide: bool, d: u8, a: u8, b: u8) {
        match cc {
            Cc::Eq | Cc::Ne => {
                self.float_compare(wide, a, b);
                self.set_byte(condition(cc), RAX);
                self.set_byte(if cc == Cc::Eq { PARITY | 1 } else { PARITY }, RCX);
                self.rr(0, if cc == Cc::Eq { 0x23 } else { 0x0b }, false, RAX, RCX);
            }
            _ => {
                // "Above" is also false if one isn't a number.
                let (a, b) = if matches!(cc, Cc::Lt | Cc::Le) { (b, a) } else { (a, b) };
                self.float_compare(wide, a, b);
                self.set_byte(if matches!(cc, Cc::Lt | Cc::Gt) { ABOVE } else { 3 }, RAX);
            }
        }
        self.rr(0, 0x0fb6, false, d, RAX);
    }

    fn int_to_float(&mut self, wide_from: bool, wide: bool, d: u8, a: u8) {
        // Otherwise it would wait for the old value of the register.
        self.rr(0, 0x0f57, false, d, d);
        self.rr(X64::float_prefix(wide), 0x0f2a, wide_from, d, a);
    }

    fn resize_float(&mut self, to_wide: bool, d: u8, a: u8) {
        self.rr(X64::float_prefix(!to_wide), 0x0f5a, false, d, a);
    }

    fn load(&mut self, d: u8, at: u8, offset: u64, bytes: u8, sign: u8, outside: Label) {
        let place = self.place(at, offset, bytes, outside);
        let (op, wide) = match (bytes, sign) {
            (1, 0) => (0x0fb6, false),
            (2, 0) => (0x0fb7, false),
            (1, s) => (0x0fbe, s == 64),
            (2, s) => (0x0fbf, s == 64),
            (4, 64) => (0x63, true),
            (4, _) => (0x8b, false),
            _ => (0x8b, true),
        };
        self.rmi(0, op, wide, d, place, false);
    }

    fn store(&mut self, s: u8, at: u8, offset: u64, bytes: u8, outside: Label) {
        let place = self.place(at, offset, bytes, outside);
        let (prefix, op) = match bytes {
            1 => (0, 0x88),
            2 => (0x66, 0x89),
            _ => (0, 0x89),
        };
        self.rmi(prefix, op, bytes == 8, s, place, bytes == 1);
    }

    fn float_load(&mut self, d: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let place = self.place(at, offset, if wide { 8 } else { 4 }, outside);
        self.rmi(X64::float_prefix(wide), 0x0f10, false, d, place, false);
    }

    fn float_store(&mut self, s: u8, at: u8, offset: u64, wide: bool, outside: Label) {
        let place = self.place(at, offset, if wide { 8 } else { 4 }, outside);
        self.rmi(X64::float_prefix(wide), 0x0f11, false, s, place, false);
    }

    fn load_shared(&mut self, d: u8, at: u32) {
        self.rm(0, 0x8b, true, d, SHARED, at as i32);
    }

    fn store_shared(&mut self, at: u32, s: u8) {
        self.rm(0, 0x89, true, s, SHARED, at as i32);
    }

    fn load_shared_float(&mut self, d: u8, at: u32) {
        self.rm(0xf2, 0x0f10, false, d, SHARED, at as i32);
    }

    fn store_shared_float(&mut self, at: u32, s: u8) {
        self.rm(0xf2, 0x0f11, false, s, SHARED, at as i32);
    }

    fn enter(&mut self) {}

    fn leave(&mut self) {
        self.byte(0xc3);
    }

    fn leave_for(&mut self) {}

    fn check_stack(&mut self, full: Label) -> usize {
        // lea rax, [rbp + the size]
        self.code.extend([0x48, 0x8d, 0x85]);
        let at = self.code.len();
        self.long(0);
        self.rm(0, 0x3b, true, RAX, SHARED, shared::LIMIT as i32);
        self.jump_on(ABOVE, full);
        at
    }

    fn spend(&mut self, over: Label) -> usize {
        // sub qword [r15 + FUEL], the number
        self.rm(0, 0x81, true, 5, SHARED, shared::FUEL as i32);
        let at = self.code.len();
        self.long(0);
        self.jump_on(SIGN, over);
        at
    }

    fn call(&mut self, slots: u32) -> usize {
        self.move_frame(X64::slot(slots));
        self.byte(0xe8);
        let at = self.code.len();
        self.long(0);
        self.move_frame(-X64::slot(slots));
        at
    }

    fn jump_to_function(&mut self) -> usize {
        self.byte(0xe9);
        let at = self.code.len();
        self.long(0);
        at
    }

    fn call_table(&mut self, number: u8, kind: u32, slots: Option<u32>, outside: Label, wrong: Label) {
        self.rr(0, 0x8b, false, RAX, number);
        self.rm(0, 0x3b, true, RAX, SHARED, shared::TABLE_LENGTH as i32);
        self.jump_on(3, outside);
        // Each entry has 16 bytes: the place of the function, and its type.
        self.rr(0, 0xc1, true, 4, RAX);
        self.byte(4);
        self.rm(0, 0x03, true, RAX, SHARED, shared::TABLE as i32);
        self.rm(0, 0x81, true, 7, RAX, 8);
        self.long(kind);
        self.jump_on(NOT_EQUAL, wrong);
        match slots {
            Some(slots) => {
                self.move_frame(X64::slot(slots));
                self.rm(0, 0xff, false, 2, RAX, 0);
                self.move_frame(-X64::slot(slots));
            }
            None => self.rm(0, 0xff, false, 4, RAX, 0),
        }
    }

    fn exit(&mut self, stub: usize, cause: u32, slot: u32) {
        self.shared_constant(shared::CAUSE, cause);
        self.rm(0, 0x8d, true, RAX, FRAME, X64::slot(slot));
        self.store_shared(shared::OPERANDS, RAX);
        self.byte(0xe8);
        let at = self.code.len();
        self.long(0);
        self.patch_call(at, stub);
    }
}
