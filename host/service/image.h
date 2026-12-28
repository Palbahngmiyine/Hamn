#ifndef HAMN_SERVICE_IMAGE_H
#define HAMN_SERVICE_IMAGE_H

#include <stddef.h>
#include <stdint.h>

#include "core/profile.h"
#include "service/definition.h"

/*
 * Turns a Docker image into the disks of a service VM.
 *
 * All work on the image happens inside the user's Docker VM, as root and only
 * with tools of the shipped guest image: Docker exports the files of a
 * container that is never started, tar unpacks them into an ext4 file system
 * in a file, and that file is sent over the profile's SSH master. The Mac
 * reads no tar and no file system. It accepts one format:
 *
 *   "hamndsk1", then the size of the disk in bytes;
 *   a record for each 64 KiB block that is not all zeros, in ascending order:
 *   its offset, then its 65536 bytes;
 *   2^64 - 1, then the SHA-256 (32 bytes) of everything before it.
 *
 * Numbers are 64-bit, most significant byte first. The size is the one that
 * was asked for, and nothing follows the digest. The same bytes can be made
 * again from the finished file without reading its holes, so that digest also
 * verifies a stored disk.
 *
 * Files:
 *   ~/.hamn/cache/service-root-<64 hex digits of the image ID>-<rootGiB>/
 *       disk.raw    the converted image, 0400, never written again
 *       image.json  its digest and what the image says about running it. Env
 *                   can hold a credential: 0400 in a directory of mode 0700.
 *   ~/.hamn/cache/.service-root.lock   never removed; holds the token of a
 *                   conversion until its work in the VM has ended
 *   <service directory>/root-<16 hex digits>.img, data.img   0600
 * A converted image gets its name by one rename, after both files are
 * verified and synced; so a crash leaves the whole of it or a ".stage" that
 * the next conversion removes. A damaged one is exchanged for the new one by
 * that same rename. A data disk is published the same way.
 *
 * What the disk holds is what a container of the image starts with, volumes
 * included: contents, owner, mode, modification time, hard and symbolic links,
 * devices, and security.capability. It differs from the image's own layers
 * where Docker does so for every container: /etc/hosts, /etc/hostname,
 * /etc/resolv.conf, /dev/console are empty files, /etc/mtab is a link, and
 * /dev/pts, /dev/shm, /proc and /sys exist. Docker's /.dockerenv is left out.
 * `docker export` drops other extended attributes and ACLs; Docker's own
 * builds do not store those either.
 *
 * Common to all functions:
 *   - Return SERVICE_IMAGE_OK, or another status with a one-line reason of
 *     printable ASCII in error, cut to cap bytes (cap > 0). A reason holds no
 *     value from the image's configuration.
 *   - deadline_ms is a time of CLOCK_MONOTONIC in milliseconds, which counts
 *     the Mac's sleep. proc_cancelled() ends the call within about 0.1 s.
 *     After either, or any other failure inside the VM, the work there is
 *     stopped and its container, volumes and files are removed, which adds at
 *     most SERVICE_IMAGE_CLEANUP_MS. That holds for work that has not begun
 *     yet too: it finds an empty file named after it in /run/hamn-service-image
 *     of the VM. When even that fails (the VM went off), the next conversion
 *     through that Docker VM removes them first.
 *   - Functions that change the cache or a disk hold one lock file, waiting
 *     for another process until the deadline. It comes after the
 *     registration lock (service/definition.h), and nothing is locked under
 *     it. A caller that converts for a service holds the registration lock
 *     until the service is registered with the image: before that, a sweep
 *     would take the new files for unused ones.
 *   - Single-threaded, as util/proc.h is. Everything in memory is bounded:
 *     about 2 MiB, whatever the size of the image.
 */

enum service_image_status {
    SERVICE_IMAGE_OK = 0,
    /* The Docker VM does not exist or is not running, or cannot be reached.
     * It is never started from here. */
    SERVICE_IMAGE_DOCKER_OFF,
    /* No such image in the VM, or no such converted image in the cache. */
    SERVICE_IMAGE_MISSING,
    SERVICE_IMAGE_PLATFORM,    /* not linux/arm64 */
    SERVICE_IMAGE_NO_COMMAND,  /* neither the image nor the definition */
    SERVICE_IMAGE_TOO_LARGE,   /* the files do not fit in rootGiB */
    SERVICE_IMAGE_GUEST_SPACE, /* the Docker VM's disk has too little space */
    SERVICE_IMAGE_HOST_SPACE,  /* the Mac's volume has */
    SERVICE_IMAGE_DATA_SIZE,   /* the data disk has another size; unchanged */
    SERVICE_IMAGE_TIMEOUT,
    SERVICE_IMAGE_CANCELLED,
    /* A path is not a private file or directory of this user. It was left as
     * it is. */
    SERVICE_IMAGE_REFUSED,
    SERVICE_IMAGE_FAILED,      /* anything else; a later call can succeed */
};

