# Packages

MuruOS starts with a shell and small tools. `pkg` installs other programs into `/usr/bin`, written in any language that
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

These are on muruos.henare.dev, which a new MuruOS uses:

| Package | |
|---|---|
| `edit` | a text editor. Ctrl-R starts a Murulang program, if `muru` is installed |
| `muru` | the Murulang compiler, and the sources of the programs of MuruOS in `/usr/src` |
| `sshd` | lets users log in from other computers with SSH, and copy files with `scp` |
| `web` | the [web server](web.md) |
| `snake` | a game |
| `rg`, `jaq` | ripgrep, which searches files, and a program that works with JSON |

## What is checked

- **The list** has to be signed with the key in `/etc/packages` (Ed25519). So the server can be any web server, also one
  without encryption.
- **Its date.** A list that is older than the last one from the same address is refused. Otherwise a server could offer an
  old version again after a mistake in it is known.
- **Each package** has to have the size and the SHA-256 checksum in the list. Then its files are written under other names,
  and each gets its own name when it is complete.
- **Its files.** They can't be outside `/usr`, have the name of a program in `/bin`, or replace a file that isn't from the
  same package.

A program runs with the rights of the user who starts it, and WASI gives it all files that this user can read. The signature
says who made the list, not what the program does.

## The files on the server

- `index` has the line `MuruOS packages 2 DATE`, where the date is a number that grows, such as seconds since 1970. Then
  comes a line for each package, with tabs between the name, the version, the file, its size, its checksum, and what it does.
- `index.signature` has the 64 bytes of the signature of `index`.
- An uncompressed `tar` archive for each package, such as `rg-15.1.0-1a2b3c4d.tar`. The paths in it are below `/usr`, such as
  `bin/rg`. Names have letters, digits, `.`, `-` and `_`, and don't start with `.` or `-`. A path has less than 100 letters.
  With the start of the checksum in the name, a cache on the way can't give out an older file for the same name.

`cargo xtask packages` makes them in `target/packages/site`. It takes the programs that `PACKAGES` in
`crates/userland` names and the crates that `xtask` lists, and signs with the secret key in `MURUOS_PACKAGE_KEY`, 64 hexadecimal digits. The website gets them as well if that is set.
The licences of the crates are next to them, in `NAME-VERSION.licences.txt`.
