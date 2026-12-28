/* platform.h for the real virtual machine: direct kernel boot under
 * Virtualization.framework, with this program as /init of the initial RAM file
 * system built by kit_tool.c. */
#include "init/platform.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/module.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include <linux/vm_sockets.h> /* needs sys/socket.h first */

#include "init/limits.h"

#define ROOT_DISK "/dev/vda"
#define DATA_DISK "/dev/vdb"
#define SERVICE_CONSOLE "/dev/hvc1"
#define KERNEL_CONSOLE "/dev/console"
#define MODULE_ORDER "/modules/order"
#define HOST_WAIT_S 10
#define LAST_MESSAGE_WAIT_S 1
#define TRACKED_CONNECTIONS_LEAST 8192

const struct platform_paths platform_paths = {
    .cgroup = "/cgroup",
    .root = "/root",
    .data = "/data",
    .files = "/files",
};
const char *const platform_network_device = "eth0";

static int mount_at(const char *type, const char *path, unsigned long flags)
{
    if (mkdir(path, 0755) != 0 && errno != EEXIST)
        return -1;
    return mount(type, path, type, flags, NULL);
}

static int point_standard_files(const char *console)
{
    int fd = open(console, O_RDWR | O_NOCTTY);
    if (fd < 0)
        return -1;
    for (int i = 0; i < 3; i++)
        if (fd != i && dup2(fd, i) < 0)
            return -1;
    if (fd > 2)
        close(fd);
    return 0;
}

int platform_prepare(void)
{
    const char *const directories[] = { platform_paths.root,
                                        platform_paths.data,
                                        platform_paths.files };
    if (mount_at("devtmpfs", "/dev", MS_NOSUID | MS_NOEXEC) != 0 ||
        point_standard_files(KERNEL_CONSOLE) != 0 ||
        mount_at("proc", "/proc", MS_NOSUID | MS_NODEV | MS_NOEXEC) != 0 ||
        mount_at("cgroup2", platform_paths.cgroup,
                 MS_NOSUID | MS_NODEV | MS_NOEXEC) != 0)
        return -1;
    for (size_t i = 0; i < sizeof(directories) / sizeof(directories[0]); i++)
        if (mkdir(directories[i], 0755) != 0 && errno != EEXIST)
            return -1;
    return 0;
}

static int load_module(const char *name)
{
    char path[256];
    snprintf(path, sizeof(path), "/modules/%s", name);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    size_t length = strlen(name);
    int packed = length > 4 && strcmp(name + length - 4, ".zst") == 0;
    int result = (int)syscall(SYS_finit_module, fd, "",
                              packed ? MODULE_INIT_COMPRESSED_FILE : 0);
    int error = errno;
    close(fd);
    errno = error;
    return result == 0 || error == EEXIST ? 0 : -1;
}

/* Each line of the order file is "GROUP FILE", dependencies first. */
int platform_load_modules(enum platform_modules group)
{
    static const char *const names[] = {
        [MODULES_HOST] = "host",
        [MODULES_FILTER] = "filter",
        [MODULES_CONNECTS] = "connects",
    };
    char line[256], line_group[16], file[200];
    FILE *order = fopen(MODULE_ORDER, "re");
    if (!order)
        return -1;
    int result = 0;
    while (result == 0 && fgets(line, sizeof(line), order))
        if (sscanf(line, "%15s %199s", line_group, file) == 2 &&
            strcmp(line_group, names[group]) == 0)
            result = load_module(file);
    int error = errno;
    fclose(order);
    errno = error;
    return result;
}

/* Reads the kernel's setting PATH, a number, into VALUE. */
static int read_setting(const char *path, long *value)
{
    char text[32];
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t n = read(fd, text, sizeof(text) - 1);
    close(fd);
    if (n <= 0)
        return -1;
    text[n] = '\0';
    *value = strtol(text, NULL, 10);
    return 0;
}

static int write_setting(const char *path, long value)
{
    char text[32];
    int length = snprintf(text, sizeof(text), "%ld", value);
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, text, (size_t)length);
    close(fd);
    return n == length ? 0 : -1;
}

int platform_set_kernel_limits(void)
{
    static const char tracked[] = "/proc/sys/net/netfilter/nf_conntrack_max";
    long most;
    /*
     * The kernel gives 256 MiB a table of 2048 tracked connections and clears
     * ended ones out late: with 150 new ones a second it held more than that,
     * although each may go after 10 s, and new ones then waited for seconds.
     * An entry takes memory only while it is there.
     */
    if (read_setting(tracked, &most) != 0 ||
        (most < TRACKED_CONNECTIONS_LEAST &&
         write_setting(tracked, TRACKED_CONNECTIONS_LEAST) != 0))
        return -1;
    /*
     * Root in a new user namespace gets every capability over new network
     * namespaces, including raw sockets and packet filters. The service lacks
     * CAP_SYS_ADMIN, so with this limit it can create no namespace at all.
     */
    return write_setting("/proc/sys/user/max_user_namespaces", 0);
}

