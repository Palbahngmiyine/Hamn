#include "service/mesh.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include "core/log.h"
#include "core/profile.h"
#include "service/launchd.h"
#include "service/redact.h"

#define EVENTS_PER_TURN 64
#define LOG_PAUSE_MS 10000

static const char ANSWER_OK[] = "{\"ok\":true}\n";
/* The names of design.md 7.2.1. */
static const char *const REASONS[] = {
    [SERVICE_RELAY_NOT_ALLOWED] = "notAllowed",
    [SERVICE_RELAY_STOPPED] = "stopped",
    [SERVICE_RELAY_REFUSED] = "refused",
    [SERVICE_RELAY_FAILED] = "failed",
    [SERVICE_RELAY_BUSY] = "busy",
};
#define REASON_COUNT (sizeof(REASONS) / sizeof(REASONS[0]))

/* Keeps a peer that asks again and again from filling the log. */
struct log_gate {
    uint64_t open_at;
    uint64_t left_out;
};

struct target {
    const char *name; /* in mesh->connects */
    char path[sizeof(((struct sockaddr_un *)0)->sun_path)];
    struct service_relay_meter meter;
    uint64_t total;
    uint64_t failed;
    const char *last_failure; /* NULL: none */
    struct log_gate log;
};

/* A service that connected to this one. Kept, because the relay counts in
 * its meter; there are no more of them than services on this Mac. */
struct sender {
    struct sender *next;
    char name[PROFILE_NAME_CAP];
    struct service_relay_meter meter;
};

enum step {
    STEP_LINE,   /* its first line is not complete */
    STEP_ANSWER, /* outgoing: the target has not answered */
    STEP_DONE,   /* the outcome waits for the owner's queue */
};

struct connection {
    struct connection *next, *previous; /* live; a dead one uses only next */
    struct connection *next_news;
    int in_news;
    int outgoing;
    enum step step;
    int asker;               /* the guest, or the peer on mesh.sock */
    int answerer;            /* outgoing: the target; otherwise -1 */
    struct target *target;   /* outgoing, once it is known */
    struct service_relay_meter *slot; /* taken, of the target or the sender */
    char line[SERVICE_MESH_LINE_MAX]; /* of the one that has to speak now */
    size_t length;
    uint64_t deadline;
    int wait_due;            /* target_wait(1) is to be reported */
    int wait_told;
    int served;              /* DONE: both ends are there */
    const char *problem;     /* DONE: what to log, or NULL */
    enum service_relay_reason reason;
    char name[PROFILE_NAME_CAP]; /* of the other service, once it is known */
    int dead;
};

struct service_mesh {
    char name[PROFILE_NAME_CAP];
    struct service_list connects;
    const struct service_map *secrets[2]; /* of the owner */
    size_t secret_maps;
    struct target *targets; /* one for each of connects */
    unsigned *open;         /* the same, for service_mesh_decide */
    dispatch_queue_t queue;
    struct service_mesh_events events;
    struct service_mesh_limits limits;
    int kqueue_fd;
    pthread_t thread;

    /* Guards what follows and every connection. Held for system calls that do
     * not wait, never for a file or a callback. */
    pthread_mutex_t lock;
    struct connection *live;
    /* Only the thread frees them: an event it holds may point to one. */
    struct connection *dead;
    struct connection *news, *last_news;
    int news_scheduled;
    unsigned held; /* descriptors of the guest */
    unsigned unborn; /* incoming ones for which there was no memory */
    int stopping;
    struct sender *senders;

    /* The owner's queue only. */
    unsigned waits_told;
    unsigned incoming_due;
    struct log_gate refused_log;
};

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

/* ---- Lines ---- */

/* Whether line is before, a service name and after; copies the name. */
static int take_name(const char *line, size_t length, const char *before,
                     char name[PROFILE_NAME_CAP])
{
    static const char after[] = "\"}";
    const size_t before_length = strlen(before);
    const size_t after_length = sizeof(after) - 1;
    if (length <= before_length + after_length ||
        length - before_length - after_length >= PROFILE_NAME_CAP ||
        memcmp(line, before, before_length) != 0 ||
        memcmp(line + length - after_length, after, after_length) != 0)
        return 0;
    size_t name_length = length - before_length - after_length;
    memcpy(name, line + before_length, name_length);
    name[name_length] = '\0';
    /* A NUL inside would hide what follows it. */
    if (strlen(name) == name_length && profile_name_valid(name))
        return 1;
    name[0] = '\0';
    return 0;
}

