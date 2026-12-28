#include "service/run_forward.h"

#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "core/log.h"
#include "service/mesh.h"
#include "service/record.h"
#include "service/relay.h"

/* Connections taken from one backlog before the main queue does something
 * else; a backlog holds 128. */
#define ACCEPT_AT_ONCE 128
/* How long nothing is accepted after the system had no descriptor for it. */
#define ACCEPT_PAUSE_MS 100
/* For a client that is refused only because of others or of a VM's end. */
#define RETRY_SOON_MS 1000

struct forward_socket {
    struct service_forward *forward;
    int fd;                   /* -1: the service has no address */
    int internal;             /* mesh.sock */
    dispatch_source_t source;
};

/* A client that was accepted and is not connected to the VM yet. */
struct client {
    struct client *next;
    int fd;
    int internal;
    struct service_relay_meter *meter; /* one slot of it is taken */
    uint64_t deadline_ms;              /* awake */
    struct dial *dial;                 /* NULL until its turn comes */
};

/* One vz_vm_connect without an answer. It has no deadline, so its client may
 * have been given up; it counts all the same. */
struct dial {
    struct service_forward *forward;
    struct client *client;
};

struct service_forward {
    struct service_forward_events events;
    enum service_relay_protocol protocol;
    struct forward_socket sockets[2];
    enum service_listen listen;
    int listening; /* the sources are resumed */
    int paused;
    struct service_relay *relay;
    struct service_mesh *mesh;
    struct service_replacement replaced; /* for its secrets */
    struct service_relay_meter address; /* connections to the listen address */
    vz_vm *vm;                          /* NULL while none takes connections */
    struct client *clients;             /* by deadline */
    dispatch_source_t timer;            /* for the first of them */
    unsigned dials;
    unsigned incoming; /* reported as opened, not yet as closed */
    unsigned outgoing; /* given to the relay */
};

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / NSEC_PER_MSEC;
}

static void report(struct service_forward *forward,
                   enum service_event_type type)
{
    forward->events.report(forward->events.context, type);
}

/* ---- The end of a connection ---- */

static void check_all_ended(struct service_forward *forward)
{
    if (service_forward_open(forward) == 0)
        forward->events.all_ended(forward->events.context);
}

static void incoming_closed(struct service_forward *forward)
{
    forward->incoming--;
    report(forward, SERVICE_EVENT_CONNECTION_CLOSED);
    check_all_ended(forward);
}

static void incoming_ended(void *context, const struct service_relay_end *end)
{
    (void)end;
    incoming_closed(context);
}

static void outgoing_ended(void *context, const struct service_relay_end *end)
{
    struct service_forward *forward = context;
    (void)end;
    forward->outgoing--;
    check_all_ended(forward);
}

static void answer(struct service_forward *forward, int fd, int internal,
                   enum service_relay_reason reason, uint64_t retry_after_ms)
{
    service_relay_answer(forward->relay, fd,
                         internal ? SERVICE_RELAY_INTERNAL : forward->protocol,
                         reason, retry_after_ms);
}

/* Ends a client that is in no list any more and has no dial. */
static void fail_client(struct service_forward *forward, struct client *client,
                        enum service_relay_reason reason)
{
    answer(forward, client->fd, client->internal, reason, RETRY_SOON_MS);
    service_relay_slot_give(client->meter);
    free(client);
    incoming_closed(forward);
}

/* ---- From an accepted client to the VM ---- */

static void set_timer(struct service_forward *forward)
{
    dispatch_time_t when = DISPATCH_TIME_FOREVER;
    if (forward->clients) {
        uint64_t now = awake_ms(), due = forward->clients->deadline_ms;
        when = dispatch_time(DISPATCH_TIME_NOW,
                             due > now ? (int64_t)((due - now) * NSEC_PER_MSEC)
                                       : 0);
    }
    dispatch_source_set_timer(forward->timer, when, DISPATCH_TIME_FOREVER,
                              NSEC_PER_MSEC);
}

/* Takes client out of the list and leaves its dial to itself. */
static void take_out(struct service_forward *forward, struct client *client)
{
    struct client **link = &forward->clients;
    int first = *link == client;
    while (*link != client)
        link = &(*link)->next;
    *link = client->next;
    if (client->dial)
        client->dial->client = NULL;
    client->dial = NULL;
    if (first)
        set_timer(forward);
}

