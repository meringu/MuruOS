//! Translates a function, instruction by instruction
//!
//! A frame has a slot of 8 bytes for each variable, and after them one for each value on the stack of WebAssembly. A value is
//! only written to its slot when it has to be: before a call, where paths meet, and when the registers run out. The
//! arguments of a call are in the last slots of the caller, which are the first ones of the function that is called, and the
//! results come back in the same place.

use crate::asm::*;
use crate::operation::Operation;
use alloc::vec::Vec;
use wasmparser::{BlockType, FuncType, FunctionBody, Operator, ValType};

/// Why the code stops, for the kernel. Other numbers are calls: `IMPORT` and up are functions of the kernel, and `OPERATION`
/// and up what is done in Rust.
pub mod cause {
    pub const DONE: u32 = 0;
    pub const SHARE: u32 = 1;
    pub const STACK: u32 = 2;
    pub const UNREACHABLE: u32 = 3;
    pub const OUTSIDE: u32 = 4;
    pub const BY_ZERO: u32 = 5;
    pub const OVERFLOW: u32 = 6;
    pub const TABLE: u32 = 7;
    pub const KIND: u32 = 8;
    pub const TRAPS: usize = 9;
    pub const OPERATION: u32 = 0x1000;
    pub const IMPORT: u32 = 0x1_0000;
}

/// What a function has to know about the module
pub struct Module {
    pub types: Vec<FuncType>,
    /// For each type the number of the first one that is the same
    pub same: Vec<u32>,
    /// The type of each function. The first ones are imported.
    pub functions: Vec<u32>,
    pub imported: u32,
    pub globals: Vec<ValType>,
}

/// A call that needs the place of a function
pub struct Call {
    pub at: usize,
    pub function: u32,
}

pub type Compiled<T> = Result<T, &'static str>;

const UNKNOWN: &str = "an instruction isn't supported";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Loc {
    /// In its slot
    Slot,
    Reg(u8),
    Float(u8),
    Const(u64),
    /// The same as a variable
    Local(u32),
    /// Only at the top, until the next instruction
    Compare(Compare),
}

#[derive(Debug, Clone, Copy)]
struct Value {
    loc: Loc,
    ty: ValType,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Home {
    Slot,
    Reg(u8),
    Float(u8),
}

struct Local {
    ty: ValType,
    home: Home,
}

struct Frame {
    label: Label,
    is_loop: bool,
    /// How many values are below
    height: usize,
    params: Vec<ValType>,
    results: Vec<ValType>,
    otherwise: Option<Label>,
    /// Where the cost of a loop is, and what it was outside
    cost: Option<(usize, u32)>,
}

/// Code after the function for what happens rarely
struct Aside {
    from: Label,
    back: Label,
    cause: u32,
}

pub struct Compiler<'m, A: Asm> {
    asm: &'m mut A,
    module: &'m Module,
    stubs: Stubs,
    calls: &'m mut Vec<Call>,
    locals: Vec<Local>,
    /// The first slot for values
    base: u32,
    stack: Vec<Value>,
    /// So many values at the bottom are in their slots or constants.
    settled: usize,
    /// The variables that have registers
    homes: Vec<u32>,
    /// Bits for the registers of the pools that are used
    used: u32,
    used_floats: u32,
    frames: Vec<Frame>,
    asides: Vec<Aside>,
    traps: [Option<Label>; cause::TRAPS],
    /// Instructions since the function or the loop started
    cost: u32,
    /// The most values so far
    highest: usize,
    results: Vec<ValType>,
}

fn is_wide(ty: ValType) -> bool {
    matches!(ty, ValType::I64 | ValType::F64)
}

fn is_float(ty: ValType) -> bool {
    matches!(ty, ValType::F32 | ValType::F64)
}

fn supported(ty: ValType) -> Compiled<ValType> {
    match ty {
        ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64 => Ok(ty),
        _ => Err(UNKNOWN),
    }
}

/// How often each variable is used, where a loop counts as eight times, and how often other functions are called
fn count_uses(body: &FunctionBody, locals: usize) -> Compiled<(Vec<u32>, u32)> {
    let (mut uses, mut calls) = (alloc::vec![0u32; locals], 0u32);
    let mut depths = alloc::vec![1u32];
    for op in body.get_operators_reader().map_err(|_| UNKNOWN)? {
        let weight = *depths.last().unwrap_or(&1);
        match op.map_err(|_| UNKNOWN)? {
            Operator::Loop { .. } => depths.push((weight * 8).min(4096)),
            Operator::Block { .. } | Operator::If { .. } => depths.push(weight),
            Operator::End => _ = depths.pop(),
            Operator::LocalGet { local_index: i }
            | Operator::LocalSet { local_index: i }
            | Operator::LocalTee { local_index: i } => {
                let n = &mut uses[i as usize];
                *n = n.saturating_add(weight);
            }
            Operator::Call { .. } | Operator::CallIndirect { .. } => calls = calls.saturating_add(weight),
            _ => {}
        }
    }
    Ok((uses, calls))
}

/// Compiles the function with this type. The code starts at the end of what `asm` has.
pub fn function<A: Asm>(
    asm: &mut A,
    module: &Module,
    stubs: Stubs,
    calls: &mut Vec<Call>,
    kind: &FuncType,
    body: &FunctionBody,
) -> Compiled<()> {
    let mut types: Vec<ValType> = kind.params().to_vec();
    for group in body.get_locals_reader().map_err(|_| UNKNOWN)? {
        let (count, ty) = group.map_err(|_| UNKNOWN)?;
        if types.len() + count as usize > 50_000 {
            return Err(UNKNOWN);
        }
        types.extend((0..count).map(|_| ty));
    }
    for &ty in types.iter().chain(kind.results()) {
        supported(ty)?;
    }
    let (uses, around) = count_uses(body, types.len())?;
    let mut locals: Vec<Local> = types.iter().map(|&ty| Local { ty, home: Home::Slot }).collect();
    // The variables that are used most get registers, if that saves more than keeping them during calls costs.
    let mut order: Vec<usize> = (0..types.len()).filter(|&i| uses[i] > around.saturating_mul(2).max(1)).collect();
    order.sort_by_key(|&i| core::cmp::Reverse(uses[i]));
    let mut homes = Vec::new();
    let (mut ints, mut floats) = (A::PINNED.iter(), A::FLOAT_PINNED.iter());
    for i in order {
        let home = match is_float(types[i]) {
            true => floats.next().map(|&r| Home::Float(r)),
            false if A::PAIRS && types[i] == ValType::I64 => None,
            false => ints.next().map(|&r| Home::Reg(r)),
        };
        let Some(home) = home else { continue };
        locals[i].home = home;
        homes.push(i as u32);
    }
    let mut c = Compiler {
        asm,
        module,
        stubs,
        calls,
        // Each call has to need space, so that a deep recursion is noticed.
        base: locals.len().max(1) as u32,
        locals,
        stack: Vec::new(),
        settled: 0,
        homes,
        used: 0,
        used_floats: 0,
        frames: Vec::new(),
        asides: Vec::new(),
        traps: [None; cause::TRAPS],
        cost: 1,
        highest: 0,
        results: kind.results().to_vec(),
    };
    c.whole(kind.params().len(), body)
}

