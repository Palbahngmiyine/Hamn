#ifndef HAMN_INIT_OUTCOME_H
#define HAMN_INIT_OUTCOME_H

/*
 * Turns kernel facts about the ended service into the "exited" message.
 * Portable and free of I/O.
 */

struct init_outcome {
    int code;    /* exit code, 0 when a signal ended the service */
    int signal;  /* 0 when it exited by itself */
    int oom;
};

/*
 * STATUS is the wait status of the service's first process. OOM_KILLS is the
 * number of its processes the kernel killed for lack of memory. The end counts
 * as out of memory when there was such a kill and the service did not end well:
 * a supervisor that exits with an error because its worker was killed is
 * reported, a clean exit is not. KILLED_BY_INIT says that init itself sent
 * SIGKILL after the grace period; SIGKILL then proves nothing about memory.
 */
struct init_outcome outcome_from(int status, unsigned long long oom_kills,
                                 int killed_by_init);

/* The oom_kill counter in the text of cgroup v2 memory.events; 0 if absent. */
unsigned long long outcome_oom_kills(const char *memory_events);

#endif
