//! Compiles WebAssembly to machine code, in one pass over each function
//!
//! A program stops when it calls a function of the kernel, has used up its share of instructions, or did something
//! impossible, and goes on later where it was. It can only reach its own memory: each access is compared with its size.
//!
//! Not all of WebAssembly is supported. `Module::load` then gives `Problem::Unsupported`, and another engine can run the
//! program.
#![no_std]

extern crate alloc;

#[cfg(target_arch = "aarch64")]
mod a64;
mod asm;
mod compile;
mod operation;
#[cfg(target_arch = "x86_64")]
mod x64;
#[cfg(target_arch = "x86")]
mod x86;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use asm::{shared, Asm, Stubs};
use compile::cause;
use core::cell::Cell;
use operation::Operation;
use wasmparser::{
    ConstExpr, DataKind, ElementItems, ElementKind, ExternalKind, Operator, Payload, TypeRef, ValType, ValidPayload,
};

#[cfg(target_arch = "x86_64")]
type Processor = x64::X64;
#[cfg(target_arch = "x86")]
type Processor = x86::X86;
#[cfg(target_arch = "aarch64")]
type Processor = a64::A64;

/// Memory with code that can run. It stays where it is.
pub trait Code {
    fn address(&self) -> usize;
}

/// Tells the processor that there is new code. ARM keeps instructions apart from data.
///
/// # Safety
/// The addresses have to belong to memory.
#[cfg(target_arch = "aarch64")]
pub unsafe fn flush(start: usize, size: usize) {
    use core::arch::asm;
    // No processor has shorter lines than this.
    let lines = || (start & !15..start + size).step_by(16);
    unsafe {
        lines().for_each(|at| asm!("dc cvau, {}", in(reg) at));
        asm!("dsb ish");
        lines().for_each(|at| asm!("ic ivau, {}", in(reg) at));
        asm!("dsb ish", "isb");
    }
}

/// Puts code into memory where it can run.
pub type Place<'a> = &'a dyn Fn(Vec<u8>) -> Box<dyn Code>;

#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    /// The program isn't valid, or needs too much memory.
    Wrong(String),
    Unsupported(&'static str),
}

/// Why a program doesn't run any more
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stop {
    /// It has had its share.
    Share,
    /// It called the imported function with this number, and needs an answer.
    Call(u32),
    Done,
    Failed(&'static str),
}

/// The size of the stack in values, at first and at most
const STACK: usize = 2048;
const MOST_STACK: usize = 1 << 20;
/// The size of the stack of return addresses, for a stack of so many values. Each call needs at least one value.
const fn returns(values: usize) -> usize {
    (values * Processor::RETURN).div_ceil(16) + 4
}
const PAGE: usize = 65536;
/// The type of an entry of the table that is empty
const NOTHING: u64 = u64::MAX;

/// What was compiled, for any number of programs that run at the same time
pub struct Module {
    code: Box<dyn Code>,
    size: usize,
    stubs: Stubs,
    globals: Vec<u64>,
    /// The size of the memory, how large it can become, and what is in it at the start
    memory: usize,
    most_memory: usize,
    data: Vec<(usize, Vec<u8>)>,
    /// The code only reads it.
    table: Vec<[u64; 2]>,
    exports: Vec<Export>,
    /// The parameters of each function that is imported
    imports: Vec<Sizes>,
    /// If the code has the address of the shared block in it, all programs use this one in turn.
    block: Box<[Cell<u64>]>,
}

/// A share of a program that can run on any core. Nobody else can use the program until it is done.
pub struct Job {
    program: *mut Program,
    share: u64,
}

// Safety: whoever has the program waits until the job is done.
unsafe impl Send for Job {}

impl Job {
    /// Whether another core than the one with the kernel can run it. In 32 bits, programs have their block in turn.
    pub const CAN_LEAVE: bool = !Processor::PAIRS;

    /// # Safety
    /// The program has to be there until this is done.
    pub unsafe fn run(self) {
        // Another core may have written the code.
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("isb");
        let program = &mut *self.program;
        program.last = Some(program.run(self.share));
    }
}

/// For each value whether it has 64 bits
type Sizes = Box<[bool]>;

struct Export {
    name: String,
    place: usize,
    params: usize,
    results: Sizes,
}

pub struct Program {
    module: Rc<Module>,
    /// What the code and the kernel share, then the globals
    shared: Vec<u64>,
    memory: Vec<u8>,
    values: Vec<u64>,
    /// ARM wants it at multiples of 16 bytes.
    returns: Vec<u128>,
    last: Option<Stop>,
}

/// The first values, with zeros in the upper halves of those that have 32 bits. Not every processor writes them.
fn clean<'a>(values: &'a mut [u64], sizes: &[bool]) -> &'a [u64] {
    let values = &mut values[..sizes.len()];
    values.iter_mut().zip(sizes).filter(|(_, wide)| !**wide).for_each(|(v, _)| *v &= u32::MAX as u64);
    values
}

