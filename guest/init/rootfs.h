#ifndef HAMN_INIT_ROOTFS_H
#define HAMN_INIT_ROOTFS_H

/*
 * Completes the mounted service image into the tree a container expects
 * (design 7.2): /proc, read-only /sys, a small /dev, the data disk, and
 * init-owned /etc/hosts, /etc/hostname and /etc/resolv.conf. Linux only.
 *
 * The image's content is untrusted, and an earlier run of the service may have
 * changed it as root: its symbolic links are resolved inside the image, never
 * against init's own files, and /proc, /sys and /dev must be real directories.
 *
 * Every mount of the image itself is expected to be nodev; the few devices the
 * service gets are bind mounts, so CAP_MKNOD opens nothing else.
 */

struct rootfs_inputs {
    const char *root;        /* where the image is mounted */
    const char *data;        /* where the data disk is mounted, or NULL */
    const char *data_mount;  /* its place in the image, absolute */
    /* Regular files that stay writable for init after the service started. */
    const char *hosts;
    const char *hostname;
    const char *resolv;
};

/*
 * Returns 0, or -1 with errno and WHAT naming the failed step. Missing mount
 * points are created. A data disk that does not show at its place in the end,
 * because a link of the image leads into /dev, /proc or /sys, is a failure: what
 * the service wrote there would be lost. The caller powers off after a failure;
 * nothing is undone.
 */
int rootfs_assemble(const struct rootfs_inputs *inputs, const char **what);

/*
 * Makes ROOT the calling process's "/", in a private mount namespace the
 * caller already has, with nothing of init's tree left reachable. Returns 0
 * or -1 with errno.
 */
int rootfs_enter(const char *root);

/*
 * Creates DIRECTORY (absolute, inside the root directory ROOT_FD) with its
 * parents and returns an O_PATH descriptor, or -1 with errno.
 */
int rootfs_directory(int root_fd, const char *directory);

#endif
