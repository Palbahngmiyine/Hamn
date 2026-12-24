/*
 * The connection helper (design 17.3 and 17.4; PROTOCOL.md): a container of
 * one static program that carries TCP connections over its standard input and
 * output, to which the host is attached.
 *
 *   hamn-helper inner PORT
 *       Shares the service's network. Says READY once 127.0.0.1:PORT takes a
 *       connection, and connects there for every OPEN of the host.
 *   hamn-helper outer ADDRESS:PORT=NAME ...
 *       Listens on each address, says READY when all are open, and asks the
 *       host with OPEN for every connection that comes. 1 to INIT_TARGETS_MAX.
 *
 * Four more roles answer one question of the host in lines of text and have
 * no connections to carry; they are in files of their own.
 *
 *   hamn-helper machine
 *       What kernel this is, and how much memory it has left (machine.h).
 *   hamn-helper routes
 *       Which address ranges this computer uses (routes.h).
 *   hamn-helper receive PORT
 *   hamn-helper send ADDRESS:PORT MILLISECONDS
 *       Whether one network reaches another (isolation.h).
 *
 * Needs no capability, no files but some of /proc, and no root.
 * Standard error gets at most one line, about why it ends; it never holds bytes
 * that came from the host or a connection.
 *
 * Ends at once when standard input ends or SIGTERM comes, whatever is under
 * way: the host does either only when it wants nothing more. As the first
 * process of a container it would not get a SIGTERM it does not handle. Its
 * connections are reset then, so that nobody takes a cut stream for a whole
 * one.
 *
 * Portable POSIX, so that all of it is tested on macOS too. Only the kernel's
 * list of open ports is Linux; without it PORTS is empty.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "helper/end.h"
#include "helper/isolation.h"
#include "helper/local.h"
#include "helper/machine.h"
#include "helper/mux.h"
#include "helper/probe.h"
#include "helper/routes.h"

/* Docker's name server listens here inside a container, always and on a port of
 * its choice (design 17.3, E4). As /proc/net/tcp writes the address. */
#define DOCKER_NAMESERVER "0B00007F"

/* Content of one DATA frame from here: small, so that connections take turns. */
#define PIECE (16 * 1024)
/* Kept free of DATA, so that control frames never wait behind a full buffer. */
#define CONTROL_ROOM (8 * 1024)
#define OUTPUT_CAPACITY (256 * 1024)
/* Without descriptors or memory for a connection, wait before the next. */
#define PAUSE_MS 100

/* Every place, every target, the probe or a list of ports, and the streams. */
#define DESCRIPTORS_MAX (MUX_PLACES + INIT_TARGETS_MAX + 16)

struct target {
    struct in_addr address;
    uint16_t port;
    char name[INIT_NAME_CAP];
    int listener;
};

static struct {
    enum mux_role role;
    struct mux mux;
    struct local locals[MUX_PLACES];  /* as the places of the mux */
    int next;                         /* the place that reads first */

    uint16_t port;                    /* inner: of the service */
    struct probe probe;
    int probe_fd;

    struct target targets[INIT_TARGETS_MAX]; /* outer */
    size_t target_count;
    int64_t accept_at;                /* not before */

    unsigned char output[OUTPUT_CAPACITY];
    size_t output_start;
    size_t output_length;
} app;

static void terminated(int signal)
{
    (void)signal;
    _exit(STATUS_ENDED);
}

static int64_t now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

/* ---- to the host ---- */

static unsigned char *output_end(void)
{
    return app.output + app.output_start + app.output_length;
}

static size_t output_space(void)
{
    return OUTPUT_CAPACITY - app.output_start - app.output_length;
}

static int takes_data(void)
{
    return OUTPUT_CAPACITY - app.output_length >=
           CONTROL_ROOM + MUX_HEADER + PIECE;
}

static void compact_output(void)
{
    if (app.output_start == 0)
        return;
    memmove(app.output, app.output + app.output_start, app.output_length);
    app.output_start = 0;
}

