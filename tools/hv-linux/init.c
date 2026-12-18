// SPDX-License-Identifier: BSD-3-Clause
/*
 * The whole userspace of the jos-hv Linux test: PID 1 says hello on the
 * console, then halts the machine (the kernel ends in `cli; hlt`, which
 * jos-hv reports as a clean halt).
 *
 *   musl-gcc -static -Os -s -o init init.c
 */
#include <fcntl.h>
#include <stdio.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/utsname.h>
#include <unistd.h>

int main(void) {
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
  if (uname(&u) != 0) {
    perror("uname");
    return 1;
  }
  printf("Hello from Linux userspace on JuanitOS hv (%s %s %s)\n", u.sysname,
         u.release, u.machine);
  fflush(stdout);
  sync();
  reboot(RB_HALT_SYSTEM);
  return 0;
}
