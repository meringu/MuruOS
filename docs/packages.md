# Packages

`pkg` installs programs that aren't part of MuruOS into `/usr/bin`. Each is one `.wasm` file, written in any language that
compiles to WASI preview 1.

| Command | |
|---|---|
| `pkg` | the programs that there are, and which are installed |
| `pkg install NAME...` | installs some. Only root can do this: `su root pkg install rg` |
| `pkg upgrade` | installs the newest version of each |
| `pkg remove NAME...` | removes them |

`/etc/packages` has a line for each place that programs come from: an address, and the public key that its list is signed
with.

```
https://example.com/packages 3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c
```

If two places have a program with the same name, the first line counts.

## What is checked

- **The list** has to be signed with the key in `/etc/packages` (Ed25519). So the server can be any web server, also one
  without encryption.
- **Its date.** A list that is older than the last one from the same address is refused. Otherwise a server could offer an
  old version again after a mistake in it is known.
- **Each program** has to have the size and the SHA-256 checksum in the list. It is saved under another name first, and gets
  its own name when it is checked and complete.
- **Its name.** A program can't have the name of one in `/bin`, or of a file in `/usr/bin` that `pkg` didn't install.

A program runs with the rights of the user who starts it, and WASI gives it all files that this user can read. The signature
says who made the list, not what the program does.

## The files on the server

- `index` has the line `MuruOS packages 1 DATE`, where the date is a number that grows, such as seconds since 1970. Then
  comes a line for each program, with tabs between the name, the version, the file, its size, its checksum, and what it does.
- `index.signature` has the 64 bytes of the signature of `index`.
- The programs, such as `rg-15.1.0.wasm`.

`cargo xtask packages` makes them in `target/packages/site`. It takes `packages/*.muru` and the crates that `xtask` lists,
and signs with the secret key in `MURUOS_PACKAGE_KEY`, 64 hexadecimal digits. The website gets them as well if that is set.
The licences of the crates are next to them, in `NAME-VERSION.licences.txt`.
