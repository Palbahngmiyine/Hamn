/* The byte relay of service-run (host/service/relay.h), over real sockets.
 *
 * relay.c is compiled into this file so that its system calls can be made to
 * fail, to be interrupted and to move only a few bytes. This thread plays
 * every client and server with non-blocking sockets and poll; the relay runs
 * on its own thread and reports on a queue. DEADLINE_MS only turns a hang into
 * a failure, and nothing is ordered by sleeping.
 *
 * What a side sends is a random stream made from a seed, so the receiver
 * knows every byte it must get. SIGPIPE keeps its default action here: a
 * relay that raises it ends the test.
 *
 * Every check returns a verdict. At the end some checks run again with a
 * sabotaged system call, and must then fail.
 *
 * Usage: test_service_relay [seed]. The seed is printed. */
#include <arpa/inet.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "service/machine.h"
#include "service/relay.h"

static ssize_t seam_read(int fd, void *data, size_t size);
static ssize_t seam_write(int fd, const void *data, size_t size);
static int seam_shutdown(int fd, int how);
static int seam_getsockopt(int fd, int level, int name, void *value,
                           socklen_t *size);
static int seam_setsockopt(int fd, int level, int name, const void *value,
                           socklen_t size);
static int seam_kevent(int kq, const struct kevent *changes, int change_count,
                       struct kevent *events, int event_count,
                       const struct timespec *timeout);
static int seam_kqueue(void);
static int seam_pthread_create(pthread_t *thread, const pthread_attr_t *attr,
                               void *(*start)(void *), void *argument);
static int seam_close(int fd);
static void *seam_malloc(size_t size);
static void *seam_calloc(size_t count, size_t size);
static void seam_free(void *memory);

#define read seam_read
#define write seam_write
#define shutdown seam_shutdown
#define setsockopt seam_setsockopt
#define getsockopt seam_getsockopt
#define kevent(...) seam_kevent(__VA_ARGS__)
#define kqueue seam_kqueue
#define pthread_create seam_pthread_create
#define close seam_close
#define malloc seam_malloc
#define calloc seam_calloc
#define free seam_free
#include "../../host/service/relay.c"
#undef read
#undef write
#undef shutdown
#undef setsockopt
#undef getsockopt
#undef kevent
#undef kqueue
#undef pthread_create
#undef close
#undef malloc
#undef calloc
#undef free

#define DEADLINE_MS 20000

/* ---- Seams ---- */

static atomic_int choppy;        /* interrupt calls and move few bytes */
static atomic_uint chop_count;
static atomic_int fail_malloc_in; /* 1: the next one fails; 0: none */
static atomic_int fail_calloc;
static atomic_int fail_filter;   /* kevent fails when it adds a filter */
static atomic_int fail_kqueue;
static atomic_int fail_thread;
static atomic_int fail_write;    /* the errno of the next write */
static atomic_int no_shutdown;   /* sabotage */
static atomic_int no_linger;
static atomic_int flip_byte;
static atomic_int leak_descriptor;
static atomic_int no_drain;
static atomic_int reset_at_once;
static atomic_uint shutdowns;    /* ends of output the relay passed on */
static atomic_int cancel_instead; /* sabotage of the test's own calls */
static atomic_int no_promise;
static atomic_long allocations;
static atomic_ulong turns;       /* how often the relay's thread woke */

/* The relay asks this way whether a promised side closed. */
static atomic_ullong first_look, last_look; /* since end_watch(); 0: none */
static atomic_int half_for_ms;   /* it is still found open that long */

static int seam_getsockopt(int fd, int level, int name, void *value,
                           socklen_t *size)
{
    int result = getsockopt(fd, level, name, value, size);
    if (name == SO_NWRITE && atomic_load(&reset_at_once))
        *(int *)value = 0;
    return result;
}

/* While set, the relay's thread stops before it waits for events. */
static atomic_int gate_closed;
static dispatch_semaphore_t gate_reached, gate_opened;

static ssize_t seam_read(int fd, void *data, size_t size)
{
    if (atomic_load(&choppy)) {
        unsigned n = atomic_fetch_add(&chop_count, 1) * 2654435761u >> 16;
        if (n % 5 == 0) {
            errno = EINTR;
            return -1;
        }
        size = size < 1 + n % 5000 ? size : 1 + n % 5000;
    }
    ssize_t n = read(fd, data, size);
    if (n > 0 && atomic_exchange(&flip_byte, 0))
        ((uint8_t *)data)[n / 2] ^= 1;
    return n;
}

static ssize_t seam_write(int fd, const void *data, size_t size)
{
    int error = atomic_exchange(&fail_write, 0);
    if (error) {
        errno = error;
        return -1;
    }
    if (atomic_load(&choppy)) {
        unsigned n = atomic_fetch_add(&chop_count, 1) * 2654435761u >> 16;
        if (n % 7 < 2) {
            errno = n % 7 ? EINTR : EAGAIN;
            return -1;
        }
        size = size < 1 + n % 3000 ? size : 1 + n % 3000;
    }
    return write(fd, data, size);
}

static int seam_shutdown(int fd, int how)
{
    atomic_fetch_add(&shutdowns, 1);
    return atomic_load(&no_shutdown) ? 0 : shutdown(fd, how);
}

static int seam_setsockopt(int fd, int level, int name, const void *value,
                           socklen_t size)
{
    if (name == SO_LINGER && level == SOL_SOCKET && atomic_load(&no_linger))
        return 0;
    if (name == SO_NOSIGPIPE) {
        unsigned long long now = clock_gettime_nsec_np(CLOCK_MONOTONIC) /
                                 1000000, none = 0;
        atomic_compare_exchange_strong(&first_look, &none, now);
        atomic_store(&last_look, now);
        if (now < atomic_load(&first_look) +
                      (unsigned long long)atomic_load(&half_for_ms))
            return 0;
    }
    return setsockopt(fd, level, name, value, size);
}

static int seam_kevent(int kq, const struct kevent *changes, int change_count,
                       struct kevent *events, int event_count,
                       const struct timespec *timeout)
{
    if (event_count > 0) {
        atomic_fetch_add(&turns, 1);
        if (atomic_exchange(&gate_closed, 0)) {
            dispatch_semaphore_signal(gate_reached);
            dispatch_semaphore_wait(gate_opened, DISPATCH_TIME_FOREVER);
        }
    } else if (changes->filter != EVFILT_USER && (changes->flags & EV_ADD) &&
             atomic_exchange(&fail_filter, 0)) {
        errno = ENOMEM;
        return -1;
    }
    return kevent(kq, changes, change_count, events, event_count, timeout);
}

static int seam_kqueue(void)
{
    if (atomic_exchange(&fail_kqueue, 0)) {
        errno = EMFILE;
        return -1;
    }
    return kqueue();
}

static int seam_pthread_create(pthread_t *thread, const pthread_attr_t *attr,
                               void *(*start)(void *), void *argument)
{
    if (atomic_exchange(&fail_thread, 0))
        return EAGAIN;
    return pthread_create(thread, attr, start, argument);
}

static int seam_close(int fd)
{
    if (atomic_exchange(&leak_descriptor, 0))
        fcntl(fd, F_DUPFD_CLOEXEC, 0);
    return close(fd);
}

static void *seam_malloc(size_t size)
{
    int before = atomic_load(&fail_malloc_in);
    if (before > 0 && atomic_fetch_sub(&fail_malloc_in, 1) == 1) {
        errno = ENOMEM;
        return NULL;
    }
    atomic_fetch_add(&allocations, 1);
    return malloc(size);
}

static void *seam_calloc(size_t count, size_t size)
{
    if (atomic_exchange(&fail_calloc, 0)) {
        errno = ENOMEM;
        return NULL;
    }
    atomic_fetch_add(&allocations, 1);
    return calloc(count, size);
}

static void seam_free(void *memory)
{
    if (memory)
        atomic_fetch_sub(&allocations, 1);
    free(memory);
}

/* ---- Tools ---- */

static uint64_t base_seed;
static int quiet;           /* a sabotaged check is expected to fail */
static int patience = DEADLINE_MS;

#define EXPECT(condition)                                                   \
    do {                                                                    \
        if (!(condition)) {                                                 \
            if (!quiet)                                                     \
                fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__,          \
                        #condition);                                        \
            return 0;                                                       \
        }                                                                   \
    } while (0)

