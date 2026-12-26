#include "service/bootkit.h"

#include <CommonCrypto/CommonDigest.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <mach-o/getsect.h>
#include <mach-o/ldsyms.h>
#include <removefile.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <zlib.h>

#include "core/log.h"
#include "core/profile.h"
#include "util/fs.h"

#define SEGMENT "__HAMN_KIT"
#define MANIFEST_MAX 512
/* build.rs refuses a larger kit; a damaged manifest must not fill the disk. */
#define KERNEL_MAX (UINT64_C(128) << 20)
#define INITRD_MAX (UINT64_C(32) << 20)
#define BLOCK 65536
#define DIGEST_CAP (2 * CC_SHA256_DIGEST_LENGTH + 1)

#ifdef HAMN_TEST
static const struct service_bootkit_sections *test_sections;
static int (*test_hook)(const char *step);
static int test_deadline = 60000;

void service_bootkit_test_sections(const struct service_bootkit_sections *sections)
{
    test_sections = sections;
}

void service_bootkit_test_hook(int (*hook)(const char *step))
{
    test_hook = hook;
}

void service_bootkit_test_lock_deadline(int milliseconds)
{
    test_deadline = milliseconds;
}

static int step_fails(const char *step)
{
    int error = test_hook ? test_hook(step) : 0;
    if (error)
        errno = error;
    return error != 0;
}

#define LOCK_DEADLINE_MS test_deadline
#else
struct service_bootkit_section {
    const unsigned char *bytes;
    size_t size;
};

struct service_bootkit_sections {
    struct service_bootkit_section manifest, kernel, initrd;
};

static int step_fails(const char *step) { (void)step; return 0; }
#define LOCK_DEADLINE_MS 60000
#endif

/* One file of the kit: what it must hold, and where its bytes come from. */
struct member {
    const char *name, *stage;
    uint64_t size;
    char digest[DIGEST_CAP];
    struct service_bootkit_section source;
    int compressed;
};

struct call {
    struct member members[2];
    char directory[sizeof("service-boot-") + DIGEST_CAP];
    char lock[sizeof(".service-boot-.lock") + DIGEST_CAP];
    char *error;
    size_t cap;
};

__attribute__((format(printf, 3, 4)))
static enum service_bootkit_status fail(const struct call *call,
                                        enum service_bootkit_status status,
                                        const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(call->error, call->cap, format, arguments);
    va_end(arguments);
    return status;
}

/* step failed with errno on entry, a name below ~/.hamn. */
static enum service_bootkit_status io_failure(const struct call *call,
                                              const char *step, const char *entry)
{
    return fail(call, SERVICE_BOOTKIT_FAILED, "boot kit: cannot %s %s: %s",
                step, entry, strerror(errno));
}

static enum service_bootkit_status refusal(const struct call *call,
                                           const char *entry)
{
    return fail(call, SERVICE_BOOTKIT_REFUSED,
                "boot kit: %s below ~/.hamn is not a private file or "
                "directory of this user; Hamn did not use or change it", entry);
}

static enum service_bootkit_status damaged(const struct call *call,
                                           const char *what)
{
    return fail(call, SERVICE_BOOTKIT_DAMAGED,
                "the boot kit in this hamn executable is damaged (%s); "
                "reinstall Hamn", what);
}

static void digest_text(CC_SHA256_CTX *context, char text[DIGEST_CAP])
{
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_Final(digest, context);
    for (size_t i = 0; i < sizeof(digest); i++)
        snprintf(text + 2 * i, 3, "%02x", digest[i]);
}

/* The manifest parsers advance *at over what they accept; the text ends with
 * a NUL, which matches nothing. */
static int parse_text(const char **at, const char *text)
{
    size_t length = strlen(text);
    if (strncmp(*at, text, length) != 0)
        return -1;
    *at += length;
    return 0;
}

static int parse_release(const char **at)
{
    size_t length = strspn(*at, "ABCDEFGHIJKLMNOPQRSTUVWXYZ"
                                "abcdefghijklmnopqrstuvwxyz0123456789._+~-");
    if (length == 0 || length > 64)
        return -1;
    *at += length;
    return 0;
}

static int parse_member(const char **at, struct member *member, uint64_t limit)
{
    size_t digits = strspn(*at, "0123456789");
    if (digits == 0 || digits > 10 || **at == '0')
        return -1;
    member->size = 0;
    for (; digits; digits--)
        member->size = member->size * 10 + (uint64_t)(*(*at)++ - '0');
    if (member->size > limit || parse_text(at, " ") != 0 ||
        strspn(*at, "0123456789abcdef") != DIGEST_CAP - 1)
        return -1;
    memcpy(member->digest, *at, DIGEST_CAP - 1);
    member->digest[DIGEST_CAP - 1] = '\0';
    *at += DIGEST_CAP - 1;
    return parse_text(at, "\n");
}

