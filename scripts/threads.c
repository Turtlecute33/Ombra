// threads: what the kernel counted for each thread of a process in a time span (macOS on Apple silicon).
//
// For each thread: its priority, its CPU time on the performance cores and on the efficiency cores, its instructions,
// and the energy that the kernel estimates for it. Use it for the daemon of Ombra Mac, to see on which core type its
// data thread runs at the rates of each day, and what it costs: docs/research/measure.md, section 7.
//
//   cc -O2 -o build/threads scripts/threads.c
//   sudo build/threads $(pgrep -x app.ombra.mac.daemon) 30      a process of root needs root
//   build/threads <pid of a process of yours> 10
//
// It only reads. The requests for the list of thread IDs and for the counters (PROC_PIDLISTTHREADIDS, 28, and
// PROC_PIDTHREADCOUNTS, 34) are in XNU (bsd/sys/proc_info_private.h) and not in the SDK, so a later macOS can refuse
// them: the tool then says so. All numbers are estimates of the kernel.
#include <libproc.h>
#include <mach/mach_time.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <sys/sysctl.h>
#include <unistd.h>

#define PROC_PIDLISTTHREADIDS 28
#define PROC_PIDTHREADCOUNTS 34
#define MAX_THREADS 512
#define MAX_CORE_TYPES 4

struct counts_data {
  uint64_t instructions, cycles, user_time, system_time, energy_nj;
};
struct counts {
  uint16_t length, reserved0;
  uint32_t reserved1;
  struct counts_data data[MAX_CORE_TYPES];
};
struct thread {
  uint64_t id;
  struct counts counts;
  int found;
};

// The threads of the process with their counters. Returns how many.
static int read_threads(int pid, struct thread *threads) {
  uint64_t ids[MAX_THREADS];
  int bytes = proc_pidinfo(pid, PROC_PIDLISTTHREADIDS, 0, ids, sizeof ids);
  if (bytes <= 0) return -1;
  int count = bytes / (int)sizeof ids[0];
  for (int i = 0; i < count; i++) {
    threads[i].id = ids[i];
    memset(&threads[i].counts, 0, sizeof threads[i].counts);
    threads[i].found = proc_pidinfo(pid, PROC_PIDTHREADCOUNTS, ids[i], &threads[i].counts, sizeof threads[i].counts) >= 8;
  }
  return count;
}

int main(int argc, char **argv) {
  if (argc < 2) return fprintf(stderr, "usage: threads <pid> [seconds, default 10]\n"), 2;
  int pid = atoi(argv[1]), seconds = argc > 2 ? atoi(argv[2]) : 10;
  static struct thread before[MAX_THREADS], after[MAX_THREADS];
  int count_before = read_threads(pid, before);
  if (count_before < 0) return fprintf(stderr, "no access to the threads of %d (a process of root needs sudo)\n", pid), 1;
  if (count_before > 0 && !before[0].found) return fprintf(stderr, "this macOS does not give the counters\n"), 1;
  sleep((unsigned)seconds);
  int count_after = read_threads(pid, after);
  if (count_after < 0) return fprintf(stderr, "the process %d ended\n", pid), 1;

  mach_timebase_info_data_t timebase;
  mach_timebase_info(&timebase);
  double ms_per_tick = (double)timebase.numer / timebase.denom / 1e6;
  char names[2][32] = {"fast", "slow"};
  size_t size = sizeof names[0];
  sysctlbyname("hw.perflevel0.name", names[0], &size, NULL, 0);
  size = sizeof names[1];
  sysctlbyname("hw.perflevel1.name", names[1], &size, NULL, 0);

  printf("process %d, %d s. Core types: 0 = %s, 1 = %s\n", pid, seconds, names[0], names[1]);
  printf("%-10s %-24s %4s %12s %12s %14s %10s\n", "thread", "name", "pri", "ms on 0", "ms on 1", "M instructions", "mW");
  for (int i = 0; i < count_after; i++) {
    struct counts zero = {0}, *old = &zero;
    for (int j = 0; j < count_before; j++)
      if (before[j].id == after[i].id) old = &before[j].counts;
    struct counts *new = &after[i].counts;
    double ms[2] = {0, 0}, instructions = 0, energy = 0;
    for (int type = 0; type < new->length && type < MAX_CORE_TYPES; type++) {
      double time = (double)(new->data[type].user_time + new->data[type].system_time) -
                    (double)(old->data[type].user_time + old->data[type].system_time);
      ms[type ? 1 : 0] += time * ms_per_tick;
      instructions += (double)(new->data[type].instructions - old->data[type].instructions);
      energy += (double)(new->data[type].energy_nj - old->data[type].energy_nj);
    }
    struct proc_threadinfo info = {0};
    proc_pidinfo(pid, PROC_PIDTHREADID64INFO, after[i].id, &info, sizeof info);
    printf("%-10llu %-24.24s %4d %12.1f %12.1f %14.1f %10.2f\n", (unsigned long long)after[i].id,
           info.pth_name[0] ? info.pth_name : "-", info.pth_priority, ms[0], ms[1], instructions / 1e6, energy / 1e6 / seconds);
  }
  return 0;
}
