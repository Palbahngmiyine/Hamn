#ifndef HAMN_INIT_SERVICE_H
#define HAMN_INIT_SERVICE_H

/*
 * The one service process tree: its cgroup, its start with reduced rights, and
 * its end. Linux only. The caller is process 1 of its PID namespace, single
 * threaded, and reaps children itself.
 */

#include <sys/types.h>

#include "init/message.h"

/*
 * Creates CGROUP_ROOT/service (cgroup v2) with memory accounting and writes
 * its path into PATH of CAPACITY bytes. Returns 0 or -1 with errno.
 */
int service_cgroup_create(const char *cgroup_root, char *path, size_t capacity);

struct service_start {
    const char *root;       /* assembled image (rootfs.h) */
    const char *cgroup;     /* from service_cgroup_create */
    const char *data;       /* where the data disk is mounted, or NULL */
    const struct init_config *config;
};

struct service_process {
    pid_t pid;
    int output;             /* nonblocking read end of stdout and stderr */
};

/*
 * Starts the service and returns after its exec succeeded: 0 with PROCESS
 * filled, or -1 with a phrase for the host in REASON (never a value from the
 * configuration) of CAPACITY bytes. After a failure no process is left.
 *
 * The service runs in its own cgroup, mount namespace and session, as the
 * image's user, with the capabilities of policy.h as its upper bound, default
 * signal handling, stdin from /dev/null and no other descriptor.
 *
 * A new data disk, which holds nothing but lost+found and whose top directory
 * belongs to root, is given to that user first: another user could never write
 * to it. Any other data disk keeps its owner.
 */
int service_start(const struct service_start *start,
                  struct service_process *process, char *reason,
                  size_t capacity);

/* Kills every process of the service at once. Returns 0 or -1 with errno. */
int service_kill(const char *cgroup);
/* How many of its processes the kernel killed for lack of memory. */
unsigned long long service_oom_kills(const char *cgroup);

#endif