impl<A: Asm> Compiler<'_, A> {
    fn whole(&mut self, params: usize, body: &FunctionBody) -> Compiled<()> {
        self.asm.enter();
        // Too little space on the stack: the kernel makes more, and it is checked again.
        let (again, full) = (self.asm.label(), self.asm.label());
        self.asm.bind(again);
        let size = self.asm.check_stack(full);
        self.asides.push(Aside { from: full, back: again, cause: cause::STACK });
        let cost = self.spend();
        for i in 0..self.locals.len() {
            match self.locals[i].home {
                Home::Slot if i >= params => self.asm.store_constant(i as u32, 0, is_wide(self.locals[i].ty)),
                Home::Slot => {}
                Home::Reg(r) if i < params => self.asm.load_slot(r, i as u32, self.locals[i].ty == ValType::I64),
                Home::Reg(r) => self.asm.constant(r, 0),
                Home::Float(r) if i < params => self.asm.load_float(r, i as u32),
                Home::Float(r) => {
                    let zero = A::POOL[A::POOL.len() - 1];
                    self.asm.constant(zero, 0);
                    self.asm.bits_to_float(r, zero);
                }
            }
        }
        let label = self.asm.label();
        let results = self.results.clone();
        let frame =
            Frame { label, is_loop: false, height: 0, params: Vec::new(), results, otherwise: None, cost: None };
        self.frames.push(frame);

        // How deep the blocks are that can't be reached
        let mut dead = 0usize;
        for op in body.get_operators_reader().map_err(|_| UNKNOWN)? {
            let op = op.map_err(|_| UNKNOWN)?;
            if dead > 0 {
                match op {
                    Operator::Block { .. } | Operator::Loop { .. } | Operator::If { .. } => dead += 1,
                    Operator::Else if dead == 1 => {
                        dead = 0;
                        self.otherwise(false)?;
                    }
                    Operator::End if dead == 1 => {
                        dead = 0;
                        self.end(false);
                    }
                    Operator::End => dead -= 1,
                    _ => {}
                }
                continue;
            }
            self.cost += 1;
            if self.instruction(&op)? {
                self.stack.iter().for_each(|v| free::<A>(&mut self.used, &mut self.used_floats, v.loc));
                self.stack.truncate(self.frames.last().map_or(0, |f| f.height));
                self.settled = self.settled.min(self.stack.len());
                debug_assert!(self.used == 0 && self.used_floats == 0);
                dead = 1;
            }
        }
        self.asm.patch_number(cost, self.cost);

        for Aside { from, back, cause } in core::mem::take(&mut self.asides) {
            self.asm.bind(from);
            self.asm.exit(self.stubs.exit, cause, 0);
            self.asm.jump(back);
        }
        for (cause, label) in self.traps.into_iter().enumerate() {
            if let Some(label) = label {
                self.asm.bind(label);
                self.asm.exit(self.stubs.exit, cause as u32, 0);
            }
        }
        // Results can need more space than all of the rest.
        let slots = (self.base as usize + self.highest + 1).max(self.results.len());
        self.asm.patch_number(size, slots as u32 * 8);
        self.asm.finish()
    }

    fn trap(&mut self, cause: u32) -> Label {
        let asm = &mut *self.asm;
        *self.traps[cause as usize].get_or_insert_with(|| asm.label())
    }

    fn spend(&mut self) -> usize {
        let (over, back) = (self.asm.label(), self.asm.label());
        let at = self.asm.spend(over);
        self.asm.bind(back);
        self.asides.push(Aside { from: over, back, cause: cause::SHARE });
        at
    }

    // --- registers and values

    fn slot(&self, at: usize) -> u32 {
        self.base + at as u32
    }

    fn push(&mut self, loc: Loc, ty: ValType) {
        self.stack.push(Value { loc, ty });
        self.highest = self.highest.max(self.stack.len());
    }

    fn pop(&mut self) -> Value {
        let v = self.stack.pop().expect("the code was checked");
        self.settled = self.settled.min(self.stack.len());
        v
    }

    /// A register that isn't used. If there is none, the value that is furthest down goes to its slot.
    fn new_reg(&mut self, wide: bool) -> u8 {
        let which = if A::PAIRS && wide { A::NARROW..A::POOL.len() } else { 0..A::NARROW };
        loop {
            if let Some(i) = which.clone().find(|i| self.used & 1 << i == 0) {
                self.used |= 1 << i;
                return A::POOL[i];
            }
            let fits = |loc| matches!(loc, Loc::Reg(r) if A::POOL[which.clone()].contains(&r));
            let i = (self.settled..self.stack.len()).find(|&i| fits(self.stack[i].loc));
            let i = i.expect("some registers are on the stack");
            self.spill(i);
        }
    }

    fn new_float(&mut self) -> u8 {
        loop {
            if let Some(i) = (0..A::FLOAT_POOL.len()).find(|i| self.used_floats & 1 << i == 0) {
                self.used_floats |= 1 << i;
                return A::FLOAT_POOL[i];
            }
            let i = (self.settled..self.stack.len()).find(|&i| matches!(self.stack[i].loc, Loc::Float(_)));
            let i = i.expect("some registers are on the stack");
            self.spill(i);
        }
    }

    fn free(&mut self, loc: Loc) {
        free::<A>(&mut self.used, &mut self.used_floats, loc);
    }

    fn free_reg(&mut self, r: u8) {
        self.free(Loc::Reg(r));
    }

    fn free_src(&mut self, src: Src) {
        if let Src::Reg(r) = src {
            self.free_reg(r);
        }
    }

    fn free_float(&mut self, r: u8) {
        self.free(Loc::Float(r));
    }

    /// Writes a value of the stack to its slot.
    fn spill(&mut self, i: usize) {
        let v = self.stack[i];
        self.store(v, self.slot(i), i);
        self.stack[i].loc = Loc::Slot;
    }

    /// Writes a value to a slot, and frees its register. `i` is its place on the stack.
    fn store(&mut self, v: Value, slot: u32, i: usize) {
        match v.loc {
            Loc::Slot => self.asm.copy_slot(slot, self.slot(i), is_wide(v.ty)),
            Loc::Reg(r) => self.asm.store_slot(slot, r),
            Loc::Float(r) => self.asm.store_float(slot, r),
            Loc::Const(n) => self.asm.store_constant(slot, n, is_wide(v.ty)),
            Loc::Local(l) => match self.locals[l as usize].home {
                Home::Slot => self.asm.copy_slot(slot, l, is_wide(v.ty)),
                Home::Reg(r) => self.asm.store_slot(slot, r),
                Home::Float(r) => self.asm.store_float(slot, r),
            },
            Loc::Compare(_) => unreachable!("comparisons are made before"),
        }
        self.free(v.loc);
    }

    /// Writes all values to their slots, except constants, which are the same on every path.
    fn flush(&mut self) {
        for i in self.settled..self.stack.len() {
            if !matches!(self.stack[i].loc, Loc::Slot | Loc::Const(_)) {
                self.spill(i);
            }
        }
        self.settled = self.stack.len();
    }

    /// The same, and the last `n` also if they are constants
    fn flush_with(&mut self, n: usize) {
        self.flush();
        for i in self.stack.len() - n..self.stack.len() {
            if self.stack[i].loc != Loc::Slot {
                self.spill(i);
            }
        }
    }

    /// The register with a value that was just popped. It can belong to a variable, so it is only for reading.
    fn reg(&mut self, v: Value) -> u8 {
        self.reg_at(v, 0)
    }

    /// The same for `depth` values further down, when several are popped at once
    fn reg_at(&mut self, v: Value, depth: usize) -> u8 {
        let wide = v.ty == ValType::I64;
        let slot = match v.loc {
            Loc::Reg(r) => return r,
            Loc::Const(n) => {
                let d = self.new_reg(wide);
                self.asm.constant(d, n);
                return d;
            }
            Loc::Local(l) => match self.locals[l as usize].home {
                Home::Reg(r) => return r,
                _ => l,
            },
            Loc::Slot => self.slot(self.stack.len() + depth),
            _ => unreachable!("floats and comparisons aren't asked for here"),
        };
        if let (true, Some(r)) = (wide, A::slot_register(slot)) {
            return r;
        }
        let d = self.new_reg(wide);
        self.asm.load_slot(d, slot, wide);
        d
    }

    fn float_at(&mut self, v: Value, depth: usize) -> u8 {
        match v.loc {
            Loc::Float(r) => return r,
            Loc::Local(l) => {
                if let Home::Float(r) = self.locals[l as usize].home {
                    return r;
                }
            }
            _ => {}
        }
        let d = self.new_float();
        match v.loc {
            Loc::Const(n) => {
                let r = self.new_reg(is_wide(v.ty));
                self.asm.constant(r, n);
                self.asm.bits_to_float(d, r);
                self.free_reg(r);
            }
            Loc::Local(l) => self.asm.load_float(d, l),
            Loc::Slot => self.asm.load_float(d, self.slot(self.stack.len() + depth)),
            _ => unreachable!("only floats are asked for here"),
        }
        d
    }

    /// The second operand: a constant or a slot as it is, otherwise a register
    fn src(&mut self, v: Value, depth: usize) -> Src {
        let wide = v.ty == ValType::I64;
        match v.loc {
            Loc::Const(n) if !wide => Src::Imm(n as u32 as i32),
            Loc::Const(n) if n as i64 as i32 as i64 == n as i64 => Src::Imm(n as i32),
            Loc::Slot => Src::Slot(self.slot(self.stack.len() + depth)),
            Loc::Local(l) if self.locals[l as usize].home == Home::Slot => Src::Slot(l),
            _ => Src::Reg(self.reg_at(v, depth)),
        }
    }

    /// Makes the comparison at the top, if there is one.
    fn settle(&mut self) {
        if let Some(&Value { loc: Loc::Compare(c), ty }) = self.stack.last() {
            self.stack.pop();
            self.free_reg(c.a);
            self.free_src(c.b);
            let d = self.new_reg(false);
            self.asm.set(c, d);
            self.push(Loc::Reg(d), ty);
        }
    }

    /// Pops a condition.
    fn condition(&mut self) -> Compare {
        let v = self.pop();
        match v.loc {
            Loc::Compare(c) => c,
            _ => Compare { cc: Cc::Ne, wide: false, a: self.reg(v), b: Src::Imm(0) },
        }
    }

    fn free_compare(&mut self, c: Compare) {
        self.free_reg(c.a);
        self.free_src(c.b);
    }

    // --- control

    fn block_type(&self, ty: BlockType) -> Compiled<(Vec<ValType>, Vec<ValType>)> {
        Ok(match ty {
            BlockType::Empty => (Vec::new(), Vec::new()),
            BlockType::Type(t) => (Vec::new(), alloc::vec![supported(t)?]),
            BlockType::FuncType(i) => {
                let kind = &self.module.types[i as usize];
                (kind.params().to_vec(), kind.results().to_vec())
            }
        })
    }

    fn begin(&mut self, ty: BlockType, is_loop: bool, otherwise: Option<Label>) -> Compiled<()> {
        let (params, results) = self.block_type(ty)?;
        let height = self.stack.len() - params.len();
        let label = self.asm.label();
        self.frames.push(Frame { label, is_loop, height, params, results, otherwise, cost: None });
        Ok(())
    }

    fn push_slots(&mut self, types: &[ValType]) {
        types.iter().for_each(|&ty| self.push(Loc::Slot, ty));
    }

    /// How many values a jump to a frame takes along
    fn arity(&self, frame: usize) -> usize {
        let f = &self.frames[frame];
        if f.is_loop {
            f.params.len()
        } else {
            f.results.len()
        }
    }

    /// Puts the last values where a frame expects them. They stay on the stack of the compiler.
    fn bring(&mut self, frame: usize) {
        let n = self.arity(frame);
        let (from, to) = (self.stack.len() - n, self.frames[frame].height);
        self.flush_with(n);
        for i in 0..n {
            let wide = is_wide(self.stack[from + i].ty);
            self.asm.copy_slot(self.slot(to + i), self.slot(from + i), wide);
        }
    }

    fn is_in_place(&self, frame: usize) -> bool {
        let n = self.arity(frame);
        n == 0 || self.stack.len() - n == self.frames[frame].height
    }

    fn end(&mut self, reachable: bool) {
        let frame = self.frames.len() - 1;
        if reachable && frame > 0 {
            self.flush_with(self.frames[frame].results.len());
        } else if reachable {
            self.give_back();
        }
        let f = self.frames.pop().unwrap();
        if let Some(label) = f.otherwise {
            self.asm.bind(label);
        }
        if let Some((at, outside)) = f.cost {
            self.asm.patch_number(at, self.cost);
            self.cost = outside;
        }
        if !f.is_loop {
            self.asm.bind(f.label);
        }
        self.stack.truncate(f.height);
        self.settled = self.settled.min(self.stack.len());
        if frame == 0 {
            // Jumps to the end of the function have put the results at the first slots of the stack.
            self.push_slots(&f.results);
            self.give_back();
            self.stack.clear();
            self.settled = 0;
        } else {
            self.push_slots(&f.results);
        }
    }

    /// Returns with the last values.
    fn give_back(&mut self) {
        self.hand_over(self.results.len());
        self.asm.leave();
    }

    /// Puts the last values into the first slots.
    fn hand_over(&mut self, n: usize) {
        let from = self.stack.len() - n;
        if n == 1 {
            let v = self.pop();
            self.store(v, 0, from);
            self.push(Loc::Slot, v.ty);
        } else {
            self.flush_with(n);
            for i in 0..n {
                self.asm.copy_slot(i as u32, self.slot(from + i), is_wide(self.stack[from + i].ty));
            }
        }
    }

    fn otherwise(&mut self, reachable: bool) -> Compiled<()> {
        let frame = self.frames.len() - 1;
        if reachable {
            self.flush_with(self.frames[frame].results.len());
            self.asm.jump(self.frames[frame].label);
        }
        let label = self.frames[frame].otherwise.take().ok_or(UNKNOWN)?;
        self.asm.bind(label);
        self.stack.truncate(self.frames[frame].height);
        self.settled = self.settled.min(self.stack.len());
        let params = self.frames[frame].params.clone();
        self.push_slots(&params);
        Ok(())
    }

    fn branch(&mut self, depth: u32) {
        let frame = self.frames.len() - 1 - depth as usize;
        if frame == 0 {
            self.give_back();
        } else {
            self.bring(frame);
            self.asm.jump(self.frames[frame].label);
        }
    }

    fn branch_if(&mut self, depth: u32) {
        let frame = self.frames.len() - 1 - depth as usize;
        let c = self.condition();
        self.flush_with(self.arity(frame));
        if self.is_in_place(frame) {
            self.asm.jump_if(c, self.frames[frame].label);
        } else {
            let over = self.asm.label();
            self.asm.jump_if(Compare { cc: c.cc.opposite(), ..c }, over);
            self.bring(frame);
            self.asm.jump(self.frames[frame].label);
            self.asm.bind(over);
        }
        self.free_compare(c);
    }

    fn branch_table(&mut self, depths: &[u32]) {
        let v = self.pop();
        let number = self.reg(v);
        let last = self.frames.len() - 1;
        let n = self.arity(last - depths[0] as usize);
        self.flush_with(n);
        let mut ways: Vec<(u32, Label, bool)> = Vec::new();
        let labels: Vec<Label> = depths
            .iter()
            .map(|&depth| {
                let frame = last - depth as usize;
                if self.is_in_place(frame) {
                    return self.frames[frame].label;
                }
                if let Some(way) = ways.iter().find(|w| w.0 == depth) {
                    return way.1;
                }
                let label = self.asm.label();
                ways.push((depth, label, true));
                label
            })
            .collect();
        if labels.len() <= 4 {
            for (i, &label) in labels[..labels.len() - 1].iter().enumerate() {
                self.asm.jump_if(Compare { cc: Cc::Eq, wide: false, a: number, b: Src::Imm(i as i32) }, label);
            }
            self.asm.jump(labels[labels.len() - 1]);
        } else {
            self.asm.jump_table(number, &labels);
        }
        self.free_reg(number);
        for (depth, label, _) in ways {
            self.asm.bind(label);
            let frame = last - depth as usize;
            self.bring(frame);
            self.asm.jump(self.frames[frame].label);
        }
    }

    // --- calls

    /// Another function can change the registers of the variables.
    fn keep_locals(&mut self, load: bool) {
        for &slot in &self.homes {
            let local = &self.locals[slot as usize];
            match (local.home, load) {
                (Home::Slot, _) => {}
                (Home::Reg(r), false) => self.asm.store_slot(slot, r),
                (Home::Reg(r), true) => self.asm.load_slot(r, slot, local.ty == ValType::I64),
                (Home::Float(r), false) => self.asm.store_float(slot, r),
                (Home::Float(r), true) => self.asm.load_float(r, slot),
            }
        }
    }

    fn drop_values(&mut self, n: usize) {
        for _ in 0..n {
            let v = self.pop();
            self.free(v.loc);
        }
    }

    fn call(&mut self, function: u32) -> Compiled<()> {
        let module = self.module;
        let kind = &module.types[module.functions[function as usize] as usize];
        let n = kind.params().len();
        self.flush_with(n);
        let first = self.slot(self.stack.len() - n);
        if function < module.imported {
            self.leave_code(cause::IMPORT + function, n);
        } else {
            self.keep_locals(false);
            let at = self.asm.call(first);
            self.calls.push(Call { at, function });
            self.keep_locals(true);
            self.drop_values(n);
        }
        self.push_slots(kind.results());
        Ok(())
    }

    /// Lets the kernel do something with the last `n` values, which have to be in their slots.
    fn leave_code(&mut self, cause: u32, n: usize) {
        let first = self.slot(self.stack.len() - n);
        self.asm.exit(self.stubs.exit, cause, first);
        self.drop_values(n);
    }

    fn call_indirect(&mut self, ty: u32, tail: bool) -> Compiled<()> {
        let module = self.module;
        let kind = &module.types[ty as usize];
        let n = kind.params().len();
        let v = self.pop();
        let number = self.reg(v);
        self.flush_with(n);
        let first = self.slot(self.stack.len() - n);
        let (outside, wrong) = (self.trap(cause::TABLE), self.trap(cause::KIND));
        let same = module.same[ty as usize];
        if tail {
            self.hand_over(n);
            self.asm.leave_for();
            self.asm.call_table(number, same, None, outside, wrong);
            self.free_reg(number);
        } else {
            self.keep_locals(false);
            self.asm.call_table(number, same, Some(first), outside, wrong);
            self.free_reg(number);
            self.keep_locals(true);
            self.drop_values(n);
            self.push_slots(kind.results());
        }
        Ok(())
    }

    fn tail_call(&mut self, function: u32) -> Compiled<()> {
        let module = self.module;
        if function < module.imported {
            self.call(function)?;
            self.give_back();
            return Ok(());
        }
        let n = module.types[module.functions[function as usize] as usize].params().len();
        self.hand_over(n);
        self.asm.leave_for();
        let at = self.asm.jump_to_function();
        self.calls.push(Call { at, function });
        Ok(())
    }

    /// Something that is done in Rust
    fn operation(&mut self, op: Operation, n: usize, result: Option<ValType>) {
        self.flush_with(n);
        self.leave_code(cause::OPERATION + op as u32, n);
        if let Some(ty) = result {
            self.push(Loc::Slot, ty);
        }
    }

    // --- calculating

    /// Pops two values, and gives them back for reading. The first one is in a register.
    fn two(&mut self) -> (u8, Src) {
        let (b, a) = (self.pop(), self.pop());
        let b = self.src(b, 1);
        (self.reg_at(a, 0), b)
    }

    fn alu(&mut self, op: Alu, ty: ValType) {
        let wide = ty == ValType::I64;
        // A constant is better as the second one.
        let n = self.stack.len();
        let first_is_better = |v: &Value| matches!(v.loc, Loc::Const(_));
        if op != Alu::Sub && first_is_better(&self.stack[n - 2]) && !first_is_better(&self.stack[n - 1]) {
            let (b, a) = (self.pop(), self.pop());
            // Both know their slots by their places, and this one isn't in a slot.
            let r = self.reg_at(b, 1);
            let a = self.src(a, 0);
            self.free_reg(r);
            self.free_src(a);
            let d = self.new_reg(wide);
            self.asm.alu(op, wide, d, r, a);
            return self.push(Loc::Reg(d), ty);
        }
        let (a, b) = self.two();
        self.free_reg(a);
        self.free_src(b);
        let d = self.new_reg(wide);
        self.asm.alu(op, wide, d, a, b);
        self.push(Loc::Reg(d), ty);
    }

    fn shift(&mut self, op: Shift, ty: ValType) {
        let (a, b) = self.two();
        self.free_reg(a);
        self.free_src(b);
        let d = self.new_reg(ty == ValType::I64);
        let bits = if ty == ValType::I64 { 63 } else { 31 };
        let by = if let Src::Imm(n) = b { Src::Imm(n & bits) } else { b };
        self.asm.shift(op, ty == ValType::I64, d, a, by);
        self.push(Loc::Reg(d), ty);
    }

    fn divide(&mut self, op: Divide, ty: ValType) {
        if A::PAIRS && ty == ValType::I64 {
            self.flush_with(2);
            let (other, end) = (self.asm.label(), self.asm.label());
            let a = self.slot(self.stack.len() - 2);
            self.asm.divide_slots(op, a, a + 1, other);
            self.asm.jump(end);
            self.asm.bind(other);
            let operation = match op {
                Divide::Signed => Operation::Divide,
                Divide::Unsigned => Operation::DivideUnsigned,
                Divide::SignedRest => Operation::Rest,
                Divide::UnsignedRest => Operation::RestUnsigned,
            };
            self.operation(operation, 2, Some(ty));
            return self.asm.bind(end);
        }
        let (b, a) = (self.pop(), self.pop());
        let b = self.reg_at(b, 1);
        let a = self.reg_at(a, 0);
        let (zero, overflow) = (self.trap(cause::BY_ZERO), self.trap(cause::OVERFLOW));
        self.free_reg(a);
        self.free_reg(b);
        let d = self.new_reg(false);
        self.asm.divide(op, ty == ValType::I64, d, a, b, [zero, overflow]);
        self.push(Loc::Reg(d), ty);
    }

    fn unary(&mut self, op: Unary, wide: bool, to: ValType) {
        let v = self.pop();
        let a = self.reg(v);
        self.free_reg(a);
        let d = self.new_reg(to == ValType::I64);
        self.asm.unary(op, wide, d, a);
        self.push(Loc::Reg(d), to);
    }

    fn compare(&mut self, cc: Cc, ty: ValType) {
        let wide = ty == ValType::I64;
        let n = self.stack.len();
        // A constant is better as the second one.
        if matches!((self.stack[n - 2].loc, self.stack[n - 1].loc), (Loc::Const(_), Loc::Reg(_) | Loc::Local(_))) {
            let (b, a) = (self.pop(), self.pop());
            let b = self.reg_at(b, 1);
            let a = self.src(a, 0);
            return self.push(Loc::Compare(Compare { cc: cc.swapped(), wide, a: b, b: a }), ValType::I32);
        }
        let (a, b) = self.two();
        self.push(Loc::Compare(Compare { cc, wide, a, b }), ValType::I32);
    }

    fn is_zero(&mut self, ty: ValType) {
        let v = self.pop();
        let c = match v.loc {
            Loc::Compare(c) => Compare { cc: c.cc.opposite(), ..c },
            _ => Compare { cc: Cc::Eq, wide: ty == ValType::I64, a: self.reg(v), b: Src::Imm(0) },
        };
        self.push(Loc::Compare(c), ValType::I32);
    }

    fn two_floats(&mut self) -> (u8, u8) {
        let (b, a) = (self.pop(), self.pop());
        let b = self.float_at(b, 1);
        let a = self.float_at(a, 0);
        self.free_float(a);
        self.free_float(b);
        (a, b)
    }

    fn float(&mut self, op: Float, ty: ValType) {
        let (a, b) = self.two_floats();
        let d = self.new_float();
        self.asm.float(op, ty == ValType::F64, d, a, b);
        self.push(Loc::Float(d), ty);
    }

    fn float_compare(&mut self, cc: Cc, ty: ValType) {
        let (a, b) = self.two_floats();
        let d = self.new_reg(false);
        self.asm.float_set(cc, ty == ValType::F64, d, a, b);
        self.push(Loc::Reg(d), ValType::I32);
    }

    /// Changes only the sign.
    fn sign(&mut self, op: Alu, ty: ValType) {
        let wide = ty == ValType::F64;
        let v = self.pop();
        let a = self.float_at(v, 0);
        self.free_float(a);
        let r = self.new_reg(wide);
        let mask = self.new_reg(wide);
        self.asm.float_bits(r, a, wide);
        let sign = if wide { 1 << 63 } else { 1 << 31 };
        self.asm.constant(mask, if op == Alu::And { sign - 1 } else { sign });
        self.asm.alu(op, wide, r, r, Src::Reg(mask));
        let d = self.new_float();
        self.asm.bits_to_float(d, r);
        self.free_reg(r);
        self.free_reg(mask);
        self.push(Loc::Float(d), ty);
    }

    fn root(&mut self, ty: ValType) {
        let v = self.pop();
        let a = self.float_at(v, 0);
        self.free_float(a);
        let d = self.new_float();
        self.asm.root(ty == ValType::F64, d, a);
        self.push(Loc::Float(d), ty);
    }

    fn resize(&mut self, to: ValType) {
        let v = self.pop();
        let a = self.float_at(v, 0);
        self.free_float(a);
        let d = self.new_float();
        self.asm.resize_float(to == ValType::F64, d, a);
        self.push(Loc::Float(d), to);
    }

    fn convert(&mut self, wide_from: bool, to: ValType) {
        let v = self.pop();
        let a = self.reg(v);
        self.free_reg(a);
        let d = self.new_float();
        self.asm.int_to_float(wide_from, to == ValType::F64, d, a);
        self.push(Loc::Float(d), to);
    }

    /// The same bits as another type
    fn same_bits(&mut self, to: ValType) {
        let v = self.pop();
        if matches!(v.loc, Loc::Const(_)) {
            return self.push(v.loc, to);
        }
        if is_float(to) {
            let a = self.reg(v);
            self.free_reg(a);
            let d = self.new_float();
            self.asm.bits_to_float(d, a);
            self.push(Loc::Float(d), to);
        } else {
            let a = self.float_at(v, 0);
            self.free_float(a);
            let d = self.new_reg(to == ValType::I64);
            self.asm.float_bits(d, a, to == ValType::I64);
            self.push(Loc::Reg(d), to);
        }
    }

    fn select(&mut self) {
        let c = self.condition();
        let (b, a) = (self.pop(), self.pop());
        let ty = a.ty;
        if is_float(ty) {
            let b = self.float_at(b, 1);
            let a = self.float_at(a, 0);
            let d = self.new_float();
            let over = self.asm.label();
            self.asm.float_copy(d, a);
            self.asm.jump_if(c, over);
            self.asm.float_copy(d, b);
            self.asm.bind(over);
            self.free_float(a);
            self.free_float(b);
            self.free_compare(c);
            return self.push(Loc::Float(d), ty);
        }
        // The result starts as the second value, in a register that nothing else needs.
        let b_reg = self.reg_at(b, 1);
        let d = if A::POOL.contains(&b_reg) {
            b_reg
        } else {
            let d = self.new_reg(ty == ValType::I64);
            self.asm.copy(d, b_reg);
            d
        };
        let a = self.reg_at(a, 0);
        self.asm.copy_if(c, d, a);
        self.free_reg(a);
        self.free_compare(c);
        self.push(Loc::Reg(d), ty);
    }

    // --- variables and memory

    fn set_local(&mut self, l: u32, keep: bool) {
        let v = self.pop();
        let home = self.locals[l as usize].home;
        if v.loc == Loc::Local(l) {
            if keep {
                self.push(v.loc, v.ty);
            }
            return;
        }
        // Values that are the same as the variable have to stay as they are.
        for i in self.settled..self.stack.len() {
            if self.stack[i].loc == Loc::Local(l) {
                let old = self.stack[i];
                if is_float(old.ty) {
                    let d = self.new_float();
                    match home {
                        Home::Float(r) => self.asm.float_copy(d, r),
                        _ => self.asm.load_float(d, l),
                    }
                    self.stack[i].loc = Loc::Float(d);
                } else {
                    let d = self.new_reg(old.ty == ValType::I64);
                    match home {
                        Home::Reg(r) => self.asm.copy(d, r),
                        _ => self.asm.load_slot(d, l, old.ty == ValType::I64),
                    }
                    self.stack[i].loc = Loc::Reg(d);
                }
            }
        }
        let wide = v.ty == ValType::I64;
        match (home, v.loc) {
            (Home::Reg(d), Loc::Const(n)) => self.asm.constant(d, n),
            (Home::Reg(d), Loc::Slot) => self.asm.load_slot(d, self.slot(self.stack.len()), wide),
            (Home::Reg(d), _) => {
                let s = self.reg(v);
                self.asm.copy(d, s);
                self.free_reg(s);
            }
            (Home::Float(d), Loc::Slot) => self.asm.load_float(d, self.slot(self.stack.len())),
            (Home::Float(d), _) => {
                let s = self.float_at(v, 0);
                self.asm.float_copy(d, s);
                self.free_float(s);
            }
            (Home::Slot, _) => {
                if keep && matches!(v.loc, Loc::Reg(_) | Loc::Float(_)) {
                    // The register still has it.
                    match v.loc {
                        Loc::Reg(r) => self.asm.store_slot(l, r),
                        Loc::Float(r) => self.asm.store_float(l, r),
                        _ => {}
                    }
                    return self.push(v.loc, v.ty);
                }
                self.store(v, l, self.stack.len());
            }
        }
        if keep {
            self.push(if matches!(v.loc, Loc::Const(_)) { v.loc } else { Loc::Local(l) }, v.ty);
        }
    }

    fn load(&mut self, offset: u64, bytes: u8, sign: u8, ty: ValType) {
        let v = self.pop();
        let at = self.reg(v);
        let outside = self.trap(cause::OUTSIDE);
        self.free_reg(at);
        if is_float(ty) {
            let d = self.new_float();
            self.asm.float_load(d, at, offset, ty == ValType::F64, outside);
            return self.push(Loc::Float(d), ty);
        }
        let d = self.new_reg(ty == ValType::I64);
        self.asm.load(d, at, offset, bytes, sign, outside);
        self.push(Loc::Reg(d), ty);
    }

    fn store_memory(&mut self, offset: u64, bytes: u8) {
        let (v, at) = (self.pop(), self.pop());
        let outside = self.trap(cause::OUTSIDE);
        if is_float(v.ty) {
            let s = self.float_at(v, 1);
            let at = self.reg_at(at, 0);
            self.asm.float_store(s, at, offset, v.ty == ValType::F64, outside);
            self.free_float(s);
            self.free_reg(at);
        } else {
            let s = self.reg_at(v, 1);
            let at = self.reg_at(at, 0);
            self.asm.store(s, at, offset, bytes, outside);
            self.free_reg(s);
            self.free_reg(at);
        }
    }

    /// Translates one instruction. Gives whether what follows can't be reached.
    fn instruction(&mut self, op: &Operator) -> Compiled<bool> {
        use Operator as O;
        use ValType::{F32, F64, I32, I64};
        if !matches!(op, O::BrIf { .. } | O::If { .. } | O::Select | O::TypedSelect { .. } | O::I32Eqz) {
            self.settle();
        }
        match *op {
            O::Nop => {}
            O::Unreachable => {
                let label = self.trap(cause::UNREACHABLE);
                self.asm.jump(label);
                return Ok(true);
            }
            O::Block { blockty } => {
                let (params, _) = self.block_type(blockty)?;
                self.flush_with(params.len());
                self.begin(blockty, false, None)?;
            }
            O::Loop { blockty } => {
                let (params, _) = self.block_type(blockty)?;
                self.flush_with(params.len());
                self.begin(blockty, true, None)?;
                let label = self.frames.last().unwrap().label;
                self.asm.bind(label);
                let at = self.spend();
                self.frames.last_mut().unwrap().cost = Some((at, self.cost));
                self.cost = 1;
            }
            O::If { blockty } => {
                let c = self.condition();
                let (params, _) = self.block_type(blockty)?;
                self.flush_with(params.len());
                let otherwise = self.asm.label();
                self.asm.jump_if(Compare { cc: c.cc.opposite(), ..c }, otherwise);
                self.free_compare(c);
                self.begin(blockty, false, Some(otherwise))?;
            }
            O::Else => self.otherwise(true)?,
            O::End => self.end(true),
            O::Br { relative_depth } => {
                self.branch(relative_depth);
                return Ok(true);
            }
            O::BrIf { relative_depth } => self.branch_if(relative_depth),
            O::BrTable { ref targets } => {
                let mut depths = targets.targets().collect::<Result<Vec<u32>, _>>().map_err(|_| UNKNOWN)?;
                depths.push(targets.default());
                self.branch_table(&depths);
                return Ok(true);
            }
            O::Return => {
                self.give_back();
                return Ok(true);
            }
            O::Call { function_index } => self.call(function_index)?,
            O::CallIndirect { type_index, table_index: 0 } => self.call_indirect(type_index, false)?,
            O::ReturnCall { function_index } => {
                self.tail_call(function_index)?;
                return Ok(true);
            }
            O::ReturnCallIndirect { type_index, table_index: 0 } => {
                self.call_indirect(type_index, true)?;
                return Ok(true);
            }
            O::Drop => self.drop_values(1),
            O::Select | O::TypedSelect { .. } => self.select(),
            O::LocalGet { local_index } => {
                let ty = self.locals[local_index as usize].ty;
                self.push(Loc::Local(local_index), ty);
            }
            O::LocalSet { local_index } => self.set_local(local_index, false),
            O::LocalTee { local_index } => self.set_local(local_index, true),
            O::GlobalGet { global_index } => {
                let ty = supported(self.module.globals[global_index as usize])?;
                let at = shared::GLOBALS + global_index * 8;
                if is_float(ty) {
                    let d = self.new_float();
                    self.asm.load_shared_float(d, at);
                    self.push(Loc::Float(d), ty);
                } else {
                    let d = self.new_reg(ty == ValType::I64);
                    self.asm.load_shared(d, at);
                    self.push(Loc::Reg(d), ty);
                }
            }
            O::GlobalSet { global_index } => {
                let at = shared::GLOBALS + global_index * 8;
                let v = self.pop();
                if is_float(v.ty) {
                    let s = self.float_at(v, 0);
                    self.asm.store_shared_float(at, s);
                    self.free_float(s);
                } else {
                    let s = self.reg(v);
                    self.asm.store_shared(at, s);
                    self.free_reg(s);
                }
            }

            O::I32Load { memarg } => self.load(memarg.offset, 4, 0, I32),
            O::I64Load { memarg } => self.load(memarg.offset, 8, 0, I64),
            O::F32Load { memarg } => self.load(memarg.offset, 4, 0, F32),
            O::F64Load { memarg } => self.load(memarg.offset, 8, 0, F64),
            O::I32Load8S { memarg } => self.load(memarg.offset, 1, 32, I32),
            O::I32Load8U { memarg } => self.load(memarg.offset, 1, 0, I32),
            O::I32Load16S { memarg } => self.load(memarg.offset, 2, 32, I32),
            O::I32Load16U { memarg } => self.load(memarg.offset, 2, 0, I32),
            O::I64Load8S { memarg } => self.load(memarg.offset, 1, 64, I64),
            O::I64Load8U { memarg } => self.load(memarg.offset, 1, 0, I64),
            O::I64Load16S { memarg } => self.load(memarg.offset, 2, 64, I64),
            O::I64Load16U { memarg } => self.load(memarg.offset, 2, 0, I64),
            O::I64Load32S { memarg } => self.load(memarg.offset, 4, 64, I64),
            O::I64Load32U { memarg } => self.load(memarg.offset, 4, 0, I64),
            O::I32Store { memarg } | O::I64Store32 { memarg } => self.store_memory(memarg.offset, 4),
            O::I64Store { memarg } => self.store_memory(memarg.offset, 8),
            O::F32Store { memarg } | O::F64Store { memarg } => self.store_memory(memarg.offset, 0),
            O::I32Store8 { memarg } | O::I64Store8 { memarg } => self.store_memory(memarg.offset, 1),
            O::I32Store16 { memarg } | O::I64Store16 { memarg } => self.store_memory(memarg.offset, 2),
            O::MemorySize { .. } => {
                let d = self.new_reg(false);
                self.asm.load_shared(d, shared::LENGTH);
                self.asm.shift(Shift::Right, !A::PAIRS, d, d, Src::Imm(16));
                self.push(Loc::Reg(d), I32);
            }
            O::MemoryGrow { .. } => self.operation(Operation::Grow, 1, Some(I32)),
            O::MemoryCopy { .. } => self.operation(Operation::Copy, 3, None),
            O::MemoryFill { .. } => self.operation(Operation::Fill, 3, None),

            O::I32Const { value } => self.push(Loc::Const(value as u32 as u64), I32),
            O::I64Const { value } => self.push(Loc::Const(value as u64), I64),
            O::F32Const { value } => self.push(Loc::Const(value.bits() as u64), F32),
            O::F64Const { value } => self.push(Loc::Const(value.bits()), F64),

            O::I32Eqz => self.is_zero(I32),
            O::I64Eqz => self.is_zero(I64),
            O::I32Eq => self.compare(Cc::Eq, I32),
            O::I32Ne => self.compare(Cc::Ne, I32),
            O::I32LtS => self.compare(Cc::Lt, I32),
            O::I32LtU => self.compare(Cc::Below, I32),
            O::I32GtS => self.compare(Cc::Gt, I32),
            O::I32GtU => self.compare(Cc::Above, I32),
            O::I32LeS => self.compare(Cc::Le, I32),
            O::I32LeU => self.compare(Cc::BelowEq, I32),
            O::I32GeS => self.compare(Cc::Ge, I32),
            O::I32GeU => self.compare(Cc::AboveEq, I32),
            O::I64Eq => self.compare(Cc::Eq, I64),
            O::I64Ne => self.compare(Cc::Ne, I64),
            O::I64LtS => self.compare(Cc::Lt, I64),
            O::I64LtU => self.compare(Cc::Below, I64),
            O::I64GtS => self.compare(Cc::Gt, I64),
            O::I64GtU => self.compare(Cc::Above, I64),
            O::I64LeS => self.compare(Cc::Le, I64),
            O::I64LeU => self.compare(Cc::BelowEq, I64),
            O::I64GeS => self.compare(Cc::Ge, I64),
            O::I64GeU => self.compare(Cc::AboveEq, I64),

            O::I32Clz => self.unary(Unary::LeadingZeros, false, I32),
            O::I32Ctz => self.unary(Unary::TrailingZeros, false, I32),
            O::I64Clz => self.unary(Unary::LeadingZeros, true, I64),
            O::I64Ctz => self.unary(Unary::TrailingZeros, true, I64),
            O::I32Popcnt => self.operation(Operation::Ones32, 1, Some(I32)),
            O::I64Popcnt => self.operation(Operation::Ones64, 1, Some(I64)),
            O::I32Extend8S => self.unary(Unary::Extend(8), false, I32),
            O::I32Extend16S => self.unary(Unary::Extend(16), false, I32),
            O::I64Extend8S => self.unary(Unary::Extend(8), true, I64),
            O::I64Extend16S => self.unary(Unary::Extend(16), true, I64),
            O::I64Extend32S | O::I64ExtendI32S => self.unary(Unary::Extend(32), true, I64),
            O::I64ExtendI32U | O::I32WrapI64 => {
                let to = if matches!(op, O::I32WrapI64) { I32 } else { I64 };
                self.unary(Unary::Low, false, to)
            }

            O::I32Add => self.alu(Alu::Add, I32),
            O::I32Sub => self.alu(Alu::Sub, I32),
            O::I32Mul => self.alu(Alu::Mul, I32),
            O::I32And => self.alu(Alu::And, I32),
            O::I32Or => self.alu(Alu::Or, I32),
            O::I32Xor => self.alu(Alu::Xor, I32),
            O::I64Add => self.alu(Alu::Add, I64),
            O::I64Sub => self.alu(Alu::Sub, I64),
            O::I64Mul => self.alu(Alu::Mul, I64),
            O::I64And => self.alu(Alu::And, I64),
            O::I64Or => self.alu(Alu::Or, I64),
            O::I64Xor => self.alu(Alu::Xor, I64),
            O::I32DivS => self.divide(Divide::Signed, I32),
            O::I32DivU => self.divide(Divide::Unsigned, I32),
            O::I32RemS => self.divide(Divide::SignedRest, I32),
            O::I32RemU => self.divide(Divide::UnsignedRest, I32),
            O::I64DivS => self.divide(Divide::Signed, I64),
            O::I64DivU => self.divide(Divide::Unsigned, I64),
            O::I64RemS => self.divide(Divide::SignedRest, I64),
            O::I64RemU => self.divide(Divide::UnsignedRest, I64),
            O::I32Shl => self.shift(Shift::Left, I32),
            O::I32ShrS => self.shift(Shift::Signed, I32),
            O::I32ShrU => self.shift(Shift::Right, I32),
            O::I32Rotl => self.shift(Shift::RotateLeft, I32),
            O::I32Rotr => self.shift(Shift::RotateRight, I32),
            O::I64Shl => self.shift(Shift::Left, I64),
            O::I64ShrS => self.shift(Shift::Signed, I64),
            O::I64ShrU => self.shift(Shift::Right, I64),
            O::I64Rotl => self.shift(Shift::RotateLeft, I64),
            O::I64Rotr => self.shift(Shift::RotateRight, I64),

            O::F32Eq => self.float_compare(Cc::Eq, F32),
            O::F32Ne => self.float_compare(Cc::Ne, F32),
            O::F32Lt => self.float_compare(Cc::Lt, F32),
            O::F32Gt => self.float_compare(Cc::Gt, F32),
            O::F32Le => self.float_compare(Cc::Le, F32),
            O::F32Ge => self.float_compare(Cc::Ge, F32),
            O::F64Eq => self.float_compare(Cc::Eq, F64),
            O::F64Ne => self.float_compare(Cc::Ne, F64),
            O::F64Lt => self.float_compare(Cc::Lt, F64),
            O::F64Gt => self.float_compare(Cc::Gt, F64),
            O::F64Le => self.float_compare(Cc::Le, F64),
            O::F64Ge => self.float_compare(Cc::Ge, F64),
            O::F32Add => self.float(Float::Add, F32),
            O::F32Sub => self.float(Float::Sub, F32),
            O::F32Mul => self.float(Float::Mul, F32),
            O::F32Div => self.float(Float::Div, F32),
            O::F32Min => self.float(Float::Min, F32),
            O::F32Max => self.float(Float::Max, F32),
            O::F64Add => self.float(Float::Add, F64),
            O::F64Sub => self.float(Float::Sub, F64),
            O::F64Mul => self.float(Float::Mul, F64),
            O::F64Div => self.float(Float::Div, F64),
            O::F64Min => self.float(Float::Min, F64),
            O::F64Max => self.float(Float::Max, F64),
            O::F32Abs => self.sign(Alu::And, F32),
            O::F64Abs => self.sign(Alu::And, F64),
            O::F32Neg => self.sign(Alu::Xor, F32),
            O::F64Neg => self.sign(Alu::Xor, F64),
            O::F32Sqrt => self.root(F32),
            O::F64Sqrt => self.root(F64),
            O::F32DemoteF64 => self.resize(F32),
            O::F64PromoteF32 => self.resize(F64),
            O::F32ConvertI32S => self.convert(false, F32),
            O::F64ConvertI32S => self.convert(false, F64),
            // The upper half is zero, so it is the same number with a sign.
            O::F32ConvertI32U => self.convert(true, F32),
            O::F64ConvertI32U => self.convert(true, F64),
            O::F32ConvertI64S => self.convert(true, F32),
            O::F64ConvertI64S => self.convert(true, F64),
            O::I32ReinterpretF32 => self.same_bits(I32),
            O::I64ReinterpretF64 => self.same_bits(I64),
            O::F32ReinterpretI32 => self.same_bits(F32),
            O::F64ReinterpretI64 => self.same_bits(F64),

            _ => {
                let (operation, n, ty) = Operation::of(op).ok_or(UNKNOWN)?;
                self.operation(operation, n, Some(ty));
            }
        }
        Ok(false)
    }
}

/// Registers of variables aren't in the pools, and stay used.
fn free<A: Asm>(used: &mut u32, used_floats: &mut u32, loc: Loc) {
    match loc {
        Loc::Reg(r) => {
            if let Some(i) = A::POOL.iter().position(|&p| p == r) {
                *used &= !(1 << i);
            }
        }
        Loc::Float(r) => {
            if let Some(i) = A::FLOAT_POOL.iter().position(|&p| p == r) {
                *used_floats &= !(1 << i);
            }
        }
        Loc::Compare(c) => {
            free::<A>(used, used_floats, Loc::Reg(c.a));
            if let Src::Reg(r) = c.b {
                free::<A>(used, used_floats, Loc::Reg(r));
            }
        }
        _ => {}
    }
}