static void clients_due(void *context)
{
    struct service_forward *forward = context;
    struct client *client;
    while ((client = forward->clients) && client->deadline_ms <= awake_ms()) {
        logmsg("service-run: the guest did not take a connection within "
               "%d s", SERVICE_FORWARD_OPEN_MS / 1000);
        take_out(forward, client);
        fail_client(forward, client, SERVICE_RELAY_FAILED);
    }
    set_timer(forward);
}

/* client is in no list any more; the VM took its connection as guest. */
static void join(struct service_forward *forward, struct client *client,
                 int guest)
{
    int peer_gone = client->internal &&
                    service_mesh_answer_ok(client->fd) != 0;
    unsigned sides = SERVICE_RELAY_SERVER_FRAMED |
                     (client->internal ? SERVICE_RELAY_CLIENT : 0);
    if (!peer_gone &&
        service_relay_open(forward->relay, client->fd, guest, sides,
                           client->meter, incoming_ended, forward) == 0) {
        free(client);
        return;
    }
    if (!peer_gone)
        logmsg("service-run: cannot forward a connection: %s", strerror(errno));
    close(guest);
    if (!client->internal) {
        fail_client(forward, client, SERVICE_RELAY_FAILED);
        return;
    }
    close(client->fd); /* it has its answer already */
    service_relay_slot_give(client->meter);
    free(client);
    incoming_closed(forward);
}

static void dial_clients(struct service_forward *forward);

static void dialed(void *context, int fd)
{
    struct dial *dial = context;
    struct service_forward *forward = dial->forward;
    struct client *client = dial->client;
    free(dial);
    forward->dials--;
    if (client) {
        client->dial = NULL;
        take_out(forward, client);
        if (fd >= 0)
            join(forward, client, fd);
        else
            fail_client(forward, client, SERVICE_RELAY_FAILED);
    } else if (fd >= 0) {
        close(fd);
    }
    dial_clients(forward);
}

static void dial_clients(struct service_forward *forward)
{
    struct client *client = forward->clients;
    while (forward->vm && client &&
           forward->dials < SERVICE_FORWARD_OPENING_MAX) {
        if (!client->dial) {
            struct dial *dial = calloc(1, sizeof(*dial));
            if (!dial)
                return; /* its deadline answers it */
            *dial = (struct dial){ forward, client };
            client->dial = dial;
            forward->dials++;
            vz_vm_connect(forward->vm, SERVICE_PORT_INCOMING, dialed, dial);
        }
        client = client->next;
    }
}

/* Takes over fd, which was reported as opened and has a slot of meter. */
static void add_client(struct service_forward *forward, int fd, int internal,
                       struct service_relay_meter *meter)
{
    struct client *client = calloc(1, sizeof(*client));
    if (!client || !forward->vm) {
        free(client);
        answer(forward, fd, internal, SERVICE_RELAY_FAILED, RETRY_SOON_MS);
        service_relay_slot_give(meter);
        incoming_closed(forward);
        return;
    }
    *client = (struct client){ .fd = fd, .internal = internal, .meter = meter,
                               .deadline_ms = awake_ms() +
                                              SERVICE_FORWARD_OPEN_MS };
    struct client **last = &forward->clients;
    while (*last)
        last = &(*last)->next;
    *last = client;
    if (forward->clients == client)
        set_timer(forward);
    dial_clients(forward);
}

/* ---- Accepting ---- */

static void set_listening(struct service_forward *forward, int listening)
{
    listening = listening && !forward->paused;
    if (forward->listening == listening)
        return;
    forward->listening = listening;
    for (size_t i = 0; i < 2; i++) {
        dispatch_source_t source = forward->sockets[i].source;
        if (source && listening)
            dispatch_resume(source);
        else if (source)
            dispatch_suspend(source);
    }
}

void service_forward_listen(struct service_forward *forward,
                            enum service_listen listen)
{
    forward->listen = listen;
    set_listening(forward, listen != SERVICE_LISTEN_LEAVE);
}

static void end_pause(void *context)
{
    struct service_forward *forward = context;
    forward->paused = 0;
    service_forward_listen(forward, forward->listen);
}

/* The next connection of one backlog, or -1 when there is none now. */
static int accept_one(struct service_forward *forward, int listener)
{
    for (;;) {
        int fd = accept(listener, NULL, NULL);
        if (fd >= 0) {
            fcntl(fd, F_SETFD, FD_CLOEXEC);
            return fd;
        }
        if (errno == EINTR || errno == ECONNABORTED)
            continue;
        if (errno != EAGAIN && !forward->paused) {
            /* Out of descriptors, say. The connection stays in the backlog,
             * and the source would fire without an end. */
            logmsg("service-run: cannot accept a connection: %s",
                   strerror(errno));
            forward->paused = 1;
            set_listening(forward, 0);
            dispatch_after_f(dispatch_time(DISPATCH_TIME_NOW,
                                           ACCEPT_PAUSE_MS * NSEC_PER_MSEC),
                             dispatch_get_main_queue(), forward, end_pause);
        }
        return -1;
    }
}