fn wrong(e: impl ToString) -> Problem {
    Problem::Wrong(e.to_string())
}

/// The value of a constant in the module
fn constant(e: &ConstExpr, globals: &[u64]) -> Result<u64, Problem> {
    let mut reader = e.get_operators_reader();
    let value = match reader.read().map_err(wrong)? {
        Operator::I32Const { value } => value as u32 as u64,
        Operator::I64Const { value } => value as u64,
        Operator::F32Const { value } => value.bits() as u64,
        Operator::F64Const { value } => value.bits(),
        Operator::GlobalGet { global_index } => globals[global_index as usize],
        _ => return Err(Problem::Unsupported("a constant is calculated")),
    };
    match reader.read().map_err(wrong)? {
        Operator::End => Ok(value),
        _ => Err(Problem::Unsupported("a constant is calculated")),
    }
}

impl Module {
    /// Compiles a program. Its memory can't grow over `most_memory` bytes. `import` is told the names of the module and
    /// the function for each one that is imported, in the order of their numbers.
    pub fn load(
        wasm: &[u8],
        import: &mut dyn FnMut(&str, &str),
        most_memory: usize,
        place: Place,
    ) -> Result<Module, Problem> {
        let unsupported = |why| Err(Problem::Unsupported(why));
        let mut validator = wasmparser::Validator::new();
        let mut allocations = wasmparser::FuncValidatorAllocations::default();
        let mut module = compile::Module {
            types: Vec::new(),
            same: Vec::new(),
            functions: Vec::new(),
            imported: 0,
            globals: Vec::new(),
        };
        let mut asm = Processor::default();
        let (mut stubs, mut block) = (Stubs::default(), Box::<[Cell<u64>]>::default());
        let mut calls = Vec::new();
        // Where each function starts that isn't imported
        let mut places: Vec<usize> = Vec::new();
        let (mut globals, mut memory, mut data, mut table) = (Vec::new(), 0, Vec::new(), Vec::new());
        let (mut exports, mut most_memory) = (Vec::new(), most_memory);
        // What is written once everything else is there
        let mut elements: Vec<(usize, Vec<u32>)> = Vec::new();

        for payload in wasmparser::Parser::new(0).parse_all(wasm) {
            let payload = payload.map_err(wrong)?;
            let valid = validator.payload(&payload).map_err(wrong)?;
            match payload {
                Payload::TypeSection(types) => {
                    for ty in types.into_iter_err_on_gc_types() {
                        let ty = ty.map_err(|_| Problem::Unsupported("types of objects"))?;
                        let same = module.types.iter().position(|t| *t == ty).unwrap_or(module.types.len());
                        module.same.push(same as u32);
                        module.types.push(ty);
                    }
                }
                Payload::ImportSection(imports) => {
                    for i in imports.into_imports() {
                        let i = i.map_err(wrong)?;
                        let TypeRef::Func(ty) = i.ty else { return unsupported("only functions can be imported") };
                        import(i.module, i.name);
                        module.functions.push(ty);
                        module.imported += 1;
                    }
                }
                Payload::FunctionSection(functions) => {
                    for f in functions {
                        module.functions.push(f.map_err(wrong)?);
                    }
                }
                Payload::TableSection(tables) => {
                    for t in tables {
                        let t = t.map_err(wrong)?;
                        if !table.is_empty() || t.ty.initial > 1 << 20 {
                            return unsupported("several tables, or a large one");
                        }
                        table = alloc::vec![[0, NOTHING]; t.ty.initial as usize];
                    }
                }
                Payload::MemorySection(memories) => {
                    if memories.count() > 1 {
                        return unsupported("several memories");
                    }
                    for m in memories {
                        let m = m.map_err(wrong)?;
                        if m.memory64 || m.shared || m.page_size_log2.is_some() {
                            return unsupported("another kind of memory");
                        }
                        let size = (m.initial as usize).saturating_mul(PAGE);
                        if size > most_memory {
                            return Err(wrong("it needs too much memory"));
                        }
                        if let Some(most) = m.maximum {
                            most_memory = most_memory.min((most as usize).saturating_mul(PAGE));
                        }
                        memory = size;
                    }
                }
                Payload::GlobalSection(all) => {
                    for g in all {
                        let g = g.map_err(wrong)?;
                        globals.push(constant(&g.init_expr, &globals)?);
                        module.globals.push(g.ty.content_type);
                    }
                }
                Payload::ExportSection(all) => {
                    for e in all {
                        let e = e.map_err(wrong)?;
                        if let ExternalKind::Func = e.kind {
                            exports.push((e.name.to_string(), e.index));
                        }
                    }
                }
                Payload::StartSection { .. } => return unsupported("a function that runs before the start"),
                Payload::ElementSection(all) => {
                    for e in all {
                        let e = e.map_err(wrong)?;
                        let (ElementKind::Active { offset_expr, .. }, ElementItems::Functions(functions)) =
                            (e.kind, e.items)
                        else {
                            return unsupported("parts of tables that are copied later");
                        };
                        let functions = functions.into_iter().collect::<Result<Vec<u32>, _>>().map_err(wrong)?;
                        elements.push((constant(&offset_expr, &globals)? as usize, functions));
                    }
                }
                Payload::DataSection(all) => {
                    for d in all {
                        let d = d.map_err(wrong)?;
                        let DataKind::Active { offset_expr, .. } = d.kind else {
                            return unsupported("parts of the memory that are copied later");
                        };
                        let at = constant(&offset_expr, &globals)? as usize;
                        if at.checked_add(d.data.len()).is_none_or(|end| end > memory) {
                            return Err(wrong("data is outside of the memory"));
                        }
                        data.push((at, d.data.to_vec()));
                    }
                }
                Payload::CodeSectionStart { .. } => {
                    if Processor::PAIRS {
                        block = alloc::vec![Cell::new(0); shared::GLOBALS as usize / 8 + globals.len()].into();
                    }
                    asm.begin(block.as_ptr() as usize);
                    stubs = asm.stubs();
                }
                Payload::CodeSectionEntry(body) => {
                    let ValidPayload::Func(check, _) = valid else { return Err(wrong("a function isn't one")) };
                    let mut check = check.into_validator(allocations);
                    check.validate(&body).map_err(wrong)?;
                    allocations = check.into_allocations();
                    let ty = module.functions[module.imported as usize + places.len()];
                    places.push(asm.here());
                    compile::function(&mut asm, &module, stubs, &mut calls, &module.types[ty as usize], &body)
                        .map_err(Problem::Unsupported)?;
                }
                _ => {}
            }
        }

        let imported = module.imported;
        for call in calls {
            asm.patch_call(call.at, places[(call.function - imported) as usize]);
        }
        let kind = |f: u32| &module.types[module.functions[f as usize] as usize];
        let sizes = |types: &[ValType]| types.iter().map(|t| matches!(t, ValType::I64 | ValType::F64)).collect();
        if exports.iter().any(|e| e.1 < imported) {
            exports.retain(|e| e.1 >= imported);
        }
        let exports = exports
            .into_iter()
            .map(|(name, f)| Export {
                name,
                place: places[(f - imported) as usize],
                params: kind(f).params().len(),
                results: sizes(kind(f).results()),
            })
            .collect();
        let code = core::mem::take(asm.code());
        let size = code.len();
        let code = place(code);
        for (at, functions) in elements {
            for (i, f) in functions.into_iter().enumerate() {
                if f < imported {
                    return unsupported("a function of the kernel in a table");
                }
                let entry = table.get_mut(at.saturating_add(i)).ok_or_else(|| wrong("the table is too small"))?;
                let kind = module.same[module.functions[f as usize] as usize];
                *entry = [(code.address() + places[(f - imported) as usize]) as u64, kind as u64];
            }
        }
        let imports = (0..imported).map(|f| sizes(kind(f).params())).collect();
        Ok(Module { code, size, stubs, globals, memory, most_memory, data, table, exports, imports, block })
    }

