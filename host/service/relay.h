#ifndef HAMN_SERVICE_RELAY_H
#define HAMN_SERVICE_RELAY_H

#include <dispatch/dispatch.h>
#include <stdatomic.h>
#include <stdint.h>

/*
 * Copies bytes between pairs of connected stream sockets (TCP, Unix, or the
 * host's end of a vsock connection), and answers connections that cannot be
 * served.
 *
 * Threads: a relay runs one thread of its own with one kqueue. The main queue
 * of service-run answers the control socket and must never wait for a peer, so
 * no socket is read or written there. A thread and not dispatch sources,
 * because one thread that owns every connection needs no lock around them,
 * closes a descriptor at a moment it knows, and turns reading and writing off
 * and on without counting suspensions. The thread sleeps in the kernel while
 * nothing moves: it has no periodic timer.
 * Every function may be called from any thread, returns without waiting for a
 * peer, and never waits for the owner's queue. A relay is not used after
 * service_relay_destroy is called.
 *
 * Forwarding: a connection has a client, the side that asked for it, and a
 * server. Each direction is independent. What one side sends arrives at the
 * other unchanged, in order and complete, then its end of input as a half
 * close (shutdown SHUT_WR). While a side does not read, at most
 * SERVICE_RELAY_CHUNK bytes are kept for it and nothing more is read from the
 * other, so a slow reader slows only its own connection; a quiet connection
 * keeps no buffer.
 *   - Not so for a VM, which is a limit of Virtualization and not solved here:
 *     while about 8 KiB from the guest lie unread in one of its descriptors,
 *     that framework moves nothing for the VM's other connections, control
 *     included, and does not report that the VM stopped (observed on macOS
 *     27.2; SO_RCVBUF did not help). One client that stops reading a large
 *     answer therefore holds up the whole service until it reads or leaves.
 *   - A side that reset the connection ends it. The other side then gets a
 *     reset if it is TCP, because a plain close would look like a complete
 *     answer. A reset does not arrive reliably while the kernel still has
 *     bytes for that side, so it waits until they are gone, at most
 *     limits.drain_ms; a side that reads nothing until then may never be told.
 *   - Unix sockets, and the host's end of a vsock connection is one, know no
 *     reset: reading ends the same way after an abort. A side that is
 *     promised to end its output with shutdown before it closes (see
 *     service_relay_open) is therefore taken to have reset the connection
 *     when it closes without that. The end of such a side is passed on a few
 *     milliseconds late, because a VM's process reports an abort in two steps.
 *     What cannot be told: an abort by a side to which the other's end of
 *     input was already passed on. It looks like a normal end. An end of
 *     output that the close follows within those milliseconds counts as a
 *     reset.
 *   - A side that reads no more but still sends (or has closed after its last
 *     answer) does not end the other direction. What still comes for it is
 *     read and dropped; once its own answer is through, for a bounded amount
 *     and time as for a failure answer below.
 *
 * Descriptors: a duplicate that somebody else keeps, such as the one inside a
 * VZ connection object, keeps the socket open after the relay closed its own;
 * the owner closes such duplicates once the relay has the connection.
 * The process needs two for each forwarded connection. A launchd
 * job may start with a soft limit of 256, so the owner raises RLIMIT_NOFILE
 * before it promises more than about 100 connections.
 */

#define SERVICE_RELAY_CHUNK 65536

struct service_relay;

/*
 * One group of connections with its own limit, such as those from the listen
 * address or those to one target. Zero-initialize it and set limit; it must
 * live until the end of every connection in it was reported. The counters may
 * be read at any time from any thread.
 */
struct service_relay_meter {
    unsigned limit;
    atomic_uint used;         /* slots taken now */
    atomic_ullong forwarded;  /* connections given to service_relay_open */
    atomic_ullong to_server;  /* bytes delivered, all connections so far */
    atomic_ullong to_client;
    /* CLOCK_MONOTONIC in ms, which on macOS runs on while the Mac sleeps;
     * 0 while no byte has moved. */
    atomic_ullong last_activity_ms;
};

/* Takes one of the meter's slots, before the server's side is connected.
 * Returns 0, or -1 when all are taken; that connection is to be answered with
 * SERVICE_RELAY_BUSY and the others go on. */
int service_relay_slot_take(struct service_relay_meter *meter);
/* Gives back a slot that service_relay_open did not take over. */
void service_relay_slot_give(struct service_relay_meter *meter);

struct service_relay_end {
    uint64_t to_server;
    uint64_t to_client;
    uint64_t last_activity_ms; /* 0: no byte moved */
    /* 0: both sides ended their input, as far as that can be told (see
     * above), and all of it was handed to the other side's socket.
     * ECANCELED: service_relay_cancel_all or service_relay_destroy.
     * ETIMEDOUT: the time of service_relay_finish_all was over first.
     * EPIPE: a side stopped reading before the other had sent everything.
     * Otherwise the error that ended it, such as ECONNRESET, which is also
     * reported for a promised side that closed without ending its output. */
    int error;
};

