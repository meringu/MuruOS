//! The engine that runs programs with the interpreter wasmi, on every processor

use crate::engine::{Called, Calling, Engine, Instance, Ran, ARGUMENTS};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use core::mem;
use wasmi::{
    CompilationMode, Config, Error, ExternType, Func, Linker, Memory, MemoryType, Module, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc, TypedResumableCall, TypedResumableCallHostTrap, TypedResumableCallOutOfFuel, Val,
    ValType,
};

pub struct Interpreter;

/// What a program called. The host function fails with this, and the program goes on once there is a result.
#[derive(Debug)]
struct Call {
    number: usize,
    arguments: [u64; ARGUMENTS],
    count: usize,
    long: bool,
    result: bool,
}

impl core::fmt::Display for Call {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "call {}", self.number)
    }
}

impl wasmi::errors::HostError for Call {}

enum State {
    New(TypedFunc<(), ()>),
    Paused(TypedResumableCallOutOfFuel<()>),
    /// The result is missing, or there.
    Calling(TypedResumableCallHostTrap<()>, Option<u64>),
    Ended,
}

struct Running {
    store: Store<StoreLimits>,
    memory: Memory,
    state: State,
}

impl Engine for Interpreter {
    fn load(
        &self,
        wasm: &[u8],
        number: &dyn Fn(&str, &str) -> usize,
        most_memory: usize,
    ) -> Result<Box<dyn Instance>, String> {
        let problem = |e: &dyn ToString| e.to_string();
        // What an engine has compiled is only freed with the engine, so each program has its own.
        // A function is checked and translated when it is first called, which skips the ones that aren't.
        let config = &mut Config::default();
        let engine = wasmi::Engine::new(config.compilation_mode(CompilationMode::Lazy).consume_fuel(true));
        let mut store = Store::new(&engine, StoreLimitsBuilder::new().memory_size(most_memory).build());
        store.limiter(|limits| limits);
        // Functions such as `memory.fill` in the start of a module need some.
        let _ = store.set_fuel(u64::MAX);
        let module = Module::new(&engine, wasm).map_err(|e| problem(&e))?;
        let mut linker = <Linker<StoreLimits>>::new(&engine);
        for import in module.imports() {
            let ExternType::Func(kind) = import.ty() else { continue };
            let number = number(import.module(), import.name());
            let (result, long) = (!kind.results().is_empty(), kind.results() == [ValType::I64]);
            let function = Func::new(&mut store, kind.clone(), move |_, given, _| {
                let mut arguments = [0; ARGUMENTS];
                for (to, from) in arguments.iter_mut().zip(given) {
                    *to = match from {
                        Val::I32(n) => *n as u32 as u64,
                        Val::I64(n) => *n as u64,
                        _ => 0,
                    };
                }
                let count = given.len().min(ARGUMENTS);
                Err(Error::host(Call { number, arguments, count, long, result }))
            });
            // The same one can be there twice.
            let _ = linker.define(import.module(), import.name(), function);
        }
        let instance = linker.instantiate_and_start(&mut store, &module).map_err(|e| problem(&e))?;
        let start = instance.get_typed_func::<(), ()>(&store, "_start").map_err(|_| "it has no `_start`")?;
        let memory = match instance.get_memory(&store, "memory") {
            Some(m) => m,
            None => Memory::new(&mut store, MemoryType::new(0, Some(0))).map_err(|e| problem(&e))?,
        };
        Ok(Box::new(Running { store, memory, state: State::New(start) }))
    }
}

impl Instance for Running {
    fn run(&mut self, share: u64, call: Calling) -> Ran {
        let needed = if let State::Paused(paused) = &self.state { paused.required_fuel() } else { 0 };
        let _ = self.store.set_fuel(share.max(needed));
        loop {
            let store = &mut self.store;
            let result = match mem::replace(&mut self.state, State::Ended) {
                State::New(start) => start.call_resumable(store, ()),
                State::Paused(paused) => paused.resume(store),
                State::Calling(waiting, None) => {
                    self.state = State::Calling(waiting, None);
                    return Ran::Later;
                }
                State::Calling(waiting, Some(value)) => {
                    let about = waiting.host_error().downcast_ref::<Call>();
                    let value = match about {
                        Some(Call { result: false, .. }) | None => None,
                        Some(Call { long: true, .. }) => Some(Val::I64(value as i64)),
                        Some(_) => Some(Val::I32(value as i32)),
                    };
                    waiting.resume(store, value.as_slice())
                }
                State::Ended => return Ran::Ended(0),
            };
            let waiting = match result {
                Ok(TypedResumableCall::Finished(())) => return Ran::Ended(0),
                Ok(TypedResumableCall::OutOfFuel(paused)) => {
                    self.state = State::Paused(paused);
                    return Ran::Share;
                }
                Ok(TypedResumableCall::HostTrap(waiting)) => waiting,
                Err(e) => return Ran::Failed(e.to_string()),
            };
            let Some(about) = waiting.host_error().downcast_ref::<Call>() else {
                return Ran::Failed(waiting.host_error().to_string());
            };
            match call(about.number, &about.arguments[..about.count], self.memory.data_mut(&mut self.store)) {
                Called::Value(value) => self.state = State::Calling(waiting, Some(value)),
                Called::Later => {
                    self.state = State::Calling(waiting, None);
                    return Ran::Later;
                }
                Called::Exit(status) => return Ran::Ended(status),
            }
        }
    }

    fn answer(&mut self, value: u64) {
        if let State::Calling(_, answer) = &mut self.state {
            *answer = Some(value);
        }
    }

    fn memory(&mut self) -> &mut [u8] {
        self.memory.data_mut(&mut self.store)
    }
}