static int parse_manifest(struct service_bootkit_section manifest,
                          struct member *kernel, struct member *initrd)
{
    char text[MANIFEST_MAX + 1];
    if (manifest.size > MANIFEST_MAX)
        return -1;
    memcpy(text, manifest.bytes, manifest.size);
    text[manifest.size] = '\0';
    const char *at = text;
    if (parse_text(&at, "hamn-boot-kit 1\nrelease ") != 0 ||
        parse_release(&at) != 0 || parse_text(&at, "\nkernel ") != 0 ||
        parse_member(&at, kernel, KERNEL_MAX) != 0 ||
        parse_text(&at, "initrd ") != 0 ||
        parse_member(&at, initrd, INITRD_MAX) != 0)
        return -1;
    return at == text + manifest.size ? 0 : -1;
}

static struct service_bootkit_section section(const char *name)
{
    unsigned long size = 0;
    const uint8_t *bytes = getsectiondata(&_mh_execute_header, SEGMENT, name,
                                          &size);
    return (struct service_bootkit_section){ bytes, bytes ? size : 0 };
}

static enum service_bootkit_status embedded_kit(struct call *call)
{
    struct service_bootkit_sections kit = {
        section("__manifest"), section("__kernel"), section("__initrd"),
    };
#ifdef HAMN_TEST
    if (test_sections)
        kit = *test_sections;
#endif
    if (!kit.manifest.size && !kit.kernel.size && !kit.initrd.size)
        return fail(call, SERVICE_BOOTKIT_ABSENT,
                    "this hamn was built without a boot kit, so it cannot "
                    "start service VMs; use a released Hamn");
    call->members[0] = (struct member){
        .name = "kernel", .stage = "kernel.stage", .source = kit.kernel,
        .compressed = 1,
    };
    call->members[1] = (struct member){
        .name = "initrd", .stage = "initrd.stage", .source = kit.initrd,
    };
    if (!kit.manifest.size || !kit.kernel.size || !kit.initrd.size ||
        kit.kernel.size > KERNEL_MAX || kit.initrd.size > INITRD_MAX ||
        parse_manifest(kit.manifest, &call->members[0], &call->members[1]) != 0)
        return damaged(call, "manifest");
    CC_SHA256_CTX context;
    char digest[DIGEST_CAP];
    CC_SHA256_Init(&context);
    CC_SHA256_Update(&context, kit.manifest.bytes, (CC_LONG)kit.manifest.size);
    digest_text(&context, digest);
    snprintf(call->directory, sizeof(call->directory), "service-boot-%s", digest);
    snprintf(call->lock, sizeof(call->lock), ".service-boot-%s.lock", digest);
    return SERVICE_BOOTKIT_READY;
}

/* Opens the directory path below parent without following a link at its last
 * name; messages call it entry. */