/* The test cannot go on; no property of the relay is meant. */
#define NEED(condition)                                                     \
    do {                                                                    \
        if (!(condition)) {                                                 \
            fprintf(stderr, "%s:%d: %s: %s\n", __FILE__, __LINE__,          \
                    #condition, strerror(errno));                           \
            exit(1);                                                        \
        }                                                                   \
    } while (0)

static int open_descriptors(void)
{
    int count = 0;
    for (int fd = 0; fd < getdtablesize(); fd++)
        count += fcntl(fd, F_GETFD) != -1;
    return count;
}

enum family { UNIX_SOCKETS, TCP_SOCKETS };

/* Two connected sockets: ours, and the one that the relay gets. */
struct pair {
    int ours;
    int relays;
};

static struct pair connected(enum family family)
{
    int fds[2];
    if (family == UNIX_SOCKETS) {
        NEED(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    } else {
        struct sockaddr_in address = {
            .sin_len = sizeof(address), .sin_family = AF_INET,
            .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
        socklen_t size = sizeof(address);
        int listener = socket(AF_INET, SOCK_STREAM, 0);
        fds[0] = socket(AF_INET, SOCK_STREAM, 0);
        NEED(listener >= 0 && fds[0] >= 0);
        NEED(bind(listener, (struct sockaddr *)&address, size) == 0);
        NEED(listen(listener, 1) == 0);
        NEED(getsockname(listener, (struct sockaddr *)&address, &size) == 0);
        NEED(connect(fds[0], (struct sockaddr *)&address, size) == 0);
        fds[1] = accept(listener, NULL, NULL);
        NEED(fds[1] >= 0);
        close(listener);
    }
    int one = 1;
    NEED(setsockopt(fds[0], SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) == 0);
    NEED(fcntl(fds[0], F_SETFL, O_NONBLOCK) == 0);
    return (struct pair){fds[0], fds[1]};
}

static void reset_ours(int fd)
{
    struct linger linger = {.l_onoff = 1, .l_linger = 0};
    NEED(setsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, sizeof(linger)) == 0);
    close(fd);
}

/* A report arrives on the queue and is waited for on this thread. */
struct report {
    dispatch_semaphore_t arrived;
    atomic_int count;
    struct service_relay_end end;
};

static void on_end(void *context, const struct service_relay_end *end)
{
    struct report *report = context;
    report->end = *end;
    atomic_fetch_add(&report->count, 1);
    dispatch_semaphore_signal(report->arrived);
}

static void report_init(struct report *report)
{
    memset(report, 0, sizeof(*report));
    report->arrived = dispatch_semaphore_create(0);
}

static int report_wait(struct report *report)
{
    return dispatch_semaphore_wait(
               report->arrived,
               dispatch_time(DISPATCH_TIME_NOW,
                             (int64_t)patience * 1000000)) == 0;
}

struct fixture {
    dispatch_queue_t queue;
    struct service_relay *relay;
    struct service_relay_meter meter;
    struct service_relay_limits limits;
};

static void set_up(struct fixture *f)
{
    static const struct service_relay_limits LIMITS =
        SERVICE_RELAY_LIMITS_DEFAULT;
    if (f->limits.drain_ms == 0)
        f->limits = LIMITS;
    if (atomic_load(&no_drain))
        f->limits.drain_bytes = 1;
    f->queue = dispatch_queue_create("owner", DISPATCH_QUEUE_SERIAL);
    f->meter.limit = 1000;
    NEED(service_relay_create(f->queue, &f->limits, &f->relay) == 0);
}

static void no_operation(void *context)
{
    (void)context;
}

static void tear_down(struct fixture *f)
{
    service_relay_destroy(f->relay);
    dispatch_sync_f(f->queue, NULL, no_operation);
    dispatch_release(f->queue);
}

static void forward_promised(struct fixture *f, int client, int server,
                             unsigned promised, struct report *report)
{
    report_init(report);
    if (atomic_load(&no_promise))
        promised = 0;
    NEED(service_relay_slot_take(&f->meter) == 0);
    NEED(service_relay_open(f->relay, client, server, promised, &f->meter,
                            on_end, report) == 0);
}

static void forward(struct fixture *f, int client, int server,
                    struct report *report)
{
    forward_promised(f, client, server, 0, report);
}

/* Byte `position` of the stream that `seed` names. */
static uint8_t stream_byte(uint64_t seed, uint64_t position)
{
    uint64_t z = seed + (position >> 3) * UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)) * UINT64_C(0x94d049bb133111eb);
    return (uint8_t)(z >> ((position & 7) * 8));
}

static void stream_fill(uint64_t seed, uint64_t position, uint8_t *data,
                        size_t size)
{
    for (size_t i = 0; i < size; i++)
        data[i] = stream_byte(seed, position + i);
}

/* One of our sockets: sends a stream, then half-closes, and expects another
 * stream and its end. */
struct endpoint {
    int fd;
    uint64_t send_seed, send_length, sent;
    uint64_t receive_seed, receive_length, received;
    int reads_last; /* reads nothing before everything is sent */
    int shut, ended, wrong;
    int error;      /* of a read, such as ECONNRESET */
};

static void endpoint_move(struct endpoint *e, short events)
{
    static uint8_t data[65536], expected[65536];
    if ((events & (POLLOUT | POLLHUP | POLLERR)) && !e->shut) {
        size_t size = e->send_length - e->sent < sizeof(data)
                          ? (size_t)(e->send_length - e->sent) : sizeof(data);
        stream_fill(e->send_seed, e->sent, data, size);
        ssize_t n = size ? write(e->fd, data, size) : 0;
        if (n > 0)
            e->sent += (uint64_t)n;
        else if (n < 0 && errno != EAGAIN)
            e->wrong = 1;
        if (e->sent == e->send_length) {
            e->shut = 1;
            if (shutdown(e->fd, SHUT_WR) != 0)
                e->wrong = 1;
        }
    }
    if ((events & (POLLIN | POLLHUP | POLLERR)) && !e->ended &&
        (!e->reads_last || e->shut)) {
        ssize_t n = read(e->fd, data, sizeof(data));
        if (n > 0) {
            stream_fill(e->receive_seed, e->received, expected, (size_t)n);
            e->received += (uint64_t)n;
            if (e->received > e->receive_length ||
                memcmp(data, expected, (size_t)n) != 0)
                e->wrong = 1;
        } else if (n == 0) {
            e->ended = 1;
        } else if (errno != EAGAIN) {
            e->error = errno;
            e->ended = 1;
        }
    }
}

static int endpoint_ok(const struct endpoint *e)
{
    return e->shut && e->ended && !e->wrong && !e->error &&
           e->received == e->receive_length;
}

/* Moves all endpoints until each has sent and received everything. */
static int run_endpoints(struct endpoint *endpoints, size_t count)
{
    struct pollfd *polls = calloc(count, sizeof(*polls));
    NEED(polls);
    int moving = 1, failed = 0;
    while (moving && !failed) {
        moving = 0;
        for (size_t i = 0; i < count; i++) {
            struct endpoint *e = &endpoints[i];
            polls[i].fd = e->shut && e->ended ? -1 : e->fd;
            polls[i].events = (short)((e->shut ? 0 : POLLOUT) |
                                      (e->ended || (e->reads_last && !e->shut)
                                           ? 0 : POLLIN));
            polls[i].revents = 0;
            moving |= polls[i].fd >= 0;
            failed |= e->wrong;
        }
        if (moving && !failed) {
            int ready = poll(polls, (nfds_t)count, patience);
            failed = ready == 0;
            for (size_t i = 0; i < count && ready > 0; i++)
                if (polls[i].revents)
                    endpoint_move(&endpoints[i], polls[i].revents);
        }
    }
    free(polls);
    for (size_t i = 0; i < count; i++)
        failed |= !endpoint_ok(&endpoints[i]);
    return !failed;
}

/* Two endpoints that send each other the given lengths. */
static void exchange(struct endpoint e[2], int client, int server,
                     uint64_t seed, uint64_t to_server, uint64_t to_client)
{
    e[0] = (struct endpoint){.fd = client, .send_seed = seed,
                             .send_length = to_server,
                             .receive_seed = ~seed,
                             .receive_length = to_client};
    e[1] = (struct endpoint){.fd = server, .send_seed = ~seed,
                             .send_length = to_client,
                             .receive_seed = seed,
                             .receive_length = to_server};
}

/* Reads until the end, `size` bytes, or an error. The count, or -1 with the
 * errno; ETIMEDOUT for a hang. *ended tells whether the end came. */
