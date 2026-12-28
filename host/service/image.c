#include "service/image.h"

#include <CommonCrypto/CommonDigest.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/clonefile.h>
#include <sys/file.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/state.h"
#include "service/record.h"
#include "sshmgr/ssh.h"
#include "util/fs.h"
#include "util/proc.h"

extern char **environ;

#define BLOCK 65536u
#define MAGIC "hamndsk1"
#define END_OF_RECORDS UINT64_MAX
#define DIGEST_CAP (2 * CC_SHA256_DIGEST_LENGTH + 1)
#define BUNDLE_PREFIX "service-root-"
#define STAGE_SUFFIX ".stage"
#define DATA_STAGE SERVICE_DATA_DISK STAGE_SUFFIX
/* What `docker image inspect` may answer, and what image.json may hold. */
#define INSPECT_MAX (1u << 20)
#define METADATA_MAX (2u << 20)
#define LIST_MAX 4096
#define MASTER_WAIT_SEC 15
/* A conversion stops before it fills the Mac's volume. */
#define HOST_RESERVE_BYTES (UINT64_C(1) << 30)
#define HOST_CHECK_BLOCKS 1024u

/* ---- The work inside the Docker VM ---- */

/* Exit statuses of the conversion with a meaning of their own; the last line
 * on stderr says more. */
#define GUEST_TOO_LARGE 40
#define GUEST_NO_SPACE 41

/* The unit and the directory are fixed names: the lock on this Mac allows one
 * conversion at a time, so whatever carries them when a conversion starts was
 * left by one that was killed. The same holds for a container, but the engine
 * is the user's: ours is one whose name and label have the same token, which
 * neither a label of the user nor one that an image passes on makes up. Such a
 * label can have several lines, but names no container by its whole ID. */
#define SCRIPT_COMMON                                                         \
    "set -euo pipefail\n"                                                     \
    "umask 077\n"                                                             \
    "export LC_ALL=C PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root\n"         \
    "export DOCKER_HOST=unix:///var/run/docker.sock DOCKER_CONFIG=/nonexistent\n" \
    "unit=hamn-service-image.service dir=/var/lib/hamn/service-image\n"       \
    "discard() {\n"                                                           \
    "    local found id name token\n"                                        \
    "    found=$(docker ps --all --no-trunc"                                  \
    " --filter label=dev.hamn.service-image --format"                         \
    " '{{.ID}} {{.Names}} {{.Label \"dev.hamn.service-image\"}}') || return\n" \
    "    while read -r id name token; do\n"                                  \
    "        [[ $id =~ ^[0-9a-f]{64}$ && $token =~ ^[0-9a-f]{16}$ &&"         \
    " $name == \"hamn-service-image-$token\" ]] || continue\n"               \
    "        docker rm --force --volumes \"$id\" >/dev/null || return\n"     \
    "    done <<<\"$found\"\n"                                               \
    "    rm -rf --one-file-system -- \"$dir\"\n"                              \
    "}\n"

/* Ending the SSH client ends nothing in the VM, not even a script_start that
 * has not come to its unit yet, or has not begun at all. So a conversion has a
 * token, and script_clean first leaves a mark with it, which script_start
 * refuses to pass. The lock is held by script_clean while it works, and from
 * script_start on by systemd-run, until the unit has ended: who has the lock
 * after the mark was made knows that no unit is to come. A mark stays until
 * its script_start sees it or the VM restarts.
 * A hamn that was killed runs no script_clean. The lock file on this Mac keeps
 * the token of its conversion, and the next script_start leaves the mark. */
#define SCRIPT_MARKS                                                          \
    SCRIPT_COMMON                                                             \
    "marks=/run/hamn-service-image\n"                                         \
    "mkdir -p \"$marks\"\n"

/* Takes the lock, stopping the unit for as long as another has it, and removes
 * what is left. CHECK goes before each stop: a script_start that comes late
 * must not stop the conversion of another, nor must a script_clean whose hamn
 * was killed: the next script_start has written into the mark then. 45 s are
 * longer than the unit may take to stop and shorter than
 * SERVICE_IMAGE_CLEANUP_MS.
 * `systemctl stop` returns when no process of the unit is left, and with the
 * last one goes its mount namespace, so also the mounted disk. */
#define SCRIPT_CLEAN(CHECK)                                                   \
    "exec 9>\"$marks/lock\"\n"                                                \
    "until " CHECK "systemctl stop \"$unit\" 2>/dev/null || :;"               \
    " flock --timeout 0.1 9; do\n"                                            \
    "    test \"$SECONDS\" -lt 45 ||"                                         \
    " { echo 'another conversion does not end' >&2; exit 1; }\n"              \
    "done\n"                                                                  \
    "if ! systemctl stop \"$unit\" 2>/dev/null &&"                            \
    " systemctl is-active --quiet \"$unit\"; then\n"                          \
    "    echo \"cannot stop $unit\" >&2; exit 1\n"                            \
    "fi\n"                                                                    \
    "systemctl reset-failed \"$unit\" 2>/dev/null || :\n"                     \
    "discard\n"

/* $1: the token of the conversion to end. */
static const char script_clean[] = SCRIPT_MARKS
    ": >>\"$marks/$1\"\n"
    SCRIPT_CLEAN("test ! -s \"$marks/$1\" || exit 0; ");

/* $1: token, $2: that of a conversion which nothing has ended, or empty, $3:
 * seconds, $4: script_convert, then the arguments of that. The unit is what
 * makes the work stoppable. Without --expand-environment=no, systemd-run would
 * replace ${...} in the script. */
static const char script_start[] = SCRIPT_MARKS
    "token=$1 before=$2 seconds=$3 script=$4; shift 4\n"
    "check() {\n"
    "    if test -e \"$marks/$token\"; then rm \"$marks/$token\"; exit 1; fi\n"
    "}\n"
    "test -z \"$before\" || echo ended >\"$marks/$before\"\n"
    SCRIPT_CLEAN("check; ")
    "check\n"
    "exec systemd-run --quiet --collect --pipe --wait --unit=\"$unit\""
    " --expand-environment=no --service-type=exec"
    " --property=PrivateMounts=yes --property=KillMode=mixed"
    " --property=TimeoutStopSec=10 --property=RuntimeMaxSec=\"$seconds\""
    " /bin/bash -c \"$script\" hamn \"$@\"\n";

/*
 * $1: image ID, or empty for an empty disk; $2: GiB; $3: script_send; $4: the
 * token of the conversion.
 * Writes the disk to stdout and nothing else there.
 *
 *   - Long steps run in the background, because bash handles a signal only
 *     between commands or in `wait`; `docker create` does not, since the
 *     daemon may finish it although its client was stopped.
 *   - Writes to the mounted disk are cached: an error of the file below it,
 *     such as a full VM disk, shows only in `sync --file-system`.
 *   - lazy_*_init=0: otherwise each service VM would write the inode tables
 *     into its own clone after its first boot.
 */