static int take_request(const char *line, size_t length,
                        char name[PROFILE_NAME_CAP])
{
    return take_name(line, length, "{\"connect\":\"", name);
}

int service_mesh_decide(const char *line, size_t length,
                        const struct service_list *connects,
                        const unsigned *open,
                        enum service_relay_reason *reason)
{
    char name[PROFILE_NAME_CAP];
    *reason = SERVICE_RELAY_NOT_ALLOWED;
    if (!take_request(line, length, name))
        return -1;
    for (size_t i = 0; i < connects->count; i++) {
        if (strcmp(connects->items[i], name) != 0)
            continue;
        if (open[i] < SERVICE_MESH_TARGET_CONNECTIONS)
            return (int)i;
        *reason = SERVICE_RELAY_BUSY;
        return -1;
    }
    return -1;
}

static int print_refusal(char *text, size_t size,
                         enum service_relay_reason reason)
{
    return snprintf(text, size, "{\"ok\":false,\"reason\":\"%s\"}\n",
                    REASONS[reason]);
}

/* 1 for success, 0 with *reason for a refusal, -1 for anything else. */
static int take_answer(const char *line, size_t length,
                       enum service_relay_reason *reason)
{
    if (length == sizeof(ANSWER_OK) - 2 && memcmp(line, ANSWER_OK, length) == 0)
        return 1;
    for (size_t i = 0; i < REASON_COUNT; i++) {
        char text[64];
        int size = print_refusal(text, sizeof(text),
                                 (enum service_relay_reason)i);
        if (length == (size_t)size - 1 && memcmp(line, text, length) == 0) {
            *reason = (enum service_relay_reason)i;
            return 0;
        }
    }
    return -1;
}

/* Reads up to the newline and not one byte further, because the bytes after it
 * are the application's. Returns 1 for a whole line, 0 when more is to come,
 * -1 for the end of input, a line that is too long, or an error. */
static int read_line(struct connection *c, int fd)
{
    for (;;) {
        char byte;
        ssize_t count = read(fd, &byte, 1);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0 && errno == EAGAIN)
            return 0;
        if (count <= 0)
            return -1;
        if (byte == '\n')
            return 1;
        if (c->length == sizeof(c->line)) {
            errno = EMSGSIZE;
            return -1;
        }
        c->line[c->length++] = byte;
    }
}

/* A line always fits the empty buffer of a socket that nobody wrote to. */
static int write_line(int fd, const char *line, size_t length)
{
    ssize_t count;
    do
        count = write(fd, line, length);
    while (count < 0 && errno == EINTR);
    return count == (ssize_t)length ? 0 : -1;
}

/* The peer still gets it after the close. Whether it does or not, it learns
 * from the close that there is no connection. */
static void refuse(int fd, enum service_relay_reason reason)
{
    char text[64];
    int length = print_refusal(text, sizeof(text), reason);
    (void)write_line(fd, text, (size_t)length);
}

int service_mesh_answer_ok(int fd)
{
    return write_line(fd, ANSWER_OK, sizeof(ANSWER_OK) - 1);
}

/* Fails for a socket that is already shut down both ways, to which a write
 * would otherwise end the process. */
static int prepare_socket(int fd)
{
    int one = 1;
    int flags = fcntl(fd, F_GETFL);
    return flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0 &&
           fcntl(fd, F_SETFD, FD_CLOEXEC) == 0 &&
           setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) == 0
               ? 0 : -1;
}

/* ---- Connections, with the lock ---- */

static int filter_change(struct service_mesh *mesh, int fd, uint16_t flags,
                         struct connection *c)
{
    struct kevent change;
    EV_SET(&change, (uintptr_t)fd, EVFILT_READ, flags, 0, 0, c);
    return kevent(mesh->kqueue_fd, &change, 1, NULL, 0, NULL);
}

static void wake(struct service_mesh *mesh)
{
    struct kevent change;
    EV_SET(&change, 1, EVFILT_USER, 0, NOTE_TRIGGER, 0, NULL);
    kevent(mesh->kqueue_fd, &change, 1, NULL, 0, NULL);
}

