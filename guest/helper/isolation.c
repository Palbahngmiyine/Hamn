#include "helper/isolation.h"

#include <arpa/inet.h>
#include <errno.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "helper/end.h"
#include "helper/local.h"

#define OWN_WAIT_MS 2000

static int64_t now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static void say(const char *line)
{
    size_t length = strlen(line);
    if (write(STDOUT_FILENO, line, length) != (ssize_t)length)
        end(STATUS_FAILED, "write to the host", errno);
}

/* Waits until FD has EVENTS. Returns 0 at UNTIL, or never without one (-1).
 * Ends the process when standard input does. */
static int wait_for(int fd, short events, int64_t until)
{
    for (;;) {
        struct pollfd polls[2] = { { STDIN_FILENO, POLLIN, 0 },
                                   { fd, events, 0 } };
        int64_t left = until - now_ms();
        int ready = poll(polls, 2, until < 0 ? -1 : left > 0 ? (int)left : 0);
        if (ready < 0 && errno != EINTR)
            end(STATUS_FAILED, "wait for events", errno);
        if (ready < 0)
            continue;
        if (polls[0].revents) {
            char byte;
            ssize_t n = read(STDIN_FILENO, &byte, 1);
            if (n == 0)
                _exit(STATUS_ENDED);
            if (n > 0)
                end(STATUS_PROTOCOL, "the host broke the protocol", 0);
            if (errno != EINTR && errno != EAGAIN && errno != EWOULDBLOCK)
                end(STATUS_FAILED, "read from the host", errno);
        }
        if (polls[1].revents)
            return 1;
        if (ready == 0)
            return 0;
    }
}

/* Returns 0 when connected, ETIMEDOUT without any answer, or another error. */
static int connect_within(struct in_addr address, uint16_t port, int wait_ms)
{
    int64_t until = now_ms() + wait_ms;
    int fd = local_connect_to(address, port);
    if (fd < 0)
        return errno;
    int error = wait_for(fd, POLLOUT, until) ? local_connect_result(fd)
                                             : ETIMEDOUT;
    close(fd);
    return error;
}

/* The address of this container on its only network. */
static struct in_addr own_address(void)
{
    struct ifaddrs *all;
    if (getifaddrs(&all) != 0)
        end(STATUS_FAILED, "read the addresses", errno);
    for (const struct ifaddrs *i = all; i; i = i->ifa_next) {
        if (!i->ifa_addr || i->ifa_addr->sa_family != AF_INET ||
            i->ifa_flags & IFF_LOOPBACK || !(i->ifa_flags & IFF_UP))
            continue;
        struct sockaddr_in address;
        memcpy(&address, i->ifa_addr, sizeof(address));
        freeifaddrs(all);
        return address.sin_addr;
    }
    end(STATUS_FAILED, "no network has an IPv4 address", 0);
}

/* Listens on PORT, or any for 0, of the own address, proves that a connection
 * gets there, and says so. Returns the listener. */
static int prove_network(uint16_t port)
{
    char line[64], text[INET_ADDRSTRLEN];
    struct sockaddr_in own;
    socklen_t size = sizeof(own);
    int listener = local_listen(own_address(), port);
    if (listener < 0 ||
        getsockname(listener, (struct sockaddr *)&own, &size) != 0)
        end(STATUS_FAILED, "listen on the own address", errno);
    int error = connect_within(own.sin_addr, ntohs(own.sin_port), OWN_WAIT_MS);
    if (error)
        end(STATUS_FAILED, "connect to the own address", error);
    inet_ntop(AF_INET, &own.sin_addr, text, sizeof(text));
    snprintf(line, sizeof(line), "ready %s:%u\n", text, ntohs(own.sin_port));
    say(line);
    return listener;
}

_Noreturn void isolation_receive(uint16_t port)
{
    int listener = prove_network(port);
    for (;;) {
        wait_for(listener, POLLIN, -1);
        /* Closed in order, not reset: the sender must see that it got here. */
        int fd = accept(listener, NULL, NULL);
        if (fd >= 0)
            close(fd);
        else if (errno != EINTR && errno != EAGAIN && errno != EWOULDBLOCK &&
                 errno != ECONNABORTED)
            end(STATUS_FAILED, "take a connection", errno);
    }
}

_Noreturn void isolation_send(struct in_addr address, uint16_t port,
                              int wait_ms)
{
    close(prove_network(0));
    int error = connect_within(address, port,
                               wait_ms > ISOLATION_UNREACHABLE_MS
                                   ? wait_ms : ISOLATION_UNREACHABLE_MS);
    if (error == 0) {
        say("result connected\n");
    } else if (error == ETIMEDOUT) {
        say("result timeout\n");
    } else {
        say("result failed\n");
        end(STATUS_ENDED, "connect", error);
    }
    _exit(STATUS_ENDED);
}
