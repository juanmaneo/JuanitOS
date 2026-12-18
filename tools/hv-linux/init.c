// SPDX-License-Identifier: BSD-3-Clause
/*
 * The whole userspace of the jos-hv Linux test: PID 1 says hello on the
 * console, shows which interrupts the kernel took (so the log tells its
 * timers and interrupt controllers), then halts the machine (the kernel
 * ends in `cli; hlt`, which jos-hv reports as a clean halt).
 *
 *   musl-gcc -static -Os -s -o init init.c
 */
#include <fcntl.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/utsname.h>
#include <unistd.h>

enum { CHUNK = 4096 };
static const mode_t PROC_MODE = 0555;

/* Copy the file at `path` to standard output. */
static void show(const char* path) {
  char buf[CHUNK];
  ssize_t n;
  int in = open(path, O_RDONLY | O_CLOEXEC);

  if (0 > in) {
    perror(path);
    return;
  }
  for (;;) {
    n = read(in, buf, sizeof(buf));
    if (0 >= n || n != write(STDOUT_FILENO, buf, (size_t)n)) {
      break;
    }
  }
  close(in);
}

int main() {
  struct utsname u;
  int fd;

  /* The RAM disk has an empty /dev: devtmpfs brings the console. */
  mount("devtmpfs", "/dev", "devtmpfs", 0, NULL);
  fd = open("/dev/console", O_RDWR);
  if (fd >= 0) {
    dup2(fd, 0);
    dup2(fd, 1);
    dup2(fd, 2);
    if (fd > 2) {
      close(fd);
    }
  }
  if (0 != uname(&u)) {
    perror("uname");
    return 1;
  }
  printf("Hello from Linux userspace on JuanitOS hv (%s %s %s)\n", u.sysname,
         u.release, u.machine);
  fflush(stdout);
  (void)mkdir("/proc", PROC_MODE);
  if (0 == mount("proc", "/proc", "proc", 0, NULL)) {
    show("/proc/interrupts");
  }
  sync();
  reboot(RB_HALT_SYSTEM);
  return 0;
}
