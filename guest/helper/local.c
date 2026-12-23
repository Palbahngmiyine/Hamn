#include "helper/local.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include "init/frame.h"

/* Apps may open many at once, and wait here while no place is free. */
#define BACKLOG 512

static int would_block(void)
{
    return errno == EAGAIN || errno == EWOULDBLOCK;
}

static int set_option(int fd, int level, int option, int value)
{
    return setsockopt(fd, level, option, &value, sizeof(value));
}

static int set_reset_on_close(int fd, int on)
{
    struct linger linger = { .l_onoff = on, .l_linger = 0 };
    return setsockopt(fd, SOL_SOCKET, SO_LINGER, &linger, sizeof(linger));
}

static int close_failed(int fd)
{
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

static int open_socket(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return -1;
    if (fcntl(fd, F_SETFL, O_NONBLOCK) != 0 ||
        set_option(fd, SOL_SOCKET, SO_SNDBUF, LOCAL_BUFFER) != 0 ||
        set_option(fd, SOL_SOCKET, SO_RCVBUF, LOCAL_BUFFER) != 0)
        return close_failed(fd);
    return fd;
}

/* Small writes go out at once: the other end waits for each answer. */
static int prepare_connection(int fd)
{
    return set_option(fd, IPPROTO_TCP, TCP_NODELAY, 1) == 0
               ? set_reset_on_close(fd, 1) : -1;
}

int local_connect(uint16_t port)
{
    return local_connect_to((struct in_addr){ htonl(INADDR_LOOPBACK) }, port);
}

int local_connect_to(struct in_addr to, uint16_t port)
{
    struct sockaddr_in address = {
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr = to,
    };
    int fd = open_socket();
    if (fd < 0)
        return -1;
    if (prepare_connection(fd) != 0 ||
        (connect(fd, (struct sockaddr *)&address, sizeof(address)) != 0 &&
         errno != EINPROGRESS))
        return close_failed(fd);
    return fd;
}

int local_connect_result(int fd)
{
    int error = 0;
    socklen_t size = sizeof(error);
    if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) != 0)
        return errno;
    if (error != 0)
        return error;
    struct sockaddr_in own, peer;
    size = sizeof(own);
    if (getsockname(fd, (struct sockaddr *)&own, &size) != 0)
        return errno;
    size = sizeof(peer);
    if (getpeername(fd, (struct sockaddr *)&peer, &size) != 0)
        return errno;
    return own.sin_port == peer.sin_port &&
                   own.sin_addr.s_addr == peer.sin_addr.s_addr
               ? ECONNREFUSED : 0;
}

int local_listen(struct in_addr address, uint16_t port)
{
    struct sockaddr_in local = { .sin_family = AF_INET,
                                 .sin_port = htons(port),
                                 .sin_addr = address };
    int fd = open_socket();
    if (fd < 0)
        return -1;
    if (set_option(fd, SOL_SOCKET, SO_REUSEADDR, 1) != 0 ||
        bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0 ||
        listen(fd, BACKLOG) != 0)
        return close_failed(fd);
    return fd;
}

int local_accept(int listener)
{
    /* The buffer sizes come from the listener. */
    int fd = accept(listener, NULL, NULL);
    if (fd < 0)
        return -1;
    if (fcntl(fd, F_SETFL, O_NONBLOCK) != 0 || prepare_connection(fd) != 0)
        return close_failed(fd);
    return fd;
}

/* ---- to the socket ---- */

static size_t drop_input(struct local *local)
{
    size_t dropped = local->length;
    free(local->input);
    local->input = NULL;
    local->length = 0;
    return dropped;
}

/* Writes until done or full. Returns the bytes written, and sets DEAF. */
static size_t write_some(struct local *local, const char *bytes, size_t length)
{
    size_t done = 0;
    while (done < length) {
        ssize_t n = write(local->fd, bytes + done, length - done);
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0 && would_block())
            break;
        if (n < 0) {
            /* EPIPE follows an end of its output that was proper. Any other
             * error is an abort, and only this write is told: reading will end
             * as if in order. */
            local->deaf = 1;
            local->aborted |= errno != EPIPE;
            break;
        }
        done += (size_t)n;
    }
    return done;
}

static int keep_input(struct local *local, const char *bytes, size_t length)
{
    if (!local->input) {
        local->input = malloc(FRAME_WINDOW_IN);
        local->offset = 0;
        if (!local->input)
            return -1;
    }
    /* The window leaves room for whatever the mux lets through. */
    size_t at = (local->offset + local->length) % FRAME_WINDOW_IN;
    size_t part = FRAME_WINDOW_IN - at < length ? FRAME_WINDOW_IN - at : length;
    memcpy(local->input + at, bytes, part);
    memcpy(local->input, bytes + part, length - part);
    local->length += length;
    return 0;
}

ssize_t local_take(struct local *local, const char *bytes, size_t length)
{
    size_t done = local->input || local->deaf
                      ? 0 : write_some(local, bytes, length);
    if (local->deaf)
        return (ssize_t)length;
    if (done < length && keep_input(local, bytes + done, length - done) != 0)
        return -1;
    return (ssize_t)done;
}

size_t local_flush(struct local *local)
{
    size_t done = 0;
    while (local->length > 0) {
        size_t part = FRAME_WINDOW_IN - local->offset;
        if (part > local->length)
            part = local->length;
        size_t n = write_some(local, local->input + local->offset, part);
        done += n;
        local->offset = (local->offset + n) % FRAME_WINDOW_IN;
        local->length -= n;
        if (local->deaf)
            break;
        if (n < part)
            return done;
    }
    done += drop_input(local);
    if (local->input_ended && !local->shut && !local->deaf) {
        local->shut = 1;
        /* An error means that the peer is gone; there is nobody to tell. */
        (void)shutdown(local->fd, SHUT_WR);
    }
    return done;
}

void local_take_end(struct local *local)
{
    local->input_ended = 1;
}

int local_done(const struct local *local)
{
    return local->length == 0 && (local->shut || local->deaf);
}

/* ---- from the socket ---- */

size_t local_read(struct local *local, void *out, size_t capacity)
{
    ssize_t n;
    do
        n = read(local->fd, out, capacity);
    while (n < 0 && errno == EINTR);
    if (n > 0)
        return (size_t)n;
    if (n < 0 && would_block())
        return 0;
    local->ended = 1;
    local->aborted |= n < 0;
    return 0;
}

void local_close(struct local *local)
{
    (void)set_reset_on_close(local->fd, 0);
    local_abort(local);
}

void local_abort(struct local *local)
{
    close(local->fd);
    (void)drop_input(local);
    local->fd = -1;
}
