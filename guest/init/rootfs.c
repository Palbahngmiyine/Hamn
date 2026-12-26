#include "init/rootfs.h"

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/openat2.h>
#include <stdio.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#include "init/policy.h"

#define QUIET_FLAGS (MS_NOSUID | MS_NODEV | MS_NOEXEC)

/* Opens PATH as a process whose root directory is ROOT_FD would. */
static int open_inside(int root_fd, const char *path, uint64_t flags,
                       uint64_t mode)
{
    struct open_how how = { .flags = flags | O_CLOEXEC, .mode = mode,
                            .resolve = RESOLVE_IN_ROOT };
    return (int)syscall(SYS_openat2, root_fd, path, &how, sizeof(how));
}

int rootfs_directory(int root_fd, const char *directory)
{
    char path[PATH_MAX];
    if (snprintf(path, sizeof(path), "%s", directory) >= (int)sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    int parent = open_inside(root_fd, "/", O_PATH | O_DIRECTORY, 0);
    for (char *part = path; parent >= 0;) {
        part += strspn(part, "/");
        if (!*part)
            return parent;
        char *end = part + strcspn(part, "/");
        char next = *end;
        *end = '\0';
        int fd = open_inside(root_fd, path, O_PATH | O_DIRECTORY, 0);
        if (fd < 0 && errno == ENOENT &&
            mkdirat(parent, part, 0755) == 0)
            fd = open_inside(root_fd, path, O_PATH | O_DIRECTORY, 0);
        int error = errno;
        close(parent);
        errno = error;
        parent = fd;
        *end = next;
        part = end;
    }
    return -1;
}

static int bind_over(const char *source, int target)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", target);
    return mount(source, path, NULL, MS_BIND, NULL);
}

/*
 * Shows the file SOURCE as /etc/NAME. A link in the image is followed inside
 * the image; one that leads nowhere is replaced, as /etc/resolv.conf often is
 * a link into a /run that only exists on a full system.
 */
static int show_file(int root_fd, const char *source, const char *name)
{
    char path[64];
    snprintf(path, sizeof(path), "/etc/%s", name);
    int etc = rootfs_directory(root_fd, "/etc");
    if (etc < 0)
        return -1;
    int target = open_inside(root_fd, path, O_PATH, 0);
    if (target < 0 && errno == ENOENT) {
        if (unlinkat(etc, name, 0) != 0 && errno != ENOENT)
            goto out;
        int made = openat(etc, name, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC,
                          0644);
        if (made < 0)
            goto out;
        close(made);
        target = open_inside(root_fd, path, O_PATH, 0);
    }
out:;
    int result = target < 0 ? -1 : bind_over(source, target);
    int error = errno;
    if (target >= 0)
        close(target);
    close(etc);
    errno = error;
    return result;
}

static int join(char *out, size_t capacity, const char *root, const char *path)
{
    int n = snprintf(out, capacity, "%s%s", root, path);
    if (n < 0 || (size_t)n >= capacity) {
        errno = ENAMETOOLONG;
        return -1;
    }
    return 0;
}

/* Ensures ROOT/PATH is a directory itself and not a link to somewhere else. */
static int real_directory(const char *path)
{
    struct stat info;
    if (mkdir(path, 0755) == 0)
        return 0;
    if (errno != EEXIST || lstat(path, &info) != 0)
        return -1;
    if (!S_ISDIR(info.st_mode)) {
        errno = ENOTDIR;
        return -1;
    }
    return 0;
}

/* A link of the image can lead the data disk to a place that a mount of init's
 * own covered later. The service would then write to that one. */
static int data_disk_shows(int root_fd, const struct rootfs_inputs *inputs)
{
    struct stat disk, seen;
    int fd = open_inside(root_fd, inputs->data_mount, O_PATH | O_DIRECTORY, 0);
    if (fd < 0)
        return -1;
    int failed = fstat(fd, &seen) != 0 || stat(inputs->data, &disk) != 0;
    int error = errno;
    close(fd);
    errno = error;
    if (!failed && (seen.st_dev != disk.st_dev || seen.st_ino != disk.st_ino)) {
        errno = EBUSY;
        failed = 1;
    }
    return failed ? -1 : 0;
}

static int mount_kernel_files(const char *root, const char *where,
                              const char *type, unsigned long flags,
                              const char *options)
{
    char path[PATH_MAX];
    if (join(path, sizeof(path), root, where) != 0 || real_directory(path) != 0)
        return -1;
    return mount(type, path, type, flags, options);
}

