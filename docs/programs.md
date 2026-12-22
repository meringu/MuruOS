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
`Cargo.toml`. Its warnings fail the build too.

The sources are also on MuruOS, in `/usr/src`. There, `muru build /usr/src/ls.muru -o /bin/ls` replaces `ls`. It
stays that way, also when a newer MuruOS is started with the same disk.

| Command on MuruOS | |
|---|---|
| `edit FILE` | the text editor. Ctrl-S saves, ctrl-X exits, ctrl-Z undoes, ctrl-Y redoes, ctrl-F finds, ctrl-K cuts lines and ctrl-U pastes them. Ctrl-R saves a `.muru` file, compiles it and starts it, or goes to the line of the first error |
| `muru run FILE.muru [ARGS...]` | compiles a program and starts it |
| `muru build FILE.muru [-o OUT.wasm]` | compiles it to a file |
| `muru check FILE.muru` | only looks for errors |

A program that starts with the line `#!/bin/muru` can be started by its name: `./hello.muru`.

## Programs in other languages

A command compiled for `wasm32-wasip1` runs if it needs no threads and no other programs. This puts
[ripgrep](https://github.com/BurntSushi/ripgrep) 16.0.0 on MuruOS, without changes to it:

```sh
rustup target add wasm32-wasip1
CARGO_PROFILE_RELEASE_STRIP=true cargo install ripgrep --locked --target wasm32-wasip1 --root out
cp out/bin/rg.wasm rootfs/bin/rg
```

Every file in `rootfs/` is part of the next build. On a MuruOS that runs, `fetch -o rg ADDRESS` gets the file from a web
server, and `./rg` starts it.

The WASI library of C and Rust treats `/x` and `x` as the same path. MuruOS gives it the current folder and the folders in
`/`, so paths such as `x`, `../x` and `/home/x` work. Two kinds don't: `/` alone means the current folder, and `home/x`
means `/home/x` even in a folder that has its own `home`.

WASI has `sock_accept` but no function that opens a port, so a server in Rust declares the one of MuruOS. The rest is the
standard library:

```rust
#[link(wasm_import_module = "muruos")]
unsafe extern "C" {
    fn listen(port: i32) -> i32;
}

let port = unsafe { TcpListener::from_raw_fd(listen(80)) };
let (stream, _) = port.accept()?;
```

## Scripts

A script is a file with commands of the shell, `mush`, which starts with the line `#!/bin/mush`.

```sh
#!/bin/mush
# Compiles each program that is named, and says which ones have errors
for program in "$@"; do
  if muru check $program 2> /tmp/errors; then
    echo $program: $(wc -l < $program) lines
  else
    echo $program: has errors
  fi
done
```

- `if` with `elif` and `else`, `for NAME in WORDS`, `while` and `until` work as in other shells. There are no functions, no
  `case`, no arithmetic (`$((1 + 1))`), and no programs in the background (`&`).
- A variable is always one word, even if it has spaces and there are no quotes around it. `$(...)` without quotes becomes
  a word for each word that was printed.
- A loop or `if` that is part of a pipeline or has a redirect runs in a shell of its own, so its `cd` and its variables end
  with it.

## What the programs share

| File | |
|---|---|
| `lib/tool.muru` | options, error messages, reading files or standard input piece by piece or line by line |
| `lib/tree.muru` | paths, and going through folders |
| `lib/pattern.muru` | `*` and `?`, and the patterns of `grep` |
| `lib/copy.muru`, `lib/dates.muru` | copying files with their times, and writing dates |
| `lib/system.muru` | starting programs, pipes, connections to other computers, single keys, power off |
| `lib/keys.muru` | what a pressed key is |
| `lib/colour.muru` | the colours of a Murulang program in the editor |
| `lib/syntax.muru`, `lib/editor.muru` | the commands and the line editor of the shell |

## What the kernel provides

- **Files, arguments, clocks and random numbers** come through WASI preview 1, which the standard library of Murulang uses.
  A call that MuruOS lacks gives the error `ENOSYS`.
- **What stays:** all files but those in `/tmp`, if there is a disk; [files.md](files.md). After `sync!` in `std/io`, what
  was written is still there if the power fails.
- **Links, times and places in files** work as WASI has them. `std/file` and `std/io` have functions for them.
- **The current folder** is `$PWD`. WASI has none, so a program adds it to relative paths itself, and Murulang's
  `std/file` does. The folder with the number 3 is `/`.
- **Connections** come from `connect!(name, port)` in `lib/system.muru`, and are read and written like files. `secure!(stream, name)`
  encrypts one, if the other computer has a certificate for the name.
- **Servers** call `open_port!(port)`, and `next!` for each connection. `secure_as!(stream, certificates, key)` encrypts it
  with files in the PEM format. A program outside `userland/` imports `/usr/src/lib/system.muru`.
  `crates/core/tests/network` has a web server in Murulang and one in Rust.
- **Several connections at once:** `poll_oneoff` waits for any number of them, and with the flag `NONBLOCK` reading, writing
  and `sock_accept` give the error `EAGAIN` instead of waiting.
- **Pipes** hold 64 KB. The program that writes waits while the pipe is full. Writing to a pipe that nobody reads any more
  is an error, which is how `yes | head` ends.
- **Memory** ends at 64 MB per program.
- **A file that starts with `#!/bin/mush`** is run by that program. `#!/bin/muru` works the same way.
- **The screen** has `$COLUMNS` columns and `$LINES` rows. It understands these escape sequences: `ESC [ row ; column H`
  moves the cursor, `ESC [ K` clears the rest of the row, `ESC [ J` that and the rows below, `ESC [ 2 J` everything, and
  `ESC [ 7 m` starts inverse letters. `ESC [ 30 m` to `37 m` are the colours black, red, green, yellow, blue, magenta, cyan
  and white, and `90 m` to `97 m` brighter ones. `ESC [ 0 m` ends all of that.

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
| `dial(name, port) -> i32` | connects to another computer, and gives a descriptor or a WASI error number below zero |
| `encrypt(descriptor, name) -> i32` | encrypts a connection with TLS. 0 if both sides agreed, otherwise an error number below zero, or a descriptor to read the reason from |
| `encrypt_as(descriptor, certificates, key) -> i32` | the same for a server. It doesn't wait for the other side: the first read or write does |
| `listen(port) -> i32` | opens a port, and gives a descriptor for `sock_accept` or `accept` |
| `accept(descriptor) -> i32` | waits for the next connection, and gives its descriptor |
| `raw(on)` | keys come one at a time as they are pressed, without being shown |
| `ask_storage(arguments) -> i32` | a command for the file system, as `/bin/fs` has them, with a zero byte after every argument. Gives a descriptor to read the answer from or, for `receive`, to write the stream to, which `fd_sync` ends |
| `poweroff()` | turns the computer off |