static enum service_bootkit_status open_directory(const struct call *call,
                                                  int parent, const char *path,
                                                  const char *entry,
                                                  mode_t forbidden, int *opened)
{
    int fd = openat(parent, path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    struct stat st;
    if (fd < 0)
        return errno == ELOOP || errno == ENOTDIR || errno == EACCES ?
            refusal(call, entry) : io_failure(call, "open", entry);
    if (fstat(fd, &st) != 0) {
        enum service_bootkit_status status = io_failure(call, "inspect", entry);
        close(fd);
        return status;
    }
    if (st.st_uid != geteuid() || (st.st_mode & forbidden)) {
        close(fd);
        return refusal(call, entry);
    }
    *opened = fd;
    return SERVICE_BOOTKIT_READY;
}

static int private_file(const struct stat *st)
{
    return S_ISREG(st->st_mode) && st->st_uid == geteuid() && st->st_nlink == 1;
}

/* Opens the lock file, creating it if needed; -1 with errno. Not one openat
 * with O_CREAT: on macOS that fails with ENOENT when another process creates
 * the file at the same time. */
static int open_lock(int cache, const char *name)
{
    for (int attempt = 0; attempt < 100; attempt++) {
        /* O_NONBLOCK: a FIFO at this name must not hang the open. */
        int flags = O_RDWR | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC;
        int fd = openat(cache, name, flags);
        if (fd >= 0 || errno != ENOENT)
            return fd;
        fd = openat(cache, name, flags | O_CREAT | O_EXCL, 0600);
        if (fd >= 0 || (errno != EEXIST && errno != ENOENT))
            return fd;
    }
    return -1;
}

static enum service_bootkit_status take_lock(const struct call *call, int cache,
                                             int *held)
{
    int fd = open_lock(cache, call->lock);
    struct stat st;
    if (fd < 0)
        return errno == ELOOP || errno == EISDIR || errno == EACCES ?
            refusal(call, call->lock) : io_failure(call, "open", call->lock);
    enum service_bootkit_status status = SERVICE_BOOTKIT_READY;
    struct timespec start, now, pause = { .tv_nsec = 10000000 };
    /* The holder stands still too while the Mac sleeps. */
    clock_gettime(CLOCK_UPTIME_RAW, &start);
    if (fstat(fd, &st) != 0)
        status = io_failure(call, "inspect", call->lock);
    else if (!private_file(&st))
        status = refusal(call, call->lock);
    while (status == SERVICE_BOOTKIT_READY && flock(fd, LOCK_EX | LOCK_NB) != 0) {
        if (errno != EWOULDBLOCK && errno != EINTR) {
            status = io_failure(call, "lock", call->lock);
            break;
        }
        clock_gettime(CLOCK_UPTIME_RAW, &now);
        if ((now.tv_sec - start.tv_sec) * 1000 +
                (now.tv_nsec - start.tv_nsec) / 1000000 >= LOCK_DEADLINE_MS)
            status = fail(call, SERVICE_BOOTKIT_BUSY,
                          "boot kit: another hamn process is still preparing "
                          "it; try again");
        else
            nanosleep(&pause, NULL);
    }
    if (status != SERVICE_BOOTKIT_READY) {
        close(fd);
        return status;
    }
    *held = fd;
    return SERVICE_BOOTKIT_READY;
}

/* Sets *intact to whether member is in directory with its exact contents and
 * permissions. A missing file, or a private one with other contents or
 * permissions, is not intact and can be replaced; anything else is refused.
 * The lock keeps another process's rename from looking like a second link. */
static enum service_bootkit_status verify(const struct call *call, int directory,
                                          const struct member *member, int *intact)
{
    struct stat st;
    *intact = 0;
    if (fstatat(directory, member->name, &st, AT_SYMLINK_NOFOLLOW) != 0)
        return errno == ENOENT ? SERVICE_BOOTKIT_READY :
            io_failure(call, "inspect", member->name);
    if (!private_file(&st))
        return refusal(call, member->name);
    if ((st.st_mode & 07777) != 0600 || (uint64_t)st.st_size != member->size)
        return SERVICE_BOOTKIT_READY;
    int fd = openat(directory, member->name,
                    O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0)
        return errno == ELOOP ? refusal(call, member->name) :
            io_failure(call, "open", member->name);
    enum service_bootkit_status status = SERVICE_BOOTKIT_READY;
    unsigned char block[BLOCK];
    char digest[DIGEST_CAP];
    CC_SHA256_CTX context;
    CC_SHA256_Init(&context);
    if (fstat(fd, &st) != 0)
        status = io_failure(call, "inspect", member->name);
    else if (!private_file(&st))
        status = refusal(call, member->name);
    while (status == SERVICE_BOOTKIT_READY) {
        ssize_t count = read(fd, block, sizeof(block));
        if (count == 0)
            break;
        if (count > 0)
            CC_SHA256_Update(&context, block, (CC_LONG)count);
        else if (errno != EINTR)
            status = io_failure(call, "read", member->name);
    }
    close(fd);
    if (status == SERVICE_BOOTKIT_READY) {
        digest_text(&context, digest);
        *intact = strcmp(digest, member->digest) == 0;
    }
    return status;
}

struct output {
    int fd;
    uint64_t written;
    CC_SHA256_CTX context;
};

static int put(struct output *output, const unsigned char *bytes, size_t size)
{
    CC_SHA256_Update(&output->context, bytes, (CC_LONG)size);
    output->written += size;
    if (step_fails("write"))
        return -1;
    while (size > 0) {
        ssize_t count = write(output->fd, bytes, size);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0)
            return -1;
        bytes += count;
        size -= (size_t)count;
    }
    return 0;
}

/* Writes the plain bytes of member to output, never more than its size.
 * Returns 0, -1 with errno, or 1 when the embedded bytes are not a whole
 * gzip stream of that size. */
