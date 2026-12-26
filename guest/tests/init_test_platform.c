/*
 * platform.h for test_init_linux.c: hamn-init's own main.c as process 1 of
 * new namespaces instead of a virtual machine. The test lays the root
 * directory out like the initial RAM file system and adds /host:
 *
 *   /host/control, /host/connect  unix sockets the test listens on (for the
 *                                 vsock ports 1024 and 1026)
 *   /host/service                 unix socket init listens on (port 1025)
 *   /host/console, /host/kernel   what the service and init print
 *   /host/clock                   every clock setting, one per line
 *   /host/image, /host/data       directories in place of the two disks
 *   /host/no-GROUP                makes loading that module group fail
 *   /host/connect-fails           connections for port 1026 fail after they
 *                                 began, as those of vsock do
 *   /host/small-control           the control connection takes some KiB
 *   /host/failing-probes          init's first connection to the service cannot
 *                                 be made, and the second one goes on only when
 *                                 the service has reset it
 *   /host/full-control            and has none left when init gets it: empty lines
 *   /host/unwatched-pipes         epoll takes no pipe
 *   /host/unreadable-files        files of the image give one byte, then EIO
 *
 * Left out, because the machine that runs the test shares them: module
 * loading, the clock, the limit on user namespaces and the power switch.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include "init/limits.h"
#include "init/platform.h"

const struct platform_paths platform_paths = {
    .cgroup = "/cgroup",
    .root = "/root",
    .data = "/data",
    .files = "/files",
};
const char *const platform_network_device = "eth0";

static int unreadable_files;

ssize_t __real_read(int fd, void *buffer, size_t size);
ssize_t __wrap_read(int fd, void *buffer, size_t size);

ssize_t __wrap_read(int fd, void *buffer, size_t size)
{
    struct stat info;
    if (!unreadable_files || fstat(fd, &info) != 0 || !S_ISREG(info.st_mode))
        return __real_read(fd, buffer, size);
    if (lseek(fd, 0, SEEK_CUR) == 0)
        return __real_read(fd, buffer, 1);
    errno = EIO;
    return -1;
}

/* glibc's read of a program with _FORTIFY_SOURCE, which Ubuntu's compiler sets
 * by itself, wherever only the run tells how much room there is. */
ssize_t __wrap___read_chk(int fd, void *buffer, size_t size, size_t room);

ssize_t __wrap___read_chk(int fd, void *buffer, size_t size, size_t room)
{
    if (size > room)
        abort();
    return __wrap_read(fd, buffer, size);
}

int __real_connect(int fd, const struct sockaddr *to, socklen_t size);
int __wrap_connect(int fd, const struct sockaddr *to, socklen_t size);

int __wrap_connect(int fd, const struct sockaddr *to, socklen_t size)
{
    static int count;
    int type = 0;
    socklen_t length = sizeof(type);
    if (to->sa_family != AF_INET ||
        getsockopt(fd, SOL_SOCKET, SO_TYPE, &type, &length) != 0 ||
        type != SOCK_STREAM || access("/host/failing-probes", F_OK) != 0 ||
        ++count > 2)
        return __real_connect(fd, to, size);
    if (count == 1) {
        errno = ENOBUFS;
        return -1;
    }
    int result = __real_connect(fd, to, size), error = errno;
    struct pollfd reset = { .fd = fd };
    (void)poll(&reset, 1, 5000);
    errno = error;
    return result;
}

int __real_epoll_ctl(int epoll, int what, int fd, struct epoll_event *event);
int __wrap_epoll_ctl(int epoll, int what, int fd, struct epoll_event *event);

int __wrap_epoll_ctl(int epoll, int what, int fd, struct epoll_event *event)
{
    struct stat info;
    if (what == EPOLL_CTL_ADD && fstat(fd, &info) == 0 &&
        S_ISFIFO(info.st_mode) && access("/host/unwatched-pipes", F_OK) == 0) {
        errno = ENOSPC;
        return -1;
    }
    return __real_epoll_ctl(epoll, what, fd, event);
}

