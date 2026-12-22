#ifndef HAMN_INIT_READY_H
#define HAMN_INIT_READY_H

/*
 * Reports when a process of the service's cgroup starts listening on a TCP
 * port, on any address, without polling. Linux only; needs CAP_BPF and
 * CAP_NET_ADMIN (or CAP_SYS_ADMIN).
 *
 * The kernel runs a small program after each listen() in the cgroup finished
 * (BPF_SOCK_OPS_TCP_LISTEN_CB); the program wakes FD when the port matches.
 * Open the watch before the service starts. A listener need not accept
 * connections on 127.0.0.1, so the caller still connects before it believes
 * the service is ready.
 */

#include <stdint.h>

struct ready_watch {
    int fd;                      /* readable after a matching listen() */
    int program;
    int link;
    unsigned long *consumed;     /* shared with the kernel */
    const unsigned long *produced;
};

/* Returns 0, or -1 with errno and nothing left open. */
int ready_watch_open(struct ready_watch *watch, const char *cgroup,
                     uint16_t port);
/* Forgets the listen() calls reported so far, so FD waits for the next one. */
void ready_watch_drain(struct ready_watch *watch);
void ready_watch_close(struct ready_watch *watch);

#endif