static int has_room(const struct service_forward *forward)
{
    return forward->incoming + forward->outgoing +
           service_mesh_held(forward->mesh) < SERVICE_VM_CONNECTIONS;
}

static void accept_clients(struct forward_socket *socket)
{
    struct service_forward *forward = socket->forward;
    for (int count = 0; count < ACCEPT_AT_ONCE &&
                        forward->listen == SERVICE_LISTEN_ACCEPT; count++) {
        int fd = accept_one(forward, socket->fd);
        if (fd < 0)
            return;
        if (!has_room(forward) ||
            (!socket->internal &&
             service_relay_slot_take(&forward->address) != 0)) {
            answer(forward, fd, socket->internal, SERVICE_RELAY_BUSY,
                   RETRY_SOON_MS);
            continue;
        }
        forward->incoming++;
        report(forward, SERVICE_EVENT_CONNECTION_OPENED);
        if (socket->internal)
            service_mesh_incoming(forward->mesh, fd);
        else
            add_client(forward, fd, 0, &forward->address);
    }
}

int service_forward_waiting(const struct service_sockets *sockets)
{
    /* poll ignores a descriptor of -1. */
    struct pollfd fds[2] = { { .fd = sockets->listen, .events = POLLIN },
                             { .fd = sockets->mesh, .events = POLLIN } };
    return poll(fds, 2, 0) > 0;
}

static void socket_event(void *context)
{
    struct forward_socket *socket = context;
    struct service_forward *forward = socket->forward;
    if (forward->listen == SERVICE_LISTEN_ACCEPT) {
        accept_clients(socket);
    } else if (forward->listen == SERVICE_LISTEN_WATCH) {
        struct service_sockets both = { .listen = forward->sockets[0].fd,
                                        .mesh = forward->sockets[1].fd };
        if (!service_forward_waiting(&both))
            return; /* it has gone again */
        /* Until the next service_forward_listen: it stays in the backlog. */
        set_listening(forward, 0);
        report(forward, SERVICE_EVENT_CONNECTION_WAITING);
    }
}

void service_forward_fail_waiting(struct service_forward *forward,
                                  enum service_result result,
                                  uint64_t retry_after_ms)
{
    enum service_relay_reason reason = result == SERVICE_RESULT_REFUSED
        ? SERVICE_RELAY_REFUSED : SERVICE_RELAY_FAILED;
    for (size_t i = 0; i < 2; i++) {
        struct forward_socket *socket = &forward->sockets[i];
        for (int count = 0; socket->fd >= 0 && count < ACCEPT_AT_ONCE;
             count++) {
            int fd = accept_one(forward, socket->fd);
            if (fd < 0)
                break;
            answer(forward, fd, socket->internal, reason, retry_after_ms);
        }
    }
}

/* ---- Other services ---- */

static void mesh_target_wait(void *context, int waiting)
{
    report(context, waiting ? SERVICE_EVENT_TARGET_WAIT_BEGIN
                            : SERVICE_EVENT_TARGET_WAIT_END);
}

static void mesh_outgoing(void *context, int guest, int target,
                          struct service_relay_meter *meter)
{
    struct service_forward *forward = context;
    if (service_relay_open(forward->relay, guest, target,
                           SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_SERVER,
                           meter, outgoing_ended, forward) == 0) {
        forward->outgoing++;
        return;
    }
    logmsg("service-run: cannot forward a connection to another service: %s",
           strerror(errno));
    close(guest);
    close(target);
    service_relay_slot_give(meter);
}

static void mesh_incoming(void *context, int fd,
                          struct service_relay_meter *meter)
{
    struct service_forward *forward = context;
    if (fd < 0)
        incoming_closed(forward);
    else
        add_client(forward, fd, 1, meter);
}

/* ---- A VM ---- */

void service_forward_begin(struct service_forward *forward, vz_vm *vm)
{
    forward->vm = vm;
}

void service_forward_from_guest(struct service_forward *forward, int fd)
{
    if (forward->vm)
        service_mesh_outgoing(forward->mesh, fd,
                              forward->incoming + forward->outgoing);
    else
        close(fd);
}

const struct service_list *service_forward_connects(
    const struct service_forward *forward)
{
    return service_mesh_connects(forward->mesh);
}

