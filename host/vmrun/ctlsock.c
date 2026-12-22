#include "vmrun/ctlsock.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include <dispatch/dispatch.h>

#ifdef HAMN_TEST
static int test_nonblocking_error;

static void (*test_before_send)(void);

void ctlsock_test_fail_nonblocking_once(int error)
{
    test_nonblocking_error = error;
}

void ctlsock_test_before_send(void (*hook)(void))
{
    test_before_send = hook;
}
#endif

#define CTL_REQUEST_CAP 512

/* An accepted connection whose request line has not fully arrived. */
struct ctl_conn {
    int fd;                   /* -1 marks a free slot */
    uint64_t order;           /* accept order: the smallest waited longest */
    dispatch_source_t source; /* reads fd; its cancel handler closes fd */
    int peer_gone;            /* closed before the accept: send no reply */
    size_t length;
    char request[CTL_REQUEST_CAP];
};

/* One served socket. Only the dispatch main queue reads or writes it, except
 * `closed`, which ctlsock_close sets from any thread and every handler reads
 * first. The listener's cancel handler frees it, on the main queue too. */
struct ctl_server {
    atomic_int closed;
    dispatch_source_t listener;
    struct ctlsock_handlers handlers;
    uint64_t start_sec;
    uint64_t start_usec;
    uint64_t accepted;
    struct ctl_conn waiting[CTLSOCK_WAITING_MAX];
};

/* Ends a waiting connection and frees its slot. The descriptor stays open
 * until the cancel handler runs, so its number cannot name a newer connection
 * before then, and a cancelled source delivers no further event, so the slot
 * can hold another connection at once. */
static void conn_end(struct ctl_conn *conn)
{
    dispatch_source_cancel(conn->source);
    dispatch_release(conn->source);
    conn->source = NULL;
    conn->fd = -1;
}

/* Answers with an observation, which can be larger than what an unread socket
 * takes at once: the send buffer is made large enough first, so that the main
 * queue never waits for a slow peer and has nothing to remember. A reply that
 * the kernel still cuts has no newline, which its reader takes as no reply. */
static void reply_observation(const struct ctl_server *server, int fd)
{
    char *text = server->handlers.observe(server->handlers.context);
    size_t length = text ? strlen(text) : 0;
    char *line = length > 0 && length < CTLSOCK_OBSERVATION_CAP &&
                 !memchr(text, '\n', length) ? malloc(length + 1) : NULL;
    if (line) {
        memcpy(line, text, length);
        line[length++] = '\n';
        int size = (int)length;
        (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &size, sizeof(size));
        (void)write(fd, line, length);
    } else {
        static const char none[] = "{\"error\":\"no observation\"}\n";
        (void)write(fd, none, sizeof(none) - 1);
    }
    free(line);
    free(text);
}

/* Reads what has arrived on a waiting connection and answers it once its
 * request is complete. An accepted connection carries no request yet when
 * its peer is still between connect() and write(), so the read source, not
 * the accept, decides when to read. */
static void conn_readable(struct ctl_server *server, struct ctl_conn *conn)
{
    if (atomic_load(&server->closed))
        return;
    ssize_t n = read(conn->fd, conn->request + conn->length,
                     sizeof(conn->request) - 1 - conn->length);
    if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR))
        return;
    if (n < 0 || (n == 0 && conn->length == 0)) {
        conn_end(conn);
        return;
    }
    conn->length += (size_t)n;
    conn->request[conn->length] = '\0';
    /* A request is one line. A peer that ended its input or filled the
     * buffer has sent all of the request that is read. */
    if (n > 0 && conn->length < sizeof(conn->request) - 1 &&
        !memchr(conn->request, '\n', conn->length))
        return;

    const struct ctlsock_handlers *handlers = &server->handlers;
    char resp[256] = "";
    int do_stop = 0;
    if (strstr(conn->request, "\"status\"")) {
        snprintf(resp, sizeof(resp),
                 "{\"state\":\"%s\",\"pid\":%d,"
                 "\"start_sec\":%" PRIu64 ",\"start_usec\":%" PRIu64
                 "}\n",
                 handlers->state(handlers->context), getpid(),
                 server->start_sec, server->start_usec);
    } else if (strstr(conn->request, "\"stop\"")) {
        snprintf(resp, sizeof(resp), "{\"ok\":true}\n");
        do_stop = 1;
    } else if (handlers->observe && strstr(conn->request, "\"service\"")) {
        if (!conn->peer_gone)
            reply_observation(server, conn->fd);
    } else {
        snprintf(resp, sizeof(resp), "{\"error\":\"unknown command\"}\n");
    }
    /* A peer that goes away now gets no reply; nobody is left to tell. */
    if (!conn->peer_gone && resp[0])
        write(conn->fd, resp, strlen(resp));
    conn_end(conn);

    /* The handler may close the server, which is then freed later. */
    if (do_stop && handlers->stop)
        handlers->stop(handlers->context);
}

