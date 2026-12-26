/*
 * hamn-init: the first process of a service VM (design 7.2).
 *
 * One thread runs one epoll loop. There are no helper processes, which a root
 * service could signal, and no locks. Nothing in the loop waits for a peer;
 * only disk mounts, the start of the service and its console block.
 *
 * Order: vsock and the packet filter first, then in parallel the network
 * address (DHCP) and the host's configuration; the service starts when both
 * are there. Decisions the protocol leaves open:
 *
 * - After "failed" init powers off at once.
 * - A malformed host line, or a second "config", before the service runs is
 *   "failed" with stage "config". Later it ends the service like "stop",
 *   because the control stream can no longer be trusted.
 * - "stop" or a closed control connection before the service runs powers off
 *   without a message: there is no exit to report.
 * - The service ends when its first process ends; what it left behind is
 *   killed. A service that a signal ended reports code 0 and the signal.
 * - From then on no new connection is taken. What the service had written
 *   still goes to the host before "exited", for at most INIT_END_MS.
 * - "refused" tells the number of connections to targets that did not reach the
 *   host, which counts all others itself: those over INIT_CONNECTIONS_MAX, and
 *   those for which the host could not be reached. One that waits because
 *   INIT_OPENING_MAX are opening is not refused, and one that the service gave
 *   up is nobody's failure.
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/random.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include "init/control.h"
#include "init/dhcp.h"
#include "init/filter.h"
#include "init/lines.h"
#include "init/link.h"
#include "init/mesh.h"
#include "init/message.h"
#include "init/netfiles.h"
#include "init/outcome.h"
#include "init/platform.h"
#include "init/ready.h"
#include "init/relay.h"
#include "init/rootfs.h"
#include "init/service.h"

#define NEVER INT64_MAX
#define PAUSE_MS 100        /* after the kernel ran out of resources */
/* Two per connection, and room for init's own. */
#define DESCRIPTORS_MAX (2 * INIT_CONNECTIONS_MAX + 256)

enum watch_kind {
    WATCH_CONTROL,
    WATCH_DHCP,
    WATCH_SIGNAL,
    WATCH_SERVICE_LISTENER,
    WATCH_TARGET_LISTENER,
    WATCH_OUTPUT,
    WATCH_LISTENING,
    WATCH_PROBE,
    WATCH_CONNECTION,
};

struct connection;

/* One descriptor in the epoll set. */
struct watch {
    enum watch_kind kind;
    int fd;
    int side;                  /* WATCH_CONNECTION: 0 or 1 */
    size_t target;             /* WATCH_TARGET_LISTENER */
    struct connection *owner;  /* WATCH_CONNECTION */
    int added;
    uint32_t events;
};

enum connection_step {
    STEP_OPENING,   /* side 1 is connecting */
    STEP_ASKED,     /* waiting for the host's answer on side 1 */
    STEP_RELAYING,
    STEP_CLOSED,    /* freed after the current batch of events */
};

/* Side 0 accepted the connection, side 1 was opened for it: the host is side 0
 * of an incoming connection and side 1 of an outgoing one. */
struct connection {
    struct watch side[2];
    enum connection_step step;
    int outgoing;              /* from the service to a target */
    size_t target;             /* when outgoing */
    struct line_reader answer; /* when outgoing */
    struct relay relay;
    struct connection *next, *previous; /* closed ones use only next */
};

enum phase {
    PHASE_BOOTING,  /* no service process yet */
    PHASE_RUNNING,
    PHASE_STOPPING, /* asked to end, grace period running */
    PHASE_ENDING,   /* its first process ended */
};

static struct {
    int epoll;
    enum phase phase;

    struct control_output control; /* its fd: -1 once the host is gone */
    int control_lost;
    struct watch control_watch;
    struct refusals refusals;
    int64_t refusals_said;     /* when the host was told last, or tried to be */
    int64_t refusals_due;      /* NEVER while there is nothing to tell */
    struct line_reader host_lines;

    struct host_message host;  /* the config; valid once configured */
    int configured;

    struct dhcp dhcp;
    struct watch dhcp_watch;
    struct dhcp_lease lease;   /* what the device has */
    int addressed;             /* the device has it now */
    int half_configured;       /* it, or its route, could not be set */
    int servers_unwritten;     /* resolv.conf does not have its servers */
    int64_t network_deadline;

    char cgroup[256];
    struct service_process service;
    int status;
    int killed;                /* init ended it after the grace period */
    int64_t stop_deadline;
    int reaped;                /* none of its processes is left */
    int64_t end_deadline;
    struct watch signal_watch;

    struct relay_flow output;
    struct watch output_watch;

    struct ready_watch listening;
    struct watch listening_watch;
    struct watch probe_watch;
    int probe_again;
    int64_t probe_at;          /* NEVER, or when a failed probe is repeated */

    struct watch service_listener;
    struct watch target_listeners[INIT_TARGETS_MAX];
    size_t connections;        /* in both directions */
    size_t opening;            /* outgoing ones in STEP_OPENING */
    struct connection *open;   /* all that are not closed */
    struct connection *closed;
    int64_t resume_at;         /* listeners are paused until then */