static ssize_t receive(int fd, void *data, size_t size, int *ended)
{
    size_t done = 0;
    *ended = 0;
    while (done < size) {
        struct pollfd p = {.fd = fd, .events = POLLIN};
        if (poll(&p, 1, patience) != 1) {
            errno = ETIMEDOUT;
            return -1;
        }
        ssize_t n = read(fd, (char *)data + done, size - done);
        if (n == 0) {
            *ended = 1;
            break;
        }
        if (n < 0 && errno != EAGAIN)
            return -1;
        done += n > 0 ? (size_t)n : 0;
    }
    return (ssize_t)done;
}

static int send_text(int fd, const char *text)
{
    return write(fd, text, strlen(text)) == (ssize_t)strlen(text);
}

static int receives_text(int fd, const char *text)
{
    char data[256];
    int ended;
    size_t size = strlen(text);
    return receive(fd, data, size, &ended) == (ssize_t)size &&
           memcmp(data, text, size) == 0;
}

static int receives_end(int fd)
{
    char byte;
    int ended;
    return receive(fd, &byte, 1, &ended) == 0 && ended;
}

static int receives_reset(int fd)
{
    char data[4096];
    int ended;
    ssize_t n;
    do {
        n = receive(fd, data, sizeof(data), &ended);
    } while (n > 0 && !ended);
    return n < 0 && errno == ECONNRESET;
}

/* ---- Checks ---- */

static int large_payloads(enum family client_family, enum family server_family,
                          uint64_t to_server, uint64_t to_client,
                          int reads_last)
{
    struct fixture f = {0};
    struct report report;
    struct endpoint e[2];
    set_up(&f);
    struct pair client = connected(client_family);
    struct pair server = connected(server_family);
    exchange(e, client.ours, server.ours, base_seed, to_server, to_client);
    e[0].reads_last = reads_last;
    forward(&f, client.relays, server.relays, &report);
    int moved = run_endpoints(e, 2);
    int reported = moved && report_wait(&report);
    close(client.ours);
    close(server.ours);
    tear_down(&f);
    EXPECT(moved);
    EXPECT(reported && atomic_load(&report.count) == 1);
    EXPECT(report.end.error == 0);
    EXPECT(report.end.to_server == to_server);
    EXPECT(report.end.to_client == to_client);
    EXPECT((report.end.last_activity_ms != 0) == (to_server + to_client > 0));
    EXPECT(atomic_load(&f.meter.to_server) == to_server);
    EXPECT(atomic_load(&f.meter.to_client) == to_client);
    EXPECT(atomic_load(&f.meter.last_activity_ms) ==
           report.end.last_activity_ms);
    EXPECT(atomic_load(&f.meter.used) == 0);
    EXPECT(atomic_load(&f.meter.forwarded) == 1);
    dispatch_release(report.arrived);
    return 1;
}

static int payloads_arrive_unchanged(void)
{
    static const enum family FAMILIES[][2] = {
        {TCP_SOCKETS, UNIX_SOCKETS},
        {UNIX_SOCKETS, UNIX_SOCKETS},
        {TCP_SOCKETS, TCP_SOCKETS},
    };
    for (size_t i = 0; i < 3; i++) {
        enum family client = FAMILIES[i][0], server = FAMILIES[i][1];
        EXPECT(large_payloads(client, server, 24 << 20, 16 << 20, 0));
        EXPECT(large_payloads(client, server, 0, 3 << 20, 0));
        EXPECT(large_payloads(client, server, 3 << 20, 1, 0));
        EXPECT(large_payloads(client, server, 0, 0, 0));
        EXPECT(large_payloads(client, server, SERVICE_RELAY_CHUNK,
                              SERVICE_RELAY_CHUNK + 1, 0));
        /* The client reads the answer only when its request is through. */
        EXPECT(large_payloads(client, server, 8 << 20, 100000, 1));
    }
    return 1;
}

static int interrupted_and_short_calls_lose_nothing(void)
{
    atomic_store(&choppy, 1);
    int ok = large_payloads(TCP_SOCKETS, UNIX_SOCKETS, 2 << 20, 3 << 20, 0) &&
             large_payloads(UNIX_SOCKETS, TCP_SOCKETS, 3 << 20, 1 << 20, 1);
    atomic_store(&choppy, 0);
    EXPECT(ok);
    return 1;
}

/* Each side ends its input first, and the other direction goes on. */
static int half_closes_pass_in_both_directions(void)
{
    for (int first = 0; first < 2; first++) {
        for (int family = 0; family < 2; family++) {
            struct fixture f = {0};
            struct report report;
            set_up(&f);
            struct pair client = connected((enum family)family);
            struct pair server = connected((enum family)family);
            int a = first == 0 ? client.ours : server.ours;
            int b = first == 0 ? server.ours : client.ours;
            forward(&f, client.relays, server.relays, &report);
            int ok = send_text(a, "question") && shutdown(a, SHUT_WR) == 0 &&
                     receives_text(b, "question") && receives_end(b);
            /* The other direction is untouched, for as long as it takes. */
            for (int i = 0; i < 3; i++)
                ok = ok && send_text(b, "part") && receives_text(a, "part");
            ok = ok && atomic_load(&report.count) == 0 &&
                 atomic_load(&f.meter.used) == 1;
            close(b);
            ok = ok && receives_end(a) && report_wait(&report);
            close(a);
            tear_down(&f);
            EXPECT(ok);
            EXPECT(report.end.error == 0);
            EXPECT((first == 0 ? report.end.to_server
                               : report.end.to_client) == 8);
            EXPECT((first == 0 ? report.end.to_client
                               : report.end.to_server) == 12);
            dispatch_release(report.arrived);
        }
    }
    return 1;
}