void service_forward_refused(struct service_forward *forward, size_t target,
                             unsigned count, enum service_relay_reason reason)
{
    service_mesh_refused(forward->mesh, target, count, reason);
}

void service_forward_end(struct service_forward *forward, int abort)
{
    forward->vm = NULL;
    if (abort)
        service_relay_cancel_all(forward->relay);
    else
        service_relay_finish_all(forward->relay);
    while (forward->clients) {
        struct client *client = forward->clients;
        take_out(forward, client);
        fail_client(forward, client, SERVICE_RELAY_FAILED);
    }
    struct service_mesh_cancelled cancelled =
        service_mesh_cancel_all(forward->mesh);
    while (cancelled.target_waits-- > 0)
        report(forward, SERVICE_EVENT_TARGET_WAIT_END);
    while (cancelled.incoming-- > 0)
        incoming_closed(forward);
}

/* ---- All of it ---- */

unsigned service_forward_open(const struct service_forward *forward)
{
    return forward->incoming + forward->outgoing;
}

int service_forward_observe(struct service_forward *forward, cJSON *reply)
{
    uint64_t last = atomic_load(&forward->address.last_activity_ms);
    uint64_t internal = service_mesh_incoming_activity(forward->mesh);
    if (internal > last)
        last = internal;
    /* The meters have CLOCK_MONOTONIC. */
    uint64_t ago = clock_gettime_nsec_np(CLOCK_MONOTONIC) / NSEC_PER_MSEC -
                   last;
    uint64_t now = clock_gettime_nsec_np(CLOCK_REALTIME) / NSEC_PER_MSEC;
    if (!cJSON_AddNumberToObject(reply, "openConnections",
                                 forward->incoming) ||
        !(last ? cJSON_AddNumberToObject(reply, "lastActivityMs",
                                         (double)(now - ago))
               : cJSON_AddNullToObject(reply, "lastActivityMs")))
        return -1;
    return service_mesh_observe(forward->mesh, reply);
}

static int open_socket(struct service_forward *forward, size_t index, int fd,
                       int internal)
{
    struct forward_socket *socket = &forward->sockets[index];
    *socket = (struct forward_socket){ forward, fd, internal, NULL };
    if (fd < 0)
        return 0;
    socket->source = dispatch_source_create(DISPATCH_SOURCE_TYPE_READ,
                                            (uintptr_t)fd, 0,
                                            dispatch_get_main_queue());
    if (!socket->source)
        return -1;
    dispatch_set_context(socket->source, socket);
    dispatch_source_set_event_handler_f(socket->source, socket_event);
    return 0;
}

int service_forward_create(const struct service_definition *definition,
                           const struct service_sockets *sockets,
                           const struct service_forward_events *events,
                           struct service_forward **out)
{
    /* Nothing is undone after a failure: the process ends then. */
    struct service_forward *forward = calloc(1, sizeof(*forward));
    char reason[SERVICE_REASON_CAP];
    *out = NULL;
    if (!forward)
        return -1;
    forward->events = *events;
    forward->protocol = definition->protocol == SERVICE_PROTOCOL_HTTP
        ? SERVICE_RELAY_HTTP : SERVICE_RELAY_TCP;
    forward->address.limit = SERVICE_VM_CONNECTIONS;
    forward->timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
                                            dispatch_get_main_queue());
    if (!forward->timer || open_socket(forward, 0, sockets->listen, 0) != 0 ||
        open_socket(forward, 1, sockets->mesh, 1) != 0) {
        errno = ENOMEM;
        return -1;
    }
    dispatch_set_context(forward->timer, forward);
    dispatch_source_set_event_handler_f(forward->timer, clients_due);
    set_timer(forward);
    dispatch_resume(forward->timer);
    if (service_relay_create(
            dispatch_get_main_queue(),
            &(struct service_relay_limits)SERVICE_RELAY_LIMITS_DEFAULT,
            &forward->relay) != 0 ||
        service_mesh_create(
            definition->name, &definition->connects, dispatch_get_main_queue(),
            &(struct service_mesh_events){ mesh_target_wait, mesh_outgoing,
                                           mesh_incoming, forward },
            &(struct service_mesh_limits)SERVICE_MESH_LIMITS_DEFAULT,
            &forward->mesh) != 0)
        return -1;
    service_mesh_hide(forward->mesh, &definition->secrets);
    /* What the version before left on the data disk can come up here too. */
    if (service_replacement_read(definition->name, &forward->replaced,
                                 reason) == 1)
        service_mesh_hide(forward->mesh, &forward->replaced.previous.secrets);
    *out = forward;
    return 0;
}