    char scratch[RELAY_SCRATCH];
} app;

static int64_t now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_BOOTTIME, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

/* Only fixed text and system errors: the log must never hold an env value. */
static void log_error(const char *what)
{
    fprintf(stderr, "hamn-init: %s: %s\n", what, strerror(errno));
}

/* ---- events ---- */

static int watch_set(struct watch *watch, uint32_t events)
{
    if (watch->added && watch->events == events)
        return 0;
    struct epoll_event event = { .events = events, .data.ptr = watch };
    if (epoll_ctl(app.epoll, watch->added ? EPOLL_CTL_MOD : EPOLL_CTL_ADD,
                  watch->fd, &event) != 0)
        return -1;
    watch->added = 1;
    watch->events = events;
    return 0;
}

static void watch_remove(struct watch *watch)
{
    if (watch->added)
        epoll_ctl(app.epoll, EPOLL_CTL_DEL, watch->fd, NULL);
    watch->added = 0;
}

static void watch_close(struct watch *watch)
{
    watch_remove(watch);
    if (watch->fd >= 0)
        close(watch->fd);
    watch->fd = -1;
}

/* ---- control connection ---- */

/* After every write: the rest goes out when the host has read. */
static void watch_control(void)
{
    if (app.control_watch.added &&
        watch_set(&app.control_watch,
                  EPOLLIN | (app.control.length ? EPOLLOUT : 0)) != 0)
        app.control_lost = 1;
}

static void send_line(const char *line, int length)
{
    if (app.control.fd < 0 || length < 0)
        return;
    if (control_say(&app.control, line, (size_t)length) != 0)
        app.control_lost = 1;
    watch_control();
}

/* Before power off: waits until END for the host to read what still waits. */
static void send_rest(int64_t end)
{
    while (app.control.fd >= 0 && control_flush(&app.control) == 0 &&
           app.control.length > 0) {
        struct pollfd wait = { .fd = app.control.fd, .events = POLLOUT };
        int64_t left = end - now_ms();
        if (left <= 0)
            return;
        (void)poll(&wait, 1, (int)left);
    }
}

static void say_refusals(int last)
{
    if (app.control.fd < 0)
        return;
    refusals_say(&app.refusals, &app.control, app.host.config.targets,
                 app.host.config.target_count, last);
    watch_control();
}

/* The host cannot know of a connection that did not reach it. */
static void count_refused(size_t target, enum refusal_reason reason)
{
    refusals_add(&app.refusals, target, reason);
    if (app.refusals_due == NEVER && app.control.fd >= 0)
        app.refusals_due = app.refusals_said + INIT_REFUSED_PAUSE_MS;
}

static void fail(enum failure_stage stage, const char *detail)
    __attribute__((noreturn));

static void fail(enum failure_stage stage, const char *detail)
{
    char line[INIT_GUEST_LINE_MAX + 2];
    fprintf(stderr, "hamn-init: %s\n", detail);
    send_line(line, message_failed(line, sizeof(line), stage, detail));
    send_rest(now_ms() + INIT_LAST_LINE_MS);
    platform_power_off(app.control.fd);
}

static void fail_errno(enum failure_stage stage, const char *what)
    __attribute__((noreturn));

static void fail_errno(enum failure_stage stage, const char *what)
{
    char detail[INIT_DETAIL_MAX + 1];
    snprintf(detail, sizeof(detail), "%s: %s", what, strerror(errno));
    fail(stage, detail);
}

static void begin_stop(void)
{
    if (app.phase == PHASE_BOOTING)
        platform_power_off(app.control.fd);
    if (app.phase != PHASE_RUNNING)
        return;
    app.phase = PHASE_STOPPING;
    app.stop_deadline = now_ms() + app.host.config.stop_grace_ms;
    app.killed = app.host.config.stop_signal == SIGKILL;
    kill(app.service.pid, app.host.config.stop_signal);
}

static void lose_control(void)
{
    watch_remove(&app.control_watch);
    close(app.control.fd);
    app.control.fd = app.control_watch.fd = -1;
    app.control_lost = 0;
    app.refusals_due = NEVER;
    begin_stop();
}

static void answer_ports(void)
{
    static const char *const tables[] = { "/proc/net/tcp", "/proc/net/tcp6" };
    struct port_set set = { 0 };
    char line[INIT_GUEST_LINE_MAX + 2];
    for (size_t i = 0; i < sizeof(tables) / sizeof(tables[0]); i++) {
        FILE *table = fopen(tables[i], "re");
        if (!table)
            continue;
        port_set_scan(&set, table);
        fclose(table);
    }
    send_line(line, message_listening(line, sizeof(line), set.ports, set.count));
}

static void set_time(int64_t time_ms)
{
    int64_t slept = time_ms - platform_clock_ms();
    if (platform_set_clock_ms(time_ms) != 0)
        log_error("set the clock");
    /* The lease kept running while the Mac slept, but no guest clock did. */
    dhcp_skip(&app.dhcp, slept);
}

/* ---- connections ---- */

