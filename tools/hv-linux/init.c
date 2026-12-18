// SPDX-License-Identifier: BSD-3-Clause
/*
 * The whole userspace of the jos-hv Linux tests: PID 1 says hello on the
 * console, tries the virtio devices jos-hv gives its VM, then halts the
 * machine (the kernel ends in `cli; hlt`, which jos-hv reports as a
 * clean halt).
 *
 * - The modules in /modules (uefi-test.sh copies virtio_mmio and
 *   virtio_net there with what they need, named <n>-<module>.ko* in
 *   load order) are loaded with the parameters the kernel command line
 *   has for them, as modprobe would: distribution kernels build
 *   virtio_mmio as a module, and the kernel itself does not hand
 *   `virtio_mmio.device=` to a module loaded later.
 * - hvc0 (virtio-console) gets a line of its own.
 * - /dev/vda (virtio-blk), if there is one, is mounted (ext4), its
 *   /signature printed, a file written, the file system unmounted, the
 *   caches dropped, and the file read back from the disk.
 * - With `jostest=net` on the command line, eth0 (virtio-net) gets
 *   10.137.0.(10 + the last byte of its MAC) and pings the VM whose MAC
 *   ends in that byte xor 1 over UDP, answering its pings likewise.
 * - Last, /proc/interrupts shows which interrupts the kernel took (so
 *   the log tells its timers, interrupt controllers and devices).
 *
 *   musl-gcc -static -Os -s -o init init.c
 */
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>

#include <net/if.h>
#include <netinet/in.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/utsname.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#define MODULES "/modules"
#define MNT "/mnt"
#define WRITTEN MNT "/written"
#define NET_DEV "eth0"

enum {
  /* finit_module: the kernel decompresses the file itself. */
  MODULE_INIT_COMPRESSED_FILE = 4,
  TEXT_MAX = 4096,
  NAME_MAX_LEN = 64,
  /* Waiting for a device: up to WAIT_STEPS times WAIT_STEP_US. */
  WAIT_STEPS = 20,
  WAIT_STEP_US = 100000,
  /* ext4: the superblock, its magic number and volume name. */
  SUPERBLOCK = 1024,
  SB_MAGIC = 56,
  SB_LABEL = 120,
  SB_LABEL_LEN = 16,
  SB_SIZE = 256,
  BYTE_BITS = 8,
  DECIMAL = 10,
  /* Of an unsigned long long, in decimal. */
  DIGITS_MAX = 20,
  KIB_SHIFT = 10,
  DIR_MODE = 0755,
  FILE_MODE = 0644,
  /* The test network: 10.137.0.0/24, hosts from .10 on. */
  NET_A = 10,
  NET_B = 137,
  HOST_BASE = 10,
  PREFIX_LEN = 24,
  ADDR_BITS = 32,
  MAC_LEN = 6,
  UDP_PORT = 7777,
  /* "ping", "pong" */
  WORD_LEN = 4,
  /* Rounds of ROUND_US: give up after NET_ROUNDS, keep answering for
   * LINGER_ROUNDS after our own ping was answered. */
  NET_ROUNDS = 150,
  LINGER_ROUNDS = 15,
  ROUND_US = 200000,
  US_PER_S = 1000000,
};

__attribute__((format(printf, 1, 2))) static void say(const char* fmt, ...) {
  va_list ap;

  va_start(ap, fmt);
  (void)vprintf(fmt, ap);
  va_end(ap);
  (void)fflush(stdout);
}

/* The contents of `path`, NUL-terminated; its length, or -1. */
static ssize_t read_text(const char* path, char* buf, size_t size) {
  ssize_t len;
  int fd = open(path, O_RDONLY | O_CLOEXEC);

  if (fd < 0) {
    return -1;
  }
  len = read(fd, buf, size - 1);
  (void)close(fd);
  buf[len < 0 ? 0 : len] = '\0';
  return len;
}

static int write_text(const char* path, const char* text) {
  size_t len = strlen(text);
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, FILE_MODE);
  int ok;

  if (fd < 0) {
    return 0;
  }
  ok = (ssize_t)len == write(fd, text, len) && 0 == fsync(fd);
  (void)close(fd);
  return ok;
}