static void deliver_news(void *context);

static void schedule_news(struct service_mesh *mesh)
{
    if (mesh->news_scheduled)
        return;
    mesh->news_scheduled = 1;
    dispatch_async_f(mesh->queue, mesh, deliver_news);
}

static void add_news(struct service_mesh *mesh, struct connection *c)
{
    if (!c->in_news) {
        c->in_news = 1;
        c->next_news = NULL;
        if (mesh->last_news)
            mesh->last_news->next_news = c;
        else
            mesh->news = c;
        mesh->last_news = c;
    }
    schedule_news(mesh);
}

/* Closing a descriptor also removes its filter. */
static void close_ends(struct service_mesh *mesh, struct connection *c)
{
    if (c->asker >= 0) {
        close(c->asker);
        if (c->outgoing)
            mesh->held--;
    }
    if (c->answerer >= 0)
        close(c->answerer);
    c->asker = c->answerer = -1;
}

/* Gives back what a connection has taken that the owner does not get. */
static void release(struct service_mesh *mesh, struct connection *c)
{
    close_ends(mesh, c);
    if (c->slot)
        service_relay_slot_give(c->slot);
    c->slot = NULL;
}

static void bury(struct service_mesh *mesh, struct connection *c)
{
    c->dead = 1;
    if (c->previous)
        c->previous->next = c->next;
    else
        mesh->live = c->next;
    if (c->next)
        c->next->previous = c->previous;
    c->next = mesh->dead;
    mesh->dead = c;
}

static void done(struct service_mesh *mesh, struct connection *c, int served)
{
    c->step = STEP_DONE;
    c->deadline = 0;
    c->served = served;
    add_news(mesh, c);
}

/* The one that asked is gone, or broke the protocol after its line. */
static void give_up(struct service_mesh *mesh, struct connection *c)
{
    c->problem = NULL;
    release(mesh, c);
    done(mesh, c, 0);
}

static void fail(struct service_mesh *mesh, struct connection *c,
                 enum service_relay_reason reason, const char *problem)
{
    if (c->target) {
        c->target->failed++;
        c->target->last_failure = REASONS[reason];
    }
    c->reason = reason;
    c->problem = problem;
    refuse(c->asker, reason);
    release(mesh, c);
    done(mesh, c, 0);
}

/* A stream connection to a Unix socket is there or refused at once: connect
 * does not wait on macOS, not even for launchd. */
