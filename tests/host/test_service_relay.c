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
 * A VM's side speaks the frames of design.md 7.2.1, in two ways: written here
 * from that text, apart from both products (struct framing), and with the
 * relay that hamn-init itself uses (guest/init/relay.h).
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
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "../../guest/tests/init_frame_golden.h"
#include "init/relay.h"
#include "service/frame.h"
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
/* This descriptor takes no more than full_left bytes. The kernel cannot be made
 * to: it was seen to enlarge the 16 KiB buffer of a client that reads nothing
 * to 526 KiB. */
static atomic_int full_fd = -1;
static atomic_long full_left;
static atomic_int no_shutdown;   /* sabotage */
static atomic_int no_linger;
static atomic_int flip_byte;
static atomic_int leak_descriptor;
static atomic_int no_drain;
static atomic_int reset_at_once;
static atomic_uint shutdowns;    /* ends of output the relay passed on */
static atomic_uint early_resets; /* with bytes for the peer still unsent */
static atomic_int cancel_instead; /* sabotage of the test's own calls */
static atomic_int no_promise;
static atomic_int leave_unread;  /* 1: from the first held byte of a VM on */
static atomic_int stops_reading;
static atomic_long allocations;
static atomic_ulong turns;       /* how often the relay's thread woke */

static atomic_uint looks; /* the relay asks whether a promised side closed */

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
    struct sockaddr_storage own;
    socklen_t own_size = sizeof(own);
    if (atomic_load(&stops_reading) &&
        getsockname(fd, (struct sockaddr *)&own, &own_size) == 0 &&
        own.ss_family == AF_UNIX) {
        errno = EAGAIN;
        return -1;
    }
    ssize_t n = read(fd, data, size);
    if (n > 0 && atomic_exchange(&flip_byte, 0))
        ((uint8_t *)data)[n / 2] ^= 1;
    return n;
}

static ssize_t seam_write(int fd, const void *data, size_t size)
{
    if (fd == atomic_load(&full_fd)) {
        long left = atomic_load(&full_left);
        if (left == 0) {
            errno = EAGAIN;
            return -1;
        }
        size = size < (size_t)left ? size : (size_t)left;
        atomic_fetch_sub(&full_left, (long)size);
    }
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
    if (name == SO_NOSIGPIPE)
        atomic_fetch_add(&looks, 1);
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

/* Bytes that the kernel still has to send to a peer that is there. */
static int unsent_bytes(int fd)
{
    int unsent = 0;
    socklen_t size = sizeof(unsent);
    struct sockaddr_storage peer;
    socklen_t peer_size = sizeof(peer);
    return getsockopt(fd, SOL_SOCKET, SO_NWRITE, &unsent, &size) == 0 &&
           getpeername(fd, (struct sockaddr *)&peer, &peer_size) == 0
               ? unsent : 0;
}

static int seam_close(int fd)
{
    struct linger linger = {0};
    socklen_t size = sizeof(linger);
    if (getsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, &size) == 0 &&
        linger.l_onoff && linger.l_linger == 0 && unsent_bytes(fd) > 0)
        atomic_fetch_add(&early_resets, 1);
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
    if (size == SERVICE_FRAME_WINDOW_FROM_GUEST && atomic_load(&leave_unread))
        atomic_store(&stops_reading, 1);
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

static void forward_sides(struct fixture *f, int client, int server,
                          unsigned sides, struct report *report)
{
    report_init(report);
    if (atomic_load(&no_promise))
        sides &= ~(unsigned)(SERVICE_RELAY_CLIENT | SERVICE_RELAY_SERVER);
    NEED(service_relay_slot_take(&f->meter) == 0);
    NEED(service_relay_open(f->relay, client, server, sides, &f->meter,
                            on_end, report) == 0);
}

static void forward(struct fixture *f, int client, int server,
                    struct report *report)
{
    forward_sides(f, client, server, 0, report);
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

/* The VM's end of a framed connection: what it keeps besides the stream. */
struct framing {
    uint8_t in[4 + 65536]; /* of an incomplete frame, from its first byte */
    size_t in_length;
    uint8_t out[4 + 65536]; /* one frame, written in pieces */
    size_t out_length, out_at;
    size_t may_send;        /* DATA the host has allowed */
    size_t uncredited;      /* DATA taken that no CREDIT covers yet */
    uint64_t random;
    int end_queued, reset;
    int no_credit;          /* gives none, like a service that reads nothing */
    int greedy;             /* sends without waiting for CREDIT */
    int deaf_host;          /* a write failed; reading tells how it ended */
};

static struct framing *framing_new(uint64_t seed)
{
    struct framing *vm = calloc(1, sizeof(*vm));
    NEED(vm);
    vm->may_send = 262144;
    vm->random = seed;
    return vm;
}

static uint64_t framing_random(struct framing *vm, uint64_t limit)
{
    uint64_t z = vm->random += UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)) * UINT64_C(0x94d049bb133111eb);
    return (z ^ (z >> 31)) % limit;
}

/* The content is in vm->out + 4 already. */
static void frame_queue(struct framing *vm, uint8_t type, size_t size)
{
    vm->out[0] = type;
    vm->out[1] = (uint8_t)(size >> 16);
    vm->out[2] = (uint8_t)(size >> 8);
    vm->out[3] = (uint8_t)size;
    vm->out_length = 4 + size;
    vm->out_at = 0;
}

static void credit_queue(struct framing *vm, size_t credit)
{
    for (int i = 0; i < 4; i++)
        vm->out[4 + i] = (uint8_t)(credit >> (24 - 8 * i));
    vm->uncredited -= credit;
    frame_queue(vm, 2, 4);
}

/* Writes a random piece of the frame. 0 when the socket failed. */
static int frame_flush(struct framing *vm, int fd)
{
    size_t left = vm->out_length - vm->out_at;
    if (left == 0)
        return 1;
    size_t piece = framing_random(vm, 4) ? left
                                         : 1 + framing_random(vm, left);
    ssize_t n = write(fd, vm->out + vm->out_at, piece);
    vm->out_at += n > 0 ? (size_t)n : 0;
    return n >= 0 || errno == EAGAIN;
}

/* One of our sockets: sends a stream, then half-closes, and expects another
 * stream and its end. With vm it does so in frames. */
struct endpoint {
    struct framing *vm;
    int fd;
    uint64_t send_seed, send_length, sent;
    uint64_t receive_seed, receive_length, received;
    int reads_last; /* reads nothing before everything is sent */
    int shut, ended, wrong;
    int error;      /* of a read, such as ECONNRESET */
};

static int vm_wants_to_write(const struct endpoint *e)
{
    const struct framing *vm = e->vm;
    return !vm->deaf_host &&
           (vm->out_at < vm->out_length || (vm->uncredited && !vm->no_credit) ||
            (e->sent < e->send_length ? vm->may_send > 0 : !vm->end_queued));
}