static void close_abruptly(int fd)
{
    /* A reset tells the peer that data may be missing. vsock ignores this. */
    struct linger now = { .l_onoff = 1, .l_linger = 0 };
    (void)setsockopt(fd, SOL_SOCKET, SO_LINGER, &now, sizeof(now));
}

static void pause_listeners(void)
{
    app.resume_at = now_ms() + PAUSE_MS;
    watch_remove(&app.service_listener);
    for (size_t i = 0; i < app.host.config.target_count; i++)
        watch_remove(&app.target_listeners[i]);
}

static void resume_listeners(void)
{
    app.resume_at = NEVER;
    int failed = app.service_listener.fd >= 0 &&
                 watch_set(&app.service_listener, EPOLLIN) != 0;
    if (app.opening < INIT_OPENING_MAX)
        for (size_t i = 0; i < app.host.config.target_count; i++)
            failed |= app.target_listeners[i].fd >= 0 &&
                      watch_set(&app.target_listeners[i], EPOLLIN) != 0;
    if (failed)
        pause_listeners();
}

static void opening_ended(const struct connection *c)
{
    if (!c->outgoing || c->step != STEP_OPENING)
        return;
    app.opening--;
    if (app.resume_at == NEVER)
        resume_listeners();
}

static void connection_close(struct connection *c, int failed)
{
    if (c->step == STEP_CLOSED)
        return;
    opening_ended(c);
    c->step = STEP_CLOSED;
    for (int i = 0; i < 2; i++) {
        if (failed)
            close_abruptly(c->side[i].fd);
        watch_close(&c->side[i]);
    }
    relay_free(&c->relay);
    line_reader_free(&c->answer);
    app.connections--;
    if (c->previous)
        c->previous->next = c->next;
    else
        app.open = c->next;
    if (c->next)
        c->next->previous = c->previous;
    c->next = app.closed;
    app.closed = c;
}

static void free_closed_connections(void)
{
    while (app.closed) {
        struct connection *c = app.closed;
        app.closed = c->next;
        free(c);
    }
}

static void connection_relay(struct connection *c)
{
    enum relay_state state = relay_step(&c->relay, app.scratch);
    if (state != RELAY_OPEN) {
        connection_close(c, state == RELAY_FAILED);
        return;
    }
    for (int i = 0; i < 2; i++) {
        short events = relay_events(&c->relay, i == c->outgoing ? RELAY_HOST
                                                                : RELAY_LOCAL);
        uint32_t wanted = (events & POLLIN ? (uint32_t)EPOLLIN : 0) |
                          (events & POLLOUT ? (uint32_t)EPOLLOUT : 0);
        if (!wanted) {
            watch_remove(&c->side[i]); /* or EPOLLHUP repeats for ever */
        } else if (watch_set(&c->side[i], wanted) != 0) {
            connection_close(c, 1);
            return;
        }
    }
}

/* For an outgoing connection whose request the host did not get. */
static void connection_unasked(struct connection *c)
{
    if (c->outgoing && c->step == STEP_OPENING)
        count_refused(c->target, REFUSAL_FAILED);
    connection_close(c, 1);
}

static void connection_ask(struct connection *c)
{
    char line[INIT_CONNECT_LINE_MAX + 2];
    int length = message_connect(line, sizeof(line),
                                 app.host.config.targets[c->target].name);
    if (length < 0 || write(c->side[1].fd, line, (size_t)length) != length ||
        watch_set(&c->side[1], EPOLLIN) != 0) {
        connection_unasked(c);
        return;
    }
    opening_ended(c);
    c->step = STEP_ASKED;
}

static void connection_answered(struct connection *c)
{
    const char *line, *rest;
    size_t length;
    ssize_t n = read(c->side[1].fd, app.scratch, INIT_CONNECT_LINE_MAX);
    if (n < 0 && (errno == EAGAIN || errno == EINTR))
        return;
    if (n <= 0 || line_reader_feed(&c->answer, app.scratch, (size_t)n) != 0) {
        connection_close(c, 1);
        return;
    }
    int complete = line_reader_next(&c->answer, &line, &length);
    if (complete == 0)
        return;
    if (complete < 0 || connect_answer_parse(line, length) != CONNECT_OK) {
        connection_close(c, 1);
        return;
    }
    /* A target that speaks first may already have done so, in frames. */
    length = line_reader_rest(&c->answer, &rest);
    if (relay_feed(&c->relay, rest, length) != 0) {
        connection_close(c, 1);
        return;
    }
    line_reader_free(&c->answer);
    c->step = STEP_RELAYING;
    connection_relay(c);
}

static void connection_event(struct watch *watch, uint32_t events)
{
    struct connection *c = watch->owner;
    int error = 0;
    socklen_t size = sizeof(error);
    if (c->step == STEP_RELAYING) {
        connection_relay(c);
    } else if (watch->side == 0 && c->step != STEP_CLOSED) {
        if (events & (EPOLLERR | EPOLLHUP))
            connection_close(c, 1);
    } else if (c->step == STEP_OPENING) {
        if (getsockopt(watch->fd, SOL_SOCKET, SO_ERROR, &error, &size) != 0 ||
            error != 0) {
            connection_unasked(c);
        } else if (c->outgoing) {
            connection_ask(c);
        } else {
            c->step = STEP_RELAYING;
            connection_relay(c);
        }
    } else if (c->step == STEP_ASKED) {
        connection_answered(c);
    }
}