    /// How many bytes the code has
    pub fn size(&self) -> usize {
        self.size
    }
}

impl Program {
    /// A new program with its own memory. `None` if there isn't enough.
    pub fn new(module: Rc<Module>) -> Option<Program> {
        let mut memory = Vec::new();
        memory.try_reserve_exact(module.memory).ok()?;
        memory.resize(module.memory, 0);
        for (at, data) in &module.data {
            memory[*at..at + data.len()].copy_from_slice(data);
        }
        let mut block = alloc::vec![0; shared::GLOBALS as usize / 8];
        block.extend(&module.globals);
        block[shared::TABLE as usize / 8] = module.table.as_ptr() as u64;
        block[shared::TABLE_LENGTH as usize / 8] = module.table.len() as u64;
        let (values, returns) = (alloc::vec![0; STACK], alloc::vec![0; returns(STACK)]);
        Some(Program { module, shared: block, memory, values, returns, last: None })
    }

    fn get(&self, at: u32) -> u64 {
        self.shared[at as usize / 8]
    }

    fn set(&mut self, at: u32, value: u64) {
        self.shared[at as usize / 8] = value;
    }

    /// Prepares to run an exported function. `None` if there is none with this name and so many parameters.
    pub fn start(&mut self, name: &str, arguments: &[u64]) -> Option<()> {
        let &Export { place: at, params, .. } = self.module.exports.iter().find(|e| e.name == name)?;
        if params != arguments.len() {
            return None;
        }
        self.values[..params].copy_from_slice(arguments);
        let last = self.returns.len() - 1;
        self.returns[last] = (self.module.code.address() + self.module.stubs.done) as u128;
        self.set(shared::NEXT, (self.module.code.address() + at) as u64);
        self.set(shared::RETURNS, &raw const self.returns[last] as u64);
        self.set(shared::FRAME, self.values.as_ptr() as u64);
        self.set(shared::LIMIT, self.values.as_ptr_range().end as u64);
        Some(())
    }

