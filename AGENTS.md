# MuruOS

An operating system with a Rust kernel and WebAssembly programs written in Murulang. `docs/design.md` describes how it
works, `docs/programs.md` how to write a program.

- Everything a user runs is a `.muru` file in `userland/`, but for the compiler, `crates/muru`. A program needs a test in `crates/core/tests/shell.rs`.
- MuruOS itself has the shell, the usual small tools, and what installs and maintains the system. Anything else is a package:
  a line in `PACKAGES` of `crates/userland`. `pkg` gets it from the website.
- What isn't about one board belongs in `crates/core`, which `cargo test` can run.
- The kernels are workspaces of their own, each with its `Cargo.lock`.
- To update the compiler, change the commit in `Cargo.toml` (github.com/meringu/murulang).
- The docs describe what is there now.

## Writing

Rules for the documentation, the website, messages and comments. Reread every changed sentence against them before a push.

- Write what happens, where, and to what: "Files in /home are stored in this browser, and aren't sent to a server",
  not "nothing you do leaves this page". A reader has to be able to check the sentence, or act on it.
- Test: if a sentence would fit on the page of any other product, or needs the reader to work out what it refers to, replace
  it with the fact behind it, or remove it.
- No slogans and no drama: "nothing you do ...", "that is all it takes", "costs nothing", "the price is", "is a promise",
  "disappears", "magic". No things that act like people ("the types travel", "the compiler quietly ...").
- No praise ("small, fast", "simply", "powerful") without a number or an example next to it.

## Checks

`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test -p muru-fs -p muru-crypto -p muru-native -p muru-core` (without `--release`, as CI does),
the same for `-p muru-native` with `--target i686-unknown-linux-musl`, then
`cargo xtask test-boot --bios` or the test of the board that changed. For the website: `cargo xtask web`, and open it.

GitHub Actions checks all boards and publishes `main` to GitHub Pages at muruos.henare.dev.