/* A reset in the middle must not look like a complete answer. */
static int resets_are_passed_on_as_resets(void)
{
    for (int who = 0; who < 2; who++) {
        struct fixture f = {0};
        struct report report;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(TCP_SOCKETS);
        int gone = who == 0 ? client.ours : server.ours;
        int left = who == 0 ? server.ours : client.ours;
        forward(&f, client.relays, server.relays, &report);
        int ok = send_text(gone, "part of it") &&
                 receives_text(left, "part of it");
        reset_ours(gone);
        ok = ok && receives_reset(left) && report_wait(&report);
        close(left);
        tear_down(&f);
        EXPECT(ok);
        EXPECT(report.end.error == ECONNRESET);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* The same while the relay holds bytes for the side that resets, so that a
 * write and not a read finds out. */
static int a_reset_of_a_slow_reader_is_passed_on(void)
{
    /* What was still unsent to it is no reason to wait for it. */
    struct fixture f = {.limits = {.drain_bytes = 1,
                                   .drain_ms = 10 * DEADLINE_MS,
                                   .answers = 1}};
    struct report report;
    static uint8_t data[1 << 20];
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(TCP_SOCKETS);
    forward(&f, client.relays, server.relays, &report);
    struct pollfd p = {.fd = server.ours, .events = POLLOUT};
    size_t sent = 0;
    while (poll(&p, 1, 100) == 1 && sent < (64u << 20)) {
        ssize_t n = write(server.ours, data, sizeof(data));
        sent += n > 0 ? (size_t)n : 0;
    }
    reset_ours(client.ours);
    int ok = receives_reset(server.ours) && report_wait(&report);
    close(server.ours);
    tear_down(&f);
    EXPECT(sent < (64u << 20)); /* backpressure */
    EXPECT(ok);
    EXPECT(report.end.error == ECONNRESET);
    dispatch_release(report.arrived);
    return 1;
}

/* The system may hand the reset to the write, so that reading ends as if the
 * side had closed: the last bytes still count, then the reset is passed on. */
static int a_reset_that_a_write_consumed_is_passed_on(void)
{
    struct fixture f = {0};
    struct report report;
    set_up(&f);
    struct pair client = connected(UNIX_SOCKETS);
    struct pair server = connected(TCP_SOCKETS);
    forward(&f, client.relays, server.relays, &report);
    int ok = send_text(client.ours, "a") && receives_text(server.ours, "a");
    atomic_store(&fail_write, ECONNRESET);
    ok = ok && send_text(server.ours, "lost");
    struct pollfd p = {.fd = -1};
    for (int i = 0; ok && atomic_load(&fail_write) && i < patience; i++)
        poll(&p, 1, 1);
    ok = ok && send_text(client.ours, "last") &&
         receives_text(server.ours, "last");
    close(client.ours);
    ok = ok && receives_reset(server.ours) && report_wait(&report);
    close(server.ours);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(report.end.error == ECONNRESET && report.end.to_server == 5);
    dispatch_release(report.arrived);
    return 1;
}

/* A server that answers early and closes without reading the request: the
 * client gets the whole answer although it is still sending. */
static int an_early_answer_survives_a_large_request(void)
{
    for (int family = 0; family < 2; family++) {
        struct fixture f = {0};
        struct report report;
        static uint8_t body[8 << 20];
        char answer[64];
        int ended = 0;
        set_up(&f);
        struct pair client = connected((enum family)family);
        struct pair server = connected(UNIX_SOCKETS);
        forward(&f, client.relays, server.relays, &report);
        int ok = send_text(client.ours, "x") && receives_text(server.ours, "x");
        ok = ok && send_text(server.ours, "too large");
        close(server.ours);
        size_t sent = 0;
        while (ok && sent < sizeof(body)) {
            struct pollfd p = {.fd = client.ours, .events = POLLOUT};
            ok = poll(&p, 1, patience) == 1;
            ssize_t n = ok ? write(client.ours, body + sent,
                                   sizeof(body) - sent) : 0;
            ok = ok && (n >= 0 || errno == EAGAIN);
            sent += n > 0 ? (size_t)n : 0;
        }
        ok = ok && receive(client.ours, answer, sizeof(answer), &ended) == 9 &&
             ended && memcmp(answer, "too large", 9) == 0;
        close(client.ours);
        ok = ok && report_wait(&report);
        tear_down(&f);
        EXPECT(ok);
        EXPECT(report.end.error == EPIPE && report.end.to_client == 9);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* One connection whose client does not read holds a bounded amount, uses no
 * processor time, and does not touch the others. */
static int a_slow_reader_slows_only_itself(void)
{
    struct fixture f = {0};
    struct report slow_report, quick_report;
    struct endpoint slow[2], quick[2];
    enum { LENGTH = 32 << 20 };
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    exchange(slow, client.ours, server.ours, base_seed + 1, 0, LENGTH);
    forward(&f, client.relays, server.relays, &slow_report);

    struct pollfd p = {.fd = server.ours, .events = POLLOUT};
    while (poll(&p, 1, 100) == 1 && slow[1].sent < LENGTH)
        endpoint_move(&slow[1], POLLOUT);
    uint64_t taken = slow[1].sent;

    struct pair client2 = connected(TCP_SOCKETS);
    struct pair server2 = connected(UNIX_SOCKETS);
    exchange(quick, client2.ours, server2.ours, base_seed + 2, 4 << 20,
             4 << 20);
    forward(&f, client2.relays, server2.relays, &quick_report);
    int ok = run_endpoints(quick, 2) && report_wait(&quick_report);

    /* Nothing can move now. The window only gives a busy loop time to show;
     * a few last turns are fine. */
    unsigned long before = atomic_load(&turns);
    poll(NULL, 0, 100);
    unsigned long woke = atomic_load(&turns) - before;

    ok = ok && run_endpoints(slow, 2) && report_wait(&slow_report);
    close(client.ours);
    close(server.ours);
    close(client2.ours);
    close(server2.ours);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(taken < LENGTH);
    EXPECT(woke < 100); /* a busy loop turns thousands of times */
    EXPECT(slow_report.end.error == 0 && slow_report.end.to_client == LENGTH);
    dispatch_release(slow_report.arrived);
    dispatch_release(quick_report.arrived);
    return 1;
}

static int many_connections_at_once(void)
{
    enum { COUNT = 200 };
    static struct endpoint e[2 * COUNT];
    static struct report reports[COUNT];
    struct fixture f = {0};
    uint64_t total = 0;
    set_up(&f);
    for (int i = 0; i < COUNT; i++) {
        struct pair client = connected(i % 2 ? TCP_SOCKETS : UNIX_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        uint64_t seed = base_seed + 100 + (uint64_t)i;
        uint64_t to_server = (stream_byte(seed, 1000) * UINT64_C(997));
        uint64_t to_client = (stream_byte(seed, 1001) * UINT64_C(1499));
        exchange(&e[2 * i], client.ours, server.ours, seed, to_server,
                 to_client);
        total += to_server;
        forward(&f, client.relays, server.relays, &reports[i]);
    }
    int all_open = atomic_load(&f.meter.used) == COUNT;
    int ok = run_endpoints(e, 2 * COUNT);
    for (int i = 0; i < COUNT; i++)
        ok = ok && report_wait(&reports[i]) && reports[i].end.error == 0 &&
             reports[i].end.to_server == e[2 * i].send_length &&
             reports[i].end.to_client == e[2 * i].receive_length;
    for (int i = 0; i < 2 * COUNT; i++)
        close(e[i].fd);
    tear_down(&f);
    EXPECT(all_open && ok);
    EXPECT(atomic_load(&f.meter.to_server) == total);
    EXPECT(atomic_load(&f.meter.used) == 0);
    for (int i = 0; i < COUNT; i++)
        dispatch_release(reports[i].arrived);
    return 1;
}

static int the_limit_refuses_only_new_connections(void)
{
    struct fixture f = {0};
    struct report reports[3];
    struct pair clients[3], servers[3];
    set_up(&f);
    f.meter.limit = 3;
    for (int i = 0; i < 3; i++) {
        clients[i] = connected(UNIX_SOCKETS);
        servers[i] = connected(UNIX_SOCKETS);
        forward(&f, clients[i].relays, servers[i].relays, &reports[i]);
    }
    int refused = service_relay_slot_take(&f.meter) == -1;
    int ok = 1;
    for (int i = 0; i < 3; i++)
        ok = ok && send_text(clients[i].ours, "still here") &&
             receives_text(servers[i].ours, "still here");
    close(clients[0].ours);
    close(servers[0].ours);
    ok = ok && report_wait(&reports[0]) &&
         service_relay_slot_take(&f.meter) == 0 &&
         service_relay_slot_take(&f.meter) == -1;
    service_relay_slot_give(&f.meter);
    for (int i = 1; i < 3; i++) {
        close(clients[i].ours);
        close(servers[i].ours);
    }
    tear_down(&f);
    EXPECT(refused && ok);
    EXPECT(atomic_load(&f.meter.used) == 0);
    for (int i = 0; i < 3; i++)
        dispatch_release(reports[i].arrived);
    return 1;
}

static int post_gets_503(struct fixture *f, enum family family, size_t length)
{
    static const char EXPECTED[] =
        "HTTP/1.1 503 Service Unavailable\r\n"
        "Content-Type: text/plain; charset=utf-8\r\n"
        "Content-Length: 8\r\n"
        "Retry-After: 4\r\n"
        "Cache-Control: no-store\r\n"
        "Connection: close\r\n"
        "\r\n"
        "refused\n";
    char head[128], answer[1024];
    static uint8_t body[8 << 20];
    int ended;
    struct pair client = connected(family);
    service_relay_answer(f->relay, client.relays, SERVICE_RELAY_HTTP,
                         SERVICE_RELAY_REFUSED, 3001);
    snprintf(head, sizeof(head),
             "POST /upload HTTP/1.1\r\nHost: web\r\nContent-Length: %zu\r\n\r\n",
             length);
    int ok = send_text(client.ours, head);
    /* The whole body first, like a client that does not look for an answer
     * while it sends. */
    size_t sent = 0;
    while (ok && sent < length) {
        struct pollfd p = {.fd = client.ours, .events = POLLOUT};
        ok = poll(&p, 1, patience) == 1;
        ssize_t n = ok ? write(client.ours, body + sent, length - sent) : 0;
        ok = ok && (n >= 0 || errno == EAGAIN);
        sent += n > 0 ? (size_t)n : 0;
    }
    ssize_t n = ok ? receive(client.ours, answer, sizeof(answer), &ended) : -1;
    close(client.ours);
    EXPECT(ok);
    EXPECT(n == (ssize_t)strlen(EXPECTED) && ended);
    EXPECT(memcmp(answer, EXPECTED, (size_t)n) == 0);
    return 1;
}

static int http_clients_read_503(void)
{
    struct fixture f = {0};
    set_up(&f);
    int ok = 1;
    for (int family = 0; family < 2; family++) {
        ok = ok && post_gets_503(&f, (enum family)family, 8 << 20);
        ok = ok && post_gets_503(&f, (enum family)family, 0);
    }
    tear_down(&f);
    EXPECT(ok);
    return 1;
}

static int answers_name_only_the_kind_of_reason(void)
{
    static const char *const NAMES[] = {"notAllowed", "stopped", "refused",
                                        "failed", "busy"};
    struct fixture f = {0};
    set_up(&f);
    int ok = 1;
    for (int reason = 0; reason < 5; reason++) {
        char want[64], got[512];
        int ended = 0;
        struct pair http = connected(TCP_SOCKETS);
        service_relay_answer(f.relay, http.relays, SERVICE_RELAY_HTTP,
                             (enum service_relay_reason)reason, 0);
        ok = ok && send_text(http.ours, "GET / HTTP/1.1\r\n\r\n");
        ssize_t n = receive(http.ours, got, sizeof(got) - 1, &ended);
        got[n > 0 ? n : 0] = '\0';
        const char *body = strstr(got, "\r\n\r\n");
        snprintf(want, sizeof(want), "\r\n\r\n%s\n", NAMES[reason]);
        ok = ok && ended && body && strcmp(body, want) == 0 &&
             strstr(got, "\r\nRetry-After: 1\r\n");
        close(http.ours);

        /* A service that asked through mesh.sock hears it at once. */
        struct pair internal = connected(UNIX_SOCKETS);
        service_relay_answer(f.relay, internal.relays, SERVICE_RELAY_INTERNAL,
                             (enum service_relay_reason)reason, 5000);
        snprintf(want, sizeof(want), "{\"ok\":false,\"reason\":\"%s\"}\n",
                 NAMES[reason]);
        ok = ok && receives_text(internal.ours, want) &&
             receives_end(internal.ours);
        close(internal.ours);

        struct pair tcp = connected(TCP_SOCKETS);
        service_relay_answer(f.relay, tcp.relays, SERVICE_RELAY_TCP,
                             (enum service_relay_reason)reason, 5000);
        ok = ok && receives_end(tcp.ours);
        close(tcp.ours);
    }
    tear_down(&f);
    EXPECT(ok);
    return 1;
}

/* No answer before there is a request, and only so many at once. */
static int answers_wait_for_a_request(void)
{
    struct fixture f = {.limits = {.drain_bytes = 1 << 20,
                                   .drain_ms = 10 * DEADLINE_MS,
                                   .answers = 2}};
    struct pair clients[3];
    char byte;
    set_up(&f);
    for (int i = 0; i < 3; i++) {
        clients[i] = connected(UNIX_SOCKETS);
        service_relay_answer(f.relay, clients[i].relays, SERVICE_RELAY_HTTP,
                             SERVICE_RELAY_FAILED, 1000);
    }
    int ok = receives_end(clients[2].ours);
    /* The first two are with the relay's thread once a later connection was
     * answered; the limit is free again when one of them has ended. */
    ok = ok && send_text(clients[1].ours, "GET / HTTP/1.1\r\n\r\n") &&
         receives_text(clients[1].ours, "HTTP/1.1 503 ");
    ok = ok && read(clients[0].ours, &byte, 1) == -1 && errno == EAGAIN;
    ok = ok && send_text(clients[0].ours, "G") &&
         receives_text(clients[0].ours, "HTTP/1.1 503 ");
    for (int i = 0; i < 3; i++)
        close(clients[i].ours);
    tear_down(&f);
    EXPECT(ok);
    return 1;
}

static int answers_end_in_time_and_size(void)
{
    struct fixture f = {.limits = {.drain_bytes = 1 << 20, .drain_ms = 300,
                                   .answers = 2}};
    set_up(&f);
    /* One never sends anything: it is closed without an answer. */
    struct pair silent = connected(UNIX_SOCKETS);
    service_relay_answer(f.relay, silent.relays, SERVICE_RELAY_HTTP,
                         SERVICE_RELAY_FAILED, 1000);
    int ok = receives_end(silent.ours);
    close(silent.ours);

    /* One never stops sending. */
    struct pair endless = connected(UNIX_SOCKETS);
    static uint8_t data[1 << 16];
    service_relay_answer(f.relay, endless.relays, SERVICE_RELAY_HTTP,
                         SERVICE_RELAY_FAILED, 1000);
    size_t sent = 0;
    int cut = 0;
    while (ok && !cut && sent < (64u << 20)) {
        struct pollfd p = {.fd = endless.ours, .events = POLLOUT};
        ok = poll(&p, 1, patience) == 1;
        ssize_t n = write(endless.ours, data, sizeof(data));
        sent += n > 0 ? (size_t)n : 0;
        cut = n < 0 && errno == EPIPE;
    }
    close(endless.ours);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(cut);
    return 1;
}

static int cancelling_ends_what_was_open(void)
{
    enum { COUNT = 20 };
    struct fixture f = {0};
    struct report reports[COUNT], later_report;
    struct pair clients[COUNT], servers[COUNT];
    set_up(&f);
    int ok = 1;
    for (int i = 0; i < COUNT; i++) {
        clients[i] = connected(TCP_SOCKETS);
        servers[i] = connected(UNIX_SOCKETS);
        forward(&f, clients[i].relays, servers[i].relays, &reports[i]);
        ok = ok && send_text(servers[i].ours, "half an ans") &&
             receives_text(clients[i].ours, "half an ans");
    }
    struct pair waiting = connected(UNIX_SOCKETS);
    service_relay_answer(f.relay, waiting.relays, SERVICE_RELAY_HTTP,
                         SERVICE_RELAY_FAILED, 1000);
    service_relay_cancel_all(f.relay);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    forward(&f, client.relays, server.relays, &later_report);
    for (int i = 0; i < COUNT; i++) {
        ok = ok && report_wait(&reports[i]) &&
             reports[i].end.error == ECANCELED &&
             receives_reset(clients[i].ours) && receives_end(servers[i].ours);
        close(clients[i].ours);
        close(servers[i].ours);
    }
    /* A connection that came later and an answer are left alone. */
    ok = ok && send_text(client.ours, "later") &&
         receives_text(server.ours, "later") &&
         send_text(waiting.ours, "GET / HTTP/1.1\r\n\r\n") &&
         receives_text(waiting.ours, "HTTP/1.1 503 ");
    close(waiting.ours);
    int before_destroy = atomic_load(&later_report.count);
    /* Destroying the relay ends the rest, and reports it. */
    service_relay_destroy(f.relay);
    ok = ok && report_wait(&later_report) &&
         later_report.end.error == ECANCELED && receives_reset(client.ours) &&
         receives_end(server.ours);
    close(client.ours);
    close(server.ours);
    dispatch_sync_f(f.queue, NULL, no_operation);
    dispatch_release(f.queue);
    EXPECT(ok && before_destroy == 0);
    EXPECT(atomic_load(&f.meter.used) == 0);
    for (int i = 0; i < COUNT; i++) {
        EXPECT(atomic_load(&reports[i].count) == 1);
        dispatch_release(reports[i].arrived);
    }
    dispatch_release(later_report.arrived);
    return 1;
}

/* ---- A VM's sockets, and a VM that is off ---- */

static void end_watch(void)
{
    atomic_store(&last_look, 0);
    atomic_store(&first_look, 0);
}

/* Waits until the relay has seen an end of output since end_watch() and has
 * found it standing alone after the time it gives an abort to show. */
static int end_confirmed(void)
{
    for (int i = 0; i < patience; i++) {
        unsigned long long first = atomic_load(&first_look);
        if (first && atomic_load(&last_look) > first + END_CHECK_MS - 1)
            return 1;
        poll(NULL, 0, 1);
    }
    return 0;
}

/* A client whose kernel takes little, and a server whose socket takes a whole
 * answer, so that a client that does not read leaves most of it unsent. */
static void slow_client(const struct pair *client, const struct pair *server)
{
    int small = 16384, large = 4 << 20;
    const struct { int fd, name, size; } SIZES[] = {
        {client->ours, SO_RCVBUF, small}, {client->relays, SO_SNDBUF, small},
        {server->ours, SO_SNDBUF, large}, {server->relays, SO_RCVBUF, large}};
    for (int i = 0; i < 4; i++)
        NEED(setsockopt(SIZES[i].fd, SOL_SOCKET, SIZES[i].name,
                        &SIZES[i].size, sizeof(int)) == 0);
}

/* The whole of a stream into a socket whose other end the relay holds. */
static int send_stream(int fd, uint64_t seed, size_t length)
{
    static uint8_t data[65536];
    for (size_t sent = 0; sent < length;) {
        size_t part = length - sent < sizeof(data) ? length - sent
                                                   : sizeof(data);
        struct pollfd p = {.fd = fd, .events = POLLOUT};
        stream_fill(seed, sent, data, part);
        if (poll(&p, 1, patience) != 1)
            return 0;
        ssize_t n = write(fd, data, part);
        if (n < 0 && errno != EAGAIN)
            return 0;
        sent += n > 0 ? (size_t)n : 0;
    }
    return 1;
}

/* Reads the stream to its end: 0, or the error that came instead. *length is
 * what arrived; -1 when a byte is wrong. */
static int receive_stream(int fd, uint64_t seed, size_t *length)
{
    static uint8_t data[65536], expected[65536];
    int ended;
    *length = 0;
    for (;;) {
        ssize_t n = receive(fd, data, 1, &ended);
        if (n < 0 || ended)
            return n < 0 ? errno : 0;
        ssize_t more = read(fd, data + 1, sizeof(data) - 1);
        if (more < 0 && errno != EAGAIN)
            return errno; /* told once */
        size_t part = 1 + (more > 0 ? (size_t)more : 0);
        stream_fill(seed, *length, expected, part);
        if (memcmp(data, expected, part) != 0)
            return -1;
        *length += part;
    }
}

/* Requirement 2.8 at the end of a VM: the service sent its whole answer and
 * ended, the VM went off, and the client reads only now. Every byte and a
 * proper end must arrive. */
static int a_finished_answer_survives_the_end_of_the_vm(void)
{
    static const size_t LENGTHS[] = {0, 1, 100000, 3000000};
    for (size_t i = 0; i < sizeof(LENGTHS) / sizeof(LENGTHS[0]); i++) {
        struct fixture f = {0};
        struct report report;
        size_t got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        slow_client(&client, &server);
        forward_promised(&f, client.relays, server.relays,
                         SERVICE_RELAY_SERVER, &report);
        int ok = send_text(client.ours, "x") && receives_text(server.ours, "x");
        end_watch();
        ok = ok && send_stream(server.ours, base_seed + i, LENGTHS[i]);
        ok = ok && shutdown(server.ours, SHUT_WR) == 0;
        /* It must notice the end of output now, although a slow client keeps
         * it from reading that far; and confirm it. */
        ok = ok && end_confirmed();
        close(server.ours);
        if (atomic_load(&cancel_instead))
            service_relay_cancel_all(f.relay);
        else
            service_relay_finish_all(f.relay);
        ok = ok && receive_stream(client.ours, base_seed + i, &got) == 0;
        close(client.ours);
        ok = ok && report_wait(&report);
        tear_down(&f);
        EXPECT(ok);
        EXPECT(got == LENGTHS[i] && report.end.to_client == LENGTHS[i]);
        EXPECT(report.end.error == 0);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* Clients that neither read nor leave, or only do not leave, do not keep the
 * process: their ends are reported within the drain time. */
static int finishing_ends_in_time(void)
{
    struct fixture f = {.limits = {.drain_bytes = 1 << 20, .drain_ms = 300,
                                   .answers = 2}};
    struct report idle_report, stuck_report, later_report;
    enum { LENGTH = 3000000 };
    size_t got = 0;
    set_up(&f);
    struct pair idle = connected(TCP_SOCKETS), idle_server =
        connected(UNIX_SOCKETS);
    struct pair stuck = connected(TCP_SOCKETS), stuck_server =
        connected(UNIX_SOCKETS);
    struct pair later = connected(TCP_SOCKETS), later_server =
        connected(UNIX_SOCKETS);
    slow_client(&stuck, &stuck_server);
    forward_promised(&f, idle.relays, idle_server.relays, SERVICE_RELAY_SERVER,
                     &idle_report);
    forward_promised(&f, stuck.relays, stuck_server.relays,
                     SERVICE_RELAY_SERVER, &stuck_report);
    int ok = send_text(idle.ours, "x") && receives_text(idle_server.ours, "x");
    end_watch();
    ok = ok && send_text(idle_server.ours, "whole") &&
         shutdown(idle_server.ours, SHUT_WR) == 0 && end_confirmed();
    ok = ok && send_stream(stuck_server.ours, base_seed, LENGTH);
    close(idle_server.ours);
    close(stuck_server.ours);
    service_relay_finish_all(f.relay);
    forward_promised(&f, later.relays, later_server.relays,
                     SERVICE_RELAY_SERVER, &later_report);
    ok = ok && receives_text(idle.ours, "whole") && receives_end(idle.ours);
    ok = ok && report_wait(&idle_report) && report_wait(&stuck_report);
    int error = receive_stream(stuck.ours, base_seed, &got);
    /* One that came after the call is left alone. */
    ok = ok && send_text(later.ours, "later") &&
         receives_text(later_server.ours, "later") &&
         atomic_load(&later_report.count) == 0;
    close(idle.ours);
    close(stuck.ours);
    close(later.ours);
    close(later_server.ours);
    ok = ok && report_wait(&later_report);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(idle_report.end.error == ETIMEDOUT);
    EXPECT(stuck_report.end.error == ETIMEDOUT);
    EXPECT(error == ECONNRESET && got < LENGTH);
    dispatch_release(idle_report.arrived);
    dispatch_release(stuck_report.arrived);
    dispatch_release(later_report.arrived);
    return 1;
}

/* A client that ended its request first is not taken for the side that is
 * gone, and an outgoing connection, where the VM is the client, finishes the
 * same way. */
static int finishing_works_in_both_directions(void)
{
    struct fixture f = {0};
    struct report in_report, out_report;
    enum { LENGTH = 2000000 };
    size_t got = 0;
    set_up(&f);
    struct pair client = connected(UNIX_SOCKETS); /* through mesh.sock */
    struct pair server = connected(UNIX_SOCKETS);
    struct pair app = connected(UNIX_SOCKETS);
    struct pair target = connected(UNIX_SOCKETS);
    slow_client(&client, &server);
    const unsigned both = SERVICE_RELAY_CLIENT | SERVICE_RELAY_SERVER;
    forward_promised(&f, client.relays, server.relays, both, &in_report);
    forward_promised(&f, app.relays, target.relays, both, &out_report);
    int ok = send_text(client.ours, "ask") &&
             shutdown(client.ours, SHUT_WR) == 0 &&
             receives_text(server.ours, "ask") && receives_end(server.ours) &&
             send_stream(server.ours, base_seed, LENGTH) &&
             shutdown(server.ours, SHUT_WR) == 0;
    end_watch();
    ok = ok && send_text(app.ours, "last words") &&
         shutdown(app.ours, SHUT_WR) == 0 && end_confirmed();
    close(server.ours);
    close(app.ours);
    service_relay_finish_all(f.relay);
    ok = ok && receives_text(target.ours, "last words") &&
         receives_end(target.ours);
    /* The app is gone: what the target still says is dropped. */
    ok = ok && send_text(target.ours, "too late") &&
         shutdown(target.ours, SHUT_WR) == 0 && report_wait(&out_report);
    ok = ok && receive_stream(client.ours, base_seed, &got) == 0 &&
         report_wait(&in_report);
    close(client.ours);
    close(target.ours);
    tear_down(&f);
    EXPECT(ok && got == LENGTH);
    EXPECT(in_report.end.error == 0 && in_report.end.to_client == LENGTH);
    EXPECT(out_report.end.error == EPIPE && out_report.end.to_client == 0);
    dispatch_release(in_report.arrived);
    dispatch_release(out_report.arrived);
    return 1;
}

/* A guest that aborts, or a VM that dies, closes without ending its output.
 * Reading says "end" all the same. The client must see a reset. */
static int an_abort_of_a_vm_is_passed_on_as_a_reset(void)
{
    /* At once; with a client that has not read yet; and as a VM's process
     * reports it, the end of output first. */
    enum { AT_ONCE, SLOW_CLIENT, IN_TWO_STEPS, CASES };
    for (int i = 0; i < CASES; i++) {
        struct fixture f = {0};
        struct report report;
        size_t length = i == SLOW_CLIENT ? 3000000 : 9, got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        slow_client(&client, &server);
        forward_promised(&f, client.relays, server.relays,
                         SERVICE_RELAY_SERVER, &report);
        int ok = send_text(client.ours, "x") && receives_text(server.ours, "x");
        ok = ok && send_stream(server.ours, base_seed, length);
        end_watch();
        atomic_store(&half_for_ms, i == IN_TWO_STEPS ? 2 : 0);
        close(server.ours);
        int error = receive_stream(client.ours, base_seed, &got);
        atomic_store(&half_for_ms, 0);
        ok = ok && report_wait(&report);
        close(client.ours);
        tear_down(&f);
        EXPECT(ok);
        EXPECT(error == ECONNRESET && report.end.error == ECONNRESET);
        EXPECT(got <= length);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* The usual client reads all the time, so the reset comes while the kernel
 * still has bytes for it. It must arrive all the same: a client that is never
 * told waits for ever. */
static int a_reset_reaches_a_client_that_is_reading(void)
{
    enum { TRIES = 24 };
    for (int i = 0; i < TRIES; i++) {
        struct fixture f = {0};
        struct report report;
        int cancel = i % 2, large = 4 << 20;
        size_t length = 300000 + (size_t)i * 70001, got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        NEED(setsockopt(server.relays, SOL_SOCKET, SO_RCVBUF, &large,
                        sizeof(large)) == 0);
        NEED(setsockopt(server.ours, SOL_SOCKET, SO_SNDBUF, &large,
                        sizeof(large)) == 0);
        forward_promised(&f, client.relays, server.relays,
                         SERVICE_RELAY_SERVER, &report);
        int ok = send_stream(server.ours, base_seed, length);
        if (cancel)
            service_relay_cancel_all(f.relay);
        else
            close(server.ours);
        int error = receive_stream(client.ours, base_seed, &got);
        ok = ok && report_wait(&report);
        close(client.ours);
        if (cancel)
            close(server.ours);
        tear_down(&f);
        EXPECT(ok && got <= length);
        EXPECT(error == ECONNRESET);
        EXPECT(report.end.error == (cancel ? ECANCELED : ECONNRESET));
        dispatch_release(report.arrived);
    }
    return 1;
}

/* nginx answering 413: the output ends, the client sends on, and only then
 * the server closes. */
static int a_promised_early_answer_survives_a_large_request(void)
{
    struct fixture f = {0};
    struct report report;
    static uint8_t body[8 << 20];
    char answer[64];
    int ended = 0;
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    forward_promised(&f, client.relays, server.relays, SERVICE_RELAY_SERVER,
                     &report);
    int ok = send_text(client.ours, "x") && receives_text(server.ours, "x");
    end_watch();
    ok = ok && send_text(server.ours, "too large") &&
         shutdown(server.ours, SHUT_WR) == 0 && end_confirmed();
    close(server.ours);
    size_t sent = 0;
    while (ok && sent < sizeof(body)) {
        struct pollfd p = {.fd = client.ours, .events = POLLOUT};
        ok = poll(&p, 1, patience) == 1;
        ssize_t n = ok ? write(client.ours, body + sent, sizeof(body) - sent)
                       : 0;
        ok = ok && (n >= 0 || errno == EAGAIN);
        sent += n > 0 ? (size_t)n : 0;
    }
    ok = ok && receive(client.ours, answer, sizeof(answer), &ended) == 9 &&
         ended && memcmp(answer, "too large", 9) == 0;
    close(client.ours);
    ok = ok && report_wait(&report);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(report.end.error == EPIPE && report.end.to_client == 9);
    dispatch_release(report.arrived);
    return 1;
}

/* The owner cancels, then turns the VM off: also when the relay's thread sees
 * both at the same moment, the client gets the reset and not the end. */
static int cancelling_comes_before_the_end_of_the_vm(void)
{
    struct fixture f = {0};
    struct report report;
    gate_reached = dispatch_semaphore_create(0);
    gate_opened = dispatch_semaphore_create(0);
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    forward(&f, client.relays, server.relays, &report);
    int ok = send_text(server.ours, "half an ans") &&
             receives_text(client.ours, "half an ans");
    atomic_store(&gate_closed, 1);
    ok = ok && send_text(client.ours, "x");
    NEED(dispatch_semaphore_wait(
             gate_reached, dispatch_time(DISPATCH_TIME_NOW,
                                         (int64_t)DEADLINE_MS * 1000000)) == 0);
    unsigned before = atomic_load(&shutdowns);
    service_relay_cancel_all(f.relay);
    close(server.ours);
    dispatch_semaphore_signal(gate_opened);
    ok = ok && receives_reset(client.ours) && report_wait(&report);
    /* Not only that the reset overtook it. */
    int passed_on = atomic_load(&shutdowns) != before;
    close(client.ours);
    tear_down(&f);
    dispatch_release(gate_reached);
    dispatch_release(gate_opened);
    EXPECT(!passed_on);
    EXPECT(ok && report.end.error == ECANCELED);
    dispatch_release(report.arrived);
    return 1;
}

/* The default times of service-run together: the VM is stopped and then
 * forced off, while its cancelled connections end, or its connections finish,
 * all before launchd's ExitTimeOut of 30 s. */
static int default_limits_fit_launchd(void)
{
    static const struct service_relay_limits RELAY =
        SERVICE_RELAY_LIMITS_DEFAULT;
    static const struct service_limits MACHINE = SERVICE_LIMITS_DEFAULT;
    EXPECT(MACHINE.stop_ms + MACHINE.force_stop_ms + RELAY.drain_ms < 30000);
    EXPECT(MACHINE.stop_ms + 2 * RELAY.drain_ms < 30000);
    return 1;
}

static void wait_for_semaphore(void *context)
{
    dispatch_semaphore_wait(context, DISPATCH_TIME_FOREVER);
}

/* Bytes, cancelling and destroying do not depend on the owner's queue, which
 * in service-run is the main queue. */
static int a_blocked_owner_does_not_stop_the_relay(void)
{
    struct fixture f = {0};
    struct report report, cancelled;
    struct endpoint e[2];
    set_up(&f);
    dispatch_semaphore_t gate = dispatch_semaphore_create(0);
    dispatch_async_f(f.queue, gate, wait_for_semaphore);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    exchange(e, client.ours, server.ours, base_seed + 3, 1 << 20, 1 << 20);
    forward(&f, client.relays, server.relays, &report);
    int ok = run_endpoints(e, 2);
    struct pair client2 = connected(TCP_SOCKETS);
    struct pair server2 = connected(UNIX_SOCKETS);
    forward(&f, client2.relays, server2.relays, &cancelled);
    service_relay_cancel_all(f.relay);
    ok = ok && receives_reset(client2.ours);
    service_relay_destroy(f.relay);
    int early = atomic_load(&report.count) + atomic_load(&cancelled.count);
    dispatch_semaphore_signal(gate);
    ok = ok && report_wait(&report) && report_wait(&cancelled);
    dispatch_sync_f(f.queue, NULL, no_operation);
    dispatch_release(f.queue);
    dispatch_release(gate);
    close(client.ours);
    close(server.ours);
    close(client2.ours);
    close(server2.ours);
    EXPECT(ok && early == 0);
    EXPECT(report.end.error == 0 && cancelled.end.error == ECANCELED);
    dispatch_release(report.arrived);
    dispatch_release(cancelled.arrived);
    return 1;
}

/* A side that was gone before the relay got it raises no SIGPIPE. */
static int a_side_that_is_gone_ends_the_connection(void)
{
    for (int family = 0; family < 2; family++) {
        struct fixture f = {0};
        struct report report;
        set_up(&f);
        struct pair client = connected((enum family)family);
        struct pair server = connected((enum family)family);
        close(client.ours);
        NEED(shutdown(client.relays, SHUT_RDWR) == 0 || errno == ENOTCONN);
        int ok = send_text(server.ours, "for nobody") &&
                 shutdown(server.ours, SHUT_WR) == 0;
        forward(&f, client.relays, server.relays, &report);
        ok = ok && receives_end(server.ours) && report_wait(&report);
        close(server.ours);
        tear_down(&f);
        EXPECT(ok && report.end.to_client == 0 && report.end.error == EPIPE);
        dispatch_release(report.arrived);
    }
    return 1;
}

static int failures_leave_nothing_behind(void)
{
    struct service_relay_limits limits = SERVICE_RELAY_LIMITS_DEFAULT;
    struct service_relay *none = (struct service_relay *)&limits;
    struct fixture f = {0};
    struct report report;
    int ok = 1;

    /* Creating. */
    dispatch_queue_t queue = dispatch_queue_create("owner", NULL);
    atomic_int *const CREATE[] = {&fail_calloc, &fail_kqueue, &fail_thread};
    static const int ERRORS[] = {ENOMEM, EMFILE, EAGAIN};
    for (int i = 0; i < 3; i++) {
        atomic_store(CREATE[i], 1);
        ok = ok && service_relay_create(queue, &limits, &none) == -1 &&
             errno == ERRORS[i] && none == NULL;
    }
    dispatch_release(queue);
    service_relay_destroy(NULL);
    EXPECT(ok);

    /* Opening: the caller keeps the descriptors and the slot. */
    set_up(&f);
    struct pair client = connected(UNIX_SOCKETS);
    struct pair server = connected(TCP_SOCKETS);
    int pipes[2];
    NEED(pipe(pipes) == 0);
    report_init(&report);
    NEED(service_relay_slot_take(&f.meter) == 0);
    atomic_store(&fail_calloc, 1);
    ok = service_relay_open(f.relay, client.relays, server.relays, 0,
                            &f.meter, on_end, &report) == -1 && errno == ENOMEM;
    ok = ok && service_relay_open(f.relay, client.relays, pipes[0], 0,
                                  &f.meter, on_end, &report) == -1 && errno == ENOTSOCK;
    ok = ok && service_relay_open(f.relay, -1, server.relays, 0,
                                  &f.meter, on_end, &report) == -1 && errno == EBADF;
    ok = ok && fcntl(client.relays, F_GETFD) != -1 &&
         fcntl(server.relays, F_GETFD) != -1 &&
         atomic_load(&f.meter.used) == 1 && atomic_load(&report.count) == 0;
    service_relay_slot_give(&f.meter);
    dispatch_release(report.arrived);
    close(pipes[0]);
    close(pipes[1]);
    /* An answer takes its descriptor even when memory runs out. */
    struct pair unanswered = connected(UNIX_SOCKETS);
    atomic_store(&fail_calloc, 1);
    service_relay_answer(f.relay, unanswered.relays, SERVICE_RELAY_HTTP,
                         SERVICE_RELAY_FAILED, 0);
    ok = ok && receives_end(unanswered.ours);
    close(unanswered.ours);
    close(client.ours);
    close(client.relays);
    close(server.ours);
    close(server.relays);
    EXPECT(ok);

    /* While forwarding: both sides see that something is missing. */
    for (int i = 0; i < 3; i++) {
        static const int FORWARD_ERRORS[] = {ENOMEM, ENOBUFS, ENOMEM};
        static uint8_t data[1 << 20];
        client = connected(TCP_SOCKETS);
        server = connected(TCP_SOCKETS);
        if (i == 0)
            atomic_store(&fail_malloc_in, 1); /* the first hold */
        else if (i == 1)
            atomic_store(&fail_write, ENOBUFS);
        else
            atomic_store(&fail_filter, 1);
        forward(&f, client.relays, server.relays, &report);
        /* Send until the client's side is full; it reads nothing. */
        size_t sent = 0;
        while (atomic_load(&report.count) == 0 && sent < (256u << 20)) {
            struct pollfd p = {.fd = server.ours, .events = POLLOUT};
            if (poll(&p, 1, patience) != 1)
                break;
            ssize_t n = write(server.ours, data, sizeof(data));
            if (n < 0 && errno != EAGAIN)
                break;
            sent += n > 0 ? (size_t)n : 0;
        }
        ok = ok && report_wait(&report) &&
             report.end.error == FORWARD_ERRORS[i] &&
             receives_reset(client.ours);
        close(client.ours);
        close(server.ours);
        dispatch_release(report.arrived);
        EXPECT(ok);
    }
    tear_down(&f);
    EXPECT(atomic_load(&f.meter.used) == 0);
    return 1;
}

struct check {
    const char *name;
    int (*run)(void);
};

/* Runs a check and compares descriptors and memory with those before. */
static int run_check(const struct check *check)
{
    int descriptors = open_descriptors();
    long memory = atomic_load(&allocations);
    uint64_t start = awake_ms();
    int ok = check->run();
    int lost = open_descriptors() - descriptors;
    long leaked = atomic_load(&allocations) - memory;
    if (quiet)
        return ok && lost == 0 && leaked == 0;
    if (lost || leaked)
        fprintf(stderr, "%s: %d descriptors and %ld allocations left\n",
                check->name, lost, leaked);
    printf("  %-48s %s (%" PRIu64 " ms)\n", check->name,
           ok && !lost && !leaked ? "ok" : "FAILED", awake_ms() - start);
    fflush(stdout);
    return ok && lost == 0 && leaked == 0;
}

/* Would the checks notice a relay that does not do its work? */
static int checks_notice_a_broken_relay(void)
{
    static const struct {
        const char *what;
        atomic_int *sabotage;
        struct check check;
    } CASES[] = {
        {"no half close", &no_shutdown,
         {"", half_closes_pass_in_both_directions}},
        {"close instead of reset", &no_linger,
         {"", resets_are_passed_on_as_resets}},
        {"one changed bit", &flip_byte, {"", payloads_arrive_unchanged}},
        {"close with the request unread", &no_drain,
         {"", http_clients_read_503}},
        {"early close of an answered request", &no_drain,
         {"", an_early_answer_survives_a_large_request}},
        {"a reset before all bytes left", &reset_at_once,
         {"", a_reset_reaches_a_client_that_is_reading}},
        {"cancel after the VM ended", &cancel_instead,
         {"", a_finished_answer_survives_the_end_of_the_vm}},
        {"an abort that nobody promised to tell", &no_promise,
         {"", an_abort_of_a_vm_is_passed_on_as_a_reset}},
        {"one descriptor not closed", &leak_descriptor,
         {"", many_connections_at_once}},
    };
    int ok = 1;
    quiet = 1;
    patience = 500;
    for (size_t i = 0; i < sizeof(CASES) / sizeof(CASES[0]); i++) {
        atomic_store(CASES[i].sabotage, 1);
        int noticed = !run_check(&CASES[i].check);
        atomic_store(CASES[i].sabotage, 0);
        printf("  sabotage: %-38s %s\n", CASES[i].what,
               noticed ? "noticed" : "NOT NOTICED");
        ok = ok && noticed;
    }
    return ok;
}

int main(int argc, char **argv)
{
    static const struct check CHECKS[] = {
#define CHECK(name) {#name, name}
        CHECK(payloads_arrive_unchanged),
        CHECK(interrupted_and_short_calls_lose_nothing),
        CHECK(half_closes_pass_in_both_directions),
        CHECK(resets_are_passed_on_as_resets),
        CHECK(a_reset_of_a_slow_reader_is_passed_on),
        CHECK(a_reset_that_a_write_consumed_is_passed_on),
        CHECK(an_early_answer_survives_a_large_request),
        CHECK(a_slow_reader_slows_only_itself),
        CHECK(many_connections_at_once),
        CHECK(the_limit_refuses_only_new_connections),
        CHECK(http_clients_read_503),
        CHECK(answers_name_only_the_kind_of_reason),
        CHECK(answers_wait_for_a_request),
        CHECK(answers_end_in_time_and_size),
        CHECK(cancelling_ends_what_was_open),
        CHECK(a_finished_answer_survives_the_end_of_the_vm),
        CHECK(finishing_ends_in_time),
        CHECK(finishing_works_in_both_directions),
        CHECK(an_abort_of_a_vm_is_passed_on_as_a_reset),
        CHECK(a_reset_reaches_a_client_that_is_reading),
        CHECK(a_promised_early_answer_survives_a_large_request),
        CHECK(cancelling_comes_before_the_end_of_the_vm),
        CHECK(default_limits_fit_launchd),
        CHECK(a_blocked_owner_does_not_stop_the_relay),
        CHECK(a_side_that_is_gone_ends_the_connection),
        CHECK(failures_leave_nothing_behind),
    };
    base_seed = argc > 1 ? strtoull(argv[1], NULL, 0)
                         : ((uint64_t)arc4random() << 32) | arc4random();
    printf("test_service_relay: seed %" PRIu64 "\n", base_seed);

    /* 200 connections have both ends of both sides in this process. */
    struct rlimit files;
    NEED(getrlimit(RLIMIT_NOFILE, &files) == 0);
    if (files.rlim_cur < 1024) {
        files.rlim_cur = 1024;
        NEED(setrlimit(RLIMIT_NOFILE, &files) == 0);
    }
    /* libdispatch keeps descriptors of its own once it is used. */
    struct fixture warm_up = {0};
    set_up(&warm_up);
    tear_down(&warm_up);

    int ok = 1;
    for (size_t i = 0; i < sizeof(CHECKS) / sizeof(CHECKS[0]); i++)
        ok &= run_check(&CHECKS[i]);
    ok &= checks_notice_a_broken_relay();
    puts(ok ? "test_service_relay: ok" : "test_service_relay: FAILED");
    return ok ? 0 : 1;
}
