# MuruOS

An operating system with a Rust kernel and WebAssembly programs written in Murulang. `docs/design.md` describes how it
works, `docs/programs.md` how to write a program.

- Everything a user runs is a `.muru` file in `userland/`. A program needs a test in `crates/core/tests/shell.rs`.
- What isn't about one board belongs in `crates/core`, which `cargo test` can run.
- The kernels are workspaces of their own, each with its `Cargo.lock`.
- To update the compiler, change the commit in `crates/userland/Cargo.toml` (github.com/meringu/murulang).
- The docs describe what is there now. Text is plain and says what things do.

Checks: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -p muru-core`, then
`cargo xtask test-boot --bios` or the test of the board that changed. For the website: `cargo xtask web`, and open it.

GitHub Actions checks all boards and publishes `main` to GitHub Pages at muruos.henare.dev.