/* Starts waiting for the request of a newly accepted connection. */
static void conn_admit(struct ctl_server *server, int cfd)
{
    /* Reading must never block the main queue. */
    int flags = fcntl(cfd, F_GETFL);
    if (flags < 0 || fcntl(cfd, F_SETFL, flags | O_NONBLOCK) != 0) {
        close(cfd);
        return;
    }
    /* A reply to a peer that has gone away must not raise SIGPIPE in the
     * supervisor. The kernel refuses the option once the peer has closed;
     * the request such a peer sent first is still carried out, without a
     * reply. */
    int one = 1;
    int peer_gone = setsockopt(cfd, SOL_SOCKET, SO_NOSIGPIPE, &one,
                               sizeof(one)) != 0;
    dispatch_source_t source = dispatch_source_create(
        DISPATCH_SOURCE_TYPE_READ, (uintptr_t)cfd, 0,
        dispatch_get_main_queue());
    if (!source) {
        close(cfd);
        return;
    }

    /* A free slot, or else the connection that has waited longest. */
    struct ctl_conn *conn = &server->waiting[0];
    for (size_t i = 0; i < CTLSOCK_WAITING_MAX; i++) {
        struct ctl_conn *candidate = &server->waiting[i];
        if (candidate->fd < 0) {
            conn = candidate;
            break;
        }
        if (candidate->order < conn->order)
            conn = candidate;
    }
    if (conn->fd >= 0)
        conn_end(conn);

    conn->fd = cfd;
    conn->order = ++server->accepted;
    conn->source = source;
    conn->peer_gone = peer_gone;
    conn->length = 0;
    dispatch_source_set_event_handler(source, ^{
        conn_readable(server, conn);
    });
    dispatch_source_set_cancel_handler(source, ^{
        close(cfd);
    });
    dispatch_resume(source);
}

static int socket_path_capture(const char *path, dev_t *dev_out,
                               ino_t *ino_out)
{
    struct stat sb;
    if (!path || !dev_out || !ino_out || lstat(path, &sb) != 0 ||
        !S_ISSOCK(sb.st_mode) || sb.st_uid != geteuid() || sb.st_nlink != 1)
        return -1;
    *dev_out = sb.st_dev;
    *ino_out = sb.st_ino;
    return 0;
}

int ctlsock_unlink_owned(const char *path, dev_t dev, ino_t ino)
{
    struct stat sb;
    if (!path) {
        errno = EINVAL;
        return -1;
    }
    if (lstat(path, &sb) != 0)
        return errno == ENOENT ? 0 : -1;
    if (!S_ISSOCK(sb.st_mode) || sb.st_dev != dev || sb.st_ino != ino) {
        errno = ESTALE;
        return -1;
    }
    return unlink(path);
}

void ctlsock_close(struct ctlsock *control)
{
    struct ctl_server *server = control->server;
    if (!server)
        return;
    control->server = NULL;
    atomic_store(&server->closed, 1);
    /* Not freed here: a handler may be running on the main queue. */
    dispatch_source_cancel(server->listener);
}