static void write_output(void)
{
    while (app.output_length > 0) {
        ssize_t n = write(STDOUT_FILENO, app.output + app.output_start,
                          app.output_length);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
            return;
        if (n < 0)
            end(STATUS_FAILED, "write to the host", errno);
        app.output_start += (size_t)n;
        app.output_length -= (size_t)n;
    }
    app.output_start = 0;
}

/* Adds the control frames that are due and writes. Afterwards none is due, or
 * output waits for the host: only then does poll wake the helper for more. */
static void say_control(void)
{
    size_t space, said;
    do {
        if (output_space() < CONTROL_ROOM)
            compact_output();
        space = output_space();
        said = mux_control(&app.mux, output_end(), space);
        app.output_length += said;
        if (app.mux.worn_out)
            end(STATUS_FAILED, "no connection number is left", 0);
        write_output();
        /* Nothing said for want of space does not mean that nothing is due. */
    } while (app.output_length == 0 && (said > 0 || space < MUX_CONTROL_MAX));
}

/* ---- connections ---- */

static void abort_connection(int place)
{
    mux_reset(&app.mux, place);
    local_abort(&app.locals[place]);
}

static void flush_connection(int place)
{
    mux_delivered(&app.mux, place, local_flush(&app.locals[place]));
}

/* One frame of what the socket has, straight into the output. */
static void read_connection(int place)
{
    struct local *local = &app.locals[place];
    size_t room = mux_room(&app.mux, place);
    if (local->ended || room == 0 || !takes_data())
        return;
    if (output_space() < CONTROL_ROOM + MUX_HEADER + PIECE)
        compact_output();
    size_t length = local_read(local, output_end() + MUX_HEADER,
                               room < PIECE ? room : PIECE);
    if (length > 0) {
        mux_data(&app.mux, place, length, output_end());
        app.output_length += MUX_HEADER + length;
    } else if (local->ended && local->aborted) {
        abort_connection(place);
    } else if (local->ended) {
        mux_end(&app.mux, place);
    }
}

static void connection_decided(int place)
{
    if (local_connect_result(app.locals[place].fd) == 0) {
        mux_opened(&app.mux, place);
        return;
    }
    mux_refuse(&app.mux, place, MUX_FAILED);
    local_abort(&app.locals[place]);
}

/* poll(2) events of a connection. -1: leave it out, also of the events that
 * poll reports unasked; they would repeat for ever. */
static int connection_events(int place)
{
    const struct mux_connection *c = &app.mux.connections[place];
    const struct local *local = &app.locals[place];
    if (c->stage == MUX_FREE)
        return -1;
    if (c->stage == MUX_ASKED) /* outer: only whether it is given up */
        return app.role == MUX_INNER && !c->opened_due ? POLLOUT : 0;
    int events = (local->length > 0 ? POLLOUT : 0) |
                 (!local->ended && mux_room(&app.mux, place) > 0 &&
                  takes_data() ? POLLIN : 0);
    return events ? events : -1;
}

static void connection_event(int place, int events)
{
    struct mux_connection *c = &app.mux.connections[place];
    if (c->stage == MUX_ASKED && app.role == MUX_INNER)
        connection_decided(place);
    else if (c->stage == MUX_ASKED && events & (POLLERR | POLLHUP))
        abort_connection(place);
    else if (c->stage == MUX_OPEN && app.locals[place].length > 0)
        flush_connection(place);
}

static void close_finished(void)
{
    for (int i = 0; i < MUX_PLACES; i++)
        if (app.mux.connections[i].stage != MUX_FREE &&
            mux_over(&app.mux, i) && local_done(&app.locals[i])) {
            local_close(&app.locals[i]);
            mux_release(&app.mux, i);
        }
}

static void accept_connections(struct target *target)
{
    while (!mux_full(&app.mux)) {
        int fd = local_accept(target->listener);
        if (fd < 0) {
            if (errno == EMFILE || errno == ENFILE || errno == ENOBUFS ||
                errno == ENOMEM)
                app.accept_at = now_ms() + PAUSE_MS;
            return;
        }
        app.locals[mux_ask(&app.mux, target->name)] =
            (struct local){ .fd = fd };
    }
}

