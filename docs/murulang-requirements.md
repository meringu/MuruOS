# What MuruOS needs from murulang

Written from the OS side, to be settled with the murulang design. The aim: coreutils and eventually mush
written in murulang and running as WASI modules on MuruOS. The stopgap today is `userland/box` (Rust, ~40 applets,
~230 KB of WASM); every item below removes something `box` does with Rust's standard library.

## Where murulang is today (from reading the repo)

Compiles to WebAssembly text (`wat` crate), imports only `wasi_snapshot_preview1.fd_write`, has two builtin
output helpers (`printi`, `printc`), integers and ternaries, curried functions with type inference, and a
`main` that returns an int. There are no strings, lists, bytes, records, errors, or I/O beyond printing.

## Compile target (hard requirements)

1. **A WASI command**: export `_start` and `memory`; the process exit status comes from `proc_exit` (or the return
   value of `main`). MuruOS only runs commands, not reactors.
2. **WASI preview 1, as-is.** No threads, no SIMD required, no reference types, no exceptions, no GC proposal.
   (wasmi supports more, but the OS should stay free to swap interpreters.) Multi-value and bulk memory are fine
   (Rust's own output uses them).
3. **Small output.** A `cat` should be a few KB, not hundreds: no big runtime, no formatting machinery pulled in
   by default. The kernel loads and validates every program from RAM each run, with no cache.
4. **Floating point is optional and slow** here (soft float). Do not use it for anything incidental (`int`
   formatting, lengths).
5. **Deterministic exit on trap**: an out-of-bounds access or `unreachable` should be a trap, not undefined
   behaviour. The OS prints the trap and returns status 134.

## Language features coreutils need

| Need | Why |
|---|---|
| **Bytes and strings** (`[u8]`, UTF-8 text, slicing, comparing, concatenation, splitting, parsing ints) | everything |
| **Lists / arrays** with `map`, `filter`, `fold`, `sort`, and growable buffers | `sort`, `uniq`, `tac`, `wc`, `grep` |
| **Recursion without stack blowup** (tail calls, or loops) | `cat` over a large file; the interpreter stack is finite |
| **Mutable local state or an effect story** (State/IO) | reading and writing, counters, buffers |
| **Result / Option-style errors** and a way to report them with an exit code | every tool: "no such file", "permission denied" |
| **Records or tuples** | directory entries, file stats |
| **Pattern matching on strings and lists** | argument parsing (`-n 5`, `--`), `cut -d`, `tr` sets |
| **Modules / imports of a standard library written in murulang** | share `argparse`, `lines`, `glob` across tools |

## Standard library (murulang-side API, WASI-backed)

Minimum for a useful `cat`/`ls`/`grep`:

- `args : [string]`, `env : string -> option string`, `exit : int -> never`
- `stdin`, `stdout`, `stderr` as streams: `read : stream -> int -> bytes` (blocking; empty = EOF),
  `write : stream -> bytes -> unit`, `lines`, `read_all`
- Files: `open path mode`, `read`, `write`, `seek`, `close`, `stat`, `read_dir`, `mkdir`, `remove`, `rename`
- `now`, `sleep`, `random_bytes`
- `isatty fd`, so output can switch between columns and one-per-line

## Conventions the OS already fixes (so the library must follow them)

- **No working directory in WASI.** The shell exports `$PWD`. Resolve relative paths against it and open them
  through the `/` preopen (fd 3). The standard library should do this once, for every program.
- **Only `/` is preopened** (fd 3). Walk `fd_prestat_get` from fd 3 upward to find preopens; stop at `EBADF`.
- **stdin** is a line-edited console (cooked, echoed, Ctrl-D = EOF) or a buffered pipe or file. `fd_read` blocks
  until a line is available.
- **A pipe is a buffered file**, not a stream: a stage runs to completion before the next starts. Programs must
  not assume they run concurrently with their neighbour.
- Exit status `0` success, `1` general failure, `2` usage; `127` and `126` are the shell's.
- The OS prints usage errors as `name: message` on stderr; follow the same shape.

## Decisions for us to make

1. **Preview 1 or the component model?** Preview 1 now; the component model when it can express streams and
   sockets and wasmi (or its successor) runs it. Is murulang happy to target preview 1 through a thin
   standard-library layer so the switch is local?
2. **How does a murulang `main` look for a command?** `main : [string] -> int` (args in, status out) is the
   obvious shape, with effects through the standard library.
3. **Process spawning for a murulang shell.** WASI has no `spawn`. MuruOS would add a custom import module, e.g.
   `muru:proc.spawn(path, argv, env, stdin_fd, stdout_fd, stderr_fd) -> pid` and `muru:proc.wait(pid) -> status`.
   murulang needs a way to declare such imports (FFI to a named host module) even if only the standard library
   uses it.
4. **Can murulang be self-hosted?** For this OS it does not need to be: compile on a development machine, run on
   MuruOS. If self-hosting is wanted later, the compiler itself must be a WASI module: no threads, no filesystem
   beyond WASI, memory under a few hundred MB, and the OS needs persistent storage first.
5. **Testing contract.** A murulang program should be testable on the host with any WASI runtime and again on
   MuruOS; `cargo xtask test-boot` is the OS-side harness and `crates/core/tests/shell.rs` shows how to run a
   command against the real WASI host in-process.

## Suggested order

1. strings + bytes + list builtins in the language, an `args`/`exit`/`stdout` library: `echo`, `true`, `false`,
   `seq`, `yes`, `basename`
2. stdin and files: `cat`, `head`, `tail`, `wc`, `tr`, `rev`, `tac`, `sort`, `uniq`, `nl`
3. directories: `ls`, `mkdir`, `rm`, `cp`, `mv`, `find`, `du`
4. `grep` (needs a small regex or glob library), `cut`, `test`
5. spawn, then mush in murulang