static void vm_write(struct endpoint *e)
{
    struct framing *vm = e->vm;
    if (vm->out_at == vm->out_length) {
        size_t size = framing_random(vm, 3) ? 65536
                                            : 1 + framing_random(vm, 300);
        if (size > e->send_length - e->sent)
            size = (size_t)(e->send_length - e->sent);
        if (size > vm->may_send)
            size = vm->may_send;
        if (vm->uncredited && !vm->no_credit &&
            (size == 0 || framing_random(vm, 2))) {
            credit_queue(vm, framing_random(vm, 2)
                                 ? vm->uncredited
                                 : 1 + framing_random(vm, vm->uncredited));
        } else if (size > 0) {
            stream_fill(e->send_seed, e->sent, vm->out + 4, size);
            frame_queue(vm, 1, size);
            e->sent += size;
            vm->may_send -= size;
        } else if (e->sent == e->send_length && !vm->end_queued) {
            frame_queue(vm, 3, 0);
            vm->end_queued = 1;
        }
    }
    vm->deaf_host = !frame_flush(vm, e->fd);
    e->shut |= vm->end_queued && vm->out_at == vm->out_length;
}

/* One complete frame of the host. 0 when it breaks the contract. */
static int vm_take(struct endpoint *e, uint8_t type, const uint8_t *content,
                   size_t size)
{
    static uint8_t expected[65536];
    struct framing *vm = e->vm;
    size_t credit = 0;
    switch (type) {
    case 1:
        if (e->ended || size == 0 || vm->uncredited + size > 65536)
            return 0;
        stream_fill(e->receive_seed, e->received, expected, size);
        e->received += size;
        vm->uncredited += size;
        return e->received <= e->receive_length &&
               memcmp(content, expected, size) == 0;
    case 2:
        for (size_t i = 0; i < size; i++)
            credit = credit << 8 | content[i];
        vm->may_send += credit;
        return size == 4 && credit > 0 &&
               (vm->greedy || vm->may_send <= 262144);
    case 3:
        if (e->ended || size != 0)
            return 0;
        e->ended = 1;
        return 1;
    case 4:
        vm->reset = 1;
        return size == 0;
    }
    return 0;
}

/* Reads what is there. 0 when the socket has ended. */
static int vm_read(struct endpoint *e)
{
    struct framing *vm = e->vm;
    ssize_t n = read(e->fd, vm->in + vm->in_length,
                     sizeof(vm->in) - vm->in_length);
    if (n <= 0)
        return n < 0 && errno == EAGAIN;
    vm->in_length += (size_t)n;
    while (vm->in_length >= 4 && !e->wrong) {
        size_t size = (size_t)vm->in[1] << 16 | (size_t)vm->in[2] << 8 |
                      vm->in[3];
        if (size > 65536)
            e->wrong = 1;
        if (e->wrong || vm->in_length < 4 + size)
            break;
        if (!vm_take(e, vm->in[0], vm->in + 4, size))
            e->wrong = 1;
        vm->in_length -= 4 + size;
        memmove(vm->in, vm->in + 4 + size, vm->in_length);
    }
    return 1;
}