/* ---- readiness ---- */

static void close_probe(void)
{
    if (app.probe_fd >= 0)
        close(app.probe_fd);
    app.probe_fd = -1;
}

static void probe_service(void)
{
    if (!probe_due(&app.probe, now_ms()))
        return;
    app.probe_fd = local_connect(app.port);
    if (app.probe_fd < 0)
        probe_failed(&app.probe, now_ms());
}

static void probe_decided(void)
{
    if (local_connect_result(app.probe_fd) != 0) {
        close_probe();
        probe_failed(&app.probe, now_ms());
        return;
    }
    struct local connected = { .fd = app.probe_fd };
    local_close(&connected);
    app.probe_fd = -1;
    mux_ready(&app.mux);
}

static void answer_ports(void)
{
    static const char *const tables[] = { "/proc/net/tcp", "/proc/net/tcp6" };
    struct port_set set = { .hidden = DOCKER_NAMESERVER };
    probe_stop(&app.probe);
    close_probe();
    for (size_t i = 0; i < sizeof(tables) / sizeof(tables[0]); i++) {
        FILE *table = fopen(tables[i], "r");
        if (!table)
            continue;
        port_set_scan(&set, table);
        fclose(table);
    }
    mux_ports(&app.mux, &set);
}

/* ---- from the host ---- */

static void host_event(enum mux_event event, const struct mux_piece *piece)
{
    /* PORTS has no place, and neither had what was dropped before it. */
    struct local *local =
        event == MUX_GOT_PORTS ? NULL : &app.locals[piece->place];
    ssize_t done;
    switch (event) {
    case MUX_GOT_OPEN:
        *local = (struct local){ .fd = local_connect(app.port) };
        if (local->fd < 0)
            mux_refuse(&app.mux, piece->place, MUX_FAILED);
        break;
    case MUX_GOT_DATA:
        done = local_take(local, piece->data, piece->length);
        if (done < 0)
            abort_connection(piece->place);
        else
            mux_delivered(&app.mux, piece->place, (size_t)done);
        break;
    case MUX_GOT_END:
        local_take_end(local);
        flush_connection(piece->place);
        break;
    case MUX_GOT_REFUSED:
    case MUX_GOT_RESET:
        local_abort(local);
        break;
    case MUX_GOT_PORTS:
        answer_ports();
        break;
    case MUX_GOT_OPENED: /* from now on the socket is read */
    case MUX_NONE:
    case MUX_ERROR:
        break;
    }
}

static void read_host(void)
{
    static char bytes[64 * 1024];
    ssize_t n = read(STDIN_FILENO, bytes, sizeof(bytes));
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR))
        return;
    if (n < 0)
        end(STATUS_FAILED, "read from the host", errno);
    if (n == 0)
        _exit(STATUS_ENDED);
    const char *input = bytes;
    size_t left = (size_t)n;
    struct mux_piece piece = { 0 };
    enum mux_event event;
    while ((event = mux_read(&app.mux, &input, &left, &piece)) != MUX_NONE) {
        if (event == MUX_ERROR)
            end(STATUS_PROTOCOL, "the host broke the protocol", 0);
        host_event(event, &piece);
    }
}

/* ---- the loop ---- */

enum { POLL_INPUT, POLL_OUTPUT, POLL_PROBE, POLL_TARGETS,
       POLL_PLACES = POLL_TARGETS + INIT_TARGETS_MAX,
       POLL_COUNT = POLL_PLACES + MUX_PLACES };

/* poll(2) for the descriptors that take part: it refuses more entries than the
 * process may have descriptors, also when they are empty. */
static int poll_used(struct pollfd *polls, int timeout)
{
    static struct pollfd used[POLL_COUNT];
    static int places[POLL_COUNT];
    int count = 0;
    for (int i = 0; i < POLL_COUNT; i++)
        if (polls[i].fd >= 0) {
            places[count] = i;
            used[count++] = polls[i];
        }
    int result = poll(used, (nfds_t)count, timeout);
    for (int i = 0; i < count; i++)
        polls[places[i]].revents = used[i].revents;
    return result;
}

