#ifndef HAMN_SERVICE_MESH_H
#define HAMN_SERVICE_MESH_H

#include <dispatch/dispatch.h>
#include <stddef.h>
#include <stdint.h>

#include "cjson/cJSON.h"
#include "service/definition.h"
#include "service/relay.h"

/*
 * Connections between services (design.md 5.6 and 7.2.1): what is said on them
 * before the first byte of the application, and who may have one.
 *
 *   web's guest --1026--> service-run web --mesh.sock--> service-run db
 *     {"connect":"db"}       is db in web's connects?
 *                            {"from":"web"}       does web's definition name db?
 *     {"ok":true}            {"ok":true}
 *
 * Every line ends with a newline, has at most SERVICE_MESH_LINE_MAX bytes
 * before it, and is written in exactly one way, which is how both ends write
 * it: no spaces, no escapes. Anything else is refused. An answer may also be
 * {"ok":false,"reason":"..."} with a name of enum service_relay_reason. After
 * {"ok":true} the connection belongs to the application, whose bytes may follow
 * the newline at once; nothing here ever takes one of them.
 *
 * The guest is not trusted: any process in it can connect to port 1026. The
 * peer on mesh.sock is a process of the same user, which could as well change
 * a definition; its line only has to be in order.
 *
 * Threads: every function is called on the owner's serial queue, the main queue
 * of service-run, and returns without waiting for a peer, a disk or another
 * process. A thread with one kqueue does the reading, so an owner that is busy
 * leaves nothing of the VM unread. Callbacks come on the owner's queue, never
 * from within a call, and may call every function here but
 * service_mesh_destroy. This file knows neither the VM nor launchd.
 */

#define SERVICE_MESH_LINE_MAX 512
/* Connections to one target at the same time, those that wait for it
 * included. */
#define SERVICE_MESH_TARGET_CONNECTIONS 64
/* vsock connections of one VM at the same time, both directions together, in
 * whatever state: the VM dies near 250. */
#define SERVICE_VM_CONNECTIONS 200

struct service_mesh;

/*
 * The decision about one request of the guest: line, without its newline, asks
 * for one of connects, to whose entry i there are open[i] connections already.
 * Returns the index, or -1 with *reason: NOT_ALLOWED for a line that is no
 * request and for a name that is not in connects, letter for letter, and BUSY.
 * Pure.
 */
int service_mesh_decide(const char *line, size_t length,
                        const struct service_list *connects,
                        const unsigned *open,
                        enum service_relay_reason *reason);

struct service_mesh_events {
    /*
     * waiting 1: an outgoing connection waits for its target's answer, which
     * may have to wake first. 0: one that was reported with 1 waits no longer,
     * whatever came of it. Each 1 is followed by exactly one 0, before the
     * outgoing() of the same connection, except where service_mesh_cancel_all
     * takes over. A connection whose answer is there before 1 was reported
     * causes neither. These are SERVICE_EVENT_TARGET_WAIT_BEGIN and _END.
     */
    void (*target_wait)(void *context, int waiting);
    /*
     * The target answered and the guest was just told so. The owner now owns
     * both descriptors and one slot of meter, and gives them to
     *   service_relay_open(relay, guest, target,
     *                      SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_SERVER,
     *                      meter, ...)
     * before it returns, because the guest sends from now on. If that fails it
     * closes both and gives the slot back. Nothing is reported for a request
     * that comes to nothing.
     */
    void (*outgoing)(void *context, int guest, int target,
                     struct service_relay_meter *meter);
    /*
     * The outcome of one service_mesh_incoming. fd is -1 when the peer was
     * refused or went away: the connection is over, and meter is NULL.
     * Otherwise the owner owns fd and one slot of meter, connects to its VM,
     * and then calls service_mesh_answer_ok(fd) and
     *   service_relay_open(relay, fd, vm,
     *                      SERVICE_RELAY_CLIENT | SERVICE_RELAY_SERVER_FRAMED,
     *                      meter, ...)
     * or, when it cannot serve the peer, gives the slot back and fd to
     * service_relay_answer with SERVICE_RELAY_INTERNAL.
     */
    void (*incoming)(void *context, int fd, struct service_relay_meter *meter);
    void *context;
};

struct service_mesh_limits {
    /* In time that the Mac is awake. For the first line of a new connection. */
    uint64_t line_ms;
    /*
     * For the target's answer. A target that is refused, fails or is stopped
     * says so earlier, or its connection ends, so this is only for one that
     * hangs. One wake takes at most about two minutes: the stop of the VM
     * before it, the lock and the ready deadline. But the ready deadline stands
     * still while the target waits for a target of its own.
     */
    uint64_t answer_ms;
};

/* Ten wakes, one after the other. */
#define SERVICE_MESH_LIMITS_DEFAULT                                          \
    { .line_ms = 5000, .answer_ms = 20 * 60 * 1000 }

/*
 * For the service name, whose targets are connects; both are copied, and stay
 * as they are for the life of the mesh. One mesh serves all VMs of a process
 * one after another, and counts from the start of the process. *events and
 * *limits are copied, queue is retained. HOME must not change afterwards.
 * Returns 0, or -1 with errno and *mesh NULL.
 */
int service_mesh_create(const char *name, const struct service_list *connects,
                        dispatch_queue_t queue,
                        const struct service_mesh_events *events,
                        const struct service_mesh_limits *limits,
                        struct service_mesh **mesh);