static int connect_target(const struct target *target)
{
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    memcpy(address.sun_path, target->path, sizeof(address.sun_path));
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;
    if (prepare_socket(fd) == 0 &&
        connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0)
        return fd;
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

static int has_secret(const struct service_mesh *mesh, const char *name)
{
    char marks[PROFILE_NAME_CAP] = { 0 };
    service_redact_mark(name, strlen(name), mesh->secrets, mesh->secret_maps,
                        marks);
    return memchr(marks, 1, sizeof(marks)) != NULL;
}

static void take_guest_line(struct service_mesh *mesh, struct connection *c)
{
    enum service_relay_reason reason;
    for (size_t i = 0; i < mesh->connects.count; i++)
        mesh->open[i] = atomic_load(&mesh->targets[i].meter.used);
    int index = service_mesh_decide(c->line, c->length, &mesh->connects,
                                    mesh->open, &reason);
    if (!take_request(c->line, c->length, c->name)) {
        fail(mesh, c, reason, "the request is malformed");
        return;
    }
    for (size_t i = 0; i < mesh->connects.count && !c->target; i++)
        if (strcmp(mesh->targets[i].name, c->name) == 0)
            c->target = &mesh->targets[i];
    if (c->target)
        c->target->total++;
    else if (has_secret(mesh, c->name))
        c->name[0] = '\0';
    if (index < 0) {
        fail(mesh, c, reason, c->target
                 ? "too many connections to it are open"
                 : "it is not in this service's connects");
        return;
    }
    struct target *target = c->target;
    service_relay_slot_take(&target->meter); /* nobody else takes them */
    c->slot = &target->meter;

    char text[PROFILE_NAME_CAP + 16];
    int length = snprintf(text, sizeof(text), "{\"from\":\"%s\"}\n",
                          mesh->name);
    c->answerer = connect_target(target);
    if (c->answerer < 0) {
        if (errno == ENOENT || errno == ECONNREFUSED)
            fail(mesh, c, SERVICE_RELAY_STOPPED, "it is stopped");
        else
            fail(mesh, c, SERVICE_RELAY_FAILED, "its socket cannot be used");
        return;
    }
    if (write_line(c->answerer, text, (size_t)length) != 0 ||
        filter_change(mesh, c->answerer, EV_ADD, c) != 0) {
        fail(mesh, c, SERVICE_RELAY_FAILED, "it cannot be asked");
        return;
    }
    c->step = STEP_ANSWER;
    c->length = 0;
    c->deadline = awake_ms() + mesh->limits.answer_ms;
    c->wait_due = 1;
    add_news(mesh, c);
}

static void take_target_line(struct service_mesh *mesh, struct connection *c)
{
    enum service_relay_reason reason;
    int answer = take_answer(c->line, c->length, &reason);
    if (answer < 0) {
        fail(mesh, c, SERVICE_RELAY_FAILED, "its answer is malformed");
    } else if (answer == 0) {
        fail(mesh, c, reason, "it answered so");
    } else {
        /* It may speak first. The guest is still watched: it is told on the
         * owner's queue, right before the relay reads it. */
        filter_change(mesh, c->answerer, EV_DELETE, NULL);
        done(mesh, c, 1);
    }
}

/* Whether sender's definition connects to this service: 1, 0, or -1 when that
 * cannot be found out. Reads a file, so the lock is not held. */
static int sender_connects(const struct service_mesh *mesh, const char *sender)
{
    struct service_definition definition;
    char reason[SERVICE_REASON_CAP];
    int found = 0;
    if (service_definition_read(sender, &definition, NULL, reason) != 0) {
        found = errno == ENOENT || errno == EINVAL ? 0 : -1;
    } else {
        for (size_t i = 0; i < definition.connects.count; i++)
            found |= strcmp(definition.connects.items[i], mesh->name) == 0;
    }
    service_definition_free(&definition);
    return found;
}

static struct sender *find_sender(struct service_mesh *mesh, const char *name)
{
    struct sender *sender = mesh->senders;
    while (sender && strcmp(sender->name, name) != 0)
        sender = sender->next;
    if (sender || !(sender = calloc(1, sizeof(*sender))))
        return sender;
    snprintf(sender->name, sizeof(sender->name), "%s", name);
    sender->meter.limit = SERVICE_VM_CONNECTIONS;
    sender->next = mesh->senders;
    mesh->senders = sender;
    return sender;
}

static void take_peer_line(struct service_mesh *mesh, struct connection *c)
{
    char name[PROFILE_NAME_CAP];
    if (!take_name(c->line, c->length, "{\"from\":\"", name)) {
        fail(mesh, c, SERVICE_RELAY_NOT_ALLOWED, "the request is malformed");
        return;
    }
    filter_change(mesh, c->asker, EV_DELETE, NULL);
    pthread_mutex_unlock(&mesh->lock);
    int allowed = sender_connects(mesh, name);
    pthread_mutex_lock(&mesh->lock);
    if (c->dead)
        return; /* cancelled meanwhile; still not freed */
    memcpy(c->name, name, sizeof(name));
    struct sender *sender = allowed > 0 ? find_sender(mesh, name) : NULL;
    if (allowed == 0) {
        fail(mesh, c, SERVICE_RELAY_NOT_ALLOWED,
             "its definition does not connect to this service");
    } else if (!sender) {
        fail(mesh, c, SERVICE_RELAY_FAILED, "it cannot be looked up");
    } else if (service_relay_slot_take(&sender->meter) != 0) {
        fail(mesh, c, SERVICE_RELAY_BUSY, "it has too many connections");
    } else {
        c->slot = &sender->meter;
        done(mesh, c, 1);
    }
}

/* ---- The thread ---- */

static void handle_event(struct service_mesh *mesh, const struct kevent *event)
{
    struct connection *c = event->udata;
    int fd = (int)event->ident;
    if (event->filter != EVFILT_READ || c->dead ||
        (fd != c->asker && fd != c->answerer))
        return; /* over since the event was taken */
    if (c->step == STEP_LINE) {
        int line = read_line(c, fd);
        if (line < 0 && c->length > 0)
            fail(mesh, c, SERVICE_RELAY_NOT_ALLOWED, "the request is malformed");
        else if (line < 0)
            give_up(mesh, c);
        else if (line > 0 && c->outgoing)
            take_guest_line(mesh, c);
        else if (line > 0)
            take_peer_line(mesh, c);
    } else if (fd == c->asker && c->outgoing) {
        char byte;
        ssize_t count = read(fd, &byte, 1);
        if (count >= 0 || (errno != EAGAIN && errno != EINTR))
            give_up(mesh, c);
    } else if (c->step == STEP_ANSWER) {
        int line = read_line(c, fd);
        if (line < 0)
            fail(mesh, c, SERVICE_RELAY_FAILED,
                 c->length == sizeof(c->line) ? "its answer is malformed"
                                              : "it ended before it answered");
        else if (line > 0)
            take_target_line(mesh, c);
    }
}

static void run_timers(struct service_mesh *mesh)
{
    uint64_t now = awake_ms();
    struct connection *next;
    for (struct connection *c = mesh->live; c; c = next) {
        next = c->next;
        if (!c->deadline || now < c->deadline)
            continue;
        if (c->step == STEP_LINE)
            fail(mesh, c, SERVICE_RELAY_NOT_ALLOWED, "it sent no request");
        else
            fail(mesh, c, SERVICE_RELAY_FAILED, "it did not answer in time");
    }
}

static void reap(struct service_mesh *mesh)
{
    while (mesh->dead) {
        struct connection *c = mesh->dead;
        mesh->dead = c->next;
        free(c);
    }
}

static void *mesh_main(void *argument)
{
    struct service_mesh *mesh = argument;
    struct kevent events[EVENTS_PER_TURN];
    pthread_setname_np("hamn-service-mesh");
    pthread_mutex_lock(&mesh->lock);
    while (!mesh->stopping) {
        uint64_t earliest = 0;
        for (struct connection *c = mesh->live; c; c = c->next)
            if (c->deadline && (!earliest || c->deadline < earliest))
                earliest = c->deadline;
        uint64_t now = awake_ms();
        uint64_t left = earliest > now ? earliest - now : 0;
        struct timespec wait = {
            .tv_sec = (time_t)(left / 1000),
            .tv_nsec = (long)(left % 1000) * 1000000,
        };
        pthread_mutex_unlock(&mesh->lock);
        /* Without a change list only a signal makes this fail. */
        int count = kevent(mesh->kqueue_fd, NULL, 0, events, EVENTS_PER_TURN,
                           earliest ? &wait : NULL);
        pthread_mutex_lock(&mesh->lock);
        for (int i = 0; i < count; i++)
            handle_event(mesh, &events[i]);
        run_timers(mesh);
        reap(mesh);
    }
    pthread_mutex_unlock(&mesh->lock);
    return NULL;
}

/* ---- The owner's queue ---- */

/* Whether count problems may be logged now, with what to add in more. */
static int pass_gate(struct log_gate *gate, unsigned count, char more[64])
{
    uint64_t now = awake_ms();
    more[0] = '\0';
    if (now < gate->open_at) {
        gate->left_out += count;
        return 0;
    }
    if (gate->left_out)
        snprintf(more, 64, " (and %llu more not logged)",
                 (unsigned long long)gate->left_out);
    gate->left_out = 0;
    gate->open_at = now + LOG_PAUSE_MS;
    return 1;
}

static void log_problem(struct service_mesh *mesh, const struct connection *c)
{
    char more[64];
    if (!pass_gate(c->target ? &c->target->log : &mesh->refused_log, 1, more))
        return;
    logmsg("%s: a connection %s %s was refused: %s: %s%s", mesh->name,
           c->outgoing ? "to" : "from",
           c->name[0] ? c->name : "an unnamed service", REASONS[c->reason],
           c->problem, more);
}

/* What one connection has to report now. The callbacks run without the lock and
 * may cancel everything, so c is not touched after one: it is forgotten before
 * or, when there is more to report, among the news again, from where a cancel
 * takes it. */
static void deliver_one(struct service_mesh *mesh, struct connection *c)
{
    const struct service_mesh_events *events = &mesh->events;
    if (c->step != STEP_DONE) {
        int begins = c->wait_due;
        c->wait_due = 0;
        c->wait_told |= begins;
        mesh->waits_told += (unsigned)begins;
        pthread_mutex_unlock(&mesh->lock);
        if (begins)
            events->target_wait(events->context, 1);
        pthread_mutex_lock(&mesh->lock);
        return;
    }
    if (c->wait_told) {
        c->wait_told = 0;
        mesh->waits_told--;
        add_news(mesh, c);
        pthread_mutex_unlock(&mesh->lock);
        events->target_wait(events->context, 0);
        pthread_mutex_lock(&mesh->lock);
        return;
    }
    if (c->served && c->outgoing) {
        filter_change(mesh, c->asker, EV_DELETE, NULL);
        if (service_mesh_answer_ok(c->asker) != 0) {
            release(mesh, c);
            c->served = 0;
        }
    }
    struct connection last = *c;
    if (c->served && c->outgoing)
        mesh->held--;
    bury(mesh, c);
    mesh->incoming_due -= !last.outgoing;
    pthread_mutex_unlock(&mesh->lock);
    if (last.problem)
        log_problem(mesh, &last);
    if (!last.outgoing)
        events->incoming(events->context, last.asker, last.slot);
    else if (last.served)
        events->outgoing(events->context, last.asker, last.answerer,
                         last.slot);
    pthread_mutex_lock(&mesh->lock);
}

static void deliver_news(void *context)
{
    struct service_mesh *mesh = context;
    pthread_mutex_lock(&mesh->lock);
    mesh->news_scheduled = 0;
    while (mesh->news) {
        struct connection *c = mesh->news;
        mesh->news = c->next_news;
        if (!mesh->news)
            mesh->last_news = NULL;
        c->in_news = 0;
        deliver_one(mesh, c);
    }
    while (mesh->unborn) {
        mesh->unborn--;
        mesh->incoming_due--;
        pthread_mutex_unlock(&mesh->lock);
        mesh->events.incoming(mesh->events.context, -1, NULL);
        pthread_mutex_lock(&mesh->lock);
    }
    pthread_mutex_unlock(&mesh->lock);
}

static void adopt(struct service_mesh *mesh, int fd, int outgoing)
{
    struct connection *c = calloc(1, sizeof(*c));
    int usable = prepare_socket(fd) == 0;
    pthread_mutex_lock(&mesh->lock);
    if (!c || !usable || filter_change(mesh, fd, EV_ADD, c) != 0) {
        if (usable)
            refuse(fd, SERVICE_RELAY_FAILED);
        close(fd);
        free(c);
        if (!outgoing) {
            mesh->unborn++;
            schedule_news(mesh);
        }
        pthread_mutex_unlock(&mesh->lock);
        return;
    }
    c->outgoing = outgoing;
    c->asker = fd;
    c->answerer = -1;
    c->deadline = awake_ms() + mesh->limits.line_ms;
    c->next = mesh->live;
    if (c->next)
        c->next->previous = c;
    mesh->live = c;
    mesh->held += (unsigned)outgoing;
    pthread_mutex_unlock(&mesh->lock);
    wake(mesh); /* for the deadline */
}

void service_mesh_hide(struct service_mesh *mesh,
                       const struct service_map *secrets)
{
    assert(mesh->secret_maps < 2);
    mesh->secrets[mesh->secret_maps++] = secrets;
}

void service_mesh_outgoing(struct service_mesh *mesh, int fd, unsigned others)
{
    if (others + service_mesh_held(mesh) < SERVICE_VM_CONNECTIONS) {
        adopt(mesh, fd, 1);
        return;
    }
    /* Which target it wants is not known, and there is no time to ask. */
    if (prepare_socket(fd) == 0)
        refuse(fd, SERVICE_RELAY_BUSY);
    close(fd);
}

const struct service_list *service_mesh_connects(
    const struct service_mesh *mesh)
{
    return &mesh->connects;
}

void service_mesh_refused(struct service_mesh *mesh, size_t target,
                          unsigned count, enum service_relay_reason reason)
{
    struct target *to = &mesh->targets[target];
    char more[64];
    pthread_mutex_lock(&mesh->lock);
    to->total += count;
    to->failed += count;
    to->last_failure = REASONS[reason];
    pthread_mutex_unlock(&mesh->lock);
    if (pass_gate(&to->log, count, more))
        logmsg("%s: %u connection%s to %s %s refused in the VM: %s%s",
               mesh->name, count, count == 1 ? "" : "s", to->name,
               count == 1 ? "was" : "were", REASONS[reason], more);
}

unsigned service_mesh_held(struct service_mesh *mesh)
{
    pthread_mutex_lock(&mesh->lock);
    unsigned held = mesh->held;
    pthread_mutex_unlock(&mesh->lock);
    return held;
}

void service_mesh_incoming(struct service_mesh *mesh, int fd)
{
    mesh->incoming_due++;
    adopt(mesh, fd, 0);
}

struct service_mesh_cancelled service_mesh_cancel_all(struct service_mesh *mesh)
{
    struct service_mesh_cancelled cancelled = {
        .target_waits = mesh->waits_told,
        .incoming = mesh->incoming_due,
    };
    pthread_mutex_lock(&mesh->lock);
    while (mesh->live) {
        struct connection *c = mesh->live;
        release(mesh, c);
        bury(mesh, c);
    }
    mesh->news = mesh->last_news = NULL;
    mesh->unborn = 0;
    pthread_mutex_unlock(&mesh->lock);
    mesh->waits_told = mesh->incoming_due = 0;
    wake(mesh); /* to free them */
    return cancelled;
}

/* ---- What it tells ---- */

static uint64_t monotonic_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000;
}