static int connect_service(void)
{
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons(app.host.config.port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd >= 0 && connect(fd, (struct sockaddr *)&address, sizeof(address)) &&
        errno != EINPROGRESS) {
        int error = errno;
        close(fd);
        errno = error;
        return -1;
    }
    return fd;
}

static void accept_connection(struct watch *listener)
{
    int outgoing = listener->kind == WATCH_TARGET_LISTENER;
    int fd = outgoing ? accept4(listener->fd, NULL, NULL,
                                SOCK_CLOEXEC | SOCK_NONBLOCK)
                      : platform_accept_service(listener->fd);
    if (fd < 0) {
        if (errno == EMFILE || errno == ENFILE || errno == ENOBUFS ||
            errno == ENOMEM)
            pause_listeners();
        return;
    }
    int other = -1;
    int room = app.connections < INIT_CONNECTIONS_MAX;
    struct connection *c = NULL;
    if (room && (c = calloc(1, sizeof(*c))) != NULL)
        other = outgoing ? platform_connect_host(INIT_CONNECT_PORT)
                         : connect_service();
    if (other < 0) {
        if (outgoing)
            count_refused(listener->target,
                          room ? REFUSAL_FAILED : REFUSAL_BUSY);
        close_abruptly(fd);
        close(fd);
        free(c);
        return;
    }
    app.connections++;
    c->outgoing = outgoing;
    if (outgoing && ++app.opening == INIT_OPENING_MAX)
        for (size_t i = 0; i < app.host.config.target_count; i++)
            watch_remove(&app.target_listeners[i]);
    c->target = listener->target;
    c->answer.limit = INIT_CONNECT_LINE_MAX;
    c->side[0] = (struct watch){ .kind = WATCH_CONNECTION, .fd = fd,
                                 .side = 0, .owner = c };
    c->side[1] = (struct watch){ .kind = WATCH_CONNECTION, .fd = other,
                                 .side = 1, .owner = c };
    relay_init(&c->relay, outgoing ? fd : other, outgoing ? other : fd);
    c->next = app.open;
    if (c->next)
        c->next->previous = c;
    app.open = c;
    if (watch_set(&c->side[0], 0) != 0 || watch_set(&c->side[1], EPOLLOUT) != 0)
        connection_unasked(c);
}

/* ---- readiness ---- */

/* A refusal says that no listener serves 127.0.0.1, and only another listen()
 * changes that. Anything else can pass, and no listen() need follow. */
static void probe_failed(int error)
{
    if (error != ECONNREFUSED)
        app.probe_at = now_ms() + PAUSE_MS;
}

static void probe_service(void)
{
    if (app.probe_watch.fd >= 0) {
        app.probe_again = 1;
        return;
    }
    app.probe_again = 0;
    app.probe_at = NEVER;
    app.probe_watch.fd = connect_service();
    if (app.probe_watch.fd >= 0 && watch_set(&app.probe_watch, EPOLLOUT) == 0)
        return;
    probe_failed(errno);
    watch_close(&app.probe_watch);
}

static void probe_event(void)
{
    char line[INIT_GUEST_LINE_MAX + 2];
    int error = 0;
    socklen_t size = sizeof(error);
    if (getsockopt(app.probe_watch.fd, SOL_SOCKET, SO_ERROR, &error, &size))
        error = errno;
    watch_close(&app.probe_watch);
    if (error == 0) {
        watch_remove(&app.listening_watch);
        ready_watch_close(&app.listening);
        send_line(line, message_ready(line, sizeof(line)));
    } else if (app.probe_again) {
        probe_service();
    } else {
        probe_failed(error);
    }
}

static void listening_event(void)
{
    ready_watch_drain(&app.listening);
    probe_service();
}

/* ---- start ---- */

static int write_file(const char *directory, const char *name, const char *text)
{
    char path[256];
    snprintf(path, sizeof(path), "%s/%s", directory, name);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, text, strlen(text));
    close(fd);
    return n == (ssize_t)strlen(text) ? 0 : -1;
}

static int write_resolver(void)
{
    char text[INIT_RESOLV_CAP];
    if (resolv_render(text, sizeof(text), app.lease.dns, app.lease.dns_count) < 0)
        return -1;
    return write_file(platform_paths.files, "resolv.conf", text);
}

static int write_names(const struct init_config *config)
{
    char hosts[INIT_HOSTS_CAP], hostname[INIT_NAME_CAP + 1];
    struct host_address targets[INIT_TARGETS_MAX];
    for (size_t i = 0; i < config->target_count; i++) {
        targets[i].name = config->targets[i].name;
        mesh_address(i, targets[i].address);
    }
    if (hosts_render(hosts, sizeof(hosts), config->name, targets,
                     config->target_count) < 0)
        return -1;
    snprintf(hostname, sizeof(hostname), "%s\n", config->name);
    return write_file(platform_paths.files, "hosts", hosts) == 0 &&
           write_file(platform_paths.files, "hostname", hostname) == 0 &&
           sethostname(config->name, strlen(config->name)) == 0 ? 0 : -1;
}