/* From here on ROOT/dev, ROOT/proc and ROOT/sys are init's own mounts. */
static int fill_dev(const char *root)
{
    static const char *const links[][2] = {
        { "/proc/self/fd", "/dev/fd" },
        { "/proc/self/fd/0", "/dev/stdin" },
        { "/proc/self/fd/1", "/dev/stdout" },
        { "/proc/self/fd/2", "/dev/stderr" },
        { "pts/ptmx", "/dev/ptmx" },
    };
    char path[PATH_MAX], source[64];
    for (size_t i = 0; policy_devices[i]; i++) {
        snprintf(source, sizeof(source), "/dev/%s", policy_devices[i]);
        if (join(path, sizeof(path), root, source) != 0)
            return -1;
        int fd = open(path, O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC, 0666);
        if (fd < 0)
            return -1;
        close(fd);
        if (mount(source, path, NULL, MS_BIND, NULL) != 0)
            return -1;
    }
    for (size_t i = 0; i < sizeof(links) / sizeof(links[0]); i++)
        if (join(path, sizeof(path), root, links[i][1]) != 0 ||
            symlink(links[i][0], path) != 0)
            return -1;
    if (mount_kernel_files(root, "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC,
                           "newinstance,ptmxmode=0666,mode=0620,gid=5") != 0)
        return -1;
    return mount_kernel_files(root, "/dev/shm", "tmpfs", QUIET_FLAGS,
                              "mode=1777,size=64m");
}

static int protect_paths(const char *root)
{
    char path[PATH_MAX];
    struct stat info;
    for (size_t i = 0; policy_read_only_paths[i]; i++) {
        if (join(path, sizeof(path), root, policy_read_only_paths[i]) != 0)
            return -1;
        if (stat(path, &info) != 0 && errno == ENOENT)
            continue;
        if (mount(path, path, NULL, MS_BIND | MS_REC, NULL) != 0 ||
            mount(NULL, path, NULL,
                  MS_REMOUNT | MS_BIND | MS_RDONLY | QUIET_FLAGS, NULL) != 0)
            return -1;
    }
    for (size_t i = 0; policy_masked_paths[i]; i++) {
        if (join(path, sizeof(path), root, policy_masked_paths[i]) != 0)
            return -1;
        if (stat(path, &info) != 0) {
            if (errno == ENOENT)
                continue;
            return -1;
        }
        if (S_ISDIR(info.st_mode)
                ? mount("tmpfs", path, "tmpfs", MS_RDONLY | QUIET_FLAGS,
                        "size=4k") != 0
                : mount("/dev/null", path, NULL, MS_BIND, NULL) != 0)
            return -1;
    }
    return 0;
}

int rootfs_assemble(const struct rootfs_inputs *inputs, const char **what)
{
    const char *root = inputs->root;
    *what = "open the image";
    int root_fd = open(root, O_PATH | O_DIRECTORY | O_CLOEXEC);
    if (root_fd < 0)
        return -1;
    int result = -1;
    if (inputs->data) {
        *what = "place the data disk";
        int target = rootfs_directory(root_fd, inputs->data_mount);
        if (target < 0)
            goto out;
        result = bind_over(inputs->data, target);
        close(target);
        if (result != 0)
            goto out;
        result = -1;
    }
    *what = "place the network files";
    if (show_file(root_fd, inputs->hosts, "hosts") != 0 ||
        show_file(root_fd, inputs->hostname, "hostname") != 0 ||
        show_file(root_fd, inputs->resolv, "resolv.conf") != 0)
        goto out;
    *what = "mount /proc";
    if (mount_kernel_files(root, "/proc", "proc", QUIET_FLAGS, NULL) != 0)
        goto out;
    *what = "mount /sys";
    if (mount_kernel_files(root, "/sys", "sysfs", MS_RDONLY | QUIET_FLAGS,
                           NULL) != 0)
        goto out;
    *what = "mount /dev";
    if (mount_kernel_files(root, "/dev", "tmpfs", MS_NOSUID | MS_NODEV,
                           "mode=0755,size=64k") != 0 ||
        fill_dev(root) != 0)
        goto out;
    *what = "protect kernel files";
    if (protect_paths(root) != 0)
        goto out;
    *what = "keep the data disk out of /dev, /proc and /sys";
    result = inputs->data ? data_disk_shows(root_fd, inputs) : 0;
out:;
    int error = errno;
    close(root_fd);
    errno = error;
    return result;
}

int rootfs_enter(const char *root)
{
    static const char *const init_mounts[] = { "/dev", "/sys", "/cgroup",
                                               "/proc" };
    if (mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0 ||
        chdir(root) != 0)
        return -1;
    /* What a chroot escape could still reach must not be useful: detach it. */
    for (size_t i = 0; i < sizeof(init_mounts) / sizeof(init_mounts[0]); i++)
        if (umount2(init_mounts[i], MNT_DETACH) != 0 && errno != EINVAL &&
            errno != ENOENT)
            return -1;
    if (mount(".", "/", NULL, MS_MOVE, NULL) != 0 || chroot(".") != 0)
        return -1;
    return chdir("/");
}