static int unpack(const struct member *member, struct output *output)
{
    const struct service_bootkit_section source = member->source;
    if (!member->compressed) {
        if (source.size != member->size)
            return 1;
        for (size_t at = 0; at < source.size; at += BLOCK) {
            size_t left = source.size - at;
            if (put(output, source.bytes + at, left < BLOCK ? left : BLOCK) != 0)
                return -1;
        }
        return 0;
    }
    unsigned char block[BLOCK];
    z_stream stream = {
        /* zlib takes a non-const pointer but does not write to it. */
        .next_in = (Bytef *)(uintptr_t)source.bytes,
        .avail_in = (uInt)source.size,
    };
    if (inflateInit2(&stream, 16 + MAX_WBITS) != Z_OK) {
        errno = ENOMEM;
        return -1;
    }
    int result = 0, state = Z_OK;
    while (result == 0 && state != Z_STREAM_END) {
        stream.next_out = block;
        stream.avail_out = sizeof(block);
        state = inflate(&stream, Z_NO_FLUSH);
        size_t size = sizeof(block) - stream.avail_out;
        if ((state != Z_OK && state != Z_STREAM_END) ||
            size > member->size - output->written)
            result = 1;
        else if (size > 0 && put(output, block, size) != 0)
            result = -1;
    }
    if (result == 0 && (stream.avail_in != 0 || output->written != member->size))
        result = 1;
    int saved = errno;
    inflateEnd(&stream);
    errno = saved;
    return result;
}

/* Puts member into directory, replacing a file of that name. Needs the lock:
 * the stage has one fixed name, so that what a crash leaves behind is the
 * next call's to remove. */
static enum service_bootkit_status extract(const struct call *call, int directory,
                                           const struct member *member)
{
    if (unlinkat(directory, member->stage, 0) != 0 && errno != ENOENT)
        return io_failure(call, "remove", member->stage);
    struct output output = { .fd = step_fails("open") ? -1 :
        openat(directory, member->stage, O_WRONLY | O_CREAT | O_EXCL |
               O_NOFOLLOW | O_CLOEXEC, 0600) };
    if (output.fd < 0)
        return io_failure(call, "create", member->stage);
    CC_SHA256_Init(&output.context);
    enum service_bootkit_status status = SERVICE_BOOTKIT_READY;
    char digest[DIGEST_CAP];
    int unpacked = unpack(member, &output);
    if (unpacked < 0)
        status = io_failure(call, "write", member->stage);
    else if (digest_text(&output.context, digest), unpacked > 0 ||
             strcmp(digest, member->digest) != 0)
        status = damaged(call, member->name);
    /* fchmod: the umask can have cleared a bit of 0600. */
    else if (fchmod(output.fd, 0600) != 0 || step_fails("fsync") ||
             fsync(output.fd) != 0)
        status = io_failure(call, "sync", member->stage);
    if (close(output.fd) != 0 && status == SERVICE_BOOTKIT_READY)
        status = io_failure(call, "close", member->stage);
    if (status == SERVICE_BOOTKIT_READY &&
        (step_fails("rename") ||
         renameat(directory, member->stage, directory, member->name) != 0))
        status = io_failure(call, "publish", member->name);
    if (status != SERVICE_BOOTKIT_READY) {
        unlinkat(directory, member->stage, 0);
        return status;
    }
    if (step_fails("fsync-directory") || fsync(directory) != 0)
        return io_failure(call, "sync the directory of", member->name);
    return SERVICE_BOOTKIT_READY;
}

static enum service_bootkit_status prepare_member(const struct call *call,
                                                  int directory,
                                                  const struct member *member)
{
    int intact;
    enum service_bootkit_status status = verify(call, directory, member, &intact);
    if (status != SERVICE_BOOTKIT_READY || intact)
        return status;
    status = extract(call, directory, member);
    if (status != SERVICE_BOOTKIT_READY)
        return status;
    /* What a VM will read is the file, not the bytes given to write. */
    status = verify(call, directory, member, &intact);
    if (status == SERVICE_BOOTKIT_READY && !intact)
        return fail(call, SERVICE_BOOTKIT_FAILED,
                    "boot kit: %s in ~/.hamn/cache changed while it was "
                    "written", member->name);
    return status;
}

static enum service_bootkit_status prepare_in(const struct call *call, int cache)
{
    int created = step_fails("mkdir") ? -1 : mkdirat(cache, call->directory, 0700);
    if (created != 0 && errno != EEXIST)
        return io_failure(call, "create", call->directory);
    if (created == 0 && (step_fails("cache-fsync") || fsync(cache) != 0))
        return io_failure(call, "sync the directory of", call->directory);
    int directory = -1;
    enum service_bootkit_status status =
        open_directory(call, cache, call->directory, call->directory, 077,
                       &directory);
    for (size_t i = 0; status == SERVICE_BOOTKIT_READY && i < 2; i++)
        status = prepare_member(call, directory, &call->members[i]);
    if (directory >= 0)
        close(directory);
    return status;
}

