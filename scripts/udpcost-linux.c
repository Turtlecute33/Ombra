// udpcost-linux: the CPU time of one UDP send on Android or Linux, for each kind of socket and with and without UDP GSO
// (docs/research/lab-2027-01-android.md). The macOS tool is scripts/udpcost.c.
//
//   NDK=$HOME/Library/Android/sdk/ndk/28.0.13004108/toolchains/llvm/prebuilt/darwin-x86_64/bin
//   $NDK/aarch64-linux-android35-clang -O2 -o build/udpcost-linux scripts/udpcost-linux.c -landroid
//   adb push build/udpcost-linux /data/local/tmp/ && adb shell /data/local/tmp/udpcost-linux 192.0.2.1 9 0
//   udpcost-linux <destination> <port> <network handle, 0 for none> [packets in a run, 2000] [runs, 21] [gap in us, 0]
//
// It sends packets of 1350 bytes from three sockets in turn: no peer and the address in each send (quinn-udp and the
// core today), connected with the address in each send (Linux then still looks the route up), and connected without an
// address (the route of the socket is used again). Each one sends single packets, and then batches of 10 with
// UDP_SEGMENT as quinn does. The result is the CPU time of the sending thread for each packet: the median and the range
// of the runs. "full" counts the sends that the kernel refused. The network handle is that of `Network.getNetworkHandle()`
// (`dumpsys connectivity` prints it); with it the socket is bound to that network as the core binds its socket. Only
// public system calls. The packets hold only the byte 0x5a, so use an address that answers nothing (192.0.2.1 is a
// documentation address) or a closed port of a host of yours.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/udp.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#ifndef UDP_SEGMENT
#define UDP_SEGMENT 103
#endif
#ifdef __ANDROID__
extern int android_setsocknetwork(uint64_t network, int fd);
#endif

enum { SIZE = 1350, BATCH = 10 };

static double thread_ns(void) {
  struct timespec t;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
  return t.tv_sec * 1e9 + t.tv_nsec;
}

static int cmp(const void *a, const void *b) {
  double x = *(const double *)a, y = *(const double *)b;
  return (x > y) - (x < y);
}

enum kind { ANY, CONNECTED_WITH_ADDRESS, CONNECTED, KINDS };
static const char *names[KINDS] = {
    "no peer, address in each send (the core today)",
    "connected, address in each send",
    "connected, no address",
};

static int make(enum kind kind, uint64_t network, const struct sockaddr_in *dst) {
  int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
  int size = 2 << 20, mtu = IP_PMTUDISC_PROBE;
  setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &size, sizeof size);
  setsockopt(fd, IPPROTO_IP, IP_MTU_DISCOVER, &mtu, sizeof mtu);
#ifdef __ANDROID__
  if (network && android_setsocknetwork(network, fd)) perror("android_setsocknetwork");
#else
  (void)network;
#endif
  struct sockaddr_in me = {.sin_family = AF_INET};
  if (bind(fd, (struct sockaddr *)&me, sizeof me)) perror("bind");
  if (kind != ANY && connect(fd, (const struct sockaddr *)dst, sizeof *dst)) perror("connect");
  return fd;
}

// Sends `count` packets, `segments` in each system call. Returns the number of refused calls.
static long send_run(int fd, enum kind kind, const struct sockaddr_in *dst, long count, int segments, long gap_us) {
  static char data[SIZE * BATCH];
  memset(data, 0x5a, sizeof data);
  long full = 0;
  for (long sent = 0; sent < count; sent += segments) {
    struct iovec iov = {.iov_base = data, .iov_len = (size_t)SIZE * segments};
    char control[CMSG_SPACE(sizeof(uint16_t))] = {0};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1};
    if (kind != CONNECTED) {
      msg.msg_name = (void *)dst;
      msg.msg_namelen = sizeof *dst;
    }
    if (segments > 1) {
      msg.msg_control = control;
      msg.msg_controllen = sizeof control;
      struct cmsghdr *cmsg = CMSG_FIRSTHDR(&msg);
      cmsg->cmsg_level = SOL_UDP;
      cmsg->cmsg_type = UDP_SEGMENT;
      cmsg->cmsg_len = CMSG_LEN(sizeof(uint16_t));
      uint16_t size = SIZE;
      memcpy(CMSG_DATA(cmsg), &size, sizeof size);
    }
    if (sendmsg(fd, &msg, 0) < 0) full++;
    if (gap_us) usleep((useconds_t)gap_us);
  }
  return full;
}

int main(int argc, char **argv) {
  if (argc < 4) {
    fprintf(stderr, "usage: %s <destination> <port> <network handle or 0> [packets] [runs] [gap in us]\n", argv[0]);
    return 2;
  }
  struct sockaddr_in dst = {.sin_family = AF_INET, .sin_port = htons((uint16_t)atoi(argv[2]))};
  if (inet_pton(AF_INET, argv[1], &dst.sin_addr) != 1) return 2;
  uint64_t network = strtoull(argv[3], NULL, 10);
  long packets = argc > 4 ? atol(argv[4]) : 2000;
  int runs = argc > 5 ? atoi(argv[5]) : 21;
  long gap_us = argc > 6 ? atol(argv[6]) : 0;
  if (runs < 1 || runs > 999 || packets < BATCH) return 2;

  int fds[KINDS];
  for (int k = 0; k < KINDS; k++) fds[k] = make(k, network, &dst);
  static double ns[2][KINDS][999];
  long full[2][KINDS] = {{0}};
  for (int run = -1; run < runs; run++) { // the first round warms up
    for (int gso = 0; gso < 2; gso++) {
      for (int k = 0; k < KINDS; k++) {
        double before = thread_ns();
        long refused = send_run(fds[k], k, &dst, packets, gso ? BATCH : 1, gso ? gap_us * BATCH : gap_us);
        double after = thread_ns();
        if (run >= 0) {
          ns[gso][k][run] = (after - before) / (double)packets;
          full[gso][k] += refused;
        }
        usleep(20000); // the queue of the interface gets empty
      }
    }
  }
  printf("packets of %d bytes, %ld in a run, %d runs, gap %ld us, network handle %llu\n", SIZE, packets, runs, gap_us,
         (unsigned long long)network);
  for (int gso = 0; gso < 2; gso++) {
    printf("%s\n", gso ? "batches of 10 with UDP_SEGMENT" : "one packet in each send");
    for (int k = 0; k < KINDS; k++) {
      qsort(ns[gso][k], (size_t)runs, sizeof(double), cmp);
      printf("  %-48s %7.0f ns for each packet [%.0f .. %.0f], full %ld\n", names[k], ns[gso][k][runs / 2], ns[gso][k][0],
             ns[gso][k][runs - 1], full[gso][k]);
    }
  }
  return 0;
}