static const char script_convert[] = SCRIPT_COMMON
    "end() {\n"
    "    status=$?\n"
    "    trap '' TERM\n"
    "    set +e\n"
    "    umount --lazy \"$dir/root\" 2>/dev/null\n"
    "    discard || exit 1\n"
    "    exit \"$status\"\n"
    "}\n"
    "trap end EXIT\n"
    "trap 'trap \"\" TERM; kill -TERM 0; exit 143' TERM\n"
    "available() { echo $(($(stat --file-system --format '%a * %S' -- \"$1\"))); }\n"
    "unwritten() {\n"
    "    if test \"$(available \"$dir\")\" -lt $((64 << 20)); then\n"
    "        echo 'its disk is full' >&2; exit 41\n"
    "    fi\n"
    "    if test \"$(stat --file-system --format %d -- \"$dir/root\")\" -lt 16; then\n"
    "        echo 'too many files' >&2; exit 40\n"
    "    fi\n"
    "    if test \"$(available \"$dir/root\")\" -lt $((4 << 20)); then\n"
    "        echo 'too much data' >&2; exit 40\n"
    "    fi\n"
    "    exit 1\n"
    "}\n"
    "image=$1 gib=$2 send=$3 token=$4\n"
    "mkdir -p \"$dir/root\"\n"
    "need=$((256 << 20))\n"
    "if test -n \"$image\"; then\n"
    "    container=$(docker create --platform linux/arm64 --pull never"
    " --network none --name \"hamn-service-image-$token\""
    " --label \"dev.hamn.service-image=$token\" -- \"$image\" hamn)\n"
    "    size=$(docker container inspect --size --format '{{.SizeRootFs}}'"
    " \"$container\")\n"
    "    test \"$size\" -le $((gib << 30)) || size=$((gib << 30))\n"
    "    need=$((need + size + size / 16))\n"
    "fi\n"
    "free=$(available \"$dir\")\n"
    "if test \"$free\" -lt \"$need\"; then\n"
    "    echo \"$((need >> 20)) MiB needed, $((free >> 20)) MiB free\" >&2\n"
    "    exit 41\n"
    "fi\n"
    "truncate --size \"${gib}G\" \"$dir/disk\"\n"
    "mke2fs -q -F -t ext4 -b 4096 -I 256 -m 0"
    " -E lazy_itable_init=0,lazy_journal_init=0 \"$dir/disk\" >&2\n"
    "mount -t ext4 -o loop,nosuid,nodev,noexec \"$dir/disk\" \"$dir/root\"\n"
    "rmdir \"$dir/root/lost+found\"\n"
    "if test -n \"$image\"; then\n"
    "    (docker export \"$container\" | tar --extract --file - --directory"
    " \"$dir/root\" --preserve-permissions --same-owner --numeric-owner"
    " --xattrs --xattrs-include='*') >&2 &\n"
    "    wait \"$!\" || unwritten\n"
    "    rm -f \"$dir/root/.dockerenv\"\n"
    "fi\n"
    "sync --file-system \"$dir/root\" || unwritten\n"
    "umount \"$dir/root\"\n"
    "e2fsck -fn \"$dir/disk\" >/dev/null\n"
    "perl -e \"$send\" \"$dir/disk\" \"$dir/digest\" &\n"
    "wait \"$!\"\n";

/* The sender of the format in image.h: disk, file for the digest. Uses only
 * the core of perl, which perl-base has: an Essential package of the guest's
 * Ubuntu. 3 is SEEK_DATA. */
static const char script_send[] =
    "use strict; my ($path, $digest) = @ARGV; my $block = 65536;\n"
    "open(my $disk, '<:raw', $path) or die \"open: $!\\n\";\n"
    "open(my $sum, '|-:raw', \"exec sha256sum >'$digest'\") or die \"sha256sum: $!\\n\";\n"
    "binmode(STDOUT);\n"
    "sub put { my $at = 0;\n"
    "    while ($at < length $_[0]) {\n"
    "        my $n = syswrite(STDOUT, $_[0], length($_[0]) - $at, $at);\n"
    "        defined $n or die \"write: $!\\n\"; $at += $n; } }\n"
    "sub out { print $sum $_[0] or die \"sha256sum: $!\\n\"; put($_[0]); }\n"
    "my $size = -s $disk; my $zeros = \"\\0\" x $block;\n"
    "out('" MAGIC "' . pack('Q>', $size));\n"
    "for (my $at = 0; $at < $size; $at += $block) {\n"
    "    my $data = sysseek($disk, $at, 3);\n"
    "    defined $data or $!{ENXIO} ? last : die \"seek: $!\\n\";\n"
    "    $at = $data - $data % $block;\n"
    "    sysseek($disk, $at, 0) or die \"seek: $!\\n\";\n"
    "    my $bytes = '';\n"
    "    while (length $bytes < $block) {\n"
    "        sysread($disk, $bytes, $block - length $bytes, length $bytes)"
    " or die \"read: $!\\n\"; }\n"
    "    out(pack('Q>', $at) . $bytes) if $bytes ne $zeros; }\n"
    "out(pack('Q>', ~0));\n"
    "close($sum) or die \"sha256sum failed\\n\";\n"
    "open(my $file, '<', $digest) or die \"digest: $!\\n\";\n"
    "put(pack('H64', scalar <$file>));\n";

/* ---- Results ---- */

struct call {
    char *error;
    size_t cap;
    uint64_t deadline_ms;
};

static struct call call_begin(char *error, size_t cap, uint64_t deadline_ms)
{
    error[0] = '\0';
    return (struct call){ error, cap, deadline_ms };
}

__attribute__((format(printf, 3, 4)))
static enum service_image_status fail(const struct call *call,
                                      enum service_image_status status,
                                      const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(call->error, call->cap, format, arguments);
    va_end(arguments);
    /* A reason can quote the Docker VM and is shown on a terminal. */
    for (unsigned char *at = (unsigned char *)call->error; *at; at++)
        if (*at < 0x20 || *at > 0x7e)
            *at = '?';
    return status;
}

static uint64_t now_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000;
}

uint64_t service_image_deadline(unsigned seconds)
{
    return now_ms() + (uint64_t)seconds * 1000;
}

/* Whether the call must end now; then errno says why. */
static int interrupted(const struct call *call)
{
    if (proc_cancelled())
        errno = ECANCELED;
    else if (now_ms() >= call->deadline_ms)
        errno = ETIMEDOUT;
    else
        return 0;
    return 1;
}

static unsigned seconds_left(const struct call *call)
{
    uint64_t now = now_ms();
    uint64_t left = call->deadline_ms > now ? (call->deadline_ms - now) / 1000 : 0;
    return left < 86400 ? (unsigned)left + 1 : 86400;
}

/* step failed on this Mac with errno. */
static enum service_image_status io_failure(const struct call *call,
                                            const char *step)
{
    int number = errno;
    switch (number) {
    case ECANCELED:
        return fail(call, SERVICE_IMAGE_CANCELLED, "cancelled");
    case ETIMEDOUT:
        return fail(call, SERVICE_IMAGE_TIMEOUT,
                    "the time limit passed before Hamn could %s", step);
    case ENOSPC:
    case EDQUOT:
        return fail(call, SERVICE_IMAGE_HOST_SPACE,
                    "cannot %s: this Mac's volume has too little free space",
                    step);
    case EPERM:
    case ELOOP:
    case ENOTDIR:
        return fail(call, SERVICE_IMAGE_REFUSED,
                    "cannot %s: a file or directory below ~/.hamn is not a "
                    "private one of this user; Hamn did not change it", step);
    default:
        return fail(call, SERVICE_IMAGE_FAILED, "cannot %s: %s", step,
                    strerror(number));
    }
}

/* ---- Files ---- */

static int full_pread(int fd, void *data, size_t length, off_t offset)
{
    for (size_t done = 0; done < length;) {
        ssize_t count = pread(fd, (char *)data + done, length - done,
                              offset + (off_t)done);
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0) {
            if (count == 0)
                errno = EBADMSG;
            return -1;
        }
        done += (size_t)count;
    }
    return 0;
}

static int full_pwrite(int fd, const void *data, size_t length, off_t offset)
{
    for (size_t done = 0; done < length;) {
        ssize_t count = pwrite(fd, (const char *)data + done, length - done,
                               offset + (off_t)done);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0)
            return -1;
        done += (size_t)count;
    }
    return 0;
}

static void close_keeping_errno(int fd)
{
    int saved = errno;
    if (fd >= 0)
        close(fd);
    errno = saved;
}

/* A directory of this user that no one else can write, or, with private,
 * even look into. name is relative to parent. */
static int directory_open(int parent, const char *name, int private)
{
    struct stat st;
    int fd = openat(parent, name, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0)
        return -1;
    if (fstat(fd, &st) != 0 || st.st_uid != geteuid() ||
        (st.st_mode & (private ? 077 : 022))) {
        close(fd);
        errno = EPERM;
        return -1;
    }
    return fd;
}

/* A regular file of this user with one link. */
static int file_open(int directory, const char *name, int flags, struct stat *st)
{
    int fd = openat(directory, name, flags | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC,
                    0600);
    if (fd < 0)
        return -1;
    if (fstat(fd, st) != 0 || !S_ISREG(st->st_mode) ||
        st->st_uid != geteuid() || st->st_nlink != 1 || (st->st_mode & 077)) {
        close(fd);
        errno = EPERM;
        return -1;
    }
    return fd;
}

static int remove_file(int directory, const char *name)
{
    return unlinkat(directory, name, 0) == 0 || errno == ENOENT ? 0 : -1;
}

static void hex_text(const unsigned char digest[CC_SHA256_DIGEST_LENGTH],
                     char text[DIGEST_CAP])
{
    for (size_t i = 0; i < CC_SHA256_DIGEST_LENGTH; i++)
        snprintf(text + 2 * i, 3, "%02x", digest[i]);
}

static void put_number(unsigned char bytes[8], uint64_t value)
{
    for (int i = 7; i >= 0; i--, value >>= 8)
        bytes[i] = (unsigned char)value;
}