/* Does `path` exist, or come to within WAIT_STEPS? */
static int wait_for(const char* path) {
  for (int i = 0; i < WAIT_STEPS; i++) {
    if (0 == access(path, F_OK)) {
      return 1;
    }
    (void)usleep(WAIT_STEP_US);
  }
  return 0;
}

/* Text put together in a buffer, always NUL-terminated (the formatting
 * functions into buffers are what clang-tidy's analyzer rejects). */
struct text {
  char* buf;
  size_t size;
  size_t len;
};

static struct text text_in(char* buf, size_t size) {
  buf[0] = '\0';
  return (struct text){.buf = buf, .size = size, .len = 0};
}

/* Up to `n` bytes of `s`, as many as fit. */
static void put(struct text* t, const char* s, size_t n) {
  for (size_t i = 0; i < n && '\0' != s[i] && t->len + 1 < t->size; i++) {
    t->buf[t->len++] = s[i];
  }
  t->buf[t->len] = '\0';
}

static void put_str(struct text* t, const char* s) { put(t, s, SIZE_MAX); }

static void put_uint(struct text* t, unsigned long long v) {
  char digits[DIGITS_MAX];
  size_t i = sizeof digits;

  do {
    digits[--i] = (char)('0' + (v % DECIMAL));
    v /= DECIMAL;
  } while (0 != v && i > 0);
  put(t, digits + i, sizeof digits - i);
}

/* The `<name>.<param>` words of `cmdline`, without `<name>.`. */
static void module_params(const char* cmdline, const char* name,
                          struct text* params) {
  size_t len = strlen(name);
  const char* p = cmdline + strspn(cmdline, " \n");

  while ('\0' != *p) {
    size_t word = strcspn(p, " \n");

    if (word > len + 1 && 0 == strncmp(p, name, len) && '.' == p[len]) {
      if (0 != params->len) {
        put_str(params, " ");
      }
      put(params, p + len + 1, word - len - 1);
    }
    p += word;
    p += strspn(p, " \n");
  }
}

static void load_module(const char* file, const char* cmdline) {
  char path_buf[TEXT_MAX];
  char name_buf[NAME_MAX_LEN];
  char params_buf[TEXT_MAX];
  struct text path = text_in(path_buf, sizeof path_buf);
  struct text name_text = text_in(name_buf, sizeof name_buf);
  struct text params_text = text_in(params_buf, sizeof params_buf);
  const char* name = name_buf;
  const char* params = params_buf;
  const char* start = strchr(file, '-');
  unsigned int flags;
  long ret;
  int fd;

  start = NULL == start ? file : start + 1;
  put(&name_text, start, strcspn(start, "."));
  put_str(&path, MODULES "/");
  put_str(&path, file);
  module_params(cmdline, name, &params_text);
  fd = open(path_buf, O_RDONLY | O_CLOEXEC);
  if (fd < 0) {
    say("module %s: %s\n", name, strerror(errno));
    return;
  }
  flags = NULL == strstr(file, ".ko.") ? 0 : MODULE_INIT_COMPRESSED_FILE;
  ret = syscall(SYS_finit_module, fd, params, flags);
  if (0 != ret && EEXIST != errno) {
    say("module %s: %s\n", name, strerror(errno));
  } else {
    say("module %s loaded%s%s\n", name, '\0' == params[0] ? "" : ": ", params);
  }
  (void)close(fd);
}

static int is_module(const struct dirent* d) {
  return NULL != strstr(d->d_name, ".ko");
}

static void load_modules(const char* cmdline) {
  struct dirent** list = NULL;
  int count = scandir(MODULES, &list, is_module, alphasort);

  for (int i = 0; i < count; i++) {
    load_module(list[i]->d_name, cmdline);
    free(list[i]);
  }
  free((void*)list);
}

static void console_test() {
  static const char line[] = "Hello over virtio-console (hvc0)\n";
  int fd;

  if (!wait_for("/dev/hvc0")) {
    say("hvc0: no virtio console\n");
    return;
  }
  fd = open("/dev/hvc0", O_WRONLY | O_NOCTTY | O_CLOEXEC);
  if (fd < 0) {
    say("hvc0: %s\n", strerror(errno));
    return;
  }
  if ((ssize_t)(sizeof line - 1) != write(fd, line, sizeof line - 1)) {
    say("hvc0: write: %s\n", strerror(errno));
  }
  (void)tcdrain(fd);
  (void)close(fd);
}