int ctlsock_serve(const char *path, const struct ctlsock_handlers *handlers,
                  uint64_t start_sec, uint64_t start_usec,
                  struct ctlsock *control)
{
    assert(handlers->state);
    *control = (struct ctlsock){ 0 };

    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;

    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) {
        close(fd);
        return -1;
    }
    strcpy(sa.sun_path, path);

    if (bind(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        close(fd);
        return -1;
    }
    dev_t path_dev;
    ino_t path_ino;
    if (socket_path_capture(path, &path_dev, &path_ino) != 0) {
        close(fd);
        return -1;
    }
    if (chmod(path, 0600) != 0 || listen(fd, 8) != 0) {
        int saved = errno;
        (void)ctlsock_unlink_owned(path, path_dev, path_ino);
        close(fd);
        errno = saved;
        return -1;
    }
    int flags = fcntl(fd, F_GETFL);
#ifdef HAMN_TEST
    if (test_nonblocking_error != 0) {
        errno = test_nonblocking_error;
        test_nonblocking_error = 0;
        flags = -1;
    }
#endif
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) != 0) {
        int saved = errno;
        (void)ctlsock_unlink_owned(path, path_dev, path_ino);
        close(fd);
        errno = saved;
        return -1;
    }

    dev_t current_dev;
    ino_t current_ino;
    if (socket_path_capture(path, &current_dev, &current_ino) != 0 ||
        current_dev != path_dev || current_ino != path_ino) {
        (void)ctlsock_unlink_owned(path, path_dev, path_ino);
        close(fd);
        errno = ESTALE;
        return -1;
    }

    struct ctl_server *server = calloc(1, sizeof(*server));
    dispatch_source_t src = server ? dispatch_source_create(
        DISPATCH_SOURCE_TYPE_READ, (uintptr_t)fd, 0,
        dispatch_get_main_queue()) : NULL;
    if (!src) {
        int saved = errno;
        free(server);
        (void)ctlsock_unlink_owned(path, path_dev, path_ino);
        close(fd);
        errno = saved;
        return -1;
    }
    server->listener = src;
    server->handlers = *handlers;
    server->start_sec = start_sec;
    server->start_usec = start_usec;
    for (size_t i = 0; i < CTLSOCK_WAITING_MAX; i++)
        server->waiting[i].fd = -1;
    dispatch_source_set_event_handler(src, ^{
        while (!atomic_load(&server->closed)) {
            int cfd = accept(fd, NULL, NULL);
            if (cfd < 0) {
                if (errno == EWOULDBLOCK || errno == EAGAIN)
                    break;
                if (errno == EINTR)
                    continue;
                break;
            }
            conn_admit(server, cfd);
        }
    });
    dispatch_source_set_cancel_handler(src, ^{
        close(fd);
        for (size_t i = 0; i < CTLSOCK_WAITING_MAX; i++)
            if (server->waiting[i].fd >= 0)
                conn_end(&server->waiting[i]);
        dispatch_release(server->listener);
        free(server);
    });
    dispatch_resume(src);
    *control = (struct ctlsock){ .server = server, .dev = path_dev,
                                 .ino = path_ino };
    return 0;
}

/* What one connection of a status query came to. */
enum status_attempt {
    ATTEMPT_REPLIED,
    ATTEMPT_UNAVAILABLE,
    ATTEMPT_UNCERTAIN,
    /* The server closed the connection without replying. */
    ATTEMPT_UNANSWERED,
};

/* The deadline of a query whose sends and receives each wait timeout_ms. */
#define NO_DEADLINE LLONG_MAX

static long long monotonic_ms(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return -1;
    return (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

/* How long the next send or receive of a query may wait: timeout_ms, or what
 * is left until deadline_ms on the monotonic clock if that is less; 0 once
 * the deadline has passed or the clock cannot be read. */
static int wait_limit_ms(int timeout_ms, long long deadline_ms)
{
    if (deadline_ms == NO_DEADLINE)
        return timeout_ms;
    long long now = monotonic_ms();
    if (now < 0 || now >= deadline_ms)
        return 0;
    long long left = deadline_ms - now;
    return left < timeout_ms ? (int)left : timeout_ms;
}

/* Sets SO_SNDTIMEO or SO_RCVTIMEO of fd to ms, at least 1: 0 would mean no
 * limit. */
static int set_wait_limit(int fd, int option, int ms)
{
    struct timeval tv = { .tv_sec = ms / 1000,
                          .tv_usec = (ms % 1000) * 1000 };
    return setsockopt(fd, SOL_SOCKET, option, &tv, sizeof(tv));
}

/* Connects to path and sends request, one line. ATTEMPT_REPLIED sets *fd_out
 * to the connection, whose receive limit is set, and the caller closes it;
 * any other result leaves nothing open. */
static enum status_attempt send_request(const char *path, const char *request,
                                        int timeout_ms, long long deadline_ms,
                                        int *fd_out)
{
    const ssize_t len = (ssize_t)strlen(request);

    /* No connection is opened once the query's time is spent. */
    int ms = wait_limit_ms(timeout_ms, deadline_ms);
    if (ms < 1)
        return ATTEMPT_UNCERTAIN;
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0)
        return ATTEMPT_UNCERTAIN;

    /* Both limits are set before connecting: once the server has closed
     * the connection, setsockopt fails with EINVAL. */
    if (set_wait_limit(fd, SO_RCVTIMEO, ms) != 0 ||
        set_wait_limit(fd, SO_SNDTIMEO, ms) != 0) {
        close(fd);
        return ATTEMPT_UNCERTAIN;
    }
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));

    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(sa.sun_path)) {
        close(fd);
        return ATTEMPT_UNCERTAIN;
    }
    strcpy(sa.sun_path, path);

    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) != 0) {
        int saved = errno;
        close(fd);
        return saved == ENOENT || saved == ECONNREFUSED ||
                       saved == ENOTSOCK
                   ? ATTEMPT_UNAVAILABLE
                   : ATTEMPT_UNCERTAIN;
    }