    /// The results of a function that is done
    pub fn results(&mut self, name: &str) -> &[u64] {
        let sizes = self.module.exports.iter().find(|e| e.name == name).map_or(&[][..], |e| &e.results);
        clean(&mut self.values, sizes)
    }

    /// The memory, which can be somewhere else after the program ran
    pub fn memory(&mut self) -> &mut [u8] {
        &mut self.memory
    }

    /// Where the operands of a call are on the stack
    fn operands(&self) -> usize {
        (self.get(shared::OPERANDS) as usize - self.values.as_ptr() as usize) / 8
    }

    /// The arguments of the call that stopped the program
    pub fn arguments(&mut self, function: u32) -> &[u64] {
        let at = self.operands();
        clean(&mut self.values[at..], &self.module.imports[function as usize])
    }

    /// The result of the call that stopped the program
    pub fn answer(&mut self, value: u64) {
        let at = self.operands();
        // A function without parameters and results can be called with a stack that is full.
        if let Some(to) = self.values.get_mut(at) {
            *to = value;
        }
    }

    /// What is left of the share
    pub fn left(&self) -> u64 {
        let left = self.get(shared::FUEL);
        (if Processor::PAIRS { left as i32 as i64 } else { left as i64 }).max(0) as u64
    }

    /// Goes on for about so many instructions, or until something else stops the program.
    pub fn run(&mut self, share: u64) -> Stop {
        self.set(shared::FUEL, share.min(if Processor::PAIRS { i32::MAX as u64 } else { i64::MAX as u64 }));
        loop {
            self.set(shared::MEMORY, self.memory.as_ptr() as u64);
            self.set(shared::LENGTH, self.memory.len() as u64);
            // Safety: the code was made for this block, and only writes to it, the memory and the two stacks.
            unsafe {
                let enter = self.module.code.address() + self.module.stubs.enter;
                let enter: extern "C" fn(*mut u64) = core::mem::transmute(enter as *const ());
                let block = &self.module.block;
                block.iter().zip(&self.shared).for_each(|(to, from)| to.set(*from));
                enter(self.shared.as_mut_ptr());
                block.iter().zip(&mut self.shared).for_each(|(from, to)| *to = from.get());
            }
            match self.get(shared::CAUSE) as u32 {
                cause::DONE => return Stop::Done,
                cause::SHARE => return Stop::Share,
                cause::STACK if self.grow_stack() => {}
                cause::STACK => return Stop::Failed("call stack exhausted"),
                cause::UNREACHABLE => return Stop::Failed("unreachable"),
                cause::OUTSIDE => return Stop::Failed("out of bounds memory access"),
                cause::BY_ZERO => return Stop::Failed(operation::BY_ZERO),
                cause::OVERFLOW => return Stop::Failed(operation::TOO_LARGE),
                cause::TABLE => return Stop::Failed("undefined element"),
                cause::KIND => return Stop::Failed("indirect call type mismatch"),
                n if n >= cause::IMPORT => return Stop::Call(n - cause::IMPORT),
                n => match self.operate(Operation::from_number(n - cause::OPERATION)) {
                    Ok(()) => {}
                    Err(why) => return Stop::Failed(why),
                },
            }
        }
    }