static void endpoint_move(struct endpoint *e, short events)
{
    static uint8_t data[65536], expected[65536];
    if (e->vm) {
        /* Closed with both ends said is how the host ends it. */
        if ((events & (POLLIN | POLLHUP)) && !vm_read(e) &&
            !(e->ended && e->shut))
            e->wrong = 1;
        if ((events & POLLOUT) && !e->wrong)
            vm_write(e);
        return;
    }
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
            if (e->vm)
                polls[i].events = (short)(POLLIN |
                                          (vm_wants_to_write(e) ? POLLOUT : 0));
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

enum { FRAMED_CLIENT = 1, FRAMED_SERVER = 2 };

static int payloads(enum family client_family, enum family server_family,
                    int framed, uint64_t to_server, uint64_t to_client,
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
    for (int i = 0; i < 2; i++)
        if (framed == 1 << i)
            e[i].vm = framing_new(base_seed + to_server);
    forward_sides(&f, client.relays, server.relays,
                  framed == FRAMED_CLIENT   ? SERVICE_RELAY_CLIENT_FRAMED
                  : framed == FRAMED_SERVER ? SERVICE_RELAY_SERVER_FRAMED : 0,
                  &report);
    int moved = run_endpoints(e, 2);
    int reported = moved && report_wait(&report);
    free(e[0].vm);
    free(e[1].vm);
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

static int large_payloads(enum family client_family, enum family server_family,
                          uint64_t to_server, uint64_t to_client,
                          int reads_last)
{
    return payloads(client_family, server_family, 0, to_server, to_client,
                    reads_last);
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

/* The VM as server, for a client of the listen address or of mesh.sock, and as
 * client, for a target. Frames of all sizes, cut anywhere. */
static int payloads_cross_in_frames(void)
{
    static const struct { enum family client, server; int framed; } SIDES[] = {
        {TCP_SOCKETS, UNIX_SOCKETS, FRAMED_SERVER},
        {UNIX_SOCKETS, UNIX_SOCKETS, FRAMED_SERVER},
        {UNIX_SOCKETS, UNIX_SOCKETS, FRAMED_CLIENT},
    };
    static const uint64_t SIZES[][2] = {
        {24 << 20, 16 << 20}, {0, 3 << 20}, {3 << 20, 1}, {0, 0},
        {65536, 262144}, {65537, 262145},
    };
    for (size_t i = 0; i < 3; i++)
        for (size_t j = 0; j < 6; j++)
            EXPECT(payloads(SIDES[i].client, SIDES[i].server, SIDES[i].framed,
                            SIZES[j][0], SIZES[j][1], 0));
    EXPECT(payloads(TCP_SOCKETS, UNIX_SOCKETS, FRAMED_SERVER, 8 << 20, 100000,
                    1));
    return 1;
}

static int interrupted_and_short_calls_lose_nothing(void)
{
    atomic_store(&choppy, 1);
    int ok = large_payloads(TCP_SOCKETS, UNIX_SOCKETS, 2 << 20, 3 << 20, 0) &&
             large_payloads(UNIX_SOCKETS, TCP_SOCKETS, 3 << 20, 1 << 20, 1) &&
             payloads(TCP_SOCKETS, UNIX_SOCKETS, FRAMED_SERVER, 2 << 20,
                      3 << 20, 0) &&
             payloads(UNIX_SOCKETS, UNIX_SOCKETS, FRAMED_CLIENT, 1 << 20,
                      2 << 20, 0);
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

/* ---- Frames alone ---- */

/* All events of `size` bytes given in pieces of `piece`: DATA is appended to
 * text, the others as a letter to order. The offset at which it ended. */
static size_t read_frames(struct service_frames *frames, const uint8_t *bytes,
                          size_t size, size_t piece, char *text, char *order)
{
    for (size_t offset = 0; offset < size; offset += piece) {
        const uint8_t *at = bytes + offset, *data;
        size_t left = piece < size - offset ? piece : size - offset, length;
        enum service_frame_event event;
        while ((event = service_frames_next(frames, &at, &left, &data,
                                            &length)) != SERVICE_FRAME_NONE) {
            if (event == SERVICE_FRAME_DATA)
                strncat(text, (const char *)data, length);
            else
                strcat(order, event == SERVICE_FRAME_END     ? "E"
                              : event == SERVICE_FRAME_RESET ? "R" : "!");
            if (event == SERVICE_FRAME_ERROR || event == SERVICE_FRAME_RESET)
                return offset + piece - left;
        }
    }
    return size;
}

static int frames_follow_the_contract(void)
{
    struct service_frames frames;
    uint8_t out[SERVICE_FRAME_CREDIT_SIZE];
    static uint8_t big[4 + 65536] = {1, 1, 0, 0};
    const uint8_t *at, *data;
    size_t left, length;

    service_frames_init(&frames);
    EXPECT(service_frames_sendable(&frames) == 65536);
    service_frames_data(&frames, 2748, out);
    EXPECT(memcmp(out, GOLDEN_DATA_2748, 4) == 0);
    EXPECT(service_frames_sendable(&frames) == 65536 - 2748);
    service_frames_init(&frames);
    service_frames_data(&frames, 65536, out);
    EXPECT(memcmp(out, GOLDEN_DATA_65536, 4) == 0);
    EXPECT(service_frames_sendable(&frames) == 0);
    service_frames_end(out);
    EXPECT(memcmp(out, GOLDEN_END, 4) == 0);
    service_frames_reset(out);
    EXPECT(memcmp(out, GOLDEN_RESET, 4) == 0);

    for (size_t piece = 1; piece <= sizeof(GOLDEN_STREAM); piece++) {
        char text[32] = "", order[8] = "";
        service_frames_init(&frames);
        service_frames_data(&frames, 65536, out);
        size_t used = read_frames(&frames, GOLDEN_STREAM,
                                  sizeof(GOLDEN_STREAM), piece, text, order);
        EXPECT(used >= sizeof(GOLDEN_STREAM));
        EXPECT(strcmp(text, "hello, world") == 0 && strcmp(order, "ER") == 0);
        EXPECT(service_frames_sendable(&frames) == 65536);
    }
    for (size_t i = 0;
         i < sizeof(GOLDEN_MALFORMED) / sizeof(GOLDEN_MALFORMED[0]); i++) {
        char text[32] = "", order[8] = "";
        size_t size = GOLDEN_MALFORMED[i].length;
        service_frames_init(&frames);
        service_frames_data(&frames, 1, out);
        if (read_frames(&frames, GOLDEN_MALFORMED[i].bytes, size - 1, 1, text,
                        order) != size - 1 || strchr(order, '!') ||
            (read_frames(&frames, GOLDEN_MALFORMED[i].bytes + size - 1, 1, 1,
                         text, order), !strchr(order, '!'))) {
            fprintf(stderr, "malformed: %s\n", GOLDEN_MALFORMED[i].what);
            EXPECT(!"the last byte makes it an error, and not one before");
        }
    }

    /* The window from the guest, to the byte, and when a credit is due. */
    service_frames_init(&frames);
    for (int i = 0; i < 4; i++) {
        at = big;
        left = sizeof(big);
        EXPECT(service_frames_next(&frames, &at, &left, &data, &length) ==
                   SERVICE_FRAME_DATA && length == 65536 && left == 0);
    }
    struct service_frames full = frames;
    static const uint8_t ONE[4] = {1, 0, 0, 1};
    at = ONE;
    left = 4;
    EXPECT(service_frames_next(&full, &at, &left, &data, &length) ==
           SERVICE_FRAME_ERROR);
    service_frames_passed_on(&frames, 65535);
    EXPECT(service_frames_credit(&frames, out) == 0);
    service_frames_passed_on(&frames, 74565 - 65535);
    EXPECT(service_frames_credit(&frames, out) == 8 &&
           memcmp(out, GOLDEN_CREDIT_74565, 8) == 0);
    EXPECT(service_frames_credit(&frames, out) == 0);
    at = ONE;
    left = 4;
    EXPECT(service_frames_next(&frames, &at, &left, &data, &length) ==
           SERVICE_FRAME_NONE);
    return 1;
}

/* Any bytes: never more content than the window, never a pointer outside of
 * what was given. Mostly frames, some of them damaged. */
static int random_frames_stay_within_the_window(void)
{
    static uint8_t bytes[600000];
    struct framing *random = framing_new(base_seed + 5);
    int errors = 0, resets = 0, ok = 1;
    for (int round = 0; round < 2000 && ok; round++) {
        struct service_frames frames;
        size_t used = 0, content = 0, offset = 0;
        service_frames_init(&frames);
        uint8_t head[SERVICE_FRAME_HEADER];
        if (framing_random(random, 2))
            service_frames_data(&frames, 1 + framing_random(random, 65536),
                                head);
        while (used < 500000 && framing_random(random, 24)) {
            size_t type = framing_random(random, 12)
                              ? 1 + framing_random(random, 2)
                              : framing_random(random, 6);
            size_t size = type == 1 ? 1 + framing_random(random, 40000)
                                    : type == 2 ? 4 : 0;
            if (!framing_random(random, 60))
                size = framing_random(random, 70000);
            bytes[used] = (uint8_t)type;
            bytes[used + 1] = (uint8_t)(size >> 16);
            bytes[used + 2] = (uint8_t)(size >> 8);
            bytes[used + 3] = (uint8_t)size;
            memset(bytes + used + 4, 0, size);
            if (type == 2)
                bytes[used + 7] = (uint8_t)framing_random(random, 200);
            used += 4 + size;
        }
        for (enum service_frame_event event = SERVICE_FRAME_NONE;
             offset < used && event == SERVICE_FRAME_NONE && ok;) {
            size_t part = 1 + framing_random(random, framing_random(random, 2)
                                                         ? 5 : 30000);
            size_t left = part < used - offset ? part : used - offset, length;
            uint8_t *exact = malloc(left); /* for the sanitizer */
            const uint8_t *at = exact, *end = exact + left, *data;
            memcpy(exact, bytes + offset, left);
            offset += left;
            while ((event = service_frames_next(&frames, &at, &left, &data,
                                                &length)) ==
                       SERVICE_FRAME_DATA || event == SERVICE_FRAME_END) {
                if (event == SERVICE_FRAME_END)
                    continue;
                ok = ok && length > 0 && data >= exact && data + length <= end;
                content += length;
            }
            errors += event == SERVICE_FRAME_ERROR;
            resets += event == SERVICE_FRAME_RESET;
            free(exact);
        }
        ok = ok && content <= 262144 &&
             service_frames_sendable(&frames) <= 65536;
    }
    free(random);
    EXPECT(ok);
    EXPECT(errors > 300 && resets > 50);
    return 1;
}

/* ---- A VM's sockets, and a VM that is off ---- */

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

/* A VM's end that sends length bytes of the stream base_seed and expects to
 * receive the other. */
static struct endpoint vm_end(int fd, uint64_t length, uint64_t receive_seed,
                              uint64_t receive_length)
{
    return (struct endpoint){.fd = fd, .vm = framing_new(base_seed + length),
                             .send_seed = base_seed, .send_length = length,
                             .receive_seed = receive_seed,
                             .receive_length = receive_length};
}

enum vm_goal { VM_SENT, VM_SHUT, VM_RECEIVED, VM_ENDED, VM_CLOSED };

/* Runs the VM's end until it has sent all its DATA, its END too, or received
 * everything, the host's END too, or the close. */
static int vm_until(struct endpoint *e, enum vm_goal goal)
{
    for (;;) {
        const struct framing *vm = e->vm;
        int sent = e->sent == e->send_length && vm->out_at == vm->out_length;
        if (e->wrong ||
            (goal == VM_SENT && sent) || (goal == VM_SHUT && e->shut) ||
            (goal == VM_RECEIVED && e->received == e->receive_length) ||
            (goal == VM_ENDED && e->ended))
            return !e->wrong;
        int writes = goal == VM_SENT ? !sent : vm_wants_to_write(e);
        struct pollfd p = {.fd = e->fd,
                           .events = (short)(POLLIN | (writes ? POLLOUT : 0))};
        if (poll(&p, 1, patience) != 1)
            return 0;
        if ((p.revents & (POLLIN | POLLHUP)) && !vm_read(e))
            return goal == VM_CLOSED;
        if ((p.revents & POLLOUT) && writes)
            vm_write(e);
    }
}

/* The thread turns no more than a few times while nothing can move. The window
 * only gives a busy loop time to show. */
static int relay_rests(void)
{
    unsigned long before = atomic_load(&turns);
    poll(NULL, 0, 100);
    return atomic_load(&turns) - before < 100;
}

/* Requirement 2.8 at the end of a VM: the service sent its whole answer and
 * ended, the VM went off, and the client reads only now. Every byte and a
 * proper end must arrive. The window is the most that a VM can have sent. */
static int a_finished_answer_survives_the_end_of_the_vm(void)
{
    static const size_t LENGTHS[] = {0, 1, 100000, 262144};
    for (size_t i = 0; i < sizeof(LENGTHS) / sizeof(LENGTHS[0]); i++) {
        struct fixture f = {0};
        struct report report;
        size_t got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        slow_client(&client, &server);
        struct endpoint vm = vm_end(server.ours, LENGTHS[i], 0, 0);
        forward_sides(&f, client.relays, server.relays,
                      SERVICE_RELAY_SERVER_FRAMED, &report);
        int ok = vm_until(&vm, VM_SHUT);
        close(server.ours);
        if (atomic_load(&cancel_instead))
            service_relay_cancel_all(f.relay);
        else
            service_relay_finish_all(f.relay);
        ok = ok && receive_stream(client.ours, base_seed, &got) == 0;
        close(client.ours);
        ok = ok && report_wait(&report);
        tear_down(&f);
        free(vm.vm);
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
    enum { LENGTH = 262144 };
    size_t got = 0;
    set_up(&f);
    struct pair idle = connected(TCP_SOCKETS), idle_server =
        connected(UNIX_SOCKETS);
    struct pair stuck = connected(TCP_SOCKETS), stuck_server =
        connected(UNIX_SOCKETS);
    struct pair later = connected(TCP_SOCKETS), later_server =
        connected(UNIX_SOCKETS);
    slow_client(&stuck, &stuck_server);
    atomic_store(&full_left, LENGTH / 2);
    atomic_store(&full_fd, stuck.relays);
    struct endpoint idle_vm = vm_end(idle_server.ours, 5, 0, 0);
    struct endpoint stuck_vm = vm_end(stuck_server.ours, LENGTH, 0, 0);
    struct endpoint later_vm = vm_end(later_server.ours, 0, base_seed, 5);
    forward_sides(&f, idle.relays, idle_server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &idle_report);
    forward_sides(&f, stuck.relays, stuck_server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &stuck_report);
    int ok = vm_until(&idle_vm, VM_SHUT) && vm_until(&stuck_vm, VM_SENT);
    close(idle_server.ours);
    close(stuck_server.ours);
    service_relay_finish_all(f.relay);
    forward_sides(&f, later.relays, later_server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &later_report);
    ok = ok && receive_stream(idle.ours, base_seed, &got) == 0 && got == 5;
    ok = ok && report_wait(&idle_report) && report_wait(&stuck_report);
    atomic_store(&full_fd, -1);
    int error = receive_stream(stuck.ours, base_seed, &got);
    /* One that came after the call is left alone. */
    ok = ok && send_stream(later.ours, base_seed, 5) &&
         vm_until(&later_vm, VM_RECEIVED) &&
         atomic_load(&later_report.count) == 0;
    close(idle.ours);
    close(stuck.ours);
    close(later.ours);
    close(later_server.ours);
    ok = ok && report_wait(&later_report);
    tear_down(&f);
    free(idle_vm.vm);
    free(stuck_vm.vm);
    free(later_vm.vm);
    EXPECT(ok);
    EXPECT(idle_report.end.error == ETIMEDOUT);
    EXPECT(stuck_report.end.error == ETIMEDOUT);
    EXPECT(error == ECONNRESET && got < LENGTH);
    dispatch_release(idle_report.arrived);
    dispatch_release(stuck_report.arrived);
    dispatch_release(later_report.arrived);
    return 1;
}

/* The time is over before the VM's END came, on a connection where the other
 * side had ended first: what arrived must not look like all of it. */
static int finishing_resets_what_the_vm_did_not_end(void)
{
    static const unsigned FRAMED[] = {SERVICE_RELAY_SERVER_FRAMED,
                                      SERVICE_RELAY_CLIENT_FRAMED};
    for (int i = 0; i < 2; i++) {
        struct fixture f = {.limits = {.drain_bytes = 1 << 20, .drain_ms = 300,
                                       .answers = 2}};
        struct report report;
        size_t got = 0;
        set_up(&f);
        struct pair other = connected(TCP_SOCKETS);
        struct pair guest = connected(UNIX_SOCKETS);
        struct endpoint vm = vm_end(guest.ours, 4, 0, 0);
        vm.vm->end_queued = 1; /* never sent */
        forward_sides(&f, i ? guest.relays : other.relays,
                      i ? other.relays : guest.relays, FRAMED[i], &report);
        int ok = shutdown(other.ours, SHUT_WR) == 0 &&
                 vm_until(&vm, VM_ENDED) && vm_until(&vm, VM_SENT);
        service_relay_finish_all(f.relay);
        int error = receive_stream(other.ours, base_seed, &got);
        ok = ok && report_wait(&report);
        close(other.ours);
        close(guest.ours);
        tear_down(&f);
        free(vm.vm);
        EXPECT(ok && got == 4);
        EXPECT(error == ECONNRESET && report.end.error == ETIMEDOUT);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* A client that ended its request first is not taken for the side that is
 * gone, and an outgoing connection, where the VM is the client, finishes the
 * same way. The other sides are relays like this one, through mesh.sock. */
static int finishing_works_in_both_directions(void)
{
    struct fixture f = {0};
    struct report in_report, out_report;
    enum { LENGTH = 200000 };
    size_t got = 0;
    set_up(&f);
    struct pair client = connected(UNIX_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    struct pair app = connected(UNIX_SOCKETS);
    struct pair target = connected(UNIX_SOCKETS);
    slow_client(&client, &server);
    struct endpoint server_vm = vm_end(server.ours, LENGTH, ~base_seed, 3);
    struct endpoint app_vm = vm_end(app.ours, 10, 0, 0);
    forward_sides(&f, client.relays, server.relays,
                  SERVICE_RELAY_CLIENT | SERVICE_RELAY_SERVER_FRAMED,
                  &in_report);
    forward_sides(&f, app.relays, target.relays,
                  SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_SERVER,
                  &out_report);
    int ok = send_stream(client.ours, ~base_seed, 3) &&
             shutdown(client.ours, SHUT_WR) == 0 &&
             vm_until(&server_vm, VM_ENDED) && server_vm.received == 3 &&
             vm_until(&server_vm, VM_SHUT) && vm_until(&app_vm, VM_SHUT);
    close(server.ours);
    close(app.ours);
    service_relay_finish_all(f.relay);
    ok = ok && receive_stream(target.ours, base_seed, &got) == 0 && got == 10;
    /* The app is gone: what the target still says is dropped. */
    ok = ok && send_text(target.ours, "too late") &&
         shutdown(target.ours, SHUT_WR) == 0 && report_wait(&out_report);
    ok = ok && receive_stream(client.ours, base_seed, &got) == 0 &&
         report_wait(&in_report);
    close(client.ours);
    close(target.ours);
    tear_down(&f);
    free(server_vm.vm);
    free(app_vm.vm);
    EXPECT(ok && got == LENGTH);
    EXPECT(in_report.end.error == 0 && in_report.end.to_client == LENGTH);
    EXPECT(out_report.end.error == EPIPE && out_report.end.to_client == 0);
    dispatch_release(in_report.arrived);
    dispatch_release(out_report.arrived);
    return 1;
}

/* A guest that aborts, or that does not keep to the frames, and a VM that
 * dies. The client gets what came before, and must see a reset. */
static int an_abort_of_a_vm_is_passed_on_as_a_reset(void)
{
    enum { CLOSED, CLOSED_WITH_A_SLOW_CLIENT, RESET_FRAME,
           RESET_WITH_A_SLOW_CLIENT, NO_FRAMES, MORE_THAN_ALLOWED, CASES };
    for (int i = 0; i < CASES; i++) {
        struct fixture f = {0};
        struct report report;
        int slow = i == CLOSED_WITH_A_SLOW_CLIENT ||
                   i == RESET_WITH_A_SLOW_CLIENT;
        size_t length = slow ? 262144 : 9, got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        if (slow)
            slow_client(&client, &server);
        if (i == MORE_THAN_ALLOWED)
            length = 1 << 30; /* the client never reads, so some is too much */
        struct endpoint vm = vm_end(server.ours, length, 0, 0);
        if (i == MORE_THAN_ALLOWED) {
            vm.vm->greedy = 1;
            vm.vm->may_send = length;
        }
        forward_sides(&f, client.relays, server.relays,
                      SERVICE_RELAY_SERVER_FRAMED, &report);
        int ok = i == MORE_THAN_ALLOWED || vm_until(&vm, VM_SENT);
        if (i == NO_FRAMES) {
            ok = ok && send_text(server.ours, "HTTP/1.1 200 OK\r\n");
        } else if (i == RESET_FRAME || i == RESET_WITH_A_SLOW_CLIENT) {
            ok = ok && write(server.ours, GOLDEN_RESET, 4) == 4;
        } else if (i != MORE_THAN_ALLOWED) {
            close(server.ours);
            server.ours = -1;
        }
        /* It is closed at once, also while the client still has to read. */
        if (server.ours >= 0)
            ok = ok && vm_until(&vm, VM_CLOSED) && !vm.ended;
        int error = receive_stream(client.ours, base_seed, &got);
        ok = ok && report_wait(&report);
        close(client.ours);
        if (server.ours >= 0)
            close(server.ours);
        tear_down(&f);
        free(vm.vm);
        EXPECT(ok);
        EXPECT(error == ECONNRESET);
        EXPECT(report.end.error ==
               (i == NO_FRAMES || i == MORE_THAN_ALLOWED ? EPROTO
                                                         : ECONNRESET));
        EXPECT(got <= length);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* The same through mesh.sock, where the other relay closes without having
 * ended its output, and reading says "end" all the same. */
static int an_abort_of_another_relay_is_passed_on_as_a_reset(void)
{
    enum { AT_ONCE, SLOW_CLIENT, TO_A_VM, CASES };
    for (int i = 0; i < CASES; i++) {
        struct fixture f = {0};
        struct report report;
        size_t length = i == SLOW_CLIENT ? 3000000 : 9, got = 0;
        int ok, error;
        set_up(&f);
        struct pair client = connected(i == TO_A_VM ? UNIX_SOCKETS
                                                    : TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        if (i == SLOW_CLIENT)
            slow_client(&client, &server);
        /* It has not ended its own side: after that nobody could tell. */
        struct endpoint vm = vm_end(client.ours, 1 << 30, base_seed, length);
        forward_sides(&f, client.relays, server.relays,
                      SERVICE_RELAY_SERVER |
                          (i == TO_A_VM ? SERVICE_RELAY_CLIENT_FRAMED : 0),
                      &report);
        ok = send_stream(server.ours, base_seed, length);
        close(server.ours);
        if (i == TO_A_VM) {
            ok = ok && vm_until(&vm, VM_CLOSED) && vm.vm->reset && !vm.ended;
            error = ECONNRESET;
        } else {
            error = receive_stream(client.ours, base_seed, &got);
        }
        ok = ok && report_wait(&report);
        close(client.ours);
        tear_down(&f);
        free(vm.vm);
        EXPECT(ok);
        EXPECT(error == ECONNRESET && report.end.error == ECONNRESET);
        EXPECT(got <= length);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* Another relay closes as soon as both ends were said. A client that is still
 * reading then gets everything: that close is no abort. */
static int a_close_of_another_relay_in_order_loses_nothing(void)
{
    struct fixture f = {0};
    struct report report;
    enum { LENGTH = 3000000 };
    size_t got = 0;
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    slow_client(&client, &server);
    forward_sides(&f, client.relays, server.relays, SERVICE_RELAY_SERVER,
                  &report);
    int ok = shutdown(client.ours, SHUT_WR) == 0 &&
             receives_end(server.ours) &&
             send_stream(server.ours, base_seed, LENGTH) &&
             shutdown(server.ours, SHUT_WR) == 0;
    close(server.ours);
    ok = ok && receive_stream(client.ours, base_seed, &got) == 0 &&
         report_wait(&report);
    close(client.ours);
    tear_down(&f);
    EXPECT(ok && got == LENGTH);
    EXPECT(report.end.error == 0);
    dispatch_release(report.arrived);
    return 1;
}

/* A client that aborts, before or after the end of its request, and a relay
 * that cancels: the VM reads RESET, so that the service hears of it. */
static int an_abort_reaches_the_vm(void)
{
    for (int i = 0; i < 2; i++) {
        struct fixture f = {0};
        struct report report;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        struct endpoint vm = vm_end(server.ours, 1 << 30, ~base_seed, 9);
        forward_sides(&f, client.relays, server.relays,
                      SERVICE_RELAY_SERVER_FRAMED, &report);
        int ok = send_stream(client.ours, ~base_seed, 9) &&
                 vm_until(&vm, VM_RECEIVED);
        if (i == 1)
            ok = ok && shutdown(client.ours, SHUT_WR) == 0 &&
                 vm_until(&vm, VM_ENDED);
        else
            reset_ours(client.ours);
        if (i == 1)
            service_relay_cancel_all(f.relay);
        ok = ok && vm_until(&vm, VM_CLOSED);
        ok = ok && report_wait(&report);
        if (i == 1)
            close(client.ours);
        close(server.ours);
        tear_down(&f);
        EXPECT(ok && vm.vm->reset);
        EXPECT(report.end.error == (i == 1 ? ECANCELED : ECONNRESET));
        free(vm.vm);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* The same while the service does not read its request, so that the relay reads
 * nothing from the client either: the end must not wait for the service, which
 * would keep the slot. The client may also have ended its request before, and
 * may be another relay, which only closes. */
static int an_abort_of_a_client_that_is_held_back_is_noticed(void)
{
    enum { QUIET_VM, SENDING_VM, ENDED_REQUEST, ANOTHER_RELAY, CASES };
    for (int i = 0; i < CASES; i++) {
        struct fixture f = {0};
        struct report report;
        size_t length = i == ENDED_REQUEST ? 9 : 65536; /* the window */
        set_up(&f);
        struct pair client = connected(i == ANOTHER_RELAY ? UNIX_SOCKETS
                                                          : TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        /* Takes the window before the VM's end reads any of it. */
        int large = 1 << 20;
        NEED(setsockopt(server.relays, SOL_SOCKET, SO_SNDBUF, &large,
                        sizeof(large)) == 0);
        NEED(setsockopt(server.ours, SOL_SOCKET, SO_RCVBUF, &large,
                        sizeof(large)) == 0);
        struct endpoint vm = vm_end(server.ours, i == SENDING_VM ? 1 << 30 : 0,
                                    ~base_seed, length);
        vm.vm->no_credit = 1;
        vm.vm->end_queued = i != SENDING_VM; /* never sent: it says nothing */
        forward_sides(&f, client.relays, server.relays,
                      SERVICE_RELAY_SERVER_FRAMED |
                          (i == ANOTHER_RELAY ? SERVICE_RELAY_CLIENT : 0),
                      &report);
        /* More than the window, but no more than the relay's kernel takes. */
        int ok = send_stream(client.ours, ~base_seed,
                             i == ENDED_REQUEST ? length : length + 5000);
        if (i == ENDED_REQUEST)
            ok = ok && shutdown(client.ours, SHUT_WR) == 0 &&
                 vm_until(&vm, VM_ENDED);
        else
            ok = ok && vm_until(&vm, VM_RECEIVED);
        ok = ok && atomic_load(&report.count) == 0;
        if (i == ANOTHER_RELAY)
            close(client.ours);
        else
            reset_ours(client.ours);
        ok = ok && vm_until(&vm, VM_CLOSED) && vm.vm->reset &&
             report_wait(&report);
        close(server.ours);
        tear_down(&f);
        free(vm.vm);
        EXPECT(ok);
        EXPECT(report.end.error == ECONNRESET);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* A client that only ends its request while it is held back did not abort. */
static int an_end_of_a_client_that_is_held_back_waits(void)
{
    struct fixture f = {0};
    struct report report;
    enum { REQUEST = 100000 };
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    struct endpoint vm = vm_end(server.ours, 3, ~base_seed, 65536);
    vm.vm->no_credit = 1;
    forward_sides(&f, client.relays, server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &report);
    int ok = send_stream(client.ours, ~base_seed, REQUEST) &&
             shutdown(client.ours, SHUT_WR) == 0 &&
             vm_until(&vm, VM_RECEIVED);
    int rests = relay_rests();
    ok = ok && atomic_load(&report.count) == 0;
    /* The service reads now, and answers. */
    vm.vm->no_credit = 0;
    vm.receive_length = REQUEST;
    ok = ok && vm_until(&vm, VM_ENDED) && vm.received == REQUEST &&
         vm_until(&vm, VM_SHUT);
    size_t got = 0;
    ok = ok && receive_stream(client.ours, base_seed, &got) == 0 && got == 3;
    ok = ok && report_wait(&report);
    close(client.ours);
    close(server.ours);
    tear_down(&f);
    free(vm.vm);
    EXPECT(ok);
    EXPECT(rests);
    EXPECT(report.end.error == 0);
    dispatch_release(report.arrived);
    return 1;
}

/* The usual client reads all the time, so the reset comes while the kernel
 * still has bytes for it. It must arrive all the same: a client that is never
 * told waits for ever. The kernel loses a reset that comes too early on some
 * Macs often and on others hardly ever, so its time is checked as well. */
static int a_reset_reaches_a_client_that_is_reading(void)
{
    enum { TRIES = 48 };
    for (int i = 0; i < TRIES; i++) {
        struct fixture f = {0};
        struct report report;
        int cancel = i % 2, large = 4 << 20, framed = i >= TRIES / 2;
        size_t length = framed ? 100000 + (size_t)(i - TRIES / 2) * 7001
                               : 300000 + (size_t)i * 70001;
        size_t got = 0;
        unsigned early = atomic_load(&early_resets);
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        NEED(setsockopt(server.relays, SOL_SOCKET, SO_RCVBUF, &large,
                        sizeof(large)) == 0);
        NEED(setsockopt(server.ours, SOL_SOCKET, SO_SNDBUF, &large,
                        sizeof(large)) == 0);
        struct endpoint vm = vm_end(server.ours, length, 0, 0);
        forward_sides(&f, client.relays, server.relays,
                      framed ? SERVICE_RELAY_SERVER_FRAMED
                             : SERVICE_RELAY_SERVER, &report);
        int ok = framed ? vm_until(&vm, VM_SENT)
                        : send_stream(server.ours, base_seed, length);
        /* More than the kernel takes for a client that has not read yet. */
        if (length > 1 << 20)
            for (int wait = 0; wait < patience &&
                               unsent_bytes(client.relays) == 0; wait++)
                poll(NULL, 0, 1);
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
        free(vm.vm);
        EXPECT(ok && got <= length);
        EXPECT(error == ECONNRESET);
        EXPECT(atomic_load(&early_resets) == early);
        EXPECT(report.end.error == (cancel ? ECANCELED : ECONNRESET));
        dispatch_release(report.arrived);
    }
    return 1;
}

/* nginx answering 413: the output ends, the client sends on, and only then
 * the server closes. */
static int an_early_answer_of_a_vm_survives_a_large_request(void)
{
    /* As hamn-init does it, which shuts its end down and waits for the relay;
     * a VM that closes at once; and another relay behind mesh.sock. */
    enum { WAITS, CLOSES, MESH, CASES };
    for (int i = 0; i < CASES; i++) {
        struct fixture f = {0};
        struct report report;
        static uint8_t body[8 << 20];
        size_t got = 0;
        set_up(&f);
        struct pair client = connected(TCP_SOCKETS);
        struct pair server = connected(UNIX_SOCKETS);
        struct endpoint vm = vm_end(server.ours, 9, 0, 0);
        unsigned before = atomic_load(&looks);
        forward_sides(&f, client.relays, server.relays,
                      i == MESH ? SERVICE_RELAY_SERVER
                                : SERVICE_RELAY_SERVER_FRAMED, &report);
        int ok = i == MESH ? send_stream(server.ours, base_seed, 9)
                           : vm_until(&vm, VM_SHUT);
        if (i != CLOSES)
            ok = ok && shutdown(server.ours, SHUT_WR) == 0;
        /* Opening asks twice, for its own purpose. */
        for (int wait = 0; i == MESH && wait < patience &&
                           atomic_load(&looks) < before + 3; wait++)
            poll(NULL, 0, 1);
        if (i != WAITS)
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
        ok = ok && receive_stream(client.ours, base_seed, &got) == 0;
        close(client.ours);
        ok = ok && report_wait(&report);
        if (i == WAITS)
            close(server.ours);
        tear_down(&f);
        free(vm.vm);
        EXPECT(ok && got == 9);
        EXPECT(report.end.error == EPIPE && report.end.to_client == 9);
        dispatch_release(report.arrived);
    }
    return 1;
}

/* Bytes that wait in a socket of the relay, which is still open. */
static int unread(int relays)
{
    int bytes = -1;
    NEED(ioctl(relays, FIONREAD, &bytes) == 0);
    return bytes;
}

/* What Virtualization needs: while a client does not read, all that the VM
 * sends is still read, up to the window and the frames after it, and the
 * other direction goes on. */
static int a_vm_is_always_read(void)
{
    struct fixture f = {0};
    struct report report;
    enum { ANSWER = 5000000, REQUEST = 1000000 };
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    int small = 16384;
    NEED(setsockopt(client.ours, SOL_SOCKET, SO_RCVBUF, &small,
                    sizeof(small)) == 0);
    NEED(setsockopt(client.relays, SOL_SOCKET, SO_SNDBUF, &small,
                    sizeof(small)) == 0);
    struct endpoint e[2];
    exchange(e, client.ours, server.ours, base_seed, REQUEST, ANSWER);
    e[1].vm = framing_new(base_seed);
    forward_sides(&f, client.relays, server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &report);
    e[0].reads_last = 1;
    int ok = 1;
    /* The client only sends, and stops short of its end. */
    e[0].send_length = REQUEST - 1;
    while (ok && (e[1].vm->may_send > 0 || e[1].received < REQUEST - 1 ||
                  vm_wants_to_write(&e[1]))) {
        struct pollfd p[2] = {
            {.fd = e[0].sent < REQUEST - 1 ? client.ours : -1,
             .events = POLLOUT},
            {.fd = server.ours,
             .events = (short)(POLLIN |
                               (vm_wants_to_write(&e[1]) ? POLLOUT : 0))}};
        ok = poll(p, 2, patience) > 0;
        if (p[0].revents) {
            uint8_t data[4096];
            size_t part = REQUEST - 1 - (size_t)e[0].sent;
            part = part < sizeof(data) ? part : sizeof(data);
            stream_fill(e[0].send_seed, e[0].sent, data, part);
            ssize_t n = write(client.ours, data, part);
            e[0].sent += n > 0 ? (uint64_t)n : 0;
        }
        endpoint_move(&e[1], p[1].revents);
        ok = ok && !e[1].wrong;
    }
    /* The relay holds the window and no more; the client's kernel has the
     * rest, and a quarter of the window may lack its CREDIT. */
    uint64_t kept = e[1].sent - atomic_load(&f.meter.to_client);
    int blocked = e[1].sent < ANSWER && kept <= 262144 &&
                  kept >= 262144 - 65536;
    for (int i = 0; i < patience && unread(server.relays) > 0; i++)
        poll(NULL, 0, 1);
    int read_all = unread(server.relays) == 0;
    int rests = relay_rests();
    e[0].send_length = REQUEST;
    ok = ok && run_endpoints(e, 2) && report_wait(&report);
    close(client.ours);
    close(server.ours);
    tear_down(&f);
    free(e[1].vm);
    EXPECT(ok);
    EXPECT(blocked);
    EXPECT(read_all);
    EXPECT(rests);
    EXPECT(report.end.error == 0 && report.end.to_client == ANSWER &&
           report.end.to_server == REQUEST);
    dispatch_release(report.arrived);
    return 1;
}

/* The other way: a service that reads nothing gets one window, and its client
 * is held back. Its own answer and its end still arrive. */
static int a_service_that_reads_nothing_blocks_one_direction(void)
{
    struct fixture f = {0};
    struct report report;
    static uint8_t data[1 << 16];
    size_t got = 0, sent = 0;
    set_up(&f);
    struct pair client = connected(TCP_SOCKETS);
    struct pair server = connected(UNIX_SOCKETS);
    struct endpoint vm = vm_end(server.ours, 500000, 0, 0);
    vm.vm->no_credit = 1;
    memset(data, 0, sizeof(data));
    forward_sides(&f, client.relays, server.relays,
                  SERVICE_RELAY_SERVER_FRAMED, &report);
    /* The first window, taken off the socket without a look at it. */
    size_t taken = 0;
    for (int idle = 0; idle < 2;) {
        struct pollfd p[2] = {{.fd = client.ours, .events = POLLOUT},
                              {.fd = server.ours, .events = POLLIN}};
        idle = poll(p, 2, 100) > 0 ? 0 : idle + 1;
        ssize_t n = p[0].revents ? write(client.ours, data, sizeof(data)) : 0;
        sent += n > 0 ? (size_t)n : 0;
        n = p[1].revents ? read(server.ours, data, sizeof(data)) : 0;
        taken += n > 0 ? (size_t)n : 0;
        memset(data, 0, sizeof(data));
        if (sent > (64u << 20))
            break;
    }
    int rests = relay_rests();
    /* Its answer, while the client reads. */
    int ok = 1;
    while (ok && got < 500000) {
        struct pollfd p[2] = {{.fd = client.ours, .events = POLLIN},
                              {.fd = server.ours,
                               .events = (short)(POLLIN |
                                                 (vm_wants_to_write(&vm)
                                                      ? POLLOUT : 0))}};
        ok = poll(p, 2, patience) > 0;
        if (p[1].revents)
            endpoint_move(&vm, p[1].revents);
        ok = ok && !vm.wrong;
        ssize_t n = p[0].revents ? read(client.ours, data, sizeof(data)) : 0;
        static uint8_t expected[1 << 16];
        if (n > 0) {
            stream_fill(base_seed, got, expected, (size_t)n);
            ok = ok && memcmp(data, expected, (size_t)n) == 0;
            got += (size_t)n;
        }
    }
    ok = ok && vm_until(&vm, VM_SHUT) && receives_end(client.ours);
    close(server.ours);
    close(client.ours);
    ok = ok && report_wait(&report);
    tear_down(&f);
    free(vm.vm);
    EXPECT(ok && rests);
    /* One window in frames, however they were cut. */
    EXPECT(sent < (64u << 20) && taken > 65536 && taken < 65536 + 65536);
    EXPECT(got == 500000);
    dispatch_release(report.arrived);
    return 1;
}

/* ---- With the relay of hamn-init ---- */

struct guest {
    struct relay relay;
    int local, host;
};

struct guests {
    struct guest *guest;
    size_t count;
    pthread_t thread;
};

/* Does what the loop of guest/init/main.c does, with poll. */
static void *guest_loop(void *argument)
{
    const struct guests *all = argument;
    static char scratch[RELAY_SCRATCH];
    struct pollfd *polls = calloc(2 * all->count, sizeof(*polls));
    size_t left = all->count;
    NEED(polls);
    while (left > 0) {
        for (size_t i = 0; i < 2 * all->count; i++) {
            const struct guest *g = &all->guest[i / 2];
            polls[i].events = g->host < 0
                                  ? 0 : relay_events(&g->relay,
                                                     i % 2 ? RELAY_HOST
                                                           : RELAY_LOCAL);
            polls[i].fd = polls[i].events ? (i % 2 ? g->host : g->local) : -1;
            polls[i].revents = 0;
        }
        if (poll(polls, (nfds_t)(2 * all->count), 2 * DEADLINE_MS) <= 0)
            break;
        for (size_t i = 0; i < all->count; i++) {
            struct guest *g = &all->guest[i];
            if (!polls[2 * i].revents && !polls[2 * i + 1].revents)
                continue;
            enum relay_state state = relay_step(&g->relay, scratch);
            if (state == RELAY_OPEN)
                continue;
            relay_free(&g->relay);
            if (state == RELAY_FAILED)
                reset_ours(g->local);
            else
                close(g->local);
            close(g->host);
            g->host = -1;
            left--;
        }
    }
    free(polls);
    return (void *)(uintptr_t)left;
}

static void guest_add(struct guests *all, int local, int host)
{
    struct guest *g = &all->guest[all->count++];
    NEED(fcntl(local, F_SETFL, O_NONBLOCK) == 0);
    int one = 1;
    NEED(setsockopt(local, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one)) == 0);
    g->local = local;
    g->host = host;
    relay_init(&g->relay, local, host);
}

/* Client, host relay, the frames, guest relay, service, and the same from the
 * service to a target. Then the endings that are not in order. */
static int both_relays_work_together(void)
{
    enum { COUNT = 24, SPECIAL = 3 };
    static struct endpoint e[2 * COUNT];
    static struct report reports[COUNT + SPECIAL];
    static struct guest guest[COUNT + SPECIAL];
    struct guests all = {.guest = guest};
    struct fixture f = {0};
    struct pair outer[COUNT + SPECIAL], inner[COUNT + SPECIAL];
    static uint8_t body[8 << 20];
    set_up(&f);
    for (int i = 0; i < COUNT + SPECIAL; i++) {
        int outgoing = i < COUNT && i % 3 == 2;
        struct pair vsock = connected(UNIX_SOCKETS);
        inner[i] = connected(TCP_SOCKETS); /* .ours is the service or app */
        outer[i] = connected(i % 3 ? UNIX_SOCKETS : TCP_SOCKETS);
        if (i >= COUNT) {
            close(outer[i].ours);
            close(outer[i].relays);
            outer[i] = connected(TCP_SOCKETS);
        }
        guest_add(&all, inner[i].relays, vsock.ours);
        if (i < COUNT) {
            uint64_t seed = base_seed + 700 + (uint64_t)i;
            exchange(&e[2 * i], outgoing ? inner[i].ours : outer[i].ours,
                     outgoing ? outer[i].ours : inner[i].ours, seed,
                     stream_byte(seed, 1000) * UINT64_C(20011),
                     stream_byte(seed, 1001) * UINT64_C(20021));
        }
        if (outgoing)
            forward_sides(&f, vsock.relays, outer[i].relays,
                          SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_SERVER,
                          &reports[i]);
        else
            forward_sides(&f, outer[i].relays, vsock.relays,
                          SERVICE_RELAY_SERVER_FRAMED, &reports[i]);
    }
    NEED(pthread_create(&all.thread, NULL, guest_loop, &all) == 0);
    int ok = run_endpoints(e, 2 * COUNT);
    for (int i = 0; i < COUNT; i++)
        ok = ok && report_wait(&reports[i]) && reports[i].end.error == 0 &&
             reports[i].end.to_server == e[2 * i].send_length &&
             reports[i].end.to_client == e[2 * i].receive_length;

    /* The service aborts in the middle of an answer. */
    int c = outer[COUNT].ours, s = inner[COUNT].ours;
    ok = ok && send_text(s, "half an ans") && receives_text(c, "half an ans");
    reset_ours(s);
    ok = ok && receives_reset(c) && report_wait(&reports[COUNT]) &&
         reports[COUNT].end.error == ECONNRESET;
    close(c);
    /* The client aborts. */
    c = outer[COUNT + 1].ours;
    s = inner[COUNT + 1].ours;
    ok = ok && send_text(c, "half a req") && receives_text(s, "half a req");
    reset_ours(c);
    ok = ok && receives_reset(s) && report_wait(&reports[COUNT + 1]) &&
         reports[COUNT + 1].end.error == ECONNRESET;
    close(s);
    /* The service answers early and closes, while the client sends 8 MiB. */
    c = outer[COUNT + 2].ours;
    s = inner[COUNT + 2].ours;
    ok = ok && send_text(s, "too large");
    close(s);
    size_t sent = 0;
    char answer[16];
    int ended = 0;
    while (ok && sent < sizeof(body)) {
        struct pollfd p = {.fd = c, .events = POLLOUT};
        ok = poll(&p, 1, patience) == 1;
        ssize_t n = ok ? write(c, body + sent, sizeof(body) - sent) : 0;
        ok = ok && (n >= 0 || errno == EAGAIN);
        sent += n > 0 ? (size_t)n : 0;
    }
    ok = ok && receive(c, answer, sizeof(answer), &ended) == 9 && ended &&
         memcmp(answer, "too large", 9) == 0;
    close(c);
    ok = ok && report_wait(&reports[COUNT + 2]) &&
         reports[COUNT + 2].end.error == EPIPE;

    void *left;
    for (int i = 0; i < COUNT; i++) {
        close(outer[i].ours);
        close(inner[i].ours);
    }
    NEED(pthread_join(all.thread, &left) == 0);
    tear_down(&f);
    EXPECT(ok);
    EXPECT(left == NULL);
    for (int i = 0; i < COUNT + SPECIAL; i++)
        dispatch_release(reports[i].arrived);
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
        /* In this order: macOS refuses it after the peer's end arrived. */
        NEED(shutdown(client.relays, SHUT_RDWR) == 0);
        close(client.ours);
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
    /* Two framed sides, and one that is both framed and promised. */
    static const unsigned SIDES[] = {
        SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_SERVER_FRAMED,
        SERVICE_RELAY_CLIENT_FRAMED | SERVICE_RELAY_CLIENT,
        SERVICE_RELAY_SERVER_FRAMED | SERVICE_RELAY_SERVER};
    for (int i = 0; i < 3; i++)
        ok = ok && service_relay_open(f.relay, client.relays, server.relays,
                                      SIDES[i], &f.meter, on_end,
                                      &report) == -1 && errno == EINVAL;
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
        /* The first hold, or a write, or a change of the filters. */
        atomic_int *const fault = i == 0   ? &fail_malloc_in
                                  : i == 1 ? &fail_write : &fail_filter;
        atomic_store(fault, i == 1 ? ENOBUFS : 1);
        forward(&f, client.relays, server.relays, &report);
        /* Send until the client's side is full; it reads nothing before
         * that, and then everything: a reset waits for it to read. */
        size_t sent = 0;
        while (atomic_load(fault) != 0 && sent < (256u << 20)) {
            struct pollfd p = {.fd = server.ours, .events = POLLOUT};
            if (poll(&p, 1, patience) != 1)
                break;
            ssize_t n = write(server.ours, data, sizeof(data));
            if (n < 0 && errno != EAGAIN)
                break;
            sent += n > 0 ? (size_t)n : 0;
        }
        ok = ok && receives_reset(client.ours) && report_wait(&report) &&
             report.end.error == FORWARD_ERRORS[i];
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
         {"", an_abort_of_another_relay_is_passed_on_as_a_reset}},
        {"a VM left unread while its client is slow", &leave_unread,
         {"", a_vm_is_always_read}},
        {"one changed bit in a frame", &flip_byte,
         {"", payloads_cross_in_frames}},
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
        atomic_store(&stops_reading, 0);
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
        CHECK(frames_follow_the_contract),
        CHECK(random_frames_stay_within_the_window),
        CHECK(payloads_arrive_unchanged),
        CHECK(payloads_cross_in_frames),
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
        CHECK(finishing_resets_what_the_vm_did_not_end),
        CHECK(finishing_works_in_both_directions),
        CHECK(an_abort_of_a_vm_is_passed_on_as_a_reset),
        CHECK(an_abort_of_another_relay_is_passed_on_as_a_reset),
        CHECK(a_close_of_another_relay_in_order_loses_nothing),
        CHECK(an_abort_reaches_the_vm),
        CHECK(an_abort_of_a_client_that_is_held_back_is_noticed),
        CHECK(an_end_of_a_client_that_is_held_back_waits),
        CHECK(a_reset_reaches_a_client_that_is_reading),
        CHECK(an_early_answer_of_a_vm_survives_a_large_request),
        CHECK(a_vm_is_always_read),
        CHECK(a_service_that_reads_nothing_blocks_one_direction),
        CHECK(both_relays_work_together),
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