/* Adds when, a time of the monotonic clock, as one since 1970. */
static int add_time(cJSON *object, const char *key, uint64_t when)
{
    struct timeval wall;
    if (when == 0)
        return cJSON_AddNullToObject(object, key) != NULL;
    uint64_t now = monotonic_ms();
    gettimeofday(&wall, NULL);
    int64_t time = (int64_t)wall.tv_sec * 1000 + wall.tv_usec / 1000 -
                   (now > when ? (int64_t)(now - when) : 0);
    return cJSON_AddNumberToObject(object, key, (double)time) != NULL;
}

static cJSON *add_entry(cJSON *list, const char *name, unsigned open)
{
    cJSON *entry = cJSON_CreateObject();
    if (entry && cJSON_AddItemToArray(list, entry) &&
        cJSON_AddStringToObject(entry, "name", name) &&
        cJSON_AddNumberToObject(entry, "open", open))
        return entry;
    return NULL; /* the caller deletes the list with what is in it */
}

static int add_senders(struct service_mesh *mesh, cJSON *list)
{
    for (struct sender *sender = mesh->senders; sender; sender = sender->next) {
        unsigned open = atomic_load(&sender->meter.used);
        if (open && !add_entry(list, sender->name, open))
            return -1;
    }
    return 0;
}