/* The disk's size and what its superblock says. */
static void disk_describe() {
  unsigned char sb[SB_SIZE];
  uint64_t bytes = 0;
  int fd = open("/dev/vda", O_RDONLY | O_CLOEXEC);

  if (fd < 0) {
    say("vda: %s\n", strerror(errno));
    return;
  }
  if (0 != ioctl(fd, BLKGETSIZE64, &bytes) ||
      (ssize_t)sizeof sb != pread(fd, sb, sizeof sb, SUPERBLOCK)) {
    say("vda: %s\n", strerror(errno));
  } else {
    say("vda: %llu KiB, superblock magic %#x, label \"%.*s\"\n",
        (unsigned long long)(bytes >> KIB_SHIFT),
        (unsigned int)(sb[SB_MAGIC] | (sb[SB_MAGIC + 1] << BYTE_BITS)),
        SB_LABEL_LEN, (const char*)sb + SB_LABEL);
  }
  (void)close(fd);
}

/* Write back and forget everything cached of the disk. */
static void disk_flush() {
  int fd = open("/dev/vda", O_RDONLY | O_CLOEXEC);

  if (fd >= 0) {
    (void)fsync(fd);
    (void)ioctl(fd, BLKFLSBUF, 0);
    (void)close(fd);
  }
  (void)write_text("/proc/sys/vm/drop_caches", "3\n");
}

static void disk_test() {
  char text_buf[TEXT_MAX];
  char back[TEXT_MAX];
  struct text text = text_in(text_buf, sizeof text_buf);
  struct timespec now = {};

  if (!wait_for("/dev/vda")) {
    say("vda: no virtio disk\n");
    return;
  }
  disk_describe();
  (void)mkdir(MNT, DIR_MODE);
  if (0 != mount("/dev/vda", MNT, "ext4", 0, NULL)) {
    say("vda: mount: %s\n", strerror(errno));
    return;
  }
  if (read_text(MNT "/signature", back, sizeof back) > 0) {
    say("vda: /signature: %s", back);
  }
  (void)clock_gettime(CLOCK_MONOTONIC, &now);
  put_str(&text, "written through virtio-blk at ");
  put_uint(&text, (unsigned long long)now.tv_sec);
  put_str(&text, " s ");
  put_uint(&text, (unsigned long long)now.tv_nsec);
  put_str(&text, " ns\n");
  if (!write_text(WRITTEN, text_buf)) {
    say("vda: writing: %s\n", strerror(errno));
  }
  (void)umount(MNT);
  disk_flush();
  if (0 != mount("/dev/vda", MNT, "ext4", 0, NULL)) {
    say("vda: remount: %s\n", strerror(errno));
    return;
  }
  if (read_text(WRITTEN, back, sizeof back) > 0 &&
      0 == strcmp(text_buf, back)) {
    say("vda: wrote, flushed, remounted and read back: %s", back);
  } else {
    say("vda: what was written did not come back\n");
  }
  (void)umount(MNT);
}

/* An IPv4 socket address, as the socket calls and ioctls take it. */
union addr {
  struct sockaddr any;
  struct sockaddr_in in;
};

/* 10.137.0.<host>, port `port`. */
static union addr ipv4(unsigned int host, unsigned int port) {
  union addr a = {};

  a.in.sin_family = AF_INET;
  a.in.sin_port = htons((uint16_t)port);
  a.in.sin_addr.s_addr =
      htonl(((uint32_t)NET_A << (3 * BYTE_BITS)) |
            ((uint32_t)NET_B << (2 * BYTE_BITS)) | (host & UINT8_MAX));
  return a;
}

/* Set an address of the interface with `request`. */
static int set_addr(int s, unsigned long request, union addr addr) {
  struct ifreq ifr = {.ifr_name = NET_DEV};

  ifr.ifr_addr = addr.any;
  return ioctl(s, request, &ifr);
}

/* Bring eth0 up as 10.137.0.(HOST_BASE + its MAC's last byte); that
 * byte, or -1. */
