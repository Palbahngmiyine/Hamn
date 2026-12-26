#ifndef HAMN_SERVICE_RUN_FORWARD_H
#define HAMN_SERVICE_RUN_FORWARD_H

#include <stdint.h>

#include "cjson/cJSON.h"
#include "service/launchd.h"
#include "service/machine.h"
#include "service/relay.h"
#include "vz/vz_shim.h"

/*
 * The connections of a service-run process: who may be accepted now, the way
 * from an accepted one to port 1025 of the VM, the answer for one that cannot
 * be served, and the guest's own connections to other services. The bytes are
 * service/relay.h's, what is said between services is service/mesh.h's.
 *
 *   listen, mesh.sock -> accept -> slot -> vz_vm_connect(1025) -> relay
 *   port 1026         -> mesh                                  -> relay
 *
 * All connections of one VM together stay within SERVICE_VM_CONNECTIONS, those
 * that are still on their way included. A client that finds no room, or whose
 * VM does not take the connection in time, is answered as the protocol says.
 *
 * One struct serves all VMs of the process, one after another, and is never
 * freed. Everything is called on the main queue, where the callbacks come too,
 * from within a call or not. Nothing here waits.
 */

/* The guest's port for its services, and those to which it connects. */
#define SERVICE_PORT_CONTROL 1024
#define SERVICE_PORT_INCOMING 1025
#define SERVICE_PORT_OUTGOING 1026

/* Connections that may be on their way to port 1025 at the same time: the
 * process of a VM died when more were opened at once (INIT_OPENING_MAX in
 * guest/init/limits.h). */
#define SERVICE_FORWARD_OPENING_MAX 16
/* From accept until the guest took the connection, in time awake. */
#ifndef SERVICE_FORWARD_OPEN_MS
#define SERVICE_FORWARD_OPEN_MS 10000
#endif

struct service_forward;

struct service_forward_events {
    /* The machine's events of the same names (service/machine.h). */
    void (*report)(void *context, enum service_event_type type);
    /* service_forward_open went to 0. */
    void (*all_ended)(void *context);
    void *context;
};

/* sockets stay the caller's, which never closes them. definition says the
 * protocol and the targets, which are copied, and the secrets, which are not:
 * definition must outlive the process's last VM. 0, or -1 with errno. */
int service_forward_create(const struct service_definition *definition,
                           const struct service_sockets *sockets,
                           const struct service_forward_events *events,
                           struct service_forward **forward);

/* What to do with new connections from now on. With WATCH, one that waits is
 * reported once for each call. */
void service_forward_listen(struct service_forward *forward,
                            enum service_listen listen);
/* Whether a connection waits in one of the two backlogs of sockets. */
int service_forward_waiting(const struct service_sockets *sockets);
/* SERVICE_ACTION_FAIL_WAITING. */
void service_forward_fail_waiting(struct service_forward *forward,
                                  enum service_result result,
                                  uint64_t retry_after_ms);

/* The VM that connections go to from now on. It stays the caller's. */
void service_forward_begin(struct service_forward *forward, vz_vm *vm);
/* Takes over fd, a connection of that VM to SERVICE_PORT_OUTGOING. */
void service_forward_from_guest(struct service_forward *forward, int fd);
/* The services that the guest may connect to, as long as forward itself. */
const struct service_list *service_forward_connects(
    const struct service_forward *forward);
/* service_mesh_refused. */
void service_forward_refused(struct service_forward *forward, size_t target,
                             unsigned count, enum service_relay_reason reason);
/* No connection is opened to or from that VM any more, and those that are on
 * their way are answered. With abort what is forwarded is cut, for a VM that
 * is about to be turned off by force; otherwise it finishes, for one that is
 * off. Reports the ends of the waits for targets. */
void service_forward_end(struct service_forward *forward, int abort);

/* Connections whose end the relay has not reported yet, both directions. */
unsigned service_forward_open(const struct service_forward *forward);
/* Adds "openConnections", "lastActivityMs", "from" and "connects" to the reply
 * of the "service" command. 0, or -1 without memory. */
int service_forward_observe(struct service_forward *forward, cJSON *reply);

#endif
