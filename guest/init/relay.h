#ifndef HAMN_INIT_RELAY_H
#define HAMN_INIT_RELAY_H

/*
 * Joins a TCP socket of the service (the local side) with a vsock connection
 * to the host that carries the frames of frame.h. Portable POSIX; no loop and
 * no clock. Both descriptors must be nonblocking and SIGPIPE must be ignored.
 * The relay never closes them.
 *
 * The two directions are independent: the end of one is passed on (shutdown
 * SHUT_WR, or END) after every byte before it, and the other keeps flowing.
 * - The host side is always read to its end, whatever the local side does.
 *   What the local side does not take yet is kept, at most FRAME_WINDOW_IN
 *   bytes; the local side is read only while the host gives room for it. So
 *   memory is bounded, and used only while a peer is slow.
 * - A local side that aborts is told to the host as RESET, after the bytes
 *   that came before. One that takes no more input, because the service
 *   answered early and closed, does not cut its answer: input is dropped.
 * - Everything said ends with a write shutdown of the vsock connection, and the
 *   relay is finished when the host then closes it: then the host has read all
 *   of it, and turning the VM off loses nothing.
 * - A host side that closes before END, or sends RESET or no frames, aborts
 *   the connection. One that closes after END takes no more: what it had sent
 *   still reaches the local side, then the relay fails, unless this side's END
 *   or RESET was out before.
 */

#include <stddef.h>

#include "init/frame.h"

/* The scratch memory of all functions here; one thread may share it. */
#define RELAY_SCRATCH (FRAME_HEADER + FRAME_DATA_MAX)

struct relay {
    int local;
    int host;
    struct frame_reader reader;
    struct frame_writer writer;

    char *input;         /* for the local side: ring of FRAME_WINDOW_IN */
    size_t input_offset;
    size_t input_length;
    char *output;        /* for the host: the rest of one frame, or NULL */
    size_t output_offset;
    size_t output_length;

    int local_ended;     /* it sends no more */
    int local_reset;     /* because it aborted */
    int local_deaf;      /* it takes no more */
    int local_shut;      /* it was told the host's end */
    int last_sent;       /* END or RESET, perhaps still in output */
    int last_out;        /* it was written whole: a host that is gone lacks
                          * nothing, also when a CREDIT after it failed */
    int all_said;        /* and nothing is in output */
    int host_deaf;       /* a write failed; reading still tells how it ended */
    int host_over;       /* read to its end */
};

enum relay_state {
    RELAY_FAILED = -1,  /* close both sides, the local one with a reset */
    RELAY_OPEN = 0,
    RELAY_FINISHED = 1, /* close both sides */
};

enum relay_side { RELAY_LOCAL, RELAY_HOST };

void relay_init(struct relay *relay, int local, int host);
void relay_free(struct relay *relay);
/*
 * Takes BYTES that were read from the host side already. Only before the first
 * step. Returns 0, or -1 when the relay failed.
 */
int relay_feed(struct relay *relay, const char *bytes, size_t length);
/* The service's process is gone: its side takes no more input. */
void relay_local_gone(struct relay *relay);
/*
 * Moves what can move now without blocking, a bounded amount per call so one
 * busy connection cannot starve others.
 */
enum relay_state relay_step(struct relay *relay, char *scratch);
/*
 * poll(2) events that SIDE waits for. 0: leave it out, also of the events that
 * poll reports unasked; they would repeat for ever.
 */
short relay_events(const struct relay *relay, enum relay_side side);

/*
 * One plain direction without frames, for the service's output. Keeps at most
 * RELAY_CHUNK bytes. PROGRESS (may be NULL) is set to 1 when anything was read
 * or written.
 */
#define RELAY_CHUNK (16 * 1024)

struct relay_flow {
    int from;
    int to;
    int ended;        /* read end of input */
    char *pending;    /* read but not yet written, or NULL */
    size_t offset;
    size_t length;
};

enum relay_state relay_flow_step(struct relay_flow *flow, char *scratch,
                                 int *progress);
void relay_flow_free(struct relay_flow *flow);

#endif