    /// The same as a job for another core. `last` has the result after it.
    pub fn job(&mut self, share: u64) -> Job {
        Job { program: self, share }
    }

    /// Why the program stopped in the last job
    pub fn last(&mut self) -> Option<Stop> {
        self.last.take()
    }

    /// Takes the share from a program that runs on another core, so that it stops soon. The core may write the old one at
    /// the same time, so this has to be called until it has stopped.
    pub fn hurry(&self) {
        // Safety: it is a number in the block.
        unsafe { self.shared.as_ptr().cast_mut().add(shared::FUEL as usize / 8).write_volatile(u64::MAX) };
    }

    /// The size of the memory
    pub fn size(&self) -> usize {
        self.memory.len()
    }

    /// Doubles both stacks. Nothing on them says where they are.
    fn grow_stack(&mut self) -> bool {
        let size = self.values.len() * 2;
        if size > MOST_STACK {
            return false;
        }
        let frame = self.get(shared::FRAME) as usize - self.values.as_ptr() as usize;
        let used = self.returns.as_ptr_range().end as usize - self.get(shared::RETURNS) as usize;
        let (mut new, count) = (Vec::new(), returns(size));
        if new.try_reserve_exact(count).is_err() || self.values.try_reserve_exact(size / 2).is_err() {
            // The values may be somewhere else now, but the program ends.
            return false;
        }
        new.resize(count, 0);
        // On x86_64 the last one can be half used.
        let words = used.div_ceil(16);
        new[count - words..].copy_from_slice(&self.returns[self.returns.len() - words..]);
        self.returns = new;
        self.values.resize(size, 0);
        self.set(shared::RETURNS, (self.returns.as_ptr_range().end as usize - used) as u64);
        self.set(shared::FRAME, self.values.as_ptr() as u64 + frame as u64);
        self.set(shared::LIMIT, self.values.as_ptr_range().end as u64);
        true
    }

    fn operate(&mut self, operation: Operation) -> Result<(), &'static str> {
        const OUTSIDE: &str = "out of bounds memory access";
        let at = self.operands();
        let given = |i: usize| self.values.get(at + i).copied().unwrap_or(0);
        let (a, b, c) = (given(0), given(1), given(2));
        let part = |at: u64, size: u64| (at as u32 as usize, (at as u32 as usize).saturating_add(size as u32 as usize));
        match operation {
            Operation::Grow => {
                let old = self.memory.len();
                let size = (a as u32 as usize).saturating_mul(PAGE).saturating_add(old);
                let fits = size <= self.module.most_memory && self.memory.try_reserve(size - old).is_ok();
                if fits {
                    self.memory.resize(size, 0);
                }
                self.values[at] = if fits { (old / PAGE) as u64 } else { u32::MAX as u64 };
            }
            Operation::Copy => {
                let ((to, to_end), (from, end)) = (part(a, c), part(b, c));
                if end > self.memory.len() || to_end > self.memory.len() {
                    return Err(OUTSIDE);
                }
                self.memory.copy_within(from..end, to);
            }
            Operation::Fill => {
                let (from, end) = part(a, c);
                self.memory.get_mut(from..end).ok_or(OUTSIDE)?.fill(b as u8);
            }
            _ => self.values[at] = operation.calculate(a, b)?,
        }
        Ok(())
    }
}
