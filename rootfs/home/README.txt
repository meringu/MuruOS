Welcome to MuruOS. Files are kept on the disk, except those in /tmp.
Without a disk, they are gone after a restart.

Try:
  ls /bin | wc -l
  echo hello | tr a-z A-Z
  seq 1 100000 | grep 77 | tail -n 3

Keep all files in /home as they are now, and look at them later:
  fs snapshot /home@monday
  ls /home/.snapshots/monday

List programs that can be installed, and install a text editor and a compiler:
  pkg
  su root pkg install edit muru

Then write a program in Murulang:
  edit hello.muru              Ctrl-R in the editor compiles and starts it
  muru run hello.muru Aroha

The compiler comes with the sources of MuruOS's programs. This makes one of them again:
  muru build /usr/src/ls.muru -o ls
