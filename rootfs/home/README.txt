Welcome to MuruOS. Files are kept in memory, and are gone after power off.

Try:
  ls /bin | wc -l
  echo hello | tr a-z A-Z
  seq 1 100000 | grep 77 | tail -n 3

Write a program in Murulang:
  edit hello.muru              Ctrl-R in the editor compiles and starts it
  muru run hello.muru Aroha

The programs that come with MuruOS are in /usr/src. This makes one of them again:
  muru build /usr/src/ls.muru -o ls