enum service_bootkit_status service_bootkit_prepare(struct service_bootkit *kit,
                                                    char *error, size_t cap)
{
    struct call call = { .error = error, .cap = cap };
    memset(kit, 0, sizeof(*kit));
    error[0] = '\0';
    enum service_bootkit_status status = embedded_kit(&call);
    if (status != SERVICE_BOOTKIT_READY)
        return status;
    char cache[PATH_MAX], kernel[PATH_MAX], initrd[PATH_MAX];
    if (!hamn_home(cache, sizeof(cache)))
        return fail(&call, SERVICE_BOOTKIT_REFUSED,
                    "boot kit: HOME is not set, or ~/.hamn is not a private "
                    "directory of this user");
    size_t root = strlen(cache);
    if (snprintf(cache + root, sizeof(cache) - root, "/cache") >=
            (int)(sizeof(cache) - root) ||
        snprintf(kernel, sizeof(kernel), "%s/%s/kernel", cache, call.directory) >=
            (int)sizeof(kernel) ||
        snprintf(initrd, sizeof(initrd), "%s/%s/initrd", cache, call.directory) >=
            (int)sizeof(initrd)) {
        errno = ENAMETOOLONG;
        return io_failure(&call, "name", call.directory);
    }
    if (fs_mkdirs(cache, 0755) != 0)
        return errno == ENOTDIR ? refusal(&call, "cache") :
            io_failure(&call, "create", "cache");
    int directory = -1, lock = -1;
    status = open_directory(&call, AT_FDCWD, cache, "cache", 022, &directory);
    if (status == SERVICE_BOOTKIT_READY)
        status = take_lock(&call, directory, &lock);
    if (status == SERVICE_BOOTKIT_READY)
        status = prepare_in(&call, directory);
    if (lock >= 0)
        close(lock);
    if (directory >= 0)
        close(directory);
    if (status == SERVICE_BOOTKIT_READY) {
        memcpy(kit->kernel, kernel, sizeof(kernel));
        memcpy(kit->initrd, initrd, sizeof(initrd));
    }
    return status;
}

/* "service-boot-" and 64 lowercase hex digits. */
static int is_kit(const char *name)
{
    size_t prefix = strlen("service-boot-");
    return strncmp(name, "service-boot-", prefix) == 0 &&
        strlen(name) == prefix + DIGEST_CAP - 1 &&
        strspn(name + prefix, "0123456789abcdef") == DIGEST_CAP - 1;
}

void service_bootkit_sweep(int (*in_use)(void *context), void *context)
{
    char error[256], path[PATH_MAX];
    struct call call = { .error = error, .cap = sizeof(error) };
    if (embedded_kit(&call) != SERVICE_BOOTKIT_READY ||
        !hamn_home(path, sizeof(path)) || strlen(path) + 7 > sizeof(path))
        return;
    strcat(path, "/cache");
    int cache = -1;
    if (open_directory(&call, AT_FDCWD, path, "cache", 022, &cache) !=
        SERVICE_BOOTKIT_READY)
        return;
    DIR *directory = fdopendir(cache);
    if (!directory) {
        close(cache);
        return;
    }
    for (struct dirent *entry; (entry = readdir(directory));) {
        char name[sizeof(".service-boot-.lock") + DIGEST_CAP];
        struct stat st;
        if (!is_kit(entry->d_name) || strcmp(entry->d_name, call.directory) == 0 ||
            fstatat(cache, entry->d_name, &st, AT_SYMLINK_NOFOLLOW) != 0 ||
            !S_ISDIR(st.st_mode) || st.st_uid != geteuid())
            continue;
        snprintf(name, sizeof(name), ".%s.lock", entry->d_name);
        int lock = open_lock(cache, name);
        if (lock < 0)
            continue;
        if (flock(lock, LOCK_EX | LOCK_NB) == 0 && !in_use(context)) {
            if (removefileat(cache, entry->d_name, NULL,
                             REMOVEFILE_RECURSIVE) == 0)
                logmsg("removed the boot kit of another version: %s/%s", path,
                       entry->d_name);
            else
                logmsg("cannot remove the boot kit of another version, %s/%s: "
                       "%s", path, entry->d_name, strerror(errno));
        }
        close(lock);
    }
    closedir(directory);
}