/* The same network settings Docker gives a container, and one of init's own. */
static int set_network_options(uint16_t port)
{
    static const char directory[] = "/proc/sys/net/ipv4";
    static const char tracking[] = "/proc/sys/net/netfilter";
    char reserved[8];
    snprintf(reserved, sizeof(reserved), "%u", (unsigned)port);
    /* An outgoing connection must not take the port before the service does. */
    return write_file(directory, "ip_local_reserved_ports", reserved) == 0 &&
           write_file(directory, "ip_unprivileged_port_start", "0") == 0 &&
           write_file(directory, "ping_group_range", "0 2147483647") == 0 &&
           /* Ended connections would stay in the tracking table for 120 s and
            * soon leave no room for new ones; see also vm.c. */
           write_file(tracking, "nf_conntrack_tcp_timeout_time_wait",
                      "10") == 0 ? 0 : -1;
}

/* What needs the configuration but no network address. */
static void configure(const struct init_config *config)
{
    const char *what = "load the connection modules";
    int listeners[INIT_TARGETS_MAX];
    if (platform_set_clock_ms(config->time_ms) != 0)
        log_error("set the clock");
    if (platform_mount_root() != 0)
        fail_errno(FAILED_MOUNT, "mount the root disk");
    if (config->data_mount && platform_mount_data() != 0)
        fail_errno(FAILED_MOUNT, "mount the data disk");
    if (write_names(config) != 0)
        fail_errno(FAILED_NETWORK, "write the host names");
    if ((config->target_count &&
         platform_load_modules(MODULES_CONNECTS) != 0) ||
        mesh_open(config->targets, config->target_count, listeners, &what) != 0)
        fail_errno(FAILED_NETWORK, what);
    platform_remove_initial_files();
    for (size_t i = 0; i < config->target_count; i++) {
        app.target_listeners[i].fd = listeners[i];
        if (watch_set(&app.target_listeners[i], EPOLLIN) != 0)
            fail_errno(FAILED_NETWORK, "watch a connection target");
    }
}

static void start_service(void)
{
    const struct init_config *config = &app.host.config;
    char hosts[128], hostname[128], resolv[128], reason[INIT_DETAIL_MAX + 1];
    const char *what;
    snprintf(hosts, sizeof(hosts), "%s/hosts", platform_paths.files);
    snprintf(hostname, sizeof(hostname), "%s/hostname", platform_paths.files);
    snprintf(resolv, sizeof(resolv), "%s/resolv.conf", platform_paths.files);
    const struct rootfs_inputs inputs = {
        .root = platform_paths.root,
        .data = config->data_mount ? platform_paths.data : NULL,
        .data_mount = config->data_mount,
        .hosts = hosts,
        .hostname = hostname,
        .resolv = resolv,
    };
    const struct service_start start = {
        .root = platform_paths.root,
        .cgroup = app.cgroup,
        .data = inputs.data,
        .config = config,
    };
    if (set_network_options(config->port) != 0)
        fail_errno(FAILED_NETWORK, "set the network options");
    if (rootfs_assemble(&inputs, &what) != 0)
        fail_errno(FAILED_MOUNT, what);
    if ((app.output.to = platform_open_output()) < 0)
        fail_errno(FAILED_MOUNT, "open the service console");
    if (platform_set_kernel_limits() != 0)
        fail_errno(FAILED_EXEC, "set the kernel's limits");
    if (service_cgroup_create(platform_paths.cgroup, app.cgroup,
                              sizeof(app.cgroup)) != 0)
        fail_errno(FAILED_EXEC, "create the service cgroup");
    if (ready_watch_open(&app.listening, app.cgroup, config->port) != 0)
        fail_errno(FAILED_EXEC, "watch the service port");
    app.listening_watch.fd = app.listening.fd;
    app.service_listener.fd = platform_listen_service();
    if (app.service_listener.fd < 0 ||
        watch_set(&app.service_listener, EPOLLIN) != 0 ||
        watch_set(&app.listening_watch, EPOLLIN) != 0)
        fail_errno(FAILED_NETWORK, "listen for the host");
    if (service_start(&start, &app.service, reason, sizeof(reason)) != 0)
        fail(FAILED_EXEC, reason);
    app.phase = PHASE_RUNNING;
    app.output.from = app.output_watch.fd = app.service.output;
    if (watch_set(&app.output_watch, EPOLLIN) != 0) {
        /* Nobody would read what it writes, and it would wait for that. */
        int error = errno;
        if (service_kill(app.cgroup) != 0)
            log_error("end the service");
        errno = error;
        fail_errno(FAILED_EXEC, "watch the service output");
    }
}

static void start_when_complete(void)
{
    if (app.phase == PHASE_BOOTING && app.configured && app.addressed)
        start_service();
}

/* ---- network address ---- */