static int add_targets(struct service_mesh *mesh, cJSON *list)
{
    for (size_t i = 0; i < mesh->connects.count; i++) {
        const struct target *target = &mesh->targets[i];
        cJSON *entry = add_entry(list, target->name,
                                 atomic_load(&target->meter.used));
        if (!entry ||
            !cJSON_AddNumberToObject(entry, "total", (double)target->total) ||
            !cJSON_AddNumberToObject(entry, "failed", (double)target->failed) ||
            !add_time(entry, "lastActivityMs",
                      atomic_load(&target->meter.last_activity_ms)) ||
            !(target->last_failure
                  ? cJSON_AddStringToObject(entry, "lastFailure",
                                            target->last_failure)
                  : cJSON_AddNullToObject(entry, "lastFailure")))
            return -1;
    }
    return 0;
}

int service_mesh_observe(struct service_mesh *mesh, cJSON *reply)
{
    cJSON *from = cJSON_AddArrayToObject(reply, "from");
    cJSON *connects = cJSON_AddArrayToObject(reply, "connects");
    if (!from || !connects)
        return -1;
    pthread_mutex_lock(&mesh->lock);
    int result = add_senders(mesh, from) == 0 && add_targets(mesh, connects) == 0
                     ? 0 : -1;
    pthread_mutex_unlock(&mesh->lock);
    return result;
}

