#ifndef HAMN_SERVICE_BOOTKIT_H
#define HAMN_SERVICE_BOOTKIT_H

#include <limits.h>
#include <stddef.h>

/*
 * The boot kit is the kernel and the initial RAM disk of every service VM.
 * build.rs puts it inside the executable as three sections of the segment
 * __HAMN_KIT, only when the build names one with HAMN_BOOT_KIT_DIR:
 *
 *   __manifest  four lines, each ended by a newline:
 *                 hamn-boot-kit 1
 *                 release <kernel release>
 *                 kernel <bytes> <64 lowercase hex digits>
 *                 initrd <bytes> <64 lowercase hex digits>
 *               sizes and SHA-256 digests of the files as the VM reads them
 *   __kernel    the kernel, compressed as one gzip stream
 *   __initrd    the initial RAM disk, unchanged
 *
 * The executable is the only source: no argument, variable or file selects
 * another kernel. VZLinuxBootLoader takes file paths, so the kit is copied to
 *
 *   ~/.hamn/cache/service-boot-<SHA-256 of __manifest>/{kernel,initrd}
 *
 * (directory 0700, files 0600), under the lock file
 * ~/.hamn/cache/.service-boot-<same digest>.lock, which is never removed.
 */

struct service_bootkit {
    char kernel[PATH_MAX];
    char initrd[PATH_MAX];
};

enum service_bootkit_status {
    SERVICE_BOOTKIT_READY = 0,
    /* This build has no kit. Nothing was read or created. */
    SERVICE_BOOTKIT_ABSENT,
    /* The kit inside the executable does not match its own manifest. */
    SERVICE_BOOTKIT_DAMAGED,
    /* A cache path is a symbolic link, has another owner, a second hard link
     * or another type, or a directory is open to other users. It was left as
     * it is. */
    SERVICE_BOOTKIT_REFUSED,
    /* Another process held the lock for 60 seconds, not counting the Mac's
     * sleep. */
    SERVICE_BOOTKIT_BUSY,
    /* Any other failure, such as a full disk. A later call can succeed. */
    SERVICE_BOOTKIT_FAILED,
};

/*
 * Gives the paths of a kernel and an initial RAM disk whose contents have the
 * digests in this executable. Reads both files in full on every call, and
 * writes a missing, damaged or wrongly permitted one again.
 *
 * Returns SERVICE_BOOTKIT_READY with *kit filled, or another status with *kit
 * empty and a one-line reason in error, cut to cap bytes (cap > 0). Does not
 * log or change errno's meaning for the caller.
 *
 * A file gets its name only when it is complete, verified and synced, so a
 * crash at any step, a full disk or a second process leaves either the
 * complete file or none; the next call repairs the rest. A file is replaced
 * by a rename, never rewritten, so a process that has it open keeps the bytes
 * it verified, and a path given earlier keeps naming the same contents.
 * Other processes of this user can still change the cache afterwards; they
 * are inside the trust boundary, as for the rest of ~/.hamn.
 *
 * Memory: under 160 KiB of stack and heap, whatever the size of the kit. Blocks on
 * file reads and on the lock (60 seconds at most); not cancellable. Any
 * thread, and several at once. Uses HOME; creates ~/.hamn/cache if needed.
 *
 * Kits of other builds are not removed here. Each stays in its own directory
 * (about 60 MB for the Ubuntu kernel) until service_bootkit_sweep, because a
 * file in use cannot be told from here: Virtualization opens it by path, in
 * another process, after this call has returned.
 */
enum service_bootkit_status service_bootkit_prepare(struct service_bootkit *kit,
                                                    char *error, size_t cap);

/*
 * Removes the kits of other builds from the cache; a build without a kit
 * removes none, since it cannot tell which one counts. in_use(context) says
 * whether a service may be between service_bootkit_prepare and the start of
 * its VM: nonzero keeps the kits for now. It is asked for each kit while the
 * lock of its digest is held, so a wake that begins later waits for that lock
 * and writes the kit again. A wake holds the lifecycle lock of its service
 * from before the one until after the other, so whether any of those is held
 * is the answer. Does not wait for a lock, reports with logmsg, and does
 * nothing without another kit; in_use is not called then.
 */
void service_bootkit_sweep(int (*in_use)(void *context), void *context);

#ifdef HAMN_TEST
struct service_bootkit_section {
    const unsigned char *bytes;
    size_t size;
};

struct service_bootkit_sections {
    struct service_bootkit_section manifest, kernel, initrd;
};

/* Uses these sections (by reference) instead of the executable's own; NULL
 * returns to those. */
void service_bootkit_test_sections(const struct service_bootkit_sections *sections);
/* Calls hook before each step that can fail: "mkdir", "cache-fsync", "open",
 * "write" (once per block), "fsync", "rename" and "fsync-directory". A
 * nonzero result is the errno with which that step fails. NULL removes it. */
void service_bootkit_test_hook(int (*hook)(const char *step));
/* The lock deadline, in milliseconds, instead of 60 seconds. */
void service_bootkit_test_lock_deadline(int milliseconds);
#endif
#endif