static int open_dhcp_socket(void)
{
    const int on = 1;
    struct sockaddr_in any = { .sin_family = AF_INET,
                               .sin_port = htons(DHCP_CLIENT_PORT) };
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0)
        return -1;
    if (setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &on, sizeof(on)) != 0 ||
        setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, platform_network_device,
                   (socklen_t)strlen(platform_network_device) + 1) != 0 ||
        bind(fd, (struct sockaddr *)&any, sizeof(any)) != 0) {
        int error = errno;
        close(fd);
        errno = error;
        return -1;
    }
    return fd;
}

static int same_configuration(const struct dhcp_lease *a,
                              const struct dhcp_lease *b)
{
    return memcmp(a->address, b->address, 4) == 0 && a->prefix == b->prefix &&
           a->has_gateway == b->has_gateway &&
           memcmp(a->gateway, b->gateway, 4) == 0;
}

static void take_lease(const struct dhcp_lease *lease)
{
    int first = app.phase == PHASE_BOOTING;
    int new_servers = app.lease.dns_count != lease->dns_count ||
                      memcmp(app.lease.dns, lease->dns, sizeof(lease->dns));
    /* What fails while the service runs is tried again at the next renewal. */
    if (!app.addressed || app.half_configured ||
        !same_configuration(&app.lease, lease)) {
        app.half_configured =
            link_configure(platform_network_device, lease) != 0;
        if (app.half_configured) {
            if (first)
                fail_errno(FAILED_NETWORK, "set the network address");
            log_error("set the network address");
        }
    }
    app.lease = *lease;
    app.addressed = 1;
    app.network_deadline = NEVER;
    /* Unchanged servers are not written again: the service may edit the file. */
    if (first || new_servers || app.servers_unwritten) {
        app.servers_unwritten = write_resolver() != 0;
        if (app.servers_unwritten) {
            if (first)
                fail_errno(FAILED_NETWORK, "write resolv.conf");
            log_error("write resolv.conf");
        }
    }
}

static void dhcp_act(const struct dhcp_output *output)
{
    if (output->lost && app.addressed) {
        if (link_forget(platform_network_device, &app.lease) != 0)
            log_error("remove the network address");
        app.addressed = 0;
    }
    if (output->bound)
        take_lease(&app.dhcp.lease);
    if (output->send) {
        struct sockaddr_in server = { .sin_family = AF_INET,
                                      .sin_port = htons(DHCP_SERVER_PORT) };
        memcpy(&server.sin_addr, output->server, 4);
        /* A lost packet is sent again at the next deadline. */
        (void)sendto(app.dhcp_watch.fd, output->packet, sizeof(output->packet),
                     0, (struct sockaddr *)&server, sizeof(server));
    }
}

static void dhcp_event(void)
{
    struct sockaddr_in from;
    socklen_t size = sizeof(from);
    struct dhcp_output output;
    ssize_t n = recvfrom(app.dhcp_watch.fd, app.scratch, sizeof(app.scratch), 0,
                         (struct sockaddr *)&from, &size);
    if (n <= 0 || from.sin_port != htons(DHCP_SERVER_PORT))
        return;
    dhcp_receive(&app.dhcp, (const uint8_t *)app.scratch, (size_t)n, now_ms(),
                 &output);
    dhcp_act(&output);
    start_when_complete();
}

static void start_network(void)
{
    uint8_t mac[6];
    uint32_t transaction;
    struct dhcp_output output;
    if (platform_load_modules(MODULES_FILTER) != 0)
        fail_errno(FAILED_NETWORK, "load the filter modules");
    /* No filter, no network: the device comes up only after this. */
    if (filter_install(platform_network_device) != 0)
        fail_errno(FAILED_NETWORK, "install the packet filter");
    if (link_up("lo") != 0 || link_mac(platform_network_device, mac) != 0 ||
        link_up(platform_network_device) != 0)
        fail_errno(FAILED_NETWORK, "bring up the network device");
    app.dhcp_watch.fd = open_dhcp_socket();
    if (app.dhcp_watch.fd < 0 || watch_set(&app.dhcp_watch, EPOLLIN) != 0 ||
        /* The number only pairs answers with requests, so it need not wait
         * for the kernel's generator. */
        getrandom(&transaction, sizeof(transaction), GRND_INSECURE) !=
            sizeof(transaction))
        fail_errno(FAILED_NETWORK, "ask for a network address");
    app.network_deadline = now_ms() + INIT_NETWORK_DEADLINE_MS;
    dhcp_start(&app.dhcp, mac, transaction, now_ms(), &output);
    dhcp_act(&output);
}

/* ---- the end ---- */

static void finish(void) __attribute__((noreturn));

static void finish(void)
{
    char line[INIT_GUEST_LINE_MAX + 2];
    int progress;
    do
        progress = 0;
    while (relay_flow_step(&app.output, app.scratch, &progress) == RELAY_OPEN &&
           progress);
    tcdrain(app.output.to);
    struct init_outcome outcome = outcome_from(
        app.status, service_oom_kills(app.cgroup), app.killed);
    int64_t end = now_ms() + INIT_LAST_LINE_MS;
    if (refusals_pending(&app.refusals)) {
        send_rest(end); /* what waits would keep them from being said */
        say_refusals(1);
    }
    send_line(line, message_exited(line, sizeof(line), outcome.code,
                                   outcome.signal, outcome.oom));
    send_rest(end);
    platform_power_off(app.control.fd);
}