uint64_t service_mesh_incoming_activity(struct service_mesh *mesh)
{
    uint64_t latest = 0;
    pthread_mutex_lock(&mesh->lock);
    for (struct sender *sender = mesh->senders; sender; sender = sender->next) {
        uint64_t when = atomic_load(&sender->meter.last_activity_ms);
        latest = when > latest ? when : latest;
    }
    pthread_mutex_unlock(&mesh->lock);
    return latest;
}

/* ---- Its life ---- */

static void free_mesh(void *context)
{
    struct service_mesh *mesh = context;
    while (mesh->senders) {
        struct sender *sender = mesh->senders;
        mesh->senders = sender->next;
        free(sender);
    }
    reap(mesh);
    service_list_free(&mesh->connects);
    free(mesh->targets);
    free(mesh->open);
    if (mesh->kqueue_fd >= 0)
        close(mesh->kqueue_fd);
    pthread_mutex_destroy(&mesh->lock);
    if (mesh->queue)
        dispatch_release(mesh->queue);
    free(mesh);
}

static int copy_targets(struct service_mesh *mesh,
                        const struct service_list *connects)
{
    size_t count = connects->count;
    if (count == 0)
        return 0;
    mesh->connects.items = calloc(count, sizeof(*mesh->connects.items));
    mesh->targets = calloc(count, sizeof(*mesh->targets));
    mesh->open = calloc(count, sizeof(*mesh->open));
    if (!mesh->connects.items || !mesh->targets || !mesh->open)
        return -1;
    for (size_t i = 0; i < count; i++) {
        struct target *target = &mesh->targets[i];
        struct service_job job; /* knows where the socket is */
        if (!(mesh->connects.items[i] = strdup(connects->items[i])))
            return -1;
        mesh->connects.count++;
        if (service_job_init(&job, connects->items[i]) != 0)
            return -1;
        if (strlen(job.mesh) >= sizeof(target->path)) {
            errno = ENAMETOOLONG;
            return -1;
        }
        memcpy(target->path, job.mesh, strlen(job.mesh) + 1);
        target->name = mesh->connects.items[i];
        target->meter.limit = SERVICE_MESH_TARGET_CONNECTIONS;
    }
    return 0;
}