static int wait_for_events(struct pollfd *polls)
{
    int64_t now = now_ms();
    int timeout = probe_timeout(&app.probe, now);
    int accepts = app.role == MUX_OUTER && !mux_full(&app.mux);
    if (accepts && now < app.accept_at) {
        timeout = (int)(app.accept_at - now);
        accepts = 0;
    }
    /* The output also without anything to write: its end is reported. */
    polls[POLL_INPUT] = (struct pollfd){ STDIN_FILENO, POLLIN, 0 };
    polls[POLL_OUTPUT] = (struct pollfd){
        STDOUT_FILENO, app.output_length > 0 ? POLLOUT : 0, 0 };
    polls[POLL_PROBE] = (struct pollfd){ app.probe_fd, POLLOUT, 0 };
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        polls[POLL_TARGETS + i] = (struct pollfd){
            accepts && i < app.target_count ? app.targets[i].listener : -1,
            POLLIN, 0 };
    for (int i = 0; i < MUX_PLACES; i++) {
        int events = connection_events(i);
        polls[POLL_PLACES + i] = (struct pollfd){
            events < 0 ? -1 : app.locals[i].fd,
            (short)(events < 0 ? 0 : events), 0 };
    }
    return poll_used(polls, timeout);
}

static _Noreturn void run(void)
{
    static struct pollfd polls[POLL_COUNT];
    for (;;) {
        say_control();
        close_finished();
        if (wait_for_events(polls) < 0) {
            if (errno == EINTR)
                continue;
            end(STATUS_FAILED, "wait for events", errno);
        }
        /* Places first: what the host says may give one to a new connection. */
        for (int i = 0; i < MUX_PLACES; i++)
            if (polls[POLL_PLACES + i].revents)
                connection_event(i, polls[POLL_PLACES + i].revents);
        say_control();
        int first = app.next;
        for (int n = 0; n < MUX_PLACES; n++) {
            int i = (first + n) % MUX_PLACES;
            const struct pollfd *p = &polls[POLL_PLACES + i];
            if (!p->revents || !(p->events & POLLIN))
                continue;
            if (takes_data())
                app.next = (i + 1) % MUX_PLACES;
            read_connection(i);
        }
        if (polls[POLL_INPUT].revents)
            read_host();
        if (polls[POLL_OUTPUT].revents & (POLLERR | POLLHUP | POLLNVAL))
            end(STATUS_FAILED, "the host does not read any more", 0);
        if (polls[POLL_PROBE].revents && app.probe_fd >= 0)
            probe_decided();
        probe_service();
        for (size_t i = 0; i < app.target_count; i++)
            if (polls[POLL_TARGETS + i].revents)
                accept_connections(&app.targets[i]);
    }
}

/* ---- start ---- */

/* A decimal number from 1 to 65535 without sign or leading zero, or 0. */
static uint16_t parse_port(const char *text)
{
    unsigned value = 0;
    if (*text == '0' || strlen(text) > 5)
        return 0;
    for (; *text; text++) {
        if (*text < '0' || *text > '9')
            return 0;
        value = value * 10 + (unsigned)(*text - '0');
    }
    return value <= 65535 ? (uint16_t)value : 0;
}

static int valid_name(const char *name)
{
    size_t length = strlen(name);
    return length > 0 && length < INIT_NAME_CAP &&
           strspn(name, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
                        "0123456789_-") == length;
}

/* "169.254.77.2:5432", but not 0.0.0.0. */
static int parse_address(const char *text, struct in_addr *address,
                         uint16_t *port)
{
    char copy[32];
    if (strlen(text) >= sizeof(copy))
        return -1;
    strcpy(copy, text);
    char *colon = strchr(copy, ':');
    if (!colon)
        return -1;
    *colon = '\0';
    *port = parse_port(colon + 1);
    return *port != 0 && inet_pton(AF_INET, copy, address) == 1 &&
                   address->s_addr != htonl(INADDR_ANY) ? 0 : -1;
}