int platform_prepare(void)
{
    /* Now, because the service's process does not see /host any more. */
    unreadable_files = access("/host/unreadable-files", F_OK) == 0;
    int fd = open("/host/kernel", O_WRONLY | O_CREAT | O_APPEND, 0600);
    return fd >= 0 && dup2(fd, 0) >= 0 && dup2(fd, 1) >= 0 && dup2(fd, 2) >= 0
               ? 0 : -1;
}

int platform_load_modules(enum platform_modules group)
{
    static const char *const refusals[] = {
        [MODULES_HOST] = "/host/no-host",
        [MODULES_FILTER] = "/host/no-filter",
        [MODULES_CONNECTS] = "/host/no-connects",
    };
    if (access(refusals[group], F_OK) != 0)
        return 0;
    errno = ENOKEY;
    return -1;
}

int platform_set_kernel_limits(void)
{
    return 0;
}

static int show(const char *source, const char *target)
{
    return mount(source, target, NULL, MS_BIND, NULL) == 0 &&
           mount(NULL, target, NULL, MS_REMOUNT | MS_BIND | MS_NODEV, NULL) == 0
               ? 0 : -1;
}

int platform_mount_root(void)
{
    return show("/host/image", platform_paths.root);
}

int platform_mount_data(void)
{
    return show("/host/data", platform_paths.data);
}

int platform_open_output(void)
{
    return open("/host/console", O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC,
                0600);
}

static int host_socket(const char *path, int flags, int listening)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    snprintf(address.sun_path, sizeof(address.sun_path), "%s", path);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | flags, 0);
    int failed = fd < 0;
    if (!failed && listening)
        failed = bind(fd, (struct sockaddr *)&address, sizeof(address)) != 0 ||
                 listen(fd, INIT_CONNECTIONS_MAX) != 0;
    else if (!failed)
        failed = connect(fd, (struct sockaddr *)&address, sizeof(address)) != 0;
    if (!failed)
        return fd;
    if (fd >= 0)
        close(fd);
    return -1;
}

int platform_connect_control(void)
{
    int fd = host_socket("/host/control", 0, 0);
    int least = 1;
    if (access("/host/small-control", F_OK) == 0)
        setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &least, sizeof(least));
    if (fd < 0 || fcntl(fd, F_SETFL, O_NONBLOCK) != 0)
        return -1;
    if (access("/host/full-control", F_OK) == 0)
        while (write(fd, "\n", 1) == 1)
            ;
    return fd;
}

/* A socket that is writable at once and has an error: the port is closed. */
static int failing_socket(void)
{
    struct sockaddr_in nobody = { .sin_family = AF_INET, .sin_port = htons(9),
                                  .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd >= 0 && connect(fd, (struct sockaddr *)&nobody, sizeof(nobody)) == 0)
        (void)!write(fd, "", 1);
    return fd;
}

int platform_connect_host(uint32_t port)
{
    if (access("/host/connect-fails", F_OK) == 0)
        return failing_socket();
    if (port == INIT_CONNECT_PORT)
        return host_socket("/host/connect", SOCK_NONBLOCK, 0);
    errno = ECONNREFUSED;
    return -1;
}

int platform_listen_service(void)
{
    return host_socket("/host/service", SOCK_NONBLOCK, 1);
}

int platform_accept_service(int listener)
{
    return accept4(listener, NULL, NULL, SOCK_CLOEXEC | SOCK_NONBLOCK);
}

int64_t platform_clock_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

int platform_set_clock_ms(int64_t now)
{
    FILE *file = fopen("/host/clock", "ae");
    if (!file)
        return -1;
    fprintf(file, "%lld\n", (long long)now);
    return fclose(file);
}

void platform_remove_initial_files(void)
{
    unlink("/init");
}

/* The end of this process ends the PID namespace. Like the real one, it waits
 * until the host has read everything, here without a limit. */
void platform_power_off(int control)
{
    char byte;
    if (control >= 0) {
        fcntl(control, F_SETFL, 0);
        shutdown(control, SHUT_WR);
        while (read(control, &byte, 1) > 0)
            ;
    }
    _exit(0);
}
