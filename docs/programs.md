# Writing a program for MuruOS

The programs in `userland/` are written in [Murulang](https://murulang.henare.dev). Each `userland/NAME.muru` becomes
`/bin/NAME`, a WebAssembly file of its own. To add one, add the file and a line to the test `programs_work` in
`crates/core/tests/shell.rs`.

```muru
# shout [FILE...]: prints the lines in capitals

import "lib/tool.muru"
import std/bytes

main!(args) =
  (status, _) = tool.lines!("shout", args, (), (_, line) => ((), bytes.upper(line) ++ "\n"))
  status
```

`cargo test -p muru-core` compiles every program and runs it. The compiler is a library that Cargo fetches at the commit in
`crates/userland/Cargo.toml`. Its warnings fail the build too.

## What the programs share

| File | |
|---|---|
| `lib/tool.muru` | options, error messages, reading files or standard input piece by piece or line by line |
| `lib/tree.muru` | paths, and going through folders |
| `lib/pattern.muru` | `*` and `?`, and the patterns of `grep` |
| `lib/system.muru` | starting programs, pipes, single keys, power off |
| `lib/syntax.muru`, `lib/editor.muru` | the commands and the line editor of the shell |

## What a program can count on

- **Files, arguments, clocks and random numbers** come through WASI preview 1, which the standard library of Murulang uses.
  Programs in other languages work as well: put a `wasm32-wasip1` command in `rootfs/bin/`. A call that MuruOS lacks gives
  the error `ENOSYS`.
- **The current folder** is `$PWD`. WASI has none, so a program adds it to relative paths itself, and Murulang's
  `std/file` does. The one folder that is open at the start is `/`.
- **Pipes** hold 64 KB. The program that writes waits while the pipe is full. Writing to a pipe that nobody reads any more
  is an error, which is how `yes | head` ends.
- **Memory** ends at 64 MB per program.
- **A file that starts with `#!/bin/mush`** is run by that program.

## Exit status

| Status | |
|---|---|
| 0 | it worked |
| 1, 2 | it didn't; 2 is for wrong arguments |
| 126 | the file isn't a program |
| 127 | there is no such program |
| 130 | ctrl-C ended it |
| 134 | it crashed |

## The `muruos` module

WASI can't start programs, so the kernel has a few more functions. `userland/lib/system.muru` declares them, and the shell
is the main program to use them.

| Function | |
|---|---|
| `spawn(file, arguments, environment, in, out, errors) -> i32` | starts a program; the texts are an address and a length each, with a zero byte after every argument. Gives its number, or a WASI error number below zero |
| `wait(program) -> i32` | waits for the end of a program, and gives its status |
| `pipe() -> i32` | makes a pipe, and gives the end to read from; the next number is the end to write to |
| `raw(on)` | keys come one at a time as they are pressed, without being shown |
| `poweroff()` | turns the computer off |