static uint64_t get_number(const unsigned char bytes[8])
{
    uint64_t value = 0;
    for (int i = 0; i < 8; i++)
        value = value << 8 | bytes[i];
    return value;
}

static int all_zeros(const unsigned char *block)
{
    static const unsigned char zeros[BLOCK];
    return memcmp(block, zeros, BLOCK) == 0;
}

/* The digest that the format of image.h gives the disk in `disk`, whose size
 * is a multiple of BLOCK; with copy >= 0, also writes its data there. Holes
 * are not read. */
static int disk_digest(const struct call *call, int disk, uint64_t size,
                       int copy, char digest[DIGEST_CAP])
{
    static unsigned char block[BLOCK];
    unsigned char number[8], result[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_CTX sum;
    CC_SHA256_Init(&sum);
    CC_SHA256_Update(&sum, MAGIC, sizeof(MAGIC) - 1);
    put_number(number, size);
    CC_SHA256_Update(&sum, number, sizeof(number));
    for (uint64_t at = 0; at < size; at += BLOCK) {
        off_t data = lseek(disk, (off_t)at, SEEK_DATA);
        if (data < 0 && errno == ENXIO)
            break;
        /* Some file systems do not know holes. */
        if (data >= 0)
            at = (uint64_t)data - (uint64_t)data % BLOCK;
        else if (errno != EINVAL && errno != ENOTSUP && errno != ENOTTY)
            return -1;
        if (interrupted(call) || full_pread(disk, block, BLOCK, (off_t)at) != 0)
            return -1;
        if (all_zeros(block))
            continue;
        put_number(number, at);
        CC_SHA256_Update(&sum, number, sizeof(number));
        CC_SHA256_Update(&sum, block, BLOCK);
        if (copy >= 0 && full_pwrite(copy, block, BLOCK, (off_t)at) != 0)
            return -1;
    }
    put_number(number, END_OF_RECORDS);
    CC_SHA256_Update(&sum, number, sizeof(number));
    CC_SHA256_Final(result, &sum);
    hex_text(result, digest);
    return 0;
}

/* ---- Receiving a disk ---- */

/* Writes what arrives to disk, an empty file already as long as the disk. A
 * record is checked before anything of it is kept. */
struct receiver {
    int disk;
    uint64_t size;
    enum { HEADER, OFFSET, DATA, DIGEST, COMPLETE } part;
    uint64_t offset;    /* DATA: of this record */
    uint64_t lowest;    /* that the next record may have */
    unsigned blocks;
    CC_SHA256_CTX sum;
    char digest[DIGEST_CAP]; /* COMPLETE */
    size_t used;
    unsigned char bytes[BLOCK];
};

static int volume_has_room(int fd)
{
    struct statfs volume;
    if (fstatfs(fd, &volume) != 0)
        return -1;
    if ((uint64_t)volume.f_bavail * volume.f_bsize < HOST_RESERVE_BYTES) {
        errno = ENOSPC;
        return -1;
    }
    return 0;
}

static int receiver_part(struct receiver *receiver)
{
    const unsigned char *bytes = receiver->bytes;
    unsigned char result[CC_SHA256_DIGEST_LENGTH];
    if (receiver->part == DIGEST) {
        CC_SHA256_Final(result, &receiver->sum);
        if (memcmp(result, bytes, sizeof(result)) != 0)
            goto malformed;
        hex_text(result, receiver->digest);
        receiver->part = COMPLETE;
        return 0;
    }
    CC_SHA256_Update(&receiver->sum, bytes, (CC_LONG)receiver->used);
    switch (receiver->part) {
    case HEADER:
        if (memcmp(bytes, MAGIC, 8) != 0 || get_number(bytes + 8) != receiver->size)
            goto malformed;
        receiver->part = OFFSET;
        return 0;
    case OFFSET:
        receiver->offset = get_number(bytes);
        if (receiver->offset == END_OF_RECORDS) {
            receiver->part = DIGEST;
            return 0;
        }
        if (receiver->offset % BLOCK || receiver->offset < receiver->lowest ||
            receiver->offset >= receiver->size)
            goto malformed;
        receiver->part = DATA;
        return 0;
    default:
        if (all_zeros(bytes))
            goto malformed;
        if ((receiver->blocks++ % HOST_CHECK_BLOCKS == 0 &&
             volume_has_room(receiver->disk) != 0) ||
            full_pwrite(receiver->disk, bytes, BLOCK, (off_t)receiver->offset) != 0)
            return -1;
        receiver->lowest = receiver->offset + BLOCK;
        receiver->part = OFFSET;
        return 0;
    }
malformed:
    errno = EBADMSG;
    return -1;
}

static int receiver_take(void *context, const unsigned char *bytes, size_t length)
{
    static const size_t lengths[] = {
        [HEADER] = 16, [OFFSET] = 8, [DATA] = BLOCK,
        [DIGEST] = CC_SHA256_DIGEST_LENGTH,
    };
    struct receiver *receiver = context;
    while (length) {
        if (receiver->part == COMPLETE) {
            errno = EBADMSG;
            return -1;
        }
        size_t wanted = lengths[receiver->part] - receiver->used;
        size_t count = length < wanted ? length : wanted;
        memcpy(receiver->bytes + receiver->used, bytes, count);
        receiver->used += count;
        bytes += count;
        length -= count;
        if (count < wanted)
            break;
        if (receiver_part(receiver) != 0)
            return -1;
        receiver->used = 0;
    }
    return 0;
}

/* ---- Commands in the Docker VM ---- */

struct docker_vm {
    struct profile profile;
    char ip[sizeof(((struct vm_state *)0)->ip)];
};

/* Fails with DOCKER_OFF for every reason not to have an SSH master. */
static enum service_image_status docker_vm_open(const struct call *call,
                                                const char *name,
                                                struct docker_vm *vm)
{
    char reason[PROFILE_FAILURE_CAP];
    struct vm_state state;
    int pid = 0;
    if (interrupted(call))
        return io_failure(call, "reach the Docker VM");
    if (profile_read_existing_explained(&vm->profile, name, reason) != 0)
        return fail(call, SERVICE_IMAGE_DOCKER_OFF, "the Docker VM: %s", reason);
    if (vm_process_probe(&vm->profile, &pid) != VM_PROCESS_VERIFIED ||
        state_load(&vm->profile, &state) != 0 ||
        strcmp(state.state, "running") != 0 || !state.ip[0])
        return fail(call, SERVICE_IMAGE_DOCKER_OFF,
                    "the Docker VM %s is not running; start it with: "
                    "vm start --profile %s", name, name);
    memcpy(vm->ip, state.ip, sizeof(vm->ip));
    unsigned wait = seconds_left(call);
    if (ssh_master_start(&vm->profile, vm->ip,
                         (int)(wait < MASTER_WAIT_SEC ? wait : MASTER_WAIT_SEC)) != 0) {
        if (interrupted(call))
            return io_failure(call, "reach the Docker VM");
        return fail(call, SERVICE_IMAGE_DOCKER_OFF,
                    "cannot reach the Docker VM %s over SSH", name);
    }
    return SERVICE_IMAGE_OK;
}

/* The end of what a command wrote to stderr. */
struct tail {
    char text[1024];
    size_t used;
};

static void tail_take(struct tail *tail, const char *bytes, size_t length)
{
    const size_t cap = sizeof(tail->text) - 1;
    if (length > cap) {
        bytes += length - cap;
        length = cap;
    }
    size_t keep = cap - length < tail->used ? cap - length : tail->used;
    memmove(tail->text, tail->text + tail->used - keep, keep);
    memcpy(tail->text + keep, bytes, length);
    tail->used = keep + length;
    tail->text[tail->used] = '\0';
}

static const char *tail_line(struct tail *tail)
{
    while (tail->used && strchr("\r\n \t", tail->text[tail->used - 1]))
        tail->text[--tail->used] = '\0';
    const char *line = strrchr(tail->text, '\n');
    line = line ? line + 1 : tail->text;
    return *line ? line : "no reason was given";
}

/* One shell word for each of words; ssh joins its arguments with spaces. */
static char *shell_command(const char *const words[])
{
    size_t length = 1;
    for (size_t i = 0; words[i]; i++) {
        length += 3;
        for (const char *at = words[i]; *at; at++)
            length += *at == '\'' ? 4 : 1;
    }
    char *command = malloc(length), *out = command;
    if (!command)
        return NULL;
    for (size_t i = 0; words[i]; i++) {
        if (i)
            *out++ = ' ';
        *out++ = '\'';
        for (const char *at = words[i]; *at; at++) {
            if (*at == '\'') {
                memcpy(out, "'\\''", 4);
                out += 4;
            } else {
                *out++ = *at;
            }
        }
        *out++ = '\'';
    }
    *out = '\0';
    return command;
}

/* Starts argv in a process group of its own, which a signal from the terminal
 * does not reach, and without any other descriptor of this process: an SSH
 * client that outlived a killed hamn would hold its locks. */
static pid_t spawn_client(const char *const argv[], int output, int errors)
{
    posix_spawn_file_actions_t actions;
    posix_spawnattr_t attributes;
    sigset_t none, all;
    pid_t pid = -1;
    sigemptyset(&none);
    sigfillset(&all);
    int error = posix_spawn_file_actions_init(&actions);
    if (error) {
        errno = error;
        return -1;
    }
    if ((error = posix_spawnattr_init(&attributes)) == 0) {
        if ((error = posix_spawn_file_actions_addopen(&actions, 0, "/dev/null",
                                                      O_RDONLY, 0)) == 0 &&
            (error = posix_spawn_file_actions_adddup2(&actions, output, 1)) == 0 &&
            (error = posix_spawn_file_actions_adddup2(&actions, errors, 2)) == 0 &&
            (error = posix_spawnattr_setsigmask(&attributes, &none)) == 0 &&
            (error = posix_spawnattr_setsigdefault(&attributes, &all)) == 0 &&
            (error = posix_spawnattr_setpgroup(&attributes, 0)) == 0 &&
            (error = posix_spawnattr_setflags(&attributes,
                 POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGMASK |
                 POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETPGROUP)) == 0)
            error = posix_spawnp(&pid, argv[0], &actions, &attributes,
                                 (char *const *)argv, environ);
        posix_spawnattr_destroy(&attributes);
    }
    posix_spawn_file_actions_destroy(&actions);
    errno = error;
    return error ? -1 : pid;
}

/* Runs words in the VM as root and gives its stdout to take, piece by piece.
 * Returns its exit status (255: SSH failed, or a signal), or -1 with errno:
 * that of interrupted(), of take, or of a failed system call. */
static int guest_run(const struct call *call, const struct docker_vm *vm,
                     const char *const words[],
                     int (*take)(void *context, const unsigned char *bytes,
                                 size_t length),
                     void *context, struct tail *tail)
{
    static unsigned char bytes[BLOCK];
    const char *argv[SSH_ARGV_MAX];
    struct ssh_strbuf storage;
    char destination[sizeof(vm->ip) + sizeof(SSH_USER) + 1];
    int output[2] = { -1, -1 }, errors[2] = { -1, -1 }, result = -1, status = 0;
    pid_t client = -1;
    char *command = shell_command(words);
    int count = ssh_base_argv(&vm->profile, argv, SSH_ARGV_MAX - 3, &storage);
    tail->used = 0;
    tail->text[0] = '\0';
    if (!command || count < 0 || interrupted(call) ||
        proc_pipe_cloexec(output) != 0 || proc_pipe_cloexec(errors) != 0)
        goto out;
    snprintf(destination, sizeof(destination), SSH_USER "@%s", vm->ip);
    argv[count++] = destination;
    argv[count++] = command;
    argv[count] = NULL;
    if ((client = spawn_client(argv, output[1], errors[1])) < 0)
        goto out;
    close(output[1]);
    close(errors[1]);
    output[1] = errors[1] = -1;
    while (output[0] >= 0 || errors[0] >= 0) {
        if (interrupted(call))
            goto out;
        struct pollfd ready[2] = {
            { .fd = output[0], .events = POLLIN },
            { .fd = errors[0], .events = POLLIN },
        };
        if (poll(ready, 2, 50) < 0 && errno != EINTR)
            goto out;
        for (int i = 0; i < 2; i++) {
            int *fd = i ? &errors[0] : &output[0];
            if (*fd < 0 || !ready[i].revents)
                continue;
            ssize_t length = read(*fd, bytes, sizeof(bytes));
            if (length < 0) {
                if (errno == EINTR)
                    continue;
                goto out;
            }
            if (length == 0) {
                close(*fd);
                *fd = -1;
            } else if (i) {
                tail_take(tail, (const char *)bytes, (size_t)length);
            } else if (take(context, bytes, (size_t)length) != 0) {
                goto out;
            }
        }
    }
    for (;;) {
        pid_t ended = waitpid(client, &status, WNOHANG);
        if (ended == client)
            break;
        if ((ended < 0 && errno != EINTR) || interrupted(call))
            goto out;
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
    }
    client = -1;
    result = WIFEXITED(status) ? WEXITSTATUS(status) : 255;
out: {
    int saved = errno;
    if (client > 0) {
        kill(client, SIGKILL);
        while (waitpid(client, NULL, 0) < 0 && errno == EINTR) {}
    }
    for (int i = 0; i < 2; i++) {
        if (output[i] >= 0) close(output[i]);
        if (errors[i] >= 0) close(errors[i]);
    }
    free(command);
    errno = saved;
    return result;
}
}

static int ignore_output(void *context, const unsigned char *bytes, size_t length)
{
    (void)context;
    (void)bytes;
    (void)length;
    return 0;
}

/* result and tail are those of guest_run, errno too when result is -1. */
static enum service_image_status guest_failure(const struct call *call,
                                               const struct docker_vm *vm,
                                               int result, struct tail *tail,
                                               const char *step)
{
    const char *name = vm->profile.name;
    if (result < 0 && errno == EBADMSG)
        return fail(call, SERVICE_IMAGE_FAILED,
                    "the Docker VM %s sent a malformed answer", name);
    if (result < 0)
        return io_failure(call, step);
    const char *line = tail_line(tail);
    if (result == 255)
        return fail(call, SERVICE_IMAGE_DOCKER_OFF,
                    "lost the connection to the Docker VM %s: %s", name, line);
    if (strstr(line, "No such image"))
        return fail(call, SERVICE_IMAGE_MISSING,
                    "the Docker VM %s does not have the image", name);
    return fail(call, SERVICE_IMAGE_FAILED,
                "cannot %s in the Docker VM %s: %s", step, name, line);
}

/* Stops what a conversion left running in the VM and removes its container,
 * volumes and files; also one that has yet to begin there. Adds to the reason
 * in call when it cannot. */
static void guest_clean(const struct call *call, const struct docker_vm *vm,
                        const char *token)
{
    const char *const words[] = {
        "sudo", "/bin/bash", "-c", script_clean, "hamn", token, NULL
    };
    struct call cleanup = *call;
    struct tail tail;
    cleanup.deadline_ms = now_ms() + SERVICE_IMAGE_CLEANUP_MS;
    proc_cleanup_begin();
    int result = guest_run(&cleanup, vm, words, ignore_output, NULL, &tail);
    proc_cleanup_end();
    size_t length = strlen(call->error);
    if (result != 0)
        snprintf(call->error + length, call->cap - length,
                 "; temporary files may remain in the Docker VM until the next "
                 "conversion");
}

/* Puts token, 16 hex digits, in the lock file and gives the one that is there,
 * "" for none. */
static int token_exchange(int lock, const char *token, char before[17])
{
    ssize_t length = pread(lock, before, 16, 0);
    if (length < 0)
        return -1;
    before[length] = '\0';
    if (strspn(before, "0123456789abcdef") != 16)
        before[0] = '\0';
    return full_pwrite(lock, token, 16, 0);
}

/* Fills disk, an empty file, with a file system of gib GiB that holds the
 * files of image_id, or none for "". lock is the lock file, which is held. */
static enum service_image_status receive_disk(const struct call *call, int lock,
                                              const char *docker_profile,
                                              const char *image_id, unsigned gib,
                                              int disk, char digest[DIGEST_CAP])
{
    struct docker_vm vm;
    enum service_image_status status = docker_vm_open(call, docker_profile, &vm);
    if (status != SERVICE_IMAGE_OK)
        return status;
    static struct receiver receiver;
    struct tail tail;
    char token[17], before[17], seconds[24], size[12], copied[DIGEST_CAP];
    const char *words[] = {
        "sudo", "/bin/bash", "-c", script_start, "hamn", token, before,
        seconds, script_convert, image_id, size, script_send, token, NULL
    };
    memset(&receiver, 0, sizeof(receiver));
    receiver.disk = disk;
    receiver.size = (uint64_t)gib << 30;
    CC_SHA256_Init(&receiver.sum);
    if (volume_has_room(disk) != 0 || ftruncate(disk, (off_t)receiver.size) != 0)
        return io_failure(call, "create a disk");
    snprintf(token, sizeof(token), "%08x%08x", arc4random(), arc4random());
    if (token_exchange(lock, token, before) != 0)
        return io_failure(call, "note the conversion");
    /* This limit only matters when this process is gone. */
    snprintf(seconds, sizeof(seconds), "%u", seconds_left(call) + 10);
    snprintf(size, sizeof(size), "%u", gib);
    int result = guest_run(call, &vm, words, receiver_take, &receiver, &tail);
    if (result == 0 && receiver.part != COMPLETE) {
        errno = EBADMSG;
        result = -1;
    }
    if (result != 0) {
        const char *line = tail_line(&tail);
        if (result == GUEST_TOO_LARGE)
            status = fail(call, SERVICE_IMAGE_TOO_LARGE,
                          "the image does not fit in a disk of %u GiB (%s); "
                          "raise rootGiB", gib, line);
        else if (result == GUEST_NO_SPACE)
            status = fail(call, SERVICE_IMAGE_GUEST_SPACE,
                          "the Docker VM %s has too little free disk space (%s)",
                          docker_profile, line);
        else
            status = guest_failure(call, &vm, result, &tail,
                                   *image_id ? "convert the image" : "make the disk");
        guest_clean(call, &vm, token);
        return status;
    }
    (void)ftruncate(lock, 0); /* the unit has ended */
    /* What was received is also what this Mac's file gives back. */
    if (disk_digest(call, disk, receiver.size, -1, copied) != 0)
        return io_failure(call, "verify the disk");
    if (strcmp(copied, receiver.digest) != 0) {
        errno = EIO;
        return io_failure(call, "verify the disk");
    }
    memcpy(digest, copied, DIGEST_CAP);
    return SERVICE_IMAGE_OK;
}

/* ---- What an image says about running it ---- */

void service_image_free(struct service_image *image)
{
    service_list_free(&image->entrypoint);
    service_list_free(&image->command);
    service_list_free(&image->env);
    service_list_free(&image->volumes);
    free(image->user);
    free(image->workdir);
    free(image->stop_signal);
    memset(image, 0, sizeof(*image));
}

/* "sha256:" and 64 lowercase hex digits. */
static int image_id_valid(const char *id)
{
    return strlen(id) == SERVICE_IMAGE_ID_CAP - 1 &&
           strncmp(id, "sha256:", 7) == 0 &&
           strspn(id + 7, "0123456789abcdef") == 64;
}

static int list_add(struct service_list *list, const char *text)
{
    char **items = realloc(list->items, (list->count + 1) * sizeof(*items));
    if (!items)
        return -1;
    list->items = items;
    if (!(items[list->count] = strdup(text)))
        return -1;
    list->count++;
    return 0;
}

/* An absent or null member is an empty list. The names of an object, which is
 * the form of Volumes, or the strings of an array. */
static int read_list(const cJSON *config, const char *key, int names,
                     struct service_list *list)
{
    const cJSON *value = cJSON_GetObjectItemCaseSensitive(config, key), *item;
    if (!value || cJSON_IsNull(value))
        return 0;
    if (!(names ? cJSON_IsObject(value) : cJSON_IsArray(value)) ||
        cJSON_GetArraySize(value) > LIST_MAX)
        return -1;
    cJSON_ArrayForEach(item, value) {
        if ((!names && !cJSON_IsString(item)) ||
            list_add(list, names ? item->string : item->valuestring) != 0)
            return -1;
    }
    return 0;
}

static int read_text(const cJSON *config, const char *key, char **text)
{
    const cJSON *value = cJSON_GetObjectItemCaseSensitive(config, key);
    if (value && !cJSON_IsNull(value) && !cJSON_IsString(value))
        return -1;
    *text = strdup(cJSON_IsString(value) ? value->valuestring : "");
    return *text ? 0 : -1;
}

/* Both Docker's answer and image.json have the members "id" and "config",
 * the latter with Docker's names. */
static int read_image(const cJSON *root, struct service_image *image)
{
    const cJSON *id = cJSON_GetObjectItemCaseSensitive(root, "id");
    const cJSON *config = cJSON_GetObjectItemCaseSensitive(root, "config");
    memset(image, 0, sizeof(*image));
    if (!cJSON_IsString(id) || !image_id_valid(id->valuestring) ||
        (!cJSON_IsObject(config) && !cJSON_IsNull(config)))
        return -1;
    memcpy(image->id, id->valuestring, sizeof(image->id));
    if (read_list(config, "Entrypoint", 0, &image->entrypoint) != 0 ||
        read_list(config, "Cmd", 0, &image->command) != 0 ||
        read_list(config, "Env", 0, &image->env) != 0 ||
        read_list(config, "Volumes", 1, &image->volumes) != 0 ||
        read_text(config, "User", &image->user) != 0 ||
        read_text(config, "WorkingDir", &image->workdir) != 0 ||
        read_text(config, "StopSignal", &image->stop_signal) != 0) {
        service_image_free(image);
        return -1;
    }
    return 0;
}

static int add_list(cJSON *config, const char *key, int names,
                    const struct service_list *list)
{
    cJSON *value = names ? cJSON_AddObjectToObject(config, key)
                         : cJSON_AddArrayToObject(config, key);
    for (size_t i = 0; value && i < list->count; i++) {
        cJSON *item = names ? cJSON_AddObjectToObject(value, list->items[i])
                            : cJSON_CreateString(list->items[i]);
        if (!item || (!names && !cJSON_AddItemToArray(value, item)))
            return -1;
    }
    return value ? 0 : -1;
}

/* The text of image.json, owned, or NULL without memory. */
static char *image_text(const struct service_image *image, unsigned gib,
                        const char *digest)
{
    char *text = NULL;
    cJSON *root = cJSON_CreateObject();
    cJSON *config = cJSON_AddObjectToObject(root, "config");
    if (config && cJSON_AddNumberToObject(root, "schemaVersion", 1) &&
        cJSON_AddStringToObject(root, "id", image->id) &&
        cJSON_AddNumberToObject(root, "rootGiB", gib) &&
        cJSON_AddStringToObject(root, "digest", digest) &&
        add_list(config, "Entrypoint", 0, &image->entrypoint) == 0 &&
        add_list(config, "Cmd", 0, &image->command) == 0 &&
        add_list(config, "Env", 0, &image->env) == 0 &&
        add_list(config, "Volumes", 1, &image->volumes) == 0 &&
        cJSON_AddStringToObject(config, "User", image->user) &&
        cJSON_AddStringToObject(config, "WorkingDir", image->workdir) &&
        cJSON_AddStringToObject(config, "StopSignal", image->stop_signal))
        text = cJSON_Print(root);
    cJSON_Delete(root);
    return text;
}

struct answer {
    char *text; /* INSPECT_MAX + 1 bytes */
    size_t used;
};

static int answer_take(void *context, const unsigned char *bytes, size_t length)
{
    struct answer *answer = context;
    if (length > INSPECT_MAX - answer->used || memchr(bytes, '\0', length)) {
        errno = EBADMSG;
        return -1;
    }
    memcpy(answer->text + answer->used, bytes, length);
    answer->used += length;
    answer->text[answer->used] = '\0';
    return 0;
}

static int reference_valid(const char *reference)
{
    size_t length = strlen(reference);
    return length > 0 && length <= 512 &&
           strspn(reference, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
                  "0123456789._/:@-") == length &&
           reference[0] != '-';
}

static int copy_list(struct service_list *to, const struct service_list *from)
{
    for (size_t i = 0; i < from->count; i++)
        if (list_add(to, from->items[i]) != 0)
            return -1;
    return 0;
}

enum service_image_status service_image_argv(
    const struct service_image *image, const struct service_list *command,
    const struct service_list *args, struct service_list *argv,
    char *error, size_t cap)
{
    struct call call = call_begin(error, cap, 0);
    const struct service_list *first = command->count ? command : &image->entrypoint;
    const struct service_list *rest =
        args->count || command->count ? args : &image->command;
    *argv = (struct service_list){ 0 };
    if (copy_list(argv, first) != 0 || copy_list(argv, rest) != 0) {
        service_list_free(argv);
        errno = ENOMEM;
        return io_failure(&call, "read the command");
    }
    if (!argv->count || !argv->items[0][0]) {
        service_list_free(argv);
        return fail(&call, SERVICE_IMAGE_NO_COMMAND,
                    "the image has no command to run; set spec.command or "
                    "spec.args");
    }
    return SERVICE_IMAGE_OK;
}

enum service_image_status service_image_resolve(
    const char *docker_profile, const char *reference,
    const struct service_list *command, const struct service_list *args,
    uint64_t deadline_ms, struct service_image *image, char *error, size_t cap)
{
    static const char script[] = SCRIPT_COMMON
        "exec timeout --kill-after=5s \"$1\" docker image inspect --format"
        " '{\"id\":{{json .Id}},\"os\":{{json .Os}},"
        "\"architecture\":{{json .Architecture}},\"config\":{{json .Config}}}'"
        " -- \"$2\"\n";
    struct call call = call_begin(error, cap, deadline_ms);
    struct docker_vm vm;
    struct tail tail;
    struct answer answer = { 0 };
    struct service_list argv;
    cJSON *root = NULL;
    memset(image, 0, sizeof(*image));
    if (!reference_valid(reference))
        return fail(&call, SERVICE_IMAGE_MISSING, "invalid image reference");
    enum service_image_status status = docker_vm_open(&call, docker_profile, &vm);
    if (status != SERVICE_IMAGE_OK)
        return status;
    const char *words[] = {
        "sudo", "/bin/bash", "-c", script, "hamn", "60", reference, NULL
    };
    if (!(answer.text = calloc(1, INSPECT_MAX + 1)))
        return io_failure(&call, "read the image");
    int result = guest_run(&call, &vm, words, answer_take, &answer, &tail);
    if (result != 0) {
        status = guest_failure(&call, &vm, result, &tail, "read the image");
        goto out;
    }
    root = service_json_holds_nul(answer.text) ? NULL : cJSON_Parse(answer.text);
    const cJSON *os = cJSON_GetObjectItemCaseSensitive(root, "os");
    const cJSON *arch = cJSON_GetObjectItemCaseSensitive(root, "architecture");
    if (!cJSON_IsString(os) || !cJSON_IsString(arch) ||
        read_image(root, image) != 0) {
        status = fail(&call, SERVICE_IMAGE_FAILED,
                      "the Docker VM %s gave an unusable description of the "
                      "image", docker_profile);
        goto out;
    }
    if (strcmp(os->valuestring, "linux") || strcmp(arch->valuestring, "arm64"))
        status = fail(&call, SERVICE_IMAGE_PLATFORM,
                      "the image is for %.32s/%.32s; a service needs linux/arm64",
                      os->valuestring, arch->valuestring);
    else if ((status = service_image_argv(image, command, args, &argv, error,
                                          cap)) == SERVICE_IMAGE_OK)
        service_list_free(&argv);
    if (status != SERVICE_IMAGE_OK)
        service_image_free(image);
out:
    cJSON_Delete(root);
    free(answer.text);
    return status;
}

/* ---- The cache ---- */

struct cache {
    int home, directory, lock;
};

static void cache_close(struct cache *cache)
{
    int saved = errno;
    if (cache->lock >= 0) close(cache->lock);
    if (cache->directory >= 0) close(cache->directory);
    if (cache->home >= 0) close(cache->home);
    errno = saved;
}

static int cache_open(struct cache *cache)
{
    char root[PROFILE_PATH_CAP], path[PROFILE_PATH_CAP + 8];
    *cache = (struct cache){ -1, -1, -1 };
    if (!hamn_home(root, sizeof(root)))
        return -1;
    snprintf(path, sizeof(path), "%s/cache", root);
    if (fs_mkdirs(path, 0700) != 0 ||
        (cache->home = hamn_home_open(root)) < 0 ||
        (cache->directory = directory_open(cache->home, "cache", 0)) < 0) {
        cache_close(cache);
        return -1;
    }
    return 0;
}

static enum service_image_status cache_lock(const struct call *call,
                                            struct cache *cache)
{
    struct stat st;
    if (cache_open(cache) != 0)
        return io_failure(call, "open ~/.hamn/cache");
    cache->lock = file_open(cache->directory, ".service-root.lock",
                            O_RDWR | O_CREAT, &st);
    if (cache->lock < 0)
        goto failed;
    while (flock(cache->lock, LOCK_EX | LOCK_NB) != 0) {
        if ((errno != EWOULDBLOCK && errno != EINTR) || interrupted(call))
            goto failed;
        nanosleep(&(struct timespec){ .tv_nsec = 50000000 }, NULL);
    }
    return SERVICE_IMAGE_OK;
failed:
    cache_close(cache);
    return io_failure(call, "wait for another image conversion");
}

#define BUNDLE_CAP 128

static void bundle_name(char name[BUNDLE_CAP], const char *image_id, unsigned gib)
{
    snprintf(name, BUNDLE_CAP, BUNDLE_PREFIX "%s-%u", image_id + 7, gib);
}

/* Removes only what this module writes; anything else in the directory makes
 * it fail. The metadata goes first: a bundle without it is not used. */
static int bundle_remove(const struct cache *cache, const char *name)
{
    int bundle = directory_open(cache->directory, name, 1);
    if (bundle < 0)
        return errno == ENOENT ? 0 : -1;
    int result = remove_file(bundle, "image.json") != 0 ||
                 remove_file(bundle, "disk.raw") != 0 ||
                 unlinkat(cache->directory, name, AT_REMOVEDIR) != 0 ? -1 : 0;
    close_keeping_errno(bundle);
    return result;
}

/* Reads image.json. Returns the open bundle, or -1 with errno: ENOENT when it
 * does not exist, EBADMSG when it is not what this module wrote. */
static int bundle_open(const struct cache *cache, const char *image_id,
                       unsigned gib, struct service_image *image,
                       char digest[DIGEST_CAP])
{
    char name[BUNDLE_CAP], *text = NULL;
    struct stat st;
    cJSON *root = NULL;
    int file = -1, error = EBADMSG;
    memset(image, 0, sizeof(*image));
    bundle_name(name, image_id, gib);
    int bundle = directory_open(cache->directory, name, 1);
    if (bundle < 0)
        return -1;
    if ((file = file_open(bundle, "image.json", O_RDONLY, &st)) < 0) {
        error = errno == ENOENT ? EBADMSG : errno;
        goto out;
    }
    if (st.st_size <= 0 || st.st_size > (off_t)METADATA_MAX)
        goto out;
    if (!(text = calloc(1, (size_t)st.st_size + 1)) ||
        full_pread(file, text, (size_t)st.st_size, 0) != 0) {
        error = errno;
        goto out;
    }
    root = service_json_holds_nul(text) ? NULL : cJSON_Parse(text);
    const cJSON *schema = cJSON_GetObjectItemCaseSensitive(root, "schemaVersion");
    const cJSON *size = cJSON_GetObjectItemCaseSensitive(root, "rootGiB");
    const cJSON *stored = cJSON_GetObjectItemCaseSensitive(root, "digest");
    if (!cJSON_IsNumber(schema) || schema->valuedouble != 1 ||
        !cJSON_IsNumber(size) || size->valuedouble != gib ||
        !cJSON_IsString(stored) || strlen(stored->valuestring) != DIGEST_CAP - 1 ||
        read_image(root, image) != 0)
        goto out;
    if (strcmp(image->id, image_id) != 0) {
        service_image_free(image);
        goto out;
    }
    memcpy(digest, stored->valuestring, DIGEST_CAP);
    error = 0;
out:
    cJSON_Delete(root);
    free(text);
    if (file >= 0)
        close(file);
    if (error) {
        close(bundle);
        errno = error;
        return -1;
    }
    return bundle;
}

/* The verified disk of a converted image, open for reading, or -1 as for
 * bundle_open. */
static int bundle_disk(const struct call *call, const struct cache *cache,
                       const char *image_id, unsigned gib)
{
    struct service_image image;
    struct stat st;
    char expected[DIGEST_CAP], actual[DIGEST_CAP];
    int bundle = bundle_open(cache, image_id, gib, &image, expected);
    if (bundle < 0)
        return -1;
    service_image_free(&image);
    int disk = file_open(bundle, "disk.raw", O_RDONLY, &st);
    if (disk < 0 && errno == ENOENT)
        errno = EBADMSG;
    close_keeping_errno(bundle);
    if (disk < 0)
        return -1;
    if ((uint64_t)st.st_size != (uint64_t)gib << 30)
        errno = EBADMSG;
    else if (disk_digest(call, disk, (uint64_t)st.st_size, -1, actual) != 0)
        errno = errno == EIO ? EBADMSG : errno;
    else if (strcmp(actual, expected) != 0)
        errno = EBADMSG;
    else
        return disk;
    close_keeping_errno(disk);
    return -1;
}

/* Whether the cache says about running the image what image says: the digest of
 * the disk does not cover that. Also when it cannot be told. */
static int bundle_agrees(const struct cache *cache,
                         const struct service_image *image, unsigned gib)
{
    struct service_image stored;
    char digest[DIGEST_CAP];
    int bundle = bundle_open(cache, image->id, gib, &stored, digest);
    if (bundle < 0)
        return 1;
    char *one = image_text(&stored, gib, ""), *other = image_text(image, gib, "");
    int agrees = !one || !other || strcmp(one, other) == 0;
    free(one);
    free(other);
    service_image_free(&stored);
    close(bundle);
    return agrees;
}

static int write_metadata(int stage, const struct service_image *image,
                          unsigned gib, const char *digest)
{
    struct stat st;
    char *text = image_text(image, gib, digest);
    if (!text) {
        errno = ENOMEM;
        return -1;
    }
    size_t length = strlen(text);
    int fd = -1, result = -1;
    if (length > METADATA_MAX)
        errno = E2BIG;
    else if ((fd = file_open(stage, "image.json", O_RDWR | O_CREAT | O_EXCL,
                             &st)) >= 0 &&
             full_pwrite(fd, text, length, 0) == 0 && fchmod(fd, 0400) == 0 &&
             fsync(fd) == 0)
        result = 0;
    int saved = errno;
    free(text);
    if (fd >= 0)
        close(fd);
    errno = saved;
    return result;
}

static int is_bundle_name(const char *name, char image_id[SERVICE_IMAGE_ID_CAP],
                          unsigned *gib, int *stage)
{
    const size_t prefix = sizeof(BUNDLE_PREFIX) - 1;
    char expected[BUNDLE_CAP];
    if (strncmp(name, BUNDLE_PREFIX, prefix) != 0 ||
        strspn(name + prefix, "0123456789abcdef") != 64 || name[prefix + 64] != '-')
        return 0;
    snprintf(image_id, SERVICE_IMAGE_ID_CAP, "sha256:%.64s", name + prefix);
    *gib = (unsigned)strtoul(name + prefix + 65, NULL, 10);
    bundle_name(expected, image_id, *gib);
    size_t length = strlen(expected);
    if (strncmp(name, expected, length) != 0)
        return 0;
    *stage = strcmp(name + length, STAGE_SUFFIX) == 0;
    return *stage || !name[length];
}

typedef int (*entry_fn)(void *context, int directory, const char *name);

/* Calls visit for each entry; goes on after a failure and returns the first
 * one, with its errno. */
static int each_entry(int directory, entry_fn visit, void *context)
{
    int copy = openat(directory, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    DIR *entries = copy < 0 ? NULL : fdopendir(copy);
    int error = entries ? 0 : errno;
    if (!entries) {
        if (copy >= 0)
            close(copy);
        errno = error;
        return -1;
    }
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(entries);
        if (!entry) {
            error = error ? error : errno;
            break;
        }
        if (strcmp(entry->d_name, ".") && strcmp(entry->d_name, "..") &&
            visit(context, directory, entry->d_name) != 0 && !error)
            error = errno;
    }
    closedir(entries);
    errno = error;
    return error ? -1 : 0;
}

/* What the entries of a directory are compared with. */
struct sweep {
    const struct cache *cache;
    const struct service_image_use *used;
    size_t count;
    int only_stages;
    const char *service; /* whose directory is read */
};

static int sweep_bundle(void *context, int directory, const char *name)
{
    const struct sweep *sweep = context;
    char image_id[SERVICE_IMAGE_ID_CAP];
    unsigned gib;
    int stage;
    (void)directory;
    if (!is_bundle_name(name, image_id, &gib, &stage) ||
        (sweep->only_stages && !stage))
        return 0;
    for (size_t i = 0; !stage && i < sweep->count; i++)
        if (sweep->used[i].root_gib == gib &&
            strcmp(sweep->used[i].image_id, image_id) == 0)
            return 0;
    return bundle_remove(sweep->cache, name);
}

enum service_image_status service_image_convert(
    const char *docker_profile, const struct service_image *image,
    unsigned root_gib, uint64_t deadline_ms, char *error, size_t cap)
{
    struct call call = call_begin(error, cap, deadline_ms);
    struct cache cache;
    struct stat st;
    char name[BUNDLE_CAP], stage[BUNDLE_CAP + sizeof(STAGE_SUFFIX)];
    char digest[DIGEST_CAP];
    int directory = -1, disk = -1;
    if (!image_id_valid(image->id) || !root_gib || root_gib > SERVICE_IMAGE_GIB_MAX)
        return fail(&call, SERVICE_IMAGE_FAILED, "invalid image ID or rootGiB");
    enum service_image_status status = cache_lock(&call, &cache);
    if (status != SERVICE_IMAGE_OK)
        return status;
    bundle_name(name, image->id, root_gib);
    snprintf(stage, sizeof(stage), "%s" STAGE_SUFFIX, name);
    struct sweep stages = { .cache = &cache, .only_stages = 1 };
    if (each_entry(cache.directory, sweep_bundle, &stages) != 0) {
        status = io_failure(&call, "remove an unfinished conversion");
        goto out;
    }
    disk = bundle_disk(&call, &cache, image->id, root_gib);
    /* A damaged one keeps its name until the new one takes it: what
     * service_image_load reads is often whole, and services need it. */
    int damaged = disk < 0 ? errno == EBADMSG :
        !bundle_agrees(&cache, image, root_gib);
    if (disk >= 0) {
        if (!damaged)
            goto out;
        close(disk);
        disk = -1;
    } else if (!damaged && errno != ENOENT) {
        status = io_failure(&call, "read the converted image");
        goto out;
    }
    if (mkdirat(cache.directory, stage, 0700) != 0 ||
        (directory = directory_open(cache.directory, stage, 1)) < 0 ||
        (disk = file_open(directory, "disk.raw", O_RDWR | O_CREAT | O_EXCL,
                          &st)) < 0) {
        status = io_failure(&call, "create the converted image");
        goto out;
    }
    logmsg("converting image %.19s to a disk of %u GiB in the Docker VM %s ...",
           image->id, root_gib, docker_profile);
    status = receive_disk(&call, cache.lock, docker_profile, image->id, root_gib,
                          disk, digest);
    if (status == SERVICE_IMAGE_OK &&
        (fchmod(disk, 0400) != 0 || fsync(disk) != 0 ||
         write_metadata(directory, image, root_gib, digest) != 0 ||
         fsync(directory) != 0 ||
         renameatx_np(cache.directory, stage, cache.directory, name,
                      damaged ? RENAME_SWAP : RENAME_EXCL) != 0 ||
         fsync(cache.directory) != 0))
        status = io_failure(&call, "store the converted image");
out:
    if (disk >= 0)
        close(disk);
    if (directory >= 0) {
        close(directory);
        /* After the rename there is none, or it is the damaged one. */
        (void)bundle_remove(&cache, stage);
    }
    cache_close(&cache);
    return status;
}

/* errno is that of bundle_open or bundle_disk. */
static enum service_image_status bundle_failure(const struct call *call)
{
    if (errno == ENOENT || errno == EBADMSG)
        return fail(call, SERVICE_IMAGE_MISSING,
                    "the converted image is %s; run vm apply again with the "
                    "Docker VM running", errno == ENOENT ? "missing" : "damaged");
    return io_failure(call, "read the converted image");
}

static int image_key_valid(const char *image_id, unsigned gib)
{
    return image_id && image_id_valid(image_id) && gib &&
           gib <= SERVICE_IMAGE_GIB_MAX;
}

enum service_image_status service_image_load(
    const char *image_id, unsigned root_gib, struct service_image *image,
    char *error, size_t cap)
{
    struct call call = call_begin(error, cap, 0);
    struct cache cache;
    char digest[DIGEST_CAP];
    memset(image, 0, sizeof(*image));
    if (!image_key_valid(image_id, root_gib))
        return fail(&call, SERVICE_IMAGE_FAILED, "invalid image ID or rootGiB");
    if (cache_open(&cache) != 0)
        return io_failure(&call, "open ~/.hamn/cache");
    int bundle = bundle_open(&cache, image_id, root_gib, image, digest);
    enum service_image_status status =
        bundle < 0 ? bundle_failure(&call) : SERVICE_IMAGE_OK;
    if (bundle >= 0)
        close(bundle);
    cache_close(&cache);
    return status;
}

/* ---- The disks of a service ---- */

/* A new file name in directory with the contents of source, private and
 * synced. No name exists after a failure. */
static int disk_copy(const struct call *call, int source, uint64_t size,
                     int directory, const char *name)
{
    struct stat st;
    char digest[DIGEST_CAP];
    int file = -1, made = 0;
    if (interrupted(call))
        return -1;
    if (fclonefileat(source, directory, name, CLONE_NOOWNERCOPY) == 0) {
        made = 1;
        /* The converted image is read-only, and so is its clone. */
        if (fchmodat(directory, name, 0600, AT_SYMLINK_NOFOLLOW) != 0 ||
            (file = file_open(directory, name, O_RDWR, &st)) < 0)
            goto failed;
    } else {
        if (errno != EXDEV && errno != ENOTSUP && errno != EOPNOTSUPP)
            return -1;
        if ((file = file_open(directory, name, O_RDWR | O_CREAT | O_EXCL, &st)) < 0)
            return -1;
        made = 1;
        if (volume_has_room(file) != 0 || ftruncate(file, (off_t)size) != 0 ||
            disk_digest(call, source, size, file, digest) != 0)
            goto failed;
    }
    if (fsync(file) != 0 || fsync(directory) != 0)
        goto failed;
    close(file);
    return 0;
failed: {
    int saved = errno;
    if (file >= 0)
        close(file);
    if (made)
        unlinkat(directory, name, 0);
    errno = saved;
    return -1;
}
}

static void new_root_name(char name[SERVICE_IMAGE_ROOT_NAME_CAP])
{
    snprintf(name, SERVICE_IMAGE_ROOT_NAME_CAP, SERVICE_ROOT_DISK_PREFIX "%08x%08x.img",
             arc4random(), arc4random());
}

static int is_root_name(const char *name)
{
    const size_t prefix = sizeof(SERVICE_ROOT_DISK_PREFIX) - 1;
    return strncmp(name, SERVICE_ROOT_DISK_PREFIX, prefix) == 0 &&
           strspn(name + prefix, "0123456789abcdef") == 16 &&
           strcmp(name + prefix + 16, ".img") == 0;
}

enum service_image_status service_image_root_disk(
    const char *image_id, unsigned root_gib, const char *directory,
    uint64_t deadline_ms, char name[SERVICE_IMAGE_ROOT_NAME_CAP],
    char *error, size_t cap)
{
    struct call call = call_begin(error, cap, deadline_ms);
    struct cache cache;
    int disk = -1, target = -1;
    name[0] = '\0';
    if (!image_key_valid(image_id, root_gib))
        return fail(&call, SERVICE_IMAGE_FAILED, "invalid image ID or rootGiB");
    enum service_image_status status = cache_lock(&call, &cache);
    if (status != SERVICE_IMAGE_OK)
        return status;
    new_root_name(name);
    if ((disk = bundle_disk(&call, &cache, image_id, root_gib)) < 0)
        status = bundle_failure(&call);
    else if ((target = directory_open(AT_FDCWD, directory, 1)) < 0 ||
             disk_copy(&call, disk, (uint64_t)root_gib << 30, target, name) != 0)
        status = io_failure(&call, "create the root disk");
    if (status != SERVICE_IMAGE_OK)
        name[0] = '\0';
    if (disk >= 0)
        close(disk);
    if (target >= 0)
        close(target);
    cache_close(&cache);
    return status;
}

enum service_image_status service_image_root_copy(
    const char *directory, const char *from, uint64_t deadline_ms,
    char name[SERVICE_IMAGE_ROOT_NAME_CAP], char *error, size_t cap)
{
    struct call call = call_begin(error, cap, deadline_ms);
    struct stat st;
    int disk = -1, target = -1;
    name[0] = '\0';
    if (!is_root_name(from))
        return fail(&call, SERVICE_IMAGE_FAILED, "invalid root disk name");
    new_root_name(name);
    enum service_image_status status = SERVICE_IMAGE_OK;
    if ((target = directory_open(AT_FDCWD, directory, 1)) < 0 ||
        (disk = file_open(target, from, O_RDONLY, &st)) < 0 ||
        disk_copy(&call, disk, (uint64_t)st.st_size, target, name) != 0)
        status = io_failure(&call, "copy the root disk");
    if (status != SERVICE_IMAGE_OK)
        name[0] = '\0';
    if (disk >= 0)
        close(disk);
    if (target >= 0)
        close(target);
    return status;
}

enum service_image_status service_image_data_disk(
    const char *docker_profile, const char *directory, unsigned data_gib,
    uint64_t deadline_ms, char *error, size_t cap)
{
    struct call call = call_begin(error, cap, deadline_ms);
    struct cache cache;
    struct stat st;
    char digest[DIGEST_CAP];
    int disk = -1, staged = 0;
    if (!data_gib || data_gib > SERVICE_IMAGE_GIB_MAX)
        return fail(&call, SERVICE_IMAGE_FAILED, "invalid data.sizeGiB");
    enum service_image_status status = cache_lock(&call, &cache);
    if (status != SERVICE_IMAGE_OK)
        return status;
    int target = directory_open(AT_FDCWD, directory, 1);
    if (target < 0) {
        status = io_failure(&call, "open the service's directory");
        goto out;
    }
    if ((disk = file_open(target, SERVICE_DATA_DISK, O_RDONLY, &st)) >= 0) {
        if ((uint64_t)st.st_size != (uint64_t)data_gib << 30)
            status = fail(&call, SERVICE_IMAGE_DATA_SIZE,
                          "the data disk has %llu GiB; its size cannot be "
                          "changed to %u GiB. It was not touched",
                          (unsigned long long)st.st_size >> 30, data_gib);
        goto out;
    }
    if (errno != ENOENT || remove_file(target, DATA_STAGE) != 0 ||
        (disk = file_open(target, DATA_STAGE, O_RDWR | O_CREAT | O_EXCL, &st)) < 0) {
        status = io_failure(&call, "create the data disk");
        goto out;
    }
    staged = 1;
    logmsg("making a data disk of %u GiB in the Docker VM %s ...", data_gib,
           docker_profile);
    status = receive_disk(&call, cache.lock, docker_profile, "", data_gib, disk,
                          digest);
    if (status == SERVICE_IMAGE_OK &&
        (fsync(disk) != 0 ||
         renameatx_np(target, DATA_STAGE, target, SERVICE_DATA_DISK,
                      RENAME_EXCL) != 0 ||
         fsync(target) != 0))
        status = io_failure(&call, "store the data disk");
out:
    if (staged)
        (void)remove_file(target, DATA_STAGE);
    if (disk >= 0)
        close(disk);
    if (target >= 0)
        close(target);
    cache_close(&cache);
    return status;
}

/* ---- Removing what nothing uses ---- */

static int sweep_disk(void *context, int directory, const char *name)
{
    const struct sweep *sweep = context;
    if (strcmp(name, DATA_STAGE) != 0) {
        if (!is_root_name(name))
            return 0;
        for (size_t i = 0; i < sweep->count; i++)
            if (sweep->used[i].root_disk &&
                strcmp(sweep->used[i].service, sweep->service) == 0 &&
                strcmp(sweep->used[i].root_disk, name) == 0)
                return 0;
    }
    return remove_file(directory, name);
}

static int sweep_service(void *context, int home, const char *name)
{
    struct sweep sweep = *(const struct sweep *)context;
    if (!profile_name_valid(name))
        return 0;
    int directory = directory_open(home, name, 1);
    /* What is no profile directory of this user holds no disk of ours. */
    if (directory < 0)
        return errno == ENOTDIR || errno == ELOOP || errno == EPERM ? 0 : -1;
    sweep.service = name;
    int result = each_entry(directory, sweep_disk, &sweep);
    close_keeping_errno(directory);
    return result;
}

enum service_image_status service_image_sweep(
    const struct service_image_use *used, size_t count, uint64_t deadline_ms,
    char *error, size_t cap)
{
    struct call call = call_begin(error, cap, deadline_ms);
    struct cache cache;
    enum service_image_status status = cache_lock(&call, &cache);
    if (status != SERVICE_IMAGE_OK)
        return status;
    struct sweep sweep = { .cache = &cache, .used = used, .count = count };
    if (each_entry(cache.directory, sweep_bundle, &sweep) != 0)
        status = io_failure(&call, "remove an unused converted image");
    if (each_entry(cache.home, sweep_service, &sweep) != 0 &&
        status == SERVICE_IMAGE_OK)
        status = io_failure(&call, "remove an unused root disk");
    cache_close(&cache);
    return status;
}