#ifdef HAMN_TEST
    if (test_before_send)
        test_before_send();
#endif
    /* A server that closed the connection before the request reached it
     * fails the write with EPIPE; one that closed it afterwards ends the
     * reply before its first byte. */
    ssize_t sent = write(fd, request, (size_t)len);
    if (sent != len) {
        int saved = errno;
        close(fd);
        return sent < 0 && saved == EPIPE ? ATTEMPT_UNANSWERED
                                          : ATTEMPT_UNCERTAIN;
    }
    if (deadline_ms != NO_DEADLINE) {
        /* The receive gets only what the send left of the query. setsockopt
         * fails once the server has closed the connection, possibly after
         * its reply, and the read then returns at once; otherwise the limit
         * set before connecting still bounds it. */
        ms = wait_limit_ms(timeout_ms, deadline_ms);
        if (ms < 1) {
            close(fd);
            return ATTEMPT_UNCERTAIN;
        }
        (void)set_wait_limit(fd, SO_RCVTIMEO, ms);
    }
    *fd_out = fd;
    return ATTEMPT_REPLIED;
}

static enum status_attempt status_attempt(const char *path, char *resp,
                                          size_t cap, int timeout_ms,
                                          long long deadline_ms)
{
    int fd;
    enum status_attempt sent = send_request(path, "{\"cmd\":\"status\"}\n",
                                            timeout_ms, deadline_ms, &fd);
    if (sent != ATTEMPT_REPLIED)
        return sent;
    ssize_t n = read(fd, resp, cap - 1);
    close(fd);
    if (n == 0)
        return ATTEMPT_UNANSWERED;
    if (n < 0)
        return ATTEMPT_UNCERTAIN;
    resp[n] = '\0';
    return ATTEMPT_REPLIED;
}

static int query_status(const char *path, char *resp, size_t cap,
                        int timeout_ms, long long deadline_ms)
{
    for (int attempt = 0; attempt < CTLSOCK_STATUS_ATTEMPTS; attempt++) {
        switch (status_attempt(path, resp, cap, timeout_ms, deadline_ms)) {
        case ATTEMPT_REPLIED:
            return CTLSOCK_QUERY_OK;
        case ATTEMPT_UNAVAILABLE:
            return CTLSOCK_QUERY_UNAVAILABLE;
        case ATTEMPT_UNCERTAIN:
            return CTLSOCK_QUERY_UNCERTAIN;
        case ATTEMPT_UNANSWERED:
            break;
        }
    }
    return CTLSOCK_QUERY_UNCERTAIN;
}

int ctlsock_query_status(const char *path, char *resp, size_t cap,
                         int timeout_ms)
{
    /* SO_SNDTIMEO and SO_RCVTIMEO of 0 would mean no limit. */
    assert(timeout_ms >= 1);
    return query_status(path, resp, cap, timeout_ms, NO_DEADLINE);
}

int ctlsock_query_status_within(const char *path, char *resp, size_t cap,
                                int budget_ms)
{
    assert(budget_ms >= 1);
    long long now = monotonic_ms();
    if (now < 0)
        return CTLSOCK_QUERY_UNCERTAIN;
    return query_status(path, resp, cap, budget_ms, now + budget_ms);
}

int ctlsock_query_service(const char *path, char *resp, size_t cap,
                          int budget_ms)
{
    assert(budget_ms >= 1);
    long long now = monotonic_ms();
    if (now < 0)
        return CTLSOCK_QUERY_UNCERTAIN;
    long long deadline_ms = now + budget_ms;
    int fd;
    switch (send_request(path, "{\"cmd\":\"service\"}\n", budget_ms,
                         deadline_ms, &fd)) {
    case ATTEMPT_REPLIED:
        break;
    case ATTEMPT_UNAVAILABLE:
        return CTLSOCK_QUERY_UNAVAILABLE;
    default:
        return CTLSOCK_QUERY_UNCERTAIN;
    }
    size_t length = 0;
    int complete = 0;
    while (!complete && length < cap) {
        int ms = wait_limit_ms(budget_ms, deadline_ms);
        if (ms < 1)
            break;
        /* Fails when the server has closed after its reply; the read then
         * returns at once. */
        (void)set_wait_limit(fd, SO_RCVTIMEO, ms);
        ssize_t n = read(fd, resp + length, cap - length);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            break;
        char *newline = memchr(resp + length, '\n', (size_t)n);
        length += (size_t)n;
        if (newline) {
            *newline = '\0';
            complete = 1;
        }
    }
    close(fd);
    return complete ? CTLSOCK_QUERY_OK : CTLSOCK_QUERY_UNCERTAIN;
}