/* "169.254.77.2:5432=db". Every address of the container is refused: each
 * target has one of its own. */
static int parse_target(const char *text, struct target *target)
{
    char copy[128];
    if (strlen(text) >= sizeof(copy))
        return -1;
    strcpy(copy, text);
    char *name = strchr(copy, '=');
    if (!name)
        return -1;
    *name++ = '\0';
    if (parse_address(copy, &target->address, &target->port) != 0 ||
        !valid_name(name))
        return -1;
    strcpy(target->name, name);
    return 0;
}

/* ISOLATION_WAIT_MIN_MS to _MAX_MS, or 0. */
static int parse_wait(const char *text)
{
    int value = parse_port(text); /* the same form, and a wider range */
    return value >= ISOLATION_WAIT_MIN_MS && value <= ISOLATION_WAIT_MAX_MS
               ? value : 0;
}

/* The roles that only answer; returns for any other. */
static void answer_once(int argc, char **argv)
{
    struct in_addr address;
    uint16_t port;
    int wait_ms;
    if (argc == 2 && strcmp(argv[1], "machine") == 0)
        machine_run();
    if (argc == 2 && strcmp(argv[1], "routes") == 0)
        routes_run();
    if (argc == 3 && strcmp(argv[1], "receive") == 0 &&
        (port = parse_port(argv[2])) != 0)
        isolation_receive(port);
    if (argc == 4 && strcmp(argv[1], "send") == 0 &&
        parse_address(argv[2], &address, &port) == 0 &&
        (wait_ms = parse_wait(argv[3])) != 0)
        isolation_send(address, port, wait_ms);
}

static int parse_arguments(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], "inner") == 0) {
        app.role = MUX_INNER;
        app.port = parse_port(argv[2]);
        return app.port ? 0 : -1;
    }
    if (argc < 3 || argc > 2 + INIT_TARGETS_MAX || strcmp(argv[1], "outer") != 0)
        return -1;
    app.role = MUX_OUTER;
    for (int i = 2; i < argc; i++)
        if (parse_target(argv[i], &app.targets[app.target_count++]) != 0)
            return -1;
    return 0;
}

/* An engine may be set to give containers few. What the hard limit does not
 * allow is refused, connection by connection. */
static void allow_descriptors(void)
{
    struct rlimit limit;
    if (getrlimit(RLIMIT_NOFILE, &limit) != 0 ||
        limit.rlim_cur >= DESCRIPTORS_MAX)
        return;
    limit.rlim_cur = limit.rlim_max < DESCRIPTORS_MAX ? limit.rlim_max
                                                      : DESCRIPTORS_MAX;
    (void)setrlimit(RLIMIT_NOFILE, &limit);
}

int main(int argc, char **argv)
{
    signal(SIGTERM, terminated);
    signal(SIGPIPE, SIG_IGN);
    answer_once(argc, argv);
    if (parse_arguments(argc, argv) != 0)
        end(STATUS_USAGE, "usage: hamn-helper inner PORT | "
                          "outer ADDRESS:PORT=NAME ... | machine | "
                          "routes | receive PORT | "
                          "send ADDRESS:PORT MILLISECONDS", 0);
    for (int fd = STDIN_FILENO; fd <= STDERR_FILENO; fd++)
        if (fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK) != 0)
            end(STATUS_FAILED, "prepare the standard streams", errno);
    allow_descriptors();
    mux_init(&app.mux, app.role);
    app.probe_fd = -1;
    if (app.role == MUX_INNER) {
        probe_start(&app.probe, now_ms());
    } else {
        for (size_t i = 0; i < app.target_count; i++) {
            struct target *t = &app.targets[i];
            if ((t->listener = local_listen(t->address, t->port)) < 0)
                end(STATUS_FAILED, "listen for a connection target", errno);
        }
        mux_ready(&app.mux);
    }
    run();
}
