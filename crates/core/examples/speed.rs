//! Compares the two engines: `cargo run --release -p muru-core --example speed --features native`

#[path = "../tests/common/mod.rs"]
mod common;

use muru_core::engine::{Called, Engine, Ran};
use muru_core::interpreter::Interpreter;
use muru_core::native::Native;
use std::time::Instant;

/// A program that calculates and gives nothing back
fn module(body: &str) -> Vec<u8> {
    wat::parse_str(format!("(module (memory (export \"memory\") 16) {body})")).unwrap()
}

fn main() {
    let programs = userland::programs().unwrap();
    let engines: [(&str, Box<dyn Engine>); 2] =
        [("interpreter", Box::new(Interpreter)), ("machine code", Box::new(Native::new(common::place)))];

    let mut all = 0;
    for (name, wasm) in &programs {
        let result = muru_native::Module::load(wasm, &mut |_, _| {}, 1 << 26, &common::place);
        if let Err(why) = result {
            println!("{name} isn't compiled: {why:?}");
        }
        all += wasm.len();
    }
    println!("{} programs with {all} bytes", programs.len());
    for (engine, e) in &engines {
        for name in ["cat", "mush", "muru"] {
            let wasm = &programs.iter().find(|p| p.0 == name).unwrap().1;
            let start = Instant::now();
            e.load(wasm, &|_, _| 0, 1 << 26).unwrap();
            let first = start.elapsed();
            e.load(wasm, &|_, _| 0, 1 << 26).unwrap();
            println!("{engine}: loading {name} takes {first:?}, then {:?}", start.elapsed() - first);
        }
    }

    let tests = [
        (
            "calls (fib 32)",
            "(func $fib (param i32) (result i32) (if (result i32) (i32.lt_s (local.get 0) (i32.const 2)) (then (local.get 0))
               (else (i32.add (call $fib (i32.sub (local.get 0) (i32.const 1))) (call $fib (i32.sub (local.get 0) (i32.const 2)))))))
             (func (export \"_start\") (drop (call $fib (i32.const 32))))",
        ),
        (
            "memory (a sieve, 20 times)",
            "(func (export \"_start\") (local $n i32) (local $i i32) (local $j i32)
               (loop $again
                 (memory.fill (i32.const 0) (i32.const 0) (i32.const 1000000))
                 (local.set $i (i32.const 2))
                 (loop $next
                   (if (i32.eqz (i32.load8_u (local.get $i))) (then
                     (local.set $j (i32.shl (local.get $i) (i32.const 1)))
                     (block $end (loop $mark
                       (br_if $end (i32.ge_u (local.get $j) (i32.const 1000000)))
                       (i32.store8 (local.get $j) (i32.const 1))
                       (local.set $j (i32.add (local.get $j) (local.get $i)))
                       (br $mark)))))
                   (br_if $next (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 1000000))))
                 (br_if $again (i32.lt_u (local.tee $n (i32.add (local.get $n) (i32.const 1))) (i32.const 20)))))",
        ),
        (
            "floats (30 million steps)",
            "(func (export \"_start\") (local $i i32) (local $x f64) (local $y f64)
               (loop $next
                 (local.set $x (f64.add (f64.mul (local.get $x) (f64.const 0.5)) (f64.convert_i32_s (local.get $i))))
                 (local.set $y (f64.sub (local.get $x) (f64.mul (local.get $y) (f64.const 0.25))))
                 (br_if $next (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 30000000)))))",
        ),
    ];
    for (what, body) in tests {
        for (engine, e) in &engines {
            let mut program = e.load(&module(body), &|_, _| 0, 1 << 26).unwrap();
            let start = Instant::now();
            while program.run(1_000_000, &mut |_, _, _| Called::Value(0)) == Ran::Share {}
            println!("{engine}: {what} {:?}", start.elapsed());
        }
    }
}
