# Writing a program for MuruOS

The programs in `userland/` are written in [Murulang](https://murulang.henare.dev). Each `userland/NAME.muru` becomes
`/bin/NAME`, a WebAssembly file of its own. To add one, add the file and a line to the test `programs_work` in
`crates/core/tests/shell.rs`. With a line in `PACKAGES` of `crates/userland/src/lib.rs` it isn't part of the system, but
a [package](packages.md) that `pkg` installs to `/usr/bin/NAME`.

```muru
# shout [FILE...]: prints the lines in capitals

import "lib/tool.muru"
import std/bytes

main!(args) =
  (status, _) = tool.lines!("shout", args, (), (_, line) => ((), bytes.upper(line) ++ "\n"))
  status
```

`cargo test -p muru-core` compiles every program and runs it. The compiler is a library that Cargo fetches at the commit
in `Cargo.toml`. Its warnings fail the build too.

`su root pkg install edit muru` installs a text editor and the compiler on MuruOS, and the sources of all these programs in
`/usr/src`. There, `muru build /usr/src/ls.muru -o /bin/ls` replaces `ls`. It stays that way, also when a newer MuruOS is
started with the same disk.

| Command on MuruOS | |
|---|---|
| `edit FILE` | the text editor. Ctrl-S saves, ctrl-X exits, ctrl-Z undoes, ctrl-Y redoes, ctrl-F finds, ctrl-K cuts lines and ctrl-U pastes them. Ctrl-R saves a `.muru` file, compiles it and starts it, or goes to the line of the first error |
| `muru run FILE.muru [ARGS...]` | compiles a program and starts it |
| `muru build FILE.muru [-o OUT.wasm]` | compiles it to a file |
| `muru check FILE.muru` | only looks for errors |

A program that starts with the line `#!/usr/bin/env muru` can be started by its name: `./hello.muru`.
`env` looks for `muru` in the folders of `$PATH`.

## Programs in other languages

A command compiled for `wasm32-wasip1` runs if it needs no threads and no other programs. This puts
[ripgrep](https://github.com/BurntSushi/ripgrep) 16.0.0 on MuruOS, without changes to it:

```sh
rustup target add wasm32-wasip1
CARGO_PROFILE_RELEASE_STRIP=true cargo install ripgrep --locked --target wasm32-wasip1 --root out
cp out/bin/rg.wasm rootfs/bin/rg
```

Every file in `rootfs/` is part of the next build. That is also how to try a package before it is published:
`cargo xtask userland` makes those of this repository in `target/programs`, to copy to `rootfs/usr/bin`. On a MuruOS that runs, `fetch -o rg ADDRESS` gets the file from a web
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

- **Commands:** `if` with `elif` and `else`, `for NAME in WORDS`, `while`, `until`, `case`, `{ ...; }`, `( ... )` and `!`
  work as in other shells, as do `break`, `continue`, `eval`, `shift` and `source`.
- **Functions:** `greet() { echo hello $1; }`. `return` ends one, and `local NAME=VALUE` gives a variable its old value
  back at the end. A function in a pipeline, with a redirect or in the background runs in a shell of its own.
- **Variables:** `$((NAME * 2))` calculates with whole numbers of 64 bits. `${NAME:-other}` is for an empty variable, and
  `${NAME:+other}` for one that isn't. `${#NAME}` is its length. `${NAME#PATTERN}` and `${NAME%PATTERN}` leave out the
  shortest start or end that fits, `##` and `%%` the longest.
- **Input and output:** `read NAME...` takes one line. Redirects are `<`, `>`, `>>`, `2>`, `&>`, `2>&1` and `>&2`.
- **Background:** `COMMAND &` doesn't wait for the command, and `$!` is its number. `jobs`, `fg`, `bg`, `wait` and
  `kill` take `%1` or such a number. Ctrl-Z stops the command in the foreground until `fg` or `bg`. `ps` lists all
  programs.
- Not there: here-documents (`<<`), arrays, `trap` and `$IFS`.
- A variable is always one word, even if it has spaces and there are no quotes around it. `$(...)` without quotes becomes
  a word for each word that was printed.
- A loop, `if` or `case` that is part of a pipeline or has a redirect runs in a shell of its own, so its `cd` and its
  variables end with it.

## What the programs share

| File | |
|---|---|
| `lib/tool.muru` | options, error messages, reading files or standard input piece by piece or line by line |
| `lib/tree.muru` | paths, and going through folders |
| `lib/pattern.muru` | `*` and `?`, and the patterns of `grep` |
| `lib/copy.muru`, `lib/dates.muru` | copying files with their times, and writing dates |
| `lib/run.muru` | starting a program by its name, as `xargs` and `timeout` do |
| `lib/system.muru` | starting programs, pipes, connections to other computers, single keys, power off |
| `lib/download.muru` | getting files from web servers |
| `lib/http.muru` | the headers and contents of HTTP messages, and the types of files |
| `lib/web-config.muru` | the settings of the [web server](web.md) |
| `lib/users.muru` | who can use the computer, and modes as text |
| `lib/keys.muru` | what a pressed key is |
| `lib/colour.muru` | the colours of a Murulang program in the editor |
| `lib/syntax.muru`, `lib/arithmetic.muru`, `lib/editor.muru` | the commands, the sums and the line editor of the shell |

## What the kernel provides

- **Files, arguments, clocks and random numbers** come through WASI preview 1, which the standard library of Murulang
  uses. A call that MuruOS lacks gives the error `ENOSYS`.
- **What stays:** all files but those in `/tmp`, if there is a disk; [files.md](files.md). After `sync!` in `std/io`, what
  was written is still there if the power fails.
- **Links, times and places in files** work as WASI has them. `std/file` and `std/io` have functions for them.
- **The current folder** is `$PWD`. WASI has none, so a program adds it to relative paths itself, and Murulang's
  `std/file` does. The folder with the number 3 is `/`.
- **Connections** come from `connect!(name, port)` in `lib/system.muru`, and are read and written like files.
  `secure!(stream, name)` encrypts one, if the other computer has a certificate for the name.
- **Servers** call `open_port!(port)`, and `next!` for each connection. `secure_as!(stream, certificates, key)` encrypts
  it with files in the PEM format. A program outside `userland/` imports `/usr/src/lib/system.muru`.
  `crates/core/tests/network` has a web server in Murulang and one in Rust.
- **Several connections at once:** `poll_oneoff` waits for any number of them, and with the flag `NONBLOCK` reading,
  writing and `sock_accept` give the error `EAGAIN` instead of waiting. `any_ready!` in `lib/system.muru` waits in the
  same way, and `userland/web.muru` serves all its connections with it.
- **Pipes** hold 64 KB. The program that writes waits while the pipe is full. Writing to a pipe that nobody reads any more
  is an error, which is how `yes | head` ends.
- **Memory** ends at 64 MB per program.
- **A file that starts with `#!/bin/mush`** is run by that program. One argument can come after it, as in
  `#!/usr/bin/env muru`. `env` is in `/bin` and in `/usr/bin`, where scripts from other systems expect it.
- **The screen** has `$COLUMNS` columns and `$LINES` rows, which the shell asks for before each command. It understands
  these escape sequences:

  | After `ESC [` | |
  |---|---|
  | `row ; column H` | moves the cursor |
  | `n A`, `n B`, `n C`, `n D` | moves it up, down, right and left by `n` |
  | `column G` | moves it in the row |
  | `K`, `2 K` | clears the rest of the row, or the whole row |
  | `J`, `2 J` | clears from the cursor on, or everything |
  | `30 m` to `37 m` | black, red, green, yellow, blue, magenta, cyan and white letters; `90 m` to `97 m` are brighter |
  | `40 m` to `47 m` | the same colours behind the letters; `100 m` to `107 m` are brighter |
  | `38 ; 5 ; n m`, `38 ; 2 ; r ; g ; b m` | the nearest of these 16 colours; with 48 behind the letters |
  | `7 m` | swaps the colours of the letters and behind them |
  | `39 m`, `49 m`, `0 m` | the usual colour of letters, behind them, or both |

## Exit status

| Status | |
|---|---|
| 0 | it worked |
| 1, 2 | it didn't; 2 is for wrong arguments |
| 126 | the file isn't a program |
| 127 | there is no such program |
| 130 | ctrl-C ended it |
| 134 | it crashed |
| 137, 143 | `kill -9` or `kill` ended it. Other signals also give 128 and their number |
| 148 | ctrl-Z stopped it, and `fg` continues it |

## The `muruos` module

WASI can't start programs, so the kernel has a few more functions. `userland/lib/system.muru` declares them, and the shell
is the main program to use them.

| Function | |
|---|---|
| `spawn(file, arguments, environment, in, out, errors, behind) -> i32` | starts a program; the texts are an address and a length each, with a zero byte after every argument. With `behind` 1 it is in the background, where it gets no keys. Gives its number, or a WASI error number below zero |
| `wait(program, how) -> i32` | gives the status of a program that this one started. With `how` 0 it waits for the end, with 1 also until ctrl-Z stops the program, and with 2 it doesn't wait. -1: no such program, -2: stopped, -3: still runs, -4: ctrl-C was pressed |
| `signal(program, number) -> i32` | sends a signal to a program and all that it started. 0, or an error number below zero |
| `signals() -> i32` | gives a descriptor with a byte for each signal that comes. From then on signals don't end this program, except 9 |
| `front(program, on) -> i32` | brings a program and all that it started to the foreground, or puts them into the background |
| `programs() -> i32` | gives a descriptor with a line for each program: number, parent, number of the user, 1 if in the background, milliseconds, kilobytes, state, arguments, with tabs between them |
| `id() -> i32` | the number of this program |
| `user() -> i32` | the number of the user whose program this is; root is 0 |
| `become(name, password, strict) -> i32` | goes on as another user. Root needs no password, unless `strict` is 1. 0, or an error number below zero |
| `set_password(name, old, new) -> i32` | changes a password; an empty one removes it. Root doesn't need the old one |
| `owner(folder, follow, path) -> i64` | the number of the owner of a file times 65536, and its mode. `folder` is a descriptor as for WASI, such as 3 for `/`. Below zero it is an error number |
| `set_mode(folder, path, mode) -> i32`, `set_owner(folder, path, user) -> i32` | change them. 0, or an error number |
| `pipe() -> i32` | makes a pipe, and gives the end to read from; the next number is the end to write to |
| `dial(name, port) -> i32` | connects to another computer, and gives a descriptor or a WASI error number below zero |
| `dial_later(name, port) -> i32` | the same without waiting. Once the descriptor is ready to write, it is connected or writing gives the error |
| `write_now(descriptor, bytes) -> i32` | writes what fits without waiting, and gives how many bytes that was |
| `peer(descriptor) -> i32` | gives a descriptor to read the address and the port of the other side from |
| `ready(events, milliseconds) -> i32` | waits until one of several descriptors is ready. `events` are numbers of 4 bytes: the descriptor times 2, and 1 more to wait for writing. Gives a descriptor to read those that are ready from, a line for each |
| `encrypt(descriptor, name) -> i32` | encrypts a connection with TLS. 0 if both sides agreed, otherwise an error number below zero, or a descriptor to read the reason from |
| `encrypt_as(descriptor, certificates, key) -> i32` | the same for a server. It doesn't wait for the other side: the first read or write does |
| `listen(port) -> i32` | opens a port, and gives a descriptor for `sock_accept` or `accept` |
| `accept(descriptor) -> i32` | waits for the next connection, and gives its descriptor |
| `admit(descriptor, key) -> i32` | lets somebody at another computer log in with SSH over a connection. `key` is the secret key of this computer, 32 bytes. Gives a descriptor for what they type and see, and the next number is for error messages. Only root can do this |
| `guest(descriptor) -> i32` | gives a descriptor to read who that is, in lines: the name, the kind of terminal, `shell`, `command` or `service`, and which |
| `dismiss(descriptor, status) -> i32` | tells them the status of what has run, and ends the connection |
| `host_key(key) -> i32` | gives a descriptor to read the public part of a key and its fingerprint |
| `size() -> i32` | the columns of the terminal times 65536, and its rows |
| `find(name) -> i32` | gives a descriptor to read the addresses of another computer from, a line for each |
| `datagrams(port) -> i32` | opens a UDP port, or any free one for 0. Each read gives one datagram and each write sends one; both start with a line `ADDRESS PORT` |
| `ping(address, milliseconds) -> i32` | how many microseconds a computer takes to answer |
| `network() -> i32` | gives a descriptor to read the addresses, ports and connections of this computer from |
| `raw(on)` | keys come one at a time as they are pressed, without being shown |
| `ask_storage(arguments) -> i32` | a command for the file system, as `/bin/fs` has them, with a zero byte after every argument. Gives a descriptor to read the answer from or, for `receive`, to write the stream to, which `fd_sync` ends |
| `core_count() -> i32` | how many cores of the processor run programs |
| `checksum() -> i32` | gives a descriptor that takes data. Reading it gives the SHA-256 checksum of that in hexadecimal digits |
| `is_signed(text, signature, key) -> i32` | 1 if the owner of an Ed25519 key signed the text, otherwise 0. The signature has 64 bytes, and the public key 32 |
| `poweroff()` | turns the computer off |
