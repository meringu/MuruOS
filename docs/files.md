# The file system

`crates/fs` keeps the files of MuruOS on one or more disks. It is a library of its own that needs no operating system, and
`crates/core/src/files.rs` turns it into the paths that programs see.

## Use

| Command | |
|---|---|
| `fs` | the disks, and the file systems on them |
| `fs snapshot /home@monday` | keeps `/home` as it is now. The files are in `/home/.snapshots/monday`, read-only |
| `fs snapshots /home` | the snapshots, and the space that each would free |
| `fs back /home@monday` | makes `/home` what it was at its last snapshot |
| `fs remove /home@monday` | removes a snapshot, or a file system without snapshots |
| `fs create /data`, `fs quota /data 500M` | another file system with a limit on its size |
| `fs encrypt /home` | encrypts a file system that is there. `fs create -e /data` makes a new one with encryption |
| `fs unlock /home`, `fs lock /home` | asks for the passphrase, and forgets the key again |
| `fs passphrase /home` | changes the passphrase |
| `fs clone /home@monday /try` | a file system that starts with the files of a snapshot, and shares their blocks |
| `fs send /home@tuesday /home@monday` | writes what changed between two snapshots; without the second, everything |
| `fs receive /copy` | reads that, into a new file system or into the copy that has the older snapshot |
| `fs scrub` | reads every block in use, compares it with its checksum, and repairs it from another disk. Files can change meanwhile |

- `/` and `/home` are file systems from the start. All of them share the space of the disk.
- **A mirror:** start MuruOS with a second, empty disk that has the mark (`cargo xtask disk FILE`). It gets a copy of
  everything, and from then on both are written. If a block on one is wrong, it is read from the other and written again.
  Either of the two is enough to start.
- **A scrub** checks the blocks that were in use when it started, about 2 MB at a time, and other programs run in between.
  Blocks that are freed meanwhile are used again only after it. If there is too little space for that, the scrub stops.
- **Encryption:** a file system with a passphrase is locked after each start. If that is `/home`, the shell asks for the
  passphrase before the first command. Mirrors, `fs scrub`, `fs send` and `fs remove` work while it is locked. A copy on
  another computer is encrypted too, and that computer needs the passphrase only to read it. `/` can't be encrypted.
- **Another version of MuruOS** takes a snapshot of `/` before it changes programs, `/.snapshots/before-...`. Files that
  you changed stay as they are.
- `/tmp` is empty after each start.
- Without a disk, all of this works in memory until the computer is turned off.

A disk is used only if its first bytes are `MURUOS DISK` and a byte 3. Nothing is written to others.

## What is written when

Changes are collected in memory. They reach the disk in two ways:

- **The log.** When all programs wait, and every two seconds while one runs, the changes since the last time are added to
  the log as a list of operations ("write these bytes to that file"). `sync` and `fd_sync` do that at once. One such write
  goes to one place on the disk, however many files changed.
- **A commit** every 30 seconds, when the changes in the log reach 256 KB, and before turning off. All changed blocks go to
  free places. When they are on the disk, one block is written that says where everything is now, the *start*. A block that
  isn't needed any more is used again two commits later at the earliest.

If the power fails, the next start of MuruOS takes the newest complete commit and repeats the operations in the log. Tests
stop the disk after each sector of a commit, and at random places while a program writes and calls `sync`. Of the sectors
that the disk hadn't confirmed yet, a random half is lost. Afterwards everything up to the last `sync` has to be there, and
of the changes after that the first ones or none, never half of one.

## Encryption

- Every block of an encrypted file system is encrypted with XChaCha20-Poly1305 and one random key. That key is in the table
  of the pool, encrypted with another one, which Argon2id makes from the passphrase with 19 MB of memory and 2 passes.
- The tag that proves a block is in the pointer to it. A node of a tree proves the pointers in it as well, so a change to
  any block is noticed up to the root. An older state of the whole file system, written back to the disk, isn't noticed.
- The disk shows the names of file systems and snapshots, their sizes, and how large blocks are and which belong together.
  It doesn't show the names, contents, sizes or number of files.
- The log is encrypted too. If the power fails, what is in it is done again when the file system is unlocked.
- `fs encrypt` writes everything again, and frees the old blocks. They stay readable on the disk until something else is
  written there. A file system that was made with `-e` never writes anything readable.
- Without the passphrase the files are lost. There is no other way in.

## Format

The disk is divided into units of 4096 bytes. All numbers are little-endian.

| Where | |
|---|---|
| unit 0 | the mark |
| units 1 to 8, and the last 8 | the starts, written in turns, each in both places. The newest one with a correct checksum counts |
| then | two lists of free units, one bit each. A commit writes the one that the last commit doesn't use |
| then | the log, 1/64 of the disk but at most 8 MB. Each entry has a checksum that includes the one before, so old entries can't be mistaken for new ones |
| the rest | blocks |

- **Blocks** have up to 64 KB of a file, or a node of a tree. They are compressed with LZ4 if that saves at least one
  unit. What points to a block has its place, its sizes and its XXH64 checksum, so a block that was written to the wrong
  place, or not at all, is noticed too.
- **Trees.** A file system is one B+ tree, with the attributes of files, the names in folders, and where the parts of files
  are. The data of a small file is in the tree itself. Another tree lists the file systems, the snapshots, and for each
  the blocks that only older snapshots still use. In an encrypted node, the pointers come after the encrypted part.
- **Snapshots.** A pointer also has the number of the commit in which the block was written. If a block is replaced and is
  older than the last snapshot, it goes on the list of that snapshot, and otherwise it is free. So taking a snapshot
  writes a few blocks no matter how many files there are, and removing one looks only at such lists.
- **Copies.** `fs send` compares two trees, and skips every part that both share by its pointer, so it reads only what
  changed. The stream has checksums. `fs receive` collects it in a hidden file system, and puts it in place with one commit
  at the end. A stream that stops in the middle changes nothing. For an encrypted file system the stream has the blocks as
  they are on the disk, each before the one that points to it. The receiver gives them new places, and keeps their
  encryption.