/* Nobody is left to take a new connection, or input on an old one, or to be
 * ready. */
static void end_connections(void)
{
    struct connection *next;
    watch_remove(&app.listening_watch);
    watch_close(&app.probe_watch);
    app.probe_at = NEVER;
    watch_close(&app.service_listener);
    for (size_t i = 0; i < app.host.config.target_count; i++)
        watch_close(&app.target_listeners[i]);
    for (struct connection *c = app.open; c; c = next) {
        next = c->next;
        if (c->step == STEP_RELAYING) {
            relay_local_gone(&c->relay);
            connection_relay(c);
        } else {
            connection_close(c, 1);
        }
    }
}

static void reap(void)
{
    int status;
    pid_t pid;
    while ((pid = waitpid(-1, &status, WNOHANG)) > 0) {
        if (app.phase == PHASE_BOOTING || pid != app.service.pid ||
            app.phase == PHASE_ENDING)
            continue;
        app.status = status;
        app.phase = PHASE_ENDING;
        app.end_deadline = now_ms() + INIT_END_MS;
        if (service_kill(app.cgroup) != 0)
            log_error("end the remaining processes");
        end_connections();
    }
    app.reaped = app.phase == PHASE_ENDING && pid < 0 && errno == ECHILD;
}

static void output_event(void)
{
    enum relay_state state = relay_flow_step(&app.output, app.scratch, NULL);
    if (state == RELAY_FINISHED) {
        /* The service closed its output but may well keep running. */
        watch_remove(&app.output_watch);
    } else if (state == RELAY_FAILED) {
        /* Never let a broken console block the service's writes. */
        log_error("write the service console");
        int nowhere = open("/dev/null", O_WRONLY | O_CLOEXEC);
        if (nowhere >= 0) {
            dup3(nowhere, app.output.to, O_CLOEXEC);
            close(nowhere);
        }
        relay_flow_free(&app.output);
    }
}

/* ---- loop ---- */

static void host_line(const char *line, size_t length)
{
    struct host_message message;
    const char *reason = "a second config";
    int valid = host_message_parse(line, length, &message, &reason) == 0;
    if (valid && message.type == HOST_CONFIG && !app.configured) {
        app.host = message;
        app.configured = 1;
        configure(&app.host.config);
        start_when_complete();
        return;
    }
    if (!valid || message.type == HOST_CONFIG) {
        if (app.phase == PHASE_BOOTING)
            fail(FAILED_CONFIG, reason);
        fprintf(stderr, "hamn-init: %s\n", reason);
        begin_stop();
    } else if (message.type == HOST_PORTS) {
        answer_ports();
    } else if (message.type == HOST_TIME) {
        set_time(message.time_ms);
    } else {
        begin_stop();
    }
    if (valid)
        host_message_clear(&message);
}

static void control_event(uint32_t events)
{
    const char *line;
    size_t length;
    int found = 0;
    if (events & EPOLLOUT) {
        if (control_flush(&app.control) != 0)
            app.control_lost = 1;
        watch_control();
    }
    ssize_t n = read(app.control.fd, app.scratch, sizeof(app.scratch));
    if (n < 0 && (errno == EAGAIN || errno == EINTR))
        return;
    if (n <= 0) {
        app.control_lost = 1;
        return;
    }
    if (line_reader_feed(&app.host_lines, app.scratch, (size_t)n) == 0)
        while ((found = line_reader_next(&app.host_lines, &line, &length)) > 0)
            host_line(line, length);
    else
        found = -1;
    if (found < 0) {
        if (app.phase == PHASE_BOOTING)
            fail(FAILED_CONFIG, "message is too long");
        app.control_lost = 1;
    }
}

static void signal_event(void)
{
    struct signalfd_siginfo info;
    while (read(app.signal_watch.fd, &info, sizeof(info)) == sizeof(info))
        ;
    reap();
}

static void dispatch(struct watch *watch, uint32_t events)
{
    if (watch->fd < 0 || !watch->added)
        return; /* closed by an earlier event of the same batch */
    switch (watch->kind) {
    case WATCH_CONTROL: control_event(events); break;
    case WATCH_DHCP: dhcp_event(); break;
    case WATCH_SIGNAL: signal_event(); break;
    case WATCH_SERVICE_LISTENER:
    case WATCH_TARGET_LISTENER: accept_connection(watch); break;
    case WATCH_OUTPUT: output_event(); break;
    case WATCH_LISTENING: listening_event(); break;
    case WATCH_PROBE: probe_event(); break;
    case WATCH_CONNECTION: connection_event(watch, events); break;
    }
}

