#include "init/mesh.h"

#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <sched.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#include "init/link.h"

#define NEAR_DEVICE "hamn0"
#define FAR_DEVICE "hamn1"
#define PREFIX 24
#define BACKLOG 128

static const uint8_t near_address[4] = { 169, 254, 77, 1 };

void mesh_address(size_t target, uint8_t address[4])
{
    memcpy(address, near_address, 4);
    address[3] = (uint8_t)(2 + target);
}

static int open_listener(const uint8_t address[4], uint16_t port)
{
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0)
        return -1;
    struct sockaddr_in local = { .sin_family = AF_INET,
                                 .sin_port = htons(port) };
    memcpy(&local.sin_addr, address, 4);
    if (bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0 ||
        listen(fd, BACKLOG) != 0) {
        int error = errno;
        close(fd);
        errno = error;
        return -1;
    }
    return fd;
}

/* Runs inside the second namespace. */
static int open_targets(const struct init_target *targets, size_t count,
                        int *listeners, const char **what)
{
    *what = "bring up the connection cable";
    if (link_up(FAR_DEVICE) != 0)
        return -1;
    for (size_t i = 0; i < count; i++) {
        uint8_t address[4];
        mesh_address(i, address);
        *what = "add a connection address";
        if (link_add_address(FAR_DEVICE, address, PREFIX) != 0)
            return -1;
        *what = "listen for a connection target";
        if ((listeners[i] = open_listener(address, targets[i].port)) < 0)
            return -1;
    }
    return 0;
}

static int open_namespace(void)
{
    return open("/proc/thread-self/ns/net", O_RDONLY | O_CLOEXEC);
}

int mesh_open(const struct init_target *targets, size_t count, int *listeners,
              const char **what)
{
    if (count == 0)
        return 0;
    int result = -1, far = -1;
    *what = "open the network namespace";
    int own = open_namespace();
    if (own < 0)
        return -1;
    *what = "create the connection namespace";
    if (unshare(CLONE_NEWNET) != 0)
        goto out;
    far = open_namespace();
    if (setns(own, CLONE_NEWNET) != 0 || far < 0)
        goto out;
    *what = "create the connection cable";
    if (link_add_veth(NEAR_DEVICE, FAR_DEVICE, far) != 0 ||
        link_up(NEAR_DEVICE) != 0 ||
        link_add_address(NEAR_DEVICE, near_address, PREFIX) != 0)
        goto out;
    *what = "enter the connection namespace";
    if (setns(far, CLONE_NEWNET) != 0)
        goto out;
    result = open_targets(targets, count, listeners, what);
    if (setns(own, CLONE_NEWNET) != 0) {
        *what = "leave the connection namespace";
        result = -1;
    }
out:;
    int error = errno;
    close(own);
    if (far >= 0)
        close(far);
    errno = error;
    return result;
}
