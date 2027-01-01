// udpcost: the CPU time of one UDP send on macOS, for each kind of socket (Ombra patch P74, docs/research/lab-2027-01.md).
//
//   cc -O2 -o build/udpcost scripts/udpcost.c
//   build/udpcost en0 <IPv4 address of a host of the LAN> <a closed UDP port> 400 25 200
//   build/udpcost <interface> <destination> <port> [packets in a run, 1000] [runs, 21] [gap in us, 0]
//
// It sends packets of 1350 bytes from four sockets in turn: the address 0.0.0.0 and no peer (the core before P74), the
// address of the interface and no peer (P74), connected (P62), and 0.0.0.0 with the source address in IP_PKTINFO. With
// a gap, one packet goes at a time, as at a rate of each day, and the time is that of each send alone. Without a gap
// the packets go as fast as the socket takes them, which fills the queue of the interface. The result is the CPU time
// of the sending thread for each packet: the median and the range of the runs. "full" counts the sends that the kernel
// refused because the queue was full. Only public system calls. The packets hold only the byte 0x5a.
// For the loopback interface, give 127.0.0.1 and a port on which a program of yours receives.
#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static double thread_ns(void) {
  struct timespec t;
  clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t);
  return t.tv_sec * 1e9 + t.tv_nsec;
}

static int cmp(const void *a, const void *b) {
  double x = *(const double *)a, y = *(const double *)b;
  return (x > y) - (x < y);
}

enum kind { ANY, BOUND, CONNECTED, ANY_PKTINFO, KINDS };
static const char *names[KINDS] = {
    "bound to 0.0.0.0, no peer (the core today)",
    "bound to the address of the interface, no peer",
    "connected",
    "bound to 0.0.0.0, no peer, source in IP_PKTINFO",
};

static int make(enum kind kind, unsigned ifindex, struct in_addr local, const struct sockaddr_in *dst) {
  int fd = socket(AF_INET, SOCK_DGRAM, 0);
  int size = 2 << 20, on = 1;
  setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &size, sizeof size);
  setsockopt(fd, IPPROTO_IP, IP_DONTFRAG, &on, sizeof on);
  if (ifindex && setsockopt(fd, IPPROTO_IP, IP_BOUND_IF, &ifindex, sizeof ifindex)) perror("IP_BOUND_IF");
  struct sockaddr_in me = {.sin_len = sizeof me, .sin_family = AF_INET};
  if (kind == BOUND) me.sin_addr = local;
  if (bind(fd, (struct sockaddr *)&me, sizeof me)) perror("bind");
  if (kind == CONNECTED && connect(fd, (const struct sockaddr *)dst, sizeof *dst)) perror("connect");
  int flags = 1;
  ioctl(fd, FIONBIO, &flags);
  return fd;
}

int main(int argc, char **argv) {
  if (argc < 4) return fprintf(stderr, "usage: udpcost <interface> <destination ip> <port> [packets] [runs]\n"), 2;
  unsigned ifindex = if_nametoindex(argv[1]);
  int packets = argc > 4 ? atoi(argv[4]) : 1000, runs = argc > 5 ? atoi(argv[5]) : 21;
  double gap_ns = argc > 6 ? atof(argv[6]) * 1000 : 0;
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  struct sockaddr_in dst = {.sin_len = sizeof dst, .sin_family = AF_INET, .sin_port = htons(atoi(argv[3]))};
  inet_pton(AF_INET, argv[2], &dst.sin_addr);
  struct in_addr local = {0};
  struct ifaddrs *list, *item;
  getifaddrs(&list);
  for (item = list; item; item = item->ifa_next)
    if (item->ifa_addr && item->ifa_addr->sa_family == AF_INET && !strcmp(item->ifa_name, argv[1]))
      local = ((struct sockaddr_in *)item->ifa_addr)->sin_addr;
  if (!local.s_addr) return fprintf(stderr, "no IPv4 address on %s\n", argv[1]), 1;
  // The loopback interface takes no IP_BOUND_IF to another address.
  if (!strncmp(argv[1], "lo", 2)) ifindex = 0;

  char packet[1350];
  memset(packet, 0x5a, sizeof packet);
  int fds[KINDS];
  double *times[KINDS];
  long errors[KINDS] = {0}, full[KINDS] = {0};
  for (int k = 0; k < KINDS; k++) {
    fds[k] = make(k, ifindex, local, &dst);
    times[k] = calloc(runs, sizeof(double));
  }
  struct {
    struct cmsghdr header;
    struct in_pktinfo info;
  } control = {.header = {.cmsg_len = CMSG_LEN(sizeof(struct in_pktinfo)), .cmsg_level = IPPROTO_IP, .cmsg_type = IP_PKTINFO}};
  control.info.ipi_spec_dst = local;
  for (int run = 0; run < runs; run++) {
    // The kinds in turn in each run, in an order that changes.
    for (int turn = 0; turn < KINDS; turn++) {
      int k = (turn + run) % KINDS;
      struct iovec data = {packet, sizeof packet};
      struct msghdr message = {.msg_iov = &data, .msg_iovlen = 1};
      if (k != CONNECTED) message.msg_name = &dst, message.msg_namelen = sizeof dst;
      if (k == ANY_PKTINFO) message.msg_control = &control, message.msg_controllen = CMSG_SPACE(sizeof(struct in_pktinfo));
      double start = thread_ns(), in_sends = 0;
      for (int i = 0; i < packets; i++) {
        double before = gap_ns ? thread_ns() : 0;
        if (sendmsg(fds[k], &message, 0) < 0) {
          if (errno == ENOBUFS || errno == EAGAIN) full[k]++;
          else errors[k]++;
        }
        if (gap_ns) {
          double after = thread_ns();
          in_sends += after - before;
          // A busy wait: a sleep would change the core and its clock frequency.
          while (thread_ns() - after < gap_ns) {}
        }
      }
      times[k][run] = (gap_ns ? in_sends : thread_ns() - start) / packets;
      // The interface sends what it has before the next kind.
      usleep(20000);
    }
  }
  for (int k = 0; k < KINDS; k++) {
    qsort(times[k], runs, sizeof(double), cmp);
    printf("%-52s %6.0f ns  [%.0f .. %.0f]  full=%ld errors=%ld\n", names[k], times[k][runs / 2], times[k][0], times[k][runs - 1],
           full[k], errors[k]);
  }
  return 0;
}