/*
 * Takes over fd, a connection that the guest made to port 1026. Reads its
 * request, decides, connects to ~/.hamn/<target>/mesh.sock, which lets launchd
 * wake a target that sleeps, and waits for the answer. Ends in outgoing(), or
 * the guest is told a reason and fd is closed:
 *   NOT_ALLOWED  see service_mesh_decide; also no whole line within line_ms
 *   STOPPED      nobody listens there: the target is not registered. macOS says
 *                the same when 128 connections already wait for the target,
 *                which takes more than one service that connects to it
 *   REFUSED, FAILED, BUSY, STOPPED, NOT_ALLOWED  what the target answered
 *   FAILED       it answered something else, ended before it answered, was
 *                silent for answer_ms, or this process is out of descriptors
 *   BUSY         SERVICE_MESH_TARGET_CONNECTIONS or SERVICE_VM_CONNECTIONS
 * others is the number of connections of the same VM that the owner has now:
 * those it got from outgoing(), those it opened or is opening to port 1025.
 * They and what the mesh holds stay within SERVICE_VM_CONNECTIONS.
 * fd is always read. Bytes before the answer are against the protocol, and
 * they, or the end of fd, give the request up at once and free the target.
 * What is refused or fails is logged with the target's name and the reason, at
 * most one line in 10 s for each target. A name that is not in connects can be
 * anything, and is left out when it has a value of service_mesh_hide in it.
 */
void service_mesh_outgoing(struct service_mesh *mesh, int fd, unsigned others);

/* Secrets that the guest can know; without a call, none. At most twice, for
 * those of two versions, and before the first connection; they must outlive
 * mesh. */
void service_mesh_hide(struct service_mesh *mesh,
                       const struct service_map *secrets);

/* The connects of service_mesh_create, as long as mesh itself. */
const struct service_list *service_mesh_connects(
    const struct service_mesh *mesh);

/* The guest's init tells that it refused count connections to connects[target]
 * by itself, the latest of them for reason, BUSY or FAILED: they count as if
 * the mesh had refused them, and are logged at the same pace. The guest can
 * make the numbers up, but only its own. */
void service_mesh_refused(struct service_mesh *mesh, size_t target,
                          unsigned count, enum service_relay_reason reason);

/* The connections to port 1026 that the mesh holds now: they count when the
 * owner decides whether there is room for one more to port 1025. */
unsigned service_mesh_held(struct service_mesh *mesh);

/*
 * Takes over fd, accepted on mesh.sock while the service can take connections;
 * whoever connects at another time gets service_relay_answer. Reads who it is
 * and looks into that service's definition whether it connects to this one.
 * Ends in one incoming(), at latest after about line_ms. The owner counts the
 * connection as open from the moment it accepts, or the VM may go to sleep
 * under it (SERVICE_EVENT_CONNECTION_OPENED).
 */
void service_mesh_incoming(struct service_mesh *mesh, int fd);

/* Tells a peer on mesh.sock that its connection is forwarded from here on.
 * Returns 0, or -1 when the peer is gone; fd stays the caller's. */
int service_mesh_answer_ok(int fd);

struct service_mesh_cancelled {
    /* How many times target_wait(1) still lacks its target_wait(0). */
    unsigned target_waits;
    /* How many service_mesh_incoming still lack their incoming(). */
    unsigned incoming;
};

/*
 * For the end of a VM (SERVICE_ACTION_FORCE_STOP and _RELEASE_VM): closes
 * everything that the mesh holds before it returns, and forgets it: no callback
 * for any of it comes any more. Instead the owner reports the returned numbers
 * of TARGET_WAIT_END and CONNECTION_CLOSED to its machine, after it has carried
 * out the output that it is at. A connection given to the mesh later belongs to
 * the next VM, so the owner itself closes one that still comes from this one.
 * What the owner got from callbacks is not touched.
 */
struct service_mesh_cancelled service_mesh_cancel_all(
    struct service_mesh *mesh);

/*
 * Adds "from" and "connects" to the reply of the control socket's "service"
 * command. Returns 0, or -1 without memory.
 *   "from":[{"name":"web","open":1}]        services that have a connection now
 *   "connects":[{"name":"db","open":1,"total":5,"failed":1,
 *                "lastActivityMs":1797900000000,"lastFailure":"refused"}]
 * One entry for each of connects, in that order. open counts those that wait
 * too. total counts the requests since the process started, those of
 * service_mesh_refused included, and failed those of them that did not reach
 * the target for a reason given above; one that the guest itself gave up is in
 * total only. Not counted for any target is what was refused before its request
 * was read, for SERVICE_VM_CONNECTIONS or line_ms. lastFailure stays after a
 * later success. lastActivityMs, since 1970, and lastFailure are null for never.
 */
int service_mesh_observe(struct service_mesh *mesh, cJSON *reply);

/* The latest byte of a connection from another service: CLOCK_MONOTONIC in ms,
 * as in struct service_relay_meter; 0 for never. */
uint64_t service_mesh_incoming_activity(struct service_mesh *mesh);

/* Cancels everything, waits for the thread, which never waits for a peer, and
 * frees the mesh with its meters: every connection that was opened with one of
 * them must have been reported as ended. NULL is allowed. */
void service_mesh_destroy(struct service_mesh *mesh);

#endif