static int net_configure(int s) {
  struct ifreq ifr = {.ifr_name = NET_DEV};
  union addr mask = ipv4(0, 0);
  unsigned int me;

  if (0 != ioctl(s, SIOCGIFHWADDR, &ifr)) {
    return -1;
  }
  me = (unsigned char)ifr.ifr_hwaddr.sa_data[MAC_LEN - 1];
  mask.in.sin_addr.s_addr = htonl(~(uint32_t)0 << (ADDR_BITS - PREFIX_LEN));
  if (0 != set_addr(s, SIOCSIFADDR, ipv4(HOST_BASE + me, 0)) ||
      0 != set_addr(s, SIOCSIFNETMASK, mask) ||
      0 != ioctl(s, SIOCGIFFLAGS, &ifr)) {
    return -1;
  }
  ifr.ifr_flags |= IFF_UP;
  return 0 == ioctl(s, SIOCSIFFLAGS, &ifr) ? (int)me : -1;
}

/* Send `<word> from <me>` to `to`. */
static void net_send(int s, const char* word, unsigned int me,
                     const union addr* to) {
  char buf[NAME_MAX_LEN];
  struct text msg = text_in(buf, sizeof buf);

  put_str(&msg, word);
  put_str(&msg, " from ");
  put_uint(&msg, me);
  (void)sendto(s, buf, msg.len, 0, &to->any, sizeof to->in);
}

/* Ping the peer until it answers, answer its pings; 1 if it answered. */
static int net_exchange(int s, unsigned int me, unsigned int peer) {
  union addr to = ipv4(HOST_BASE + peer, UDP_PORT);
  struct timeval wait = {.tv_sec = 0, .tv_usec = ROUND_US};
  char msg[NAME_MAX_LEN];
  int answered = 0;
  int linger = LINGER_ROUNDS;

  (void)setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &wait, sizeof wait);
  for (int round = 0; round < NET_ROUNDS && linger > 0; round++) {
    union addr from = {};
    socklen_t from_len = sizeof from.in;
    ssize_t n;

    if (!answered) {
      net_send(s, "ping", me, &to);
    } else {
      linger--;
    }
    n = recvfrom(s, msg, sizeof msg - 1, 0, &from.any, &from_len);
    if (n <= 0) {
      continue;
    }
    msg[n] = '\0';
    if (0 == strncmp(msg, "ping", WORD_LEN)) {
      net_send(s, "pong", me, &from);
    } else if (0 == strncmp(msg, "pong", WORD_LEN) && !answered) {
      answered = 1;
      say("eth0: %s (%s)\n", msg, inet_ntoa(from.in.sin_addr));
    }
  }
  return answered;
}

static void net_test() {
  union addr any = ipv4(0, UDP_PORT);
  int s;
  int me;

  for (int i = 0; i < WAIT_STEPS && 0 == if_nametoindex(NET_DEV); i++) {
    (void)usleep(WAIT_STEP_US);
  }
  s = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
  if (s < 0) {
    say("eth0: socket: %s\n", strerror(errno));
    return;
  }
  me = net_configure(s);
  any.in.sin_addr.s_addr = htonl(INADDR_ANY);
  if (me < 0 || 0 != bind(s, &any.any, sizeof any.in)) {
    say("eth0: %s\n", strerror(errno));
  } else {
    say("eth0: up as 10.137.0.%d\n", HOST_BASE + me);
    if (!net_exchange(s, (unsigned int)me, (unsigned int)me ^ 1U)) {
      say("eth0: no answer from 10.137.0.%u\n",
          HOST_BASE + ((unsigned int)me ^ 1U));
    }
  }
  (void)close(s);
}

/* Copy the file at `path` to standard output. */
static void show(const char* path) {
  char buf[TEXT_MAX];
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
  (void)close(in);
}

int main() {
  char cmdline[TEXT_MAX];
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

  (void)mkdir("/proc", DIR_MODE);
  (void)mount("proc", "/proc", "proc", 0, NULL);
  if (read_text("/proc/cmdline", cmdline, sizeof cmdline) < 0) {
    cmdline[0] = '\0';
  }
  load_modules(cmdline);
  console_test();
  disk_test();
  if (NULL != strstr(cmdline, "jostest=net")) {
    net_test();
  }
  show("/proc/interrupts");
  sync();
  reboot(RB_HALT_SYSTEM);
  return 0;
}
