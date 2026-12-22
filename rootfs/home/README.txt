Welcome to MuruOS. Files are kept on the disk, except those in /tmp.
Without a disk, they are gone after a restart.

Try:
  ls /bin | wc -l
  echo hello | tr a-z A-Z
  seq 1 100000 | grep 77 | tail -n 3

Keep all files in /home as they are now, and look at them later:
  fs snapshot /home@monday
  ls /home/.snapshots/monday

Write a program in Murulang:
  edit hello.muru              Ctrl-R in the editor compiles and starts it
  muru run hello.muru Aroha

The programs that come with MuruOS are in /usr/src. This makes one of them again:
  muru build /usr/src/ls.muru -o ls
