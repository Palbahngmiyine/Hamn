#ifndef HAMN_VMRUN_PIPE_RELAY_H
#define HAMN_VMRUN_PIPE_RELAY_H

#include <stddef.h>

/*
 * Reads one of a VM's console pipes to its end, on a serial dispatch queue of
 * its own, and hands every byte on, in order.
 *
 * The reading goes on whatever the receiver does with the bytes: a pipe that
 * nobody empties blocks the guest that prints into it.
 */

struct pipe_relay_sink {
    /* length is at least 1; the bytes are valid during the call only. What it
     * waits for, the guest's output waits for. */
    void (*bytes)(void *context, const void *bytes, size_t length);
    /* The last call: the pipe has ended, or a read error was logged, and
     * read_fd is closed. */
    void (*ended)(void *context);
    void *context;
};

/*
 * Starts reading read_fd (made non-blocking) and takes it over; *sink is
 * copied. Both functions are called on the relay's queue. log_name begins the
 * line of a read error and must stay valid until `ended`. Returns 0, or -1
 * with read_fd closed and neither function called.
 */
int pipe_relay_start(int read_fd, const char *log_name,
                     const struct pipe_relay_sink *sink);

#endif