static int mount_disk(const char *disk, const char *path)
{
    /* nodev: the service keeps CAP_MKNOD, but its device nodes open nothing. */
    return mount(disk, path, "ext4", MS_NOATIME | MS_NODEV,
                 "errors=remount-ro");
}

int platform_mount_root(void)
{
    return mount_disk(ROOT_DISK, platform_paths.root);
}

int platform_mount_data(void)
{
    return mount_disk(DATA_DISK, platform_paths.data);
}

int platform_open_output(void)
{
    struct termios mode;
    int fd = open(SERVICE_CONSOLE, O_WRONLY | O_NOCTTY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    if (tcgetattr(fd, &mode) == 0) {
        cfmakeraw(&mode); /* the log keeps the bytes the service wrote */
        (void)tcsetattr(fd, TCSANOW, &mode);
    }
    return fd;
}

static int vsock_open(int flags)
{
    return socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC | flags, 0);
}

static int vsock_connect(int fd, uint32_t port)
{
    struct sockaddr_vm host = { .svm_family = AF_VSOCK,
                                .svm_cid = VMADDR_CID_HOST,
                                .svm_port = port };
    return connect(fd, (struct sockaddr *)&host, sizeof(host));
}

static int close_failed(int fd)
{
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

int platform_connect_control(void)
{
    struct timeval wait = { .tv_sec = HOST_WAIT_S };
    int fd = vsock_open(0);
    if (fd < 0)
        return -1;
    if (setsockopt(fd, AF_VSOCK, SO_VM_SOCKETS_CONNECT_TIMEOUT, &wait,
                   sizeof(wait)) != 0 ||
        vsock_connect(fd, INIT_CONTROL_PORT) != 0 ||
        fcntl(fd, F_SETFL, O_NONBLOCK) != 0)
        return close_failed(fd);
    return fd;
}

int platform_connect_host(uint32_t port)
{
    int fd = vsock_open(SOCK_NONBLOCK);
    if (fd >= 0 && vsock_connect(fd, port) != 0 && errno != EINPROGRESS)
        return close_failed(fd);
    return fd;
}

int platform_listen_service(void)
{
    struct sockaddr_vm local = { .svm_family = AF_VSOCK,
                                 .svm_cid = VMADDR_CID_ANY,
                                 .svm_port = INIT_SERVICE_PORT };
    int fd = vsock_open(SOCK_NONBLOCK);
    if (fd >= 0 && (bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0 ||
                    listen(fd, INIT_CONNECTIONS_MAX) != 0))
        return close_failed(fd);
    return fd;
}

int platform_accept_service(int listener)
{
    struct sockaddr_vm peer = { 0 };
    socklen_t length = sizeof(peer);
    int fd = accept4(listener, (struct sockaddr *)&peer, &length,
                     SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (fd >= 0 && peer.svm_cid != VMADDR_CID_HOST) {
        errno = EACCES;
        return close_failed(fd);
    }
    return fd;
}

int64_t platform_clock_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

int platform_set_clock_ms(int64_t now)
{
    struct timespec time = { .tv_sec = now / 1000,
                             .tv_nsec = (long)(now % 1000) * 1000000 };
    return clock_settime(CLOCK_REALTIME, &time);
}

void platform_remove_initial_files(void)
{
    char line[256], group[16], file[200], path[256];
    FILE *order = fopen(MODULE_ORDER, "re");
    while (order && fgets(line, sizeof(line), order))
        if (sscanf(line, "%15s %199s", group, file) == 2) {
            snprintf(path, sizeof(path), "/modules/%s", file);
            unlink(path);
        }
    if (order)
        fclose(order);
    unlink(MODULE_ORDER);
    rmdir("/modules");
    unlink("/init");
}

static void make_clean(const char *path)
{
    /* Not mounted yet is EINVAL. A clean disk needs no journal replay. */
    if (mount(NULL, path, NULL, MS_REMOUNT | MS_RDONLY, NULL) != 0 &&
        errno != EINVAL)
        fprintf(stderr, "hamn-init: %s was not detached cleanly: %s\n", path,
                strerror(errno));
}

void platform_power_off(int control)
{
    if (control >= 0) {
        /* A lingering close returns once the host side answered it, and so
         * has taken everything sent before. */
        struct linger linger = { .l_onoff = 1,
                                 .l_linger = LAST_MESSAGE_WAIT_S };
        (void)setsockopt(control, SOL_SOCKET, SO_LINGER, &linger,
                         sizeof(linger));
        (void)fcntl(control, F_SETFL, 0);
        close(control);
    }
    sync();
    make_clean(platform_paths.root);
    make_clean(platform_paths.data);
    sync();
    /* Never a restart: the VM would come back without its owner knowing. */
    reboot(RB_POWER_OFF);
    fprintf(stderr, "hamn-init: power off failed: %s\n", strerror(errno));
    /* The first process must not end, whatever happens. */
    for (;;)
        pause();
}