#define SERVICE_IMAGE_CLEANUP_MS 60000
#define SERVICE_IMAGE_ID_CAP 72        /* "sha256:" and 64 hex digits */
#define SERVICE_IMAGE_ROOT_NAME_CAP 26 /* "root-", 16 hex digits, ".img" */
/* The largest root or data disk. */
#define SERVICE_IMAGE_GIB_MAX 1024u

/* What an image says about running it. Zero is a valid empty value;
 * service_image_free releases the rest. */
struct service_image {
    char id[SERVICE_IMAGE_ID_CAP];
    struct service_list entrypoint, command, env; /* env: "NAME=value" */
    struct service_list volumes; /* the paths of VOLUME */
    char *user;                  /* owned, as USER says; "" is root */
    char *workdir;               /* owned; "" is "/" */
    char *stop_signal;           /* owned; "" is SIGTERM */
};
void service_image_free(struct service_image *image);

/* The time of CLOCK_MONOTONIC in milliseconds, seconds from now. */
uint64_t service_image_deadline(unsigned seconds);

/* Asks the Docker VM docker_profile for the image that reference (a name with
 * an optional tag or digest, or an ID) means now, and fills image. Refuses
 * another platform than linux/arm64, and an image without a command unless
 * command or args, the definition's, supply one. Changes nothing.
 * Use only image->id from then on: a tag can move. */
enum service_image_status service_image_resolve(
    const char *docker_profile, const char *reference,
    const struct service_list *command, const struct service_list *args,
    uint64_t deadline_ms, struct service_image *image, char *error, size_t cap);

/* The program and arguments of the service, copied to argv, by the rule of
 * Kubernetes: command replaces ENTRYPOINT and CMD, args replaces CMD. */
enum service_image_status service_image_argv(
    const struct service_image *image, const struct service_list *command,
    const struct service_list *args, struct service_list *argv,
    char *error, size_t cap);

/* Makes sure that the converted image of image->id at root_gib is in the
 * cache; image is as service_image_resolve or service_image_load filled it.
 * One that is there and matches its digest is used without contacting the VM.
 * Otherwise the image is converted in docker_profile, whose disk needs room
 * for the image's files once more. A damaged one stays until the new one is
 * complete, so that service_image_load still works after a failure; until then
 * the Mac has to hold both. */
enum service_image_status service_image_convert(
    const char *docker_profile, const struct service_image *image,
    unsigned root_gib, uint64_t deadline_ms, char *error, size_t cap);

/* Fills image from the converted image in the cache, without reading the
 * disk. For a wake and for commands that must work without the Docker VM. */
enum service_image_status service_image_load(
    const char *image_id, unsigned root_gib, struct service_image *image,
    char *error, size_t cap);

/* Makes a new root disk in directory, the service's own, from the converted
 * image, and gives its name. The disk is verified, shares its blocks with the
 * cache where the volume can clone, and is synced. */
enum service_image_status service_image_root_disk(
    const char *image_id, unsigned root_gib, const char *directory,
    uint64_t deadline_ms, char name[SERVICE_IMAGE_ROOT_NAME_CAP],
    char *error, size_t cap);

/* The same from the root disk `from` in directory, with what the service
 * wrote to it. The caller has made sure that no VM uses it. */
enum service_image_status service_image_root_copy(
    const char *directory, const char *from, uint64_t deadline_ms,
    char name[SERVICE_IMAGE_ROOT_NAME_CAP], char *error, size_t cap);

/* Makes sure that directory has a data disk of data_gib. An existing one is
 * never changed: with that size it is used without contacting the VM, with
 * another it is refused. A new one is an ext4 file system without any file,
 * not even lost+found, which some databases refuse to start beside. */
enum service_image_status service_image_data_disk(
    const char *docker_profile, const char *directory, unsigned data_gib,
    uint64_t deadline_ms, char *error, size_t cap);

/* What one registration uses. A definition is one entry; so is each side of a
 * replacement record. */
struct service_image_use {
    const char *service;   /* profile name */
    const char *image_id;
    unsigned root_gib;
    const char *root_disk; /* file name; NULL when it has none any more */
};

/* Removes every converted image and every root disk of a profile directory
 * that no entry of used names, and unfinished stages. The caller holds the
 * registration lock since before it read the definitions, and used covers all
 * of them: when one cannot be read, do not call this. Data disks are never
 * removed. Goes on after a failure and reports the first. */
enum service_image_status service_image_sweep(
    const struct service_image_use *used, size_t count, uint64_t deadline_ms,
    char *error, size_t cap);

#endif