static int64_t next_deadline(void)
{
    const int64_t deadlines[] = { app.dhcp.deadline, app.network_deadline,
                                  app.stop_deadline, app.end_deadline,
                                  app.resume_at, app.refusals_due,
                                  app.probe_at };
    int64_t next = NEVER;
    for (size_t i = 0; i < sizeof(deadlines) / sizeof(deadlines[0]); i++)
        if (deadlines[i] < next)
            next = deadlines[i];
    return next;
}

static void run_deadlines(void)
{
    int64_t now = now_ms();
    if (now >= app.dhcp.deadline) {
        struct dhcp_output output;
        dhcp_expire(&app.dhcp, now, &output);
        dhcp_act(&output);
    }
    if (now >= app.network_deadline)
        fail(FAILED_NETWORK, "no address from DHCP");
    if (now >= app.stop_deadline) {
        app.stop_deadline = NEVER;
        if (app.phase == PHASE_STOPPING) {
            app.killed = 1;
            if (service_kill(app.cgroup) != 0)
                log_error("end the service");
        }
    }
    /* Or a client does not read, or a process is stuck in the kernel. */
    if ((app.reaped && !app.open) || now >= app.end_deadline)
        finish();
    if (now >= app.resume_at)
        resume_listeners();
    if (now >= app.probe_at)
        probe_service();
    if (now >= app.refusals_due) {
        say_refusals(0);
        app.refusals_said = now;
        app.refusals_due = refusals_pending(&app.refusals)
                               ? now + INIT_REFUSED_PAUSE_MS : NEVER;
    }
}

static void loop(void) __attribute__((noreturn));

static void loop(void)
{
    struct epoll_event events[64];
    for (;;) {
        if (app.control_lost)
            lose_control();
        int64_t wait = next_deadline() == NEVER ? -1 : next_deadline() - now_ms();
        if (next_deadline() != NEVER)
            wait = wait < 0 ? 0 : wait > 3600000 ? 3600000 : wait;
        int count = epoll_wait(app.epoll, events, 64, (int)wait);
        if (count < 0 && errno != EINTR) {
            log_error("wait for events");
            platform_power_off(app.control.fd);
        }
        for (int i = 0; i < count; i++)
            dispatch(events[i].data.ptr, events[i].events);
        free_closed_connections();
        run_deadlines();
    }
}

static int prepare_loop(void)
{
    const struct rlimit files = { DESCRIPTORS_MAX, DESCRIPTORS_MAX };
    sigset_t child;
    sigemptyset(&child);
    sigaddset(&child, SIGCHLD);
    signal(SIGPIPE, SIG_IGN);
    app.epoll = epoll_create1(EPOLL_CLOEXEC);
    app.signal_watch.fd = signalfd(-1, &child, SFD_CLOEXEC | SFD_NONBLOCK);
    if (app.epoll < 0 || app.signal_watch.fd < 0 ||
        sigprocmask(SIG_SETMASK, &child, NULL) != 0 ||
        setrlimit(RLIMIT_NOFILE, &files) != 0)
        return -1;
    return watch_set(&app.signal_watch, EPOLLIN);
}

static void set_defaults(void)
{
    app.control.fd = -1;
    app.refusals_said = -INIT_REFUSED_PAUSE_MS;
    app.refusals_due = NEVER;
    app.host_lines.limit = INIT_HOST_LINE_MAX;
    app.dhcp.deadline = app.network_deadline = NEVER;
    app.stop_deadline = app.end_deadline = app.resume_at = NEVER;
    app.probe_at = NEVER;
    app.output.from = app.output.to = -1;
    app.control_watch = (struct watch){ .kind = WATCH_CONTROL, .fd = -1 };
    app.dhcp_watch = (struct watch){ .kind = WATCH_DHCP, .fd = -1 };
    app.signal_watch = (struct watch){ .kind = WATCH_SIGNAL, .fd = -1 };
    app.output_watch = (struct watch){ .kind = WATCH_OUTPUT, .fd = -1 };
    app.listening_watch = (struct watch){ .kind = WATCH_LISTENING, .fd = -1 };
    app.probe_watch = (struct watch){ .kind = WATCH_PROBE, .fd = -1 };
    app.service_listener =
        (struct watch){ .kind = WATCH_SERVICE_LISTENER, .fd = -1 };
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        app.target_listeners[i] = (struct watch){
            .kind = WATCH_TARGET_LISTENER, .fd = -1, .target = i };
}

int main(void)
{
    char line[INIT_GUEST_LINE_MAX + 2];
    set_defaults();
    const char *what = "prepare the first process";
    if (platform_prepare() != 0 || prepare_loop() != 0 ||
        (what = "load the host device modules",
         platform_load_modules(MODULES_HOST) != 0) ||
        (what = "connect to the host",
         (app.control.fd = platform_connect_control()) < 0)) {
        /* Nobody can hear a message yet; the kernel console has the reason. */
        log_error(what);
        platform_power_off(-1);
    }
    app.control_watch.fd = app.control.fd;
    /* Watched first: what does not fit now goes out when there is room. */
    if (watch_set(&app.control_watch, EPOLLIN) != 0)
        platform_power_off(app.control.fd);
    send_line(line, message_hello(line, sizeof(line)));
    start_network();
    loop();
}
