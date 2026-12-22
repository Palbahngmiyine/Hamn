#ifndef HAMN_INIT_RELAY_H
#define HAMN_INIT_RELAY_H

/*
 * Copies bytes both ways between two connected stream sockets and keeps the
 * two directions independent: end of input on one side is passed on as a
 * write shutdown only after every byte before it was written, and the other
 * direction keeps flowing. Portable POSIX; no loop and no clock.
 *
 * Both descriptors must be nonblocking and SIGPIPE must be ignored. The
 * relay never closes them. Memory is allocated only while a peer accepts less
 * than was read, at most RELAY_CHUNK bytes per direction, which also bounds
 * how far a fast sender can run ahead of a slow receiver.
 */

#include <stddef.h>

#define RELAY_CHUNK (16 * 1024)

struct relay_flow {
    int from;
    int to;
    int ended;        /* read end of input */
    int closed;       /* end of input passed on */
    char *pending;    /* read but not yet written, or NULL */
    size_t offset;
    size_t length;
};

struct relay {
    struct relay_flow flow[2]; /* [0] reads side 0, [1] reads side 1 */
};

enum relay_state {
    RELAY_FAILED = -1,  /* a socket error: abort both sides */
    RELAY_OPEN = 0,
    RELAY_FINISHED = 1, /* both directions ended and were passed on */
};

void relay_init(struct relay *relay, int side0, int side1);
void relay_free(struct relay *relay);
/*
 * Queues BYTES (at most RELAY_CHUNK) as if they had been read from SIDE. Only
 * before the first step. Returns 0, or -1 when memory is exhausted.
 */
int relay_preload(struct relay *relay, int side, const char *bytes,
                  size_t length);
/*
 * Moves what can move now without blocking, a bounded amount per call so one
 * busy connection cannot starve others. SCRATCH holds RELAY_CHUNK bytes and
 * may be shared by all relays of one thread. PROGRESS (may be NULL) is set to
 * 1 when anything was read, written or shut down.
 */
enum relay_state relay_step(struct relay *relay, char *scratch, int *progress);
/* poll(2) events side SIDE currently waits for; 0 when it waits for none. */
short relay_events(const struct relay *relay, int side);

/* One direction, for output that has no reverse flow. Same results. */
enum relay_state relay_flow_step(struct relay_flow *flow, char *scratch,
                                 int *progress);
void relay_flow_free(struct relay_flow *flow);

#endif