static int start_thread(struct service_mesh *mesh)
{
    struct kevent change;
    sigset_t all, old;
    mesh->kqueue_fd = kqueue();
    EV_SET(&change, 1, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0, NULL);
    if (mesh->kqueue_fd < 0 || fcntl(mesh->kqueue_fd, F_SETFD, FD_CLOEXEC) ||
        kevent(mesh->kqueue_fd, &change, 1, NULL, 0, NULL) != 0)
        return -1;
    /* Signals are the main thread's business. */
    sigfillset(&all);
    pthread_sigmask(SIG_SETMASK, &all, &old);
    int error = pthread_create(&mesh->thread, NULL, mesh_main, mesh);
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    errno = error;
    return error == 0 ? 0 : -1;
}

int service_mesh_create(const char *name, const struct service_list *connects,
                        dispatch_queue_t queue,
                        const struct service_mesh_events *events,
                        const struct service_mesh_limits *limits,
                        struct service_mesh **out)
{
    *out = NULL;
    struct service_mesh *mesh = calloc(1, sizeof(*mesh));
    if (!mesh)
        return -1;
    int error = pthread_mutex_init(&mesh->lock, NULL);
    if (error != 0) {
        free(mesh);
        errno = error;
        return -1;
    }
    snprintf(mesh->name, sizeof(mesh->name), "%s", name);
    mesh->kqueue_fd = -1;
    mesh->events = *events;
    mesh->limits = *limits;
    if (copy_targets(mesh, connects) != 0 || start_thread(mesh) != 0) {
        error = errno;
        free_mesh(mesh);
        errno = error;
        return -1;
    }
    dispatch_retain(queue);
    mesh->queue = queue;
    *out = mesh;
    return 0;
}

void service_mesh_destroy(struct service_mesh *mesh)
{
    if (!mesh)
        return;
    pthread_mutex_lock(&mesh->lock);
    mesh->stopping = 1;
    pthread_mutex_unlock(&mesh->lock);
    service_mesh_cancel_all(mesh);
    pthread_join(mesh->thread, NULL);
    /* After the news that are still scheduled, which then find none. */
    dispatch_async_f(mesh->queue, mesh, free_mesh);
}
