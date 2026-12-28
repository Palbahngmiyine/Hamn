#ifndef HAMN_HELPER_LOCAL_H
#define HAMN_HELPER_LOCAL_H

/*
 * The helper's TCP sockets, and what it keeps for one of them. Portable POSIX;
 * no loop and no clock. All descriptors are nonblocking; SIGPIPE must be
 * ignored. The rules for ends and aborts are those of init/relay.h:
 *
 * - The end of one direction is passed on after every byte before it, and the
 *   other keeps flowing.
 * - A side that takes no more input, because the service answered early and
 *   closed, does not cut its answer: input is dropped.
 * - An abort is an abort on the other side. A socket is set up so that any
 *   close resets the connection, also the one by the kernel when the helper is
 *   killed; only local_close() ends it in order.
 */

#include <netinet/in.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

/*
 * SO_SNDBUF and SO_RCVBUF, set before the connection exists. With the
 * kernel's own sizes 200 stopped connections cost a helper's container 142 to
 * 196 MB (design 17.3, E3). With these it was 71 to 73 MB when neither the
 * host nor the service read (tests/test_helper_docker.c).
 */
#define LOCAL_BUFFER (64 * 1024)

/* Begins to connect, the first one to 127.0.0.1. Returns the descriptor, which
 * becomes writable when it is decided, or -1 with errno. */
int local_connect(uint16_t port);
int local_connect_to(struct in_addr address, uint16_t port);
/*
 * Whether a socket of these is connected, once it is writable.
 * Returns 0, or an error number. While nobody listens on a port of the range
 * the kernel takes source ports from, a socket may get that very port and be
 * connected to itself; that is ECONNREFUSED.
 */
int local_connect_result(int fd);
/* Returns a listening socket, or -1 with errno. */
int local_listen(struct in_addr address, uint16_t port);
/* Returns the next connection, or -1 with errno. */
int local_accept(int listener);

struct local {
    int fd;
    char *input;      /* for the socket: ring of FRAME_WINDOW_IN, or NULL */
    size_t offset;
    size_t length;
    int input_ended;  /* the host's END came */
    int shut;         /* and was passed on */
    int deaf;         /* the socket takes no more */
    int ended;        /* it sends no more */
    int aborted;      /* it was reset */
};

/*
 * Gives LENGTH bytes, at most what the window allows, to the socket or keeps
 * them. Returns how many are off the hands of the helper now, written or
 * dropped, for a CREDIT; or -1 without memory.
 */
ssize_t local_take(struct local *local, const char *bytes, size_t length);
/* The host's END came. */
void local_take_end(struct local *local);
/* Writes what is kept, and the end after it. Returns as local_take(). */
size_t local_flush(struct local *local);
/*
 * Reads up to CAPACITY bytes from the socket. Returns their number, or 0 when
 * there are none now or when ENDED or ABORTED became true.
 */
size_t local_read(struct local *local, void *out, size_t capacity);
/* Nothing is left to be written, and the end was passed on. */
int local_done(const struct local *local);
/* Closes the socket, in order or with a reset, and frees what was kept. */
void local_close(struct local *local);
void local_abort(struct local *local);

#endif