typedef void (*service_relay_end_fn)(void *context,
                                     const struct service_relay_end *end);

struct service_relay_limits {
    /* What a connection may still send, and for how long it may stay, not
     * counting the Mac's sleep, after it was answered with a failure or was to
     * finish. */
    uint64_t drain_bytes;
    uint64_t drain_ms;
    /* Failure answers at the same time; one more is closed at once. */
    unsigned answers;
};

#define SERVICE_RELAY_LIMITS_DEFAULT                                        \
    { .drain_bytes = 64u << 20, .drain_ms = 5000, .answers = 128 }

/* Starts a relay that reports on queue, which it retains. Returns 0, or -1
 * with errno and *relay NULL. */
int service_relay_create(dispatch_queue_t queue,
                         const struct service_relay_limits *limits,
                         struct service_relay **relay);

/* Sides that end their output with shutdown(SHUT_WR) before they close,
 * unless they abort. True for a VM, because hamn-init does so, and for
 * mesh.sock, whose other end is a relay like this one. Only for Unix sockets:
 * TCP tells a reset by itself. */
enum service_relay_side {
    SERVICE_RELAY_CLIENT = 1,
    SERVICE_RELAY_SERVER = 2,
};

/*
 * Forwards between client and server, two connected stream sockets, in a slot
 * the caller took from meter. promised is 0 or an OR of service_relay_side. On
 * success the relay owns both descriptors and the slot; when the connection
 * has ended it closes them, gives the slot back and calls ended(context, end)
 * once, on the relay's queue. Returns -1 with errno (ENOTSOCK, ENOMEM, ...)
 * when it cannot; then the caller keeps the descriptors and the slot, and
 * ended is not called. Either way both are non-blocking and close-on-exec
 * afterwards.
 */
int service_relay_open(struct service_relay *relay, int client, int server,
                       unsigned promised, struct service_relay_meter *meter,
                       service_relay_end_fn ended, void *context);

enum service_relay_protocol {
    SERVICE_RELAY_TCP,
    SERVICE_RELAY_HTTP,
    SERVICE_RELAY_INTERNAL, /* another service, through mesh.sock */
};

/* Kinds of reasons, all that a failure answer tells. */
enum service_relay_reason {
    SERVICE_RELAY_NOT_ALLOWED,
    SERVICE_RELAY_STOPPED,
    SERVICE_RELAY_REFUSED,
    SERVICE_RELAY_FAILED,
    SERVICE_RELAY_BUSY,
};

/*
 * Answers fd, a connected stream socket nobody has written to, with a failure
 * and closes it. Takes fd over in every case. Nothing is reported, no slot is
 * used, and service_relay_cancel_all leaves it alone.
 *   TCP       closed at once.
 *   HTTP      after the first bytes of the request: 503 with Retry-After and
 *             the reason as its body. Earlier, a client may take the answer
 *             for one to nothing and drop the connection. A client that sends
 *             nothing gets nothing.
 *   INTERNAL  at once: {"ok":false,"reason":"..."} and a newline.
 * After the answer comes the end of output, then what the peer still sends is
 * read and dropped until it ends, or until limits.drain_bytes or
 * limits.drain_ms is used up: closing with unread input would reset the
 * connection, and a client that is still sending might lose the answer.
 * retry_after_ms is rounded up to whole seconds, at least 1.
 */
void service_relay_answer(struct service_relay *relay, int fd,
                          enum service_relay_protocol protocol,
                          enum service_relay_reason reason,
                          uint64_t retry_after_ms);

/* Ends every connection opened before this call, with a reset where the
 * socket can. Their ends are reported as usual, with ECANCELED, within about
 * limits.drain_ms; the process must not end before. For a VM that is about to
 * be turned off by force: an end that its sockets show after this call is not
 * passed on any more, so no client takes a cut answer for whole. */
void service_relay_cancel_all(struct service_relay *relay);

/* For a VM that is off: lets every connection opened before this call finish.
 * What a side had sent before it ended still arrives, then its end, and what
 * the other side sends to a promised side that is gone is dropped. A
 * connection that has not ended after limits.drain_ms is closed with
 * ETIMEDOUT, with a reset if a side did not get everything. So all their ends
 * are reported within about twice that time, and until then the process must
 * not end. Failure answers are left alone. */
void service_relay_finish_all(struct service_relay *relay);

/* Cancels everything, answers too, and frees the relay. It waits for the
 * relay's thread, which never waits for a peer. The ends of the connections
 * are still reported on the queue, after this returns too. NULL is allowed. */
void service_relay_destroy(struct service_relay *relay);

#endif
