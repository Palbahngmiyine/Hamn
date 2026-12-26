/*
 * Converting an image to disks (host/service/image.h), on the side of the Mac.
 *
 *   test_service_image [SEED]
 *
 * The Docker VM is played by this program itself: started under the name ssh,
 * it answers with the bytes and the exit status that the test wrote down, and
 * notes what it was asked. The streams come from the format in image.h, not
 * from the module. What the scripts do in a real Docker VM is not tested here,
 * but the order in which they start and stop the unit is, with stand-ins for
 * the tools of the VM that this program plays too.
 * The module is included, so that its system calls can be made to fail.
 */
#include <CommonCrypto/CommonDigest.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdarg.h>
#include <stdint.h>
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

#include "core/lifecycle.h"
#include "core/log.h"
#include "core/profile.h"
#include "core/state.h"
#include "service/control.h"
#include "service/image.h"
#include "service/prepare.h"
#include "util/fs.h"
#include "util/proc.h"

/* Before the nth call of the named system call from the module this process
 * stands still until FAKE_VM/go is there. FAKE_VM/stands says that it does. */
struct place { const char *call; int nth; };
static struct place stand_at;
static void stand(void);

/* The nth call of the named system call from the module fails with error. */
static struct fault { const char *name; int nth, error, fired; } fault;
static int step_fails(const char *name)
{
    if (stand_at.nth && strcmp(stand_at.call, name) == 0 && --stand_at.nth == 0)
        stand();
    if (!fault.name || strcmp(fault.name, name) != 0 || --fault.nth != 0)
        return 0;
    fault.fired = 1;
    errno = fault.error;
    return 1;
}

/* The volume cannot clone files. */
static int no_clone;

static enum vm_process_state probe_answer = VM_PROCESS_VERIFIED;
static enum vm_process_state fake_probe(const struct profile *p, int *pid)
{
    (void)p;
    *pid = 1;
    return probe_answer;
}

/* Bytes that the volume says it has left, once it is asked for the nth time;
 * no fault while nth is 0. */
static struct { int nth; uint64_t left; } room;
static int fake_fstatfs(int fd, struct statfs *volume)
{
    if (step_fails("fstatfs") || fstatfs(fd, volume) != 0)
        return -1;
    if (room.nth && --room.nth == 0)
        volume->f_bavail = room.left / volume->f_bsize;
    return 0;
}

#define vm_process_probe fake_probe
#define logmsg(...) ((void)0)
#define fsync(fd) (step_fails("fsync") ? -1 : fsync(fd))
#define fchmod(fd, mode) (step_fails("fchmod") ? -1 : fchmod(fd, mode))
#define fchmodat(d, n, m, f) (step_fails("fchmodat") ? -1 : fchmodat(d, n, m, f))
#define mkdirat(d, n, m) (step_fails("mkdirat") ? -1 : mkdirat(d, n, m))
#define ftruncate(fd, size) (step_fails("ftruncate") ? -1 : ftruncate(fd, size))
#define pwrite(fd, b, n, o) (step_fails("pwrite") ? -1 : pwrite(fd, b, n, o))
#define pread(fd, b, n, o) (step_fails("pread") ? -1 : pread(fd, b, n, o))
#define unlinkat(d, n, f) (step_fails("unlinkat") ? -1 : unlinkat(d, n, f))
#define fstatfs(fd, v) fake_fstatfs(fd, v)
#define openat(...) (step_fails("openat") ? -1 : openat(__VA_ARGS__))
#define renameatx_np(a, b, c, d, f) \
    (step_fails("renameatx_np") ? -1 : renameatx_np(a, b, c, d, f))
#define flock(fd, how) (step_fails("flock") ? -1 : flock(fd, how))
#define fclonefileat(s, d, n, f) \
    (step_fails("fclonefileat") ? -1 : no_clone ? (errno = EXDEV, -1) :       \
     fclonefileat(s, d, n, f))
#include "../../host/service/image.c"
#undef fsync
#undef fchmod
#undef fchmodat
#undef mkdirat
#undef ftruncate
#undef pwrite
#undef pread
#undef unlinkat
#undef fstatfs
#undef openat
#undef renameatx_np
#undef flock
#undef fclonefileat
#undef logmsg

static char root[PATH_MAX], cache[PATH_MAX], web[PATH_MAX];
static char error[512];
static const char *current = "";

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: %s: errno=%s; last reason: %s\n",     \
                    __FILE__, __LINE__, current, #condition, strerror(errno), \
                    error);                                                   \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

#define ID_A "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
#define ID_B "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
#define GIB (UINT64_C(1) << 30)
#define UNIT 65536u
#define BLOCKS 9
#define STREAM_MAX (16 + (BLOCKS + 1) * (8 + UNIT) + 8 + 32 + 64)

static uint32_t state;
static uint32_t next_random(void)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state;
}

/* ---- The Docker VM ---- */

/* The files with which the test and its ssh talk, in the directory
 * FAKE_VM. `stream` goes to stdout, `reason` to stderr; `exit` is
 * "<status of a conversion or a question> <status of a cleanup>", and an
 * existing `hang` keeps a conversion from ending. */
static void vm_path(char path[PATH_MAX], const char *name)
{
    snprintf(path, PATH_MAX, "%s/%s", getenv("FAKE_VM"), name);
}

static int play_ssh(int argc, char **argv)
{
    char path[PATH_MAX], line[4096];
    static char bytes[1 << 16];
    const char *words[16] = { 0 };
    int count = 0, status = 0, cleanup = 0;
    for (int i = 1; i < argc; i++)
        if (strcmp(argv[i], "-O") == 0)
            return 0; /* the master is alive */
    /* Let a shell take the command apart, as sshd's does. */
    const char *command = argv[argc - 1];
    size_t length = strlen(command) + 32, used = 0;
    char *split = malloc(length);
    snprintf(split, length, "printf '%%s\\0' %s", command);
    FILE *pipe = popen(split, "r");
    if (!pipe)
        return 99;
    size_t got = fread(bytes, 1, sizeof(bytes) - 1, pipe);
    if (pclose(pipe) != 0)
        return 99;
    while (used < got && count < 16) {
        words[count++] = bytes + used;
        used += strlen(bytes + used) + 1;
    }
    if (count < 4 || strcmp(words[0], "sudo") || strcmp(words[1], "/bin/bash") ||
        strcmp(words[2], "-c"))
        return 98;
    int convert = count == 13, inspect = count == 7;
    if (!convert && !inspect && count != 6)
        return 98;
    if (convert)
        snprintf(line, sizeof(line), "convert [%s] %s\n", words[9], words[10]);
    else if (inspect)
        snprintf(line, sizeof(line), "inspect %s\n", words[6]);
    else
        snprintf(line, sizeof(line), "clean\n");
    /* A conversion has a token of its own, and a cleanup the one of the
     * conversion before it. */
    if (!inspect) {
        char last[64] = "";
        vm_path(path, "token");
        int token = open(path, O_RDWR | O_CREAT, 0600);
        if (token < 0 || read(token, last, sizeof(last) - 1) < 0 ||
            strlen(words[5]) != 16 ||
            strspn(words[5], "0123456789abcdef") != 16 ||
            (strcmp(last, words[5]) == 0) == convert ||
            pwrite(token, words[5], 16, 0) != 16)
            return 93;
        close(token);
    }
    if (convert) {
        vm_path(path, "before");
        FILE *before = fopen(path, "w");
        if (!before || fputs(words[6], before) < 0 || fclose(before) != 0)
            return 92;
    }
    /* bash must be able to read each script. */
    for (int i = 3; i < (convert ? 9 : 4); i += 5) {
        pid_t child = fork();
        if (child == 0) {
            execl("/bin/bash", "bash", "-n", "-c", words[i], (char *)NULL);
            _exit(127);
        }
        int result;
        waitpid(child, &result, 0);
        if (result != 0)
            return 97;
    }
    vm_path(path, "log");
    int log = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (write(log, line, strlen(line)) < 0)
        return 96;
    close(log);
    vm_path(path, "exit");
    FILE *file = fopen(path, "r");
    if (!file || fscanf(file, "%d %d", &status, &cleanup) != 2)
        return 95;
    fclose(file);
    if (!convert && !inspect)
        return cleanup;
    vm_path(path, "reason");
    if ((file = fopen(path, "r"))) {
        while (fgets(line, sizeof(line), file))
            fputs(line, stderr);
        fclose(file);
    }
    /* What docker says about an image, when it is not the stream. */
    vm_path(path, "answer");
    if (!inspect || access(path, F_OK) != 0)
        vm_path(path, "stream");
    int stream = open(path, O_RDONLY);
    ssize_t n;
    /* In pieces of changing size, so that no boundary is a favourite. */
    for (size_t piece = 1; (n = read(stream, bytes, piece)) > 0;
         piece = piece * 7 % 32749 + 1)
        for (ssize_t done = 0, w; done < n; done += w)
            if ((w = write(1, bytes + done, (size_t)(n - done))) < 0)
                return 94;
    vm_path(path, "hang");
    if (access(path, F_OK) == 0) {
        vm_path(path, "hanging");
        close(open(path, O_WRONLY | O_CREAT, 0600));
        /* Ends with the file too: the client of a killed process has nobody
         * else to stop it. */
        vm_path(path, "hang");
        while (access(path, F_OK) == 0)
            nanosleep(&(struct timespec){ .tv_nsec = 20000000 }, NULL);
    }
    return status;
}

/* The tools of the VM that the scripts call to start and stop a conversion, in
 * the directory GUEST. `unit` exists while the unit is active, and holds its
 * process; `log` has a line for each stop and each start. The tool that GATE
 * names waits for the file `gate` to go and makes `at-gate` before. */
static void guest_path(char path[PATH_MAX], const char *name)
{
    snprintf(path, PATH_MAX, "%s/%s", getenv("GUEST"), name);
}

static void guest_wait_gone(const char *name)
{
    char path[PATH_MAX];
    guest_path(path, name);
    while (access(path, F_OK) == 0)
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
}

static void guest_log(const char *what, const char *of)
{
    char path[PATH_MAX], line[128];
    guest_path(path, "log");
    int length = snprintf(line, sizeof(line), "%s%s\n", what, of);
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    if (fd < 0 || write(fd, line, (size_t)length) != length)
        _exit(90);
    close(fd);
}

static int play_guest_tool(const char *tool, int argc, char **argv)
{
    char unit[PATH_MAX], path[PATH_MAX];
    const char *gate = getenv("GATE");
    alarm(60);
    guest_path(unit, "unit");
    if (gate && strcmp(gate, tool) == 0) {
        guest_path(path, "at-gate");
        close(open(path, O_WRONLY | O_CREAT, 0600));
        guest_wait_gone("gate");
    }
    if (strcmp(tool, "docker") == 0) {
        /* `containers`, if there is one, is what `docker ps` prints. */
        if (strcmp(argv[1], "rm") == 0)
            guest_log("rm ", argv[argc - 1]);
        guest_path(path, "containers");
        int list = strcmp(argv[1], "ps") == 0 ? open(path, O_RDONLY) : -1;
        char text[1024];
        ssize_t length = list < 0 ? 0 : read(list, text, sizeof(text));
        return length < 0 || write(1, text, (size_t)length) != length;
    }
    if (strcmp(tool, "flock") == 0) {
        /* --timeout 0.1 9 */
        for (int i = 0; i < 20; i++) {
            if (flock(atoi(argv[argc - 1]), LOCK_EX | LOCK_NB) == 0)
                return 0;
            nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
        }
        return 1;
    }
    if (strcmp(tool, "systemctl") == 0) {
        int active = access(unit, F_OK) == 0, pid = 0;
        if (strcmp(argv[1], "is-active") == 0)
            return active ? 0 : 3;
        if (strcmp(argv[1], "stop") != 0)
            return 0;
        guest_log("stop", "");
        FILE *file = fopen(unit, "r");
        if (!file)
            return 5;
        if (fscanf(file, "%d", &pid) == 1)
            kill(pid, SIGTERM);
        fclose(file);
        guest_wait_gone("unit");
        return 0;
    }
    /* systemd-run --wait; the last argument stands for the work. */
    sigset_t term, pending;
    sigemptyset(&term);
    sigaddset(&term, SIGTERM);
    sigprocmask(SIG_BLOCK, &term, NULL);
    if (access(unit, F_OK) == 0)
        return 1;
    guest_path(path, "unit.new");
    FILE *file = fopen(path, "w");
    if (!file || fprintf(file, "%d", getpid()) < 0 || fclose(file) != 0)
        return 91;
    guest_log("run ", argv[argc - 1]);
    if (rename(path, unit) != 0)
        return 92;
    /* The file also goes when the test failed and removed everything. */
    do {
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
        sigpending(&pending);
    } while (!sigismember(&pending, SIGTERM) && access(unit, F_OK) == 0);
    unlink(unit);
    return 143;
}

static void vm_put(const char *name, const void *data, size_t size)
{
    char path[PATH_MAX];
    vm_path(path, name);
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0 && write(fd, data, size) == (ssize_t)size && close(fd) == 0);
}

static void vm_drop(const char *name)
{
    char path[PATH_MAX];
    vm_path(path, name);
    REQUIRE(fs_unlink_if_exists(path) == 0);
}

/* What the VM is to do next; forgets what it was asked. */
static void vm_script(const void *stream, size_t size, const char *reason,
                      int status, int cleanup)
{
    char text[32];
    int length = snprintf(text, sizeof(text), "%d %d", status, cleanup);
    vm_put("stream", stream, size);
    vm_put("reason", reason, strlen(reason));
    vm_put("exit", text, (size_t)length);
    vm_drop("log");
}

static const char *vm_read(const char *name)
{
    static char text[4096];
    char path[PATH_MAX];
    vm_path(path, name);
    int fd = open(path, O_RDONLY);
    ssize_t n = fd < 0 ? 0 : read(fd, text, sizeof(text) - 1);
    if (fd >= 0)
        close(fd);
    REQUIRE(n >= 0);
    text[n] = '\0';
    return text;
}

static const char *vm_log(void)
{
    return vm_read("log");
}

/* ---- Disks and their streams ---- */

struct disk {
    uint64_t offsets[BLOCKS];
    unsigned char blocks[BLOCKS][UNIT];
};

static struct disk plain;
static unsigned char stream[STREAM_MAX];
static size_t stream_size;

static void add_number(uint64_t value)
{
    for (int shift = 56; shift >= 0; shift -= 8)
        stream[stream_size++] = (unsigned char)(value >> shift);
}

static void add_digest(void)
{
    CC_SHA256(stream, (CC_LONG)stream_size, stream + stream_size);
    stream_size += 32;
}

static void begin_stream(uint64_t size)
{
    memcpy(stream, "hamndsk1", 8);
    stream_size = 8;
    add_number(size);
}

static void add_block(uint64_t offset, const unsigned char *block)
{
    add_number(offset);
    memcpy(stream + stream_size, block, UNIT);
    stream_size += UNIT;
}

/* A disk of 1 GiB with data in its first, its last and some other blocks,
 * two of them neighbours; some hold a single byte that is not zero. */
static void make_disk(void)
{
    uint64_t at = 0;
    memset(&plain, 0, sizeof(plain));
    for (int i = 0; i < BLOCKS; i++) {
        plain.offsets[i] = i == BLOCKS - 1 ? GIB - UNIT : at;
        at += i == 2 ? UNIT : UNIT * (UINT64_C(1) + next_random() % 1500);
        if (next_random() % 3 == 0)
            plain.blocks[i][next_random() % UNIT] = 1;
        else
            for (unsigned j = 0; j < UNIT; j++)
                plain.blocks[i][j] = (unsigned char)(next_random() | (j == 0));
    }
    begin_stream(GIB);
    for (int i = 0; i < BLOCKS; i++)
        add_block(plain.offsets[i], plain.blocks[i]);
    add_number(UINT64_MAX);
    add_digest();
}

/* Reads the whole file: every byte is the disk's, holes included. */
static int file_is_disk(const char *path)
{
    static unsigned char data[UNIT];
    static const unsigned char zeros[UNIT];
    struct stat st;
    int fd = open(path, O_RDONLY | O_NOFOLLOW), next = 0, same = 1;
    if (fd < 0 || fstat(fd, &st) != 0 || (uint64_t)st.st_size != GIB)
        return 0;
    for (uint64_t at = 0; same && at < GIB; at += UNIT) {
        REQUIRE(read(fd, data, UNIT) == UNIT);
        int filled = next < BLOCKS && plain.offsets[next] == at;
        same = memcmp(data, filled ? plain.blocks[next] : zeros, UNIT) == 0;
        next += filled;
    }
    close(fd);
    return same;
}

static mode_t mode_of(const char *path)
{
    struct stat st;
    REQUIRE(lstat(path, &st) == 0 && st.st_nlink >= 1);
    return st.st_mode & 07777;
}

static int exists(const char *path)
{
    struct stat st;
    return lstat(path, &st) == 0;
}

static int remove_tree(const char *path)
{
    char *argv[] = { "rm", "-rf", (char *)(uintptr_t)path, NULL };
    pid_t pid;
    int status;
    return posix_spawnp(&pid, "rm", NULL, NULL, argv, environ) == 0 &&
           waitpid(pid, &status, 0) == pid && status == 0 ? 0 : -1;
}

static pid_t main_process;
static void remove_root(void)
{
    if (getpid() == main_process && root[0])
        remove_tree(root);
}

/* Entries of directory whose names begin with prefix. */
static int count_entries(const char *directory, const char *prefix)
{
    DIR *entries = opendir(directory);
    REQUIRE(entries);
    int count = 0;
    struct dirent *entry;
    while ((entry = readdir(entries)))
        count += strncmp(entry->d_name, prefix, strlen(prefix)) == 0;
    closedir(entries);
    return count;
}

static const char *bundle(const char *id, unsigned gib, const char *file)
{
    static char paths[4][PATH_MAX];
    static int turn;
    char *path = paths[turn++ % 4];
    snprintf(path, PATH_MAX, "%s/service-root-%s-%u%s%s", cache, id + 7, gib,
             *file ? "/" : "", file);
    return path;
}

static const struct service_list no_list;
static char *words_of_image[] = { "/bin/run", "--flag" };
static char *env_of_image[] = { "TOKEN=se\"cret\n", "EMPTY=" };
static char *volumes_of_image[] = { "/data" };
static const struct service_image fixture = {
    .id = ID_A,
    .entrypoint = { words_of_image, 1 },
    .command = { words_of_image + 1, 1 },
    .env = { env_of_image, 2 },
    .volumes = { volumes_of_image, 1 },
    .user = "app:app", .workdir = "/work", .stop_signal = "SIGQUIT",
};

static uint64_t soon(void) { return service_image_deadline(60); }

static enum service_image_status convert(const struct service_image *image)
{
    return service_image_convert("docker", image, 1, soon(), error, sizeof(error));
}

/* Changes one byte of the converted image. */
static void damage_disk(void)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s", bundle(ID_A, 1, "disk.raw"));
    REQUIRE(chmod(path, 0600) == 0);
    int fd = open(path, O_RDWR);
    REQUIRE(fd >= 0 && pwrite(fd, "\1", 1, GIB / 2 + 5) == 1 && close(fd) == 0);
}

/* Whether that byte is still there; reading the whole disk takes long. */
static int disk_is_damaged(void)
{
    char byte = 0;
    int fd = open(bundle(ID_A, 1, "disk.raw"), O_RDONLY);
    REQUIRE(fd >= 0 && pread(fd, &byte, 1, GIB / 2 + 5) == 1 && close(fd) == 0);
    return byte != 0;
}

static int loads(void)
{
    struct service_image image;
    enum service_image_status status =
        service_image_load(ID_A, 1, &image, error, sizeof(error));
    int same = status == SERVICE_IMAGE_OK && image.entrypoint.count == 1 &&
               strcmp(image.user, "app:app") == 0;
    service_image_free(&image);
    return same;
}

static void clear_cache(void)
{
    REQUIRE(service_image_sweep(NULL, 0, soon(), error, sizeof(error)) == 0);
    REQUIRE(count_entries(cache, "service-root-") == 0);
}

/* ---- Tests ---- */

static void test_conversion(void)
{
    struct service_image image;
    char name[SERVICE_IMAGE_ROOT_NAME_CAP], other[sizeof(name)], path[PATH_MAX];
    struct stat st;
    vm_script(stream, stream_size, "tar: a warning\n", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK && !error[0]);
    REQUIRE(strcmp(vm_log(), "convert [" ID_A "] 1\n") == 0);
    REQUIRE(file_is_disk(bundle(ID_A, 1, "disk.raw")));
    REQUIRE(stat(bundle(ID_A, 1, "disk.raw"), &st) == 0);
    REQUIRE((uint64_t)st.st_blocks * 512 < GIB / 4);
    REQUIRE(mode_of(bundle(ID_A, 1, "")) == 0700);
    REQUIRE(mode_of(bundle(ID_A, 1, "disk.raw")) == 0400);
    REQUIRE(mode_of(bundle(ID_A, 1, "image.json")) == 0400);

    /* Again, with the Docker VM off: nothing asks it. */
    vm_drop("log");
    probe_answer = VM_PROCESS_STALE;
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    REQUIRE(service_image_load(ID_A, 1, &image, error, sizeof(error)) == 0);
    REQUIRE(strcmp(image.id, ID_A) == 0 && strcmp(image.user, "app:app") == 0);
    REQUIRE(strcmp(image.workdir, "/work") == 0);
    REQUIRE(strcmp(image.stop_signal, "SIGQUIT") == 0);
    REQUIRE(image.entrypoint.count == 1 && image.command.count == 1);
    REQUIRE(image.env.count == 2 &&
            strcmp(image.env.items[0], "TOKEN=se\"cret\n") == 0);
    REQUIRE(image.volumes.count == 1 &&
            strcmp(image.volumes.items[0], "/data") == 0);
    service_image_free(&image);
    REQUIRE(service_image_load(ID_A, 2, &image, error, sizeof(error)) ==
            SERVICE_IMAGE_MISSING);
    REQUIRE(service_image_load(ID_B, 1, &image, error, sizeof(error)) ==
            SERVICE_IMAGE_MISSING);

    /* Two root disks, also where the volume cannot clone. */
    REQUIRE(service_image_root_disk(ID_A, 1, web, soon(), name, error,
                                    sizeof(error)) == SERVICE_IMAGE_OK);
    fault = (struct fault){ "fclonefileat", 1, EXDEV, 0 };
    REQUIRE(service_image_root_disk(ID_A, 1, web, soon(), other, error,
                                    sizeof(error)) == SERVICE_IMAGE_OK);
    REQUIRE(fault.fired && strcmp(name, other) != 0);
    for (int i = 0; i < 2; i++) {
        snprintf(path, sizeof(path), "%s/%s", web, i ? other : name);
        REQUIRE(file_is_disk(path) && mode_of(path) == 0600);
    }
    /* What the service wrote goes to the copy, and not to the cache. */
    int fd = open(path, O_RDWR);
    REQUIRE(fd >= 0 && pwrite(fd, "written", 7, GIB / 2) == 7 && close(fd) == 0);
    REQUIRE(service_image_root_copy(web, other, soon(), name, error,
                                    sizeof(error)) == SERVICE_IMAGE_OK);
    char text[8] = "";
    snprintf(path, sizeof(path), "%s/%s", web, name);
    fd = open(path, O_RDONLY);
    REQUIRE(fd >= 0 && pread(fd, text, 7, GIB / 2) == 7 && close(fd) == 0);
    REQUIRE(strcmp(text, "written") == 0 && mode_of(path) == 0600);
    REQUIRE(file_is_disk(bundle(ID_A, 1, "disk.raw")));
    REQUIRE(service_image_root_copy(web, "../docker/config.yaml", soon(), name,
                                    error, sizeof(error)) == SERVICE_IMAGE_FAILED);
    int disks = count_entries(web, "root-");
    REQUIRE(service_image_root_copy(web, other, service_image_deadline(0), name,
                                    error, sizeof(error)) ==
            SERVICE_IMAGE_TIMEOUT);
    REQUIRE(!name[0] && count_entries(web, "root-") == disks);
    REQUIRE(strcmp(vm_log(), "") == 0);

    /* One changed bit is found; the image is then converted again. */
    damage_disk();
    REQUIRE(service_image_root_disk(ID_A, 1, web, soon(), name, error,
                                    sizeof(error)) == SERVICE_IMAGE_MISSING);
    REQUIRE(!name[0] && convert(&fixture) == SERVICE_IMAGE_DOCKER_OFF);
    probe_answer = VM_PROCESS_VERIFIED;
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK &&
            file_is_disk(bundle(ID_A, 1, "disk.raw")));
    clear_cache();
}

struct call_expectation {
    enum service_image_status status;
    const char *reason; /* part of it */
};

/* The conversion fails, leaves nothing here and has the VM cleaned. */
/* A metadata file that is not exactly this image's is not believed, and the
 * image is converted again. */
static void test_damaged_metadata(void)
{
    static char big[2 << 20];
    static const struct { const char *from, *to; } changes[] = {
        { "{", "[" }, { "aaaa", "aaab" }, { "\"rootGiB\":\t1", "\"rootGiB\":\t2" },
        { "\"schemaVersion\":\t1", "\"schemaVersion\":\t2" },
        { "\"digest\":\t\"", "\"digest\":\t\"x" }, { "app:app", "app\\u0000" },
        { "\"config\"", "\"Config\"" }, { "[\"/bin/run\"]", "\"/bin/run\"  " },
    };
    const size_t count = sizeof(changes) / sizeof(changes[0]);
    char path[PATH_MAX], text[4096] = "", before[4096];
    struct service_image image;
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    snprintf(path, sizeof(path), "%s", bundle(ID_A, 1, "image.json"));
    int fd = open(path, O_RDONLY);
    ssize_t size = read(fd, before, sizeof(before) - 1);
    REQUIRE(fd >= 0 && size > 0 && close(fd) == 0);
    memset(big, ' ', sizeof(big));
    for (size_t i = 0; i < count + 3; i++) {
        const char *data = text;
        size_t length;
        memcpy(text, before, (size_t)size + 1);
        text[size] = '\0';
        if (i < count) {
            current = changes[i].from;
            char *at = strstr(text, current);
            REQUIRE(at);
            char tail[4096];
            snprintf(tail, sizeof(tail), "%s", at + strlen(current));
            snprintf(at, sizeof(text) - (size_t)(at - text), "%s%s",
                     changes[i].to, tail);
            length = strlen(text);
        } else {
            current = "empty, cut or too large";
            length = i == count ? 0 : i == count + 1 ? (size_t)size / 2 : sizeof(big);
            data = i == count + 2 ? big : text;
        }
        REQUIRE(chmod(path, 0600) == 0);
        fd = open(path, O_WRONLY | O_TRUNC);
        REQUIRE(fd >= 0 && write(fd, data, length) == (ssize_t)length);
        REQUIRE(close(fd) == 0);
        REQUIRE(service_image_load(ID_A, 1, &image, error, sizeof(error)) !=
                SERVICE_IMAGE_OK);
        REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
        REQUIRE(service_image_load(ID_A, 1, &image, error, sizeof(error)) ==
                SERVICE_IMAGE_OK);
        service_image_free(&image);
    }
    current = "";
    clear_cache();
}

/* A damaged user in the metadata would run the service as another one. The
 * digest of the disk does not show it, but what Docker says does. */
static void test_metadata_of_another_user(void)
{
    char path[PATH_MAX], text[4096] = "";
    struct service_image image;
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    snprintf(path, sizeof(path), "%s", bundle(ID_A, 1, "image.json"));
    REQUIRE(chmod(path, 0600) == 0);
    int fd = open(path, O_RDWR);
    REQUIRE(fd >= 0 && read(fd, text, sizeof(text) - 1) > 0);
    char *user = strstr(text, "app:app");
    REQUIRE(user && pwrite(fd, "0000000", 7, user - text) == 7 &&
            close(fd) == 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    REQUIRE(service_image_load(ID_A, 1, &image, error, sizeof(error)) ==
            SERVICE_IMAGE_OK && strcmp(image.user, "app:app") == 0);
    service_image_free(&image);
    clear_cache();
}

static void expect_refusal(const char *what, const struct call_expectation *e)
{
    current = what;
    REQUIRE(convert(&fixture) == e->status && strstr(error, e->reason));
    REQUIRE(count_entries(cache, "service-root-") == 0);
    REQUIRE(strcmp(vm_log(), "convert [" ID_A "] 1\nclean\n") == 0);
    current = "";
}

static void test_streams(void)
{
    static unsigned char good[STREAM_MAX];
    static const unsigned char zeros[UNIT];
    static const struct call_expectation malformed = {
        SERVICE_IMAGE_FAILED, "malformed" };
    const size_t good_size = stream_size;
    memcpy(good, stream, good_size);
#define REFUSED(what)                                                         \
    do {                                                                      \
        vm_script(stream, stream_size, "", 0, 0);                             \
        expect_refusal(what, &malformed);                                     \
    } while (0)

    /* Cut in and after each part, up to one byte before the end. */
    const size_t cuts[] = { 0, 7, 8, 15, 16, 20, 24, 25, 24 + UNIT - 1, 24 + UNIT,
                            good_size - 40, good_size - 32, good_size - 1 };
    for (size_t i = 0; i < sizeof(cuts) / sizeof(cuts[0]); i++) {
        stream_size = cuts[i];
        REFUSED("cut");
    }
    stream_size = good_size;
    stream[stream_size++] = 0;
    REFUSED("a byte after the digest");
    memcpy(stream + good_size, good, 16);
    stream_size = good_size + 16;
    REFUSED("a second stream");

#define ONE_BLOCK(what, size, offset, block)                                  \
    do {                                                                      \
        begin_stream(size);                                                   \
        add_block(offset, block);                                             \
        add_number(UINT64_MAX);                                               \
        add_digest();                                                         \
        REFUSED(what);                                                        \
    } while (0)
    ONE_BLOCK("another size", 2 * GIB, 0, plain.blocks[0]);
    ONE_BLOCK("an offset inside a block", GIB, 4096, plain.blocks[0]);
    ONE_BLOCK("the first offset after the disk", GIB, GIB, plain.blocks[0]);
    ONE_BLOCK("the last offset below the end mark", GIB,
              UINT64_MAX - UINT64_MAX % UNIT, plain.blocks[0]);
    ONE_BLOCK("a block of zeros", GIB, 0, zeros);
    begin_stream(GIB);
    stream[0] ^= 1;
    add_number(UINT64_MAX);
    add_digest();
    REFUSED("another format");
    for (int back = 0; back < 2; back++) {
        begin_stream(GIB);
        add_block(5 * UNIT, plain.blocks[0]);
        add_block(back ? 4 * UNIT : 5 * UNIT, plain.blocks[1]);
        add_number(UINT64_MAX);
        add_digest();
        REFUSED(back ? "a smaller offset" : "the same offset twice");
    }
    /* Any single changed bit. */
    for (int i = 0; i < 40; i++) {
        size_t at = i % 2 ? next_random() % good_size
                          : 16 + (next_random() % BLOCKS) * (8 + UNIT) +
                                next_random() % 8;
        memcpy(stream, good, good_size);
        stream_size = good_size;
        stream[at] ^= (unsigned char)(1u << next_random() % 8);
        REFUSED("a changed bit");
    }
    memcpy(stream, good, good_size);
    stream_size = good_size;

    /* A whole stream does not count when the work ended badly. */
    static const struct {
        int status;
        const char *reason;
        struct call_expectation expected;
    } ends[] = {
        { 40, "x\ntoo many files\n",
          { SERVICE_IMAGE_TOO_LARGE, "1 GiB (too many files); raise rootGiB" } },
        { 41, "its disk is full\n",
          { SERVICE_IMAGE_GUEST_SPACE, "docker has too little free disk space" } },
        { 1, "Error response from daemon: No such image: x\n",
          { SERVICE_IMAGE_MISSING, "does not have the image" } },
        { 1, "", { SERVICE_IMAGE_FAILED, "no reason was given" } },
        { 7, "an \x1b[31mescape\n",
          { SERVICE_IMAGE_FAILED, "an ?[31mescape" } },
        { 255, "Connection closed\n",
          { SERVICE_IMAGE_DOCKER_OFF, "lost the connection" } },
    };
    for (size_t i = 0; i < sizeof(ends) / sizeof(ends[0]); i++) {
        vm_script(stream, stream_size, ends[i].reason, ends[i].status, 0);
        expect_refusal("a failed end", &ends[i].expected);
    }
    /* The last line survives any amount before it. */
    static char noise[100000];
    memset(noise, 'n', sizeof(noise));
    memcpy(noise + sizeof(noise) - 11, "\nthe reason", 11);
    noise[sizeof(noise) - 1] = '\0';
    vm_script(stream, 0, noise, 1, 0);
    expect_refusal("much output", &(struct call_expectation){
        SERVICE_IMAGE_FAILED, "the reaso" });
    /* A cleanup that fails too is said, and does not hide the first reason. */
    vm_script(stream, 0, "broken\n", 1, 3);
    expect_refusal("a failed cleanup", &(struct call_expectation){
        SERVICE_IMAGE_FAILED,
        "broken; temporary files may remain in the Docker VM" });
}

static pid_t start_conversion(void)
{
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        proc_cancel_install();
        enum service_image_status status = convert(&fixture);
        _exit(status == SERVICE_IMAGE_CANCELLED && strcmp(error, "cancelled") != 0
              ? 99 : (int)status);
    }
    return child;
}

static void wait_for(const char *name)
{
    char path[PATH_MAX];
    vm_path(path, name);
    uint64_t deadline = soon();
    while (!exists(path)) {
        REQUIRE(service_image_deadline(0) < deadline);
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
    }
}

static int exit_of(pid_t child)
{
    int status;
    while (waitpid(child, &status, 0) < 0)
        REQUIRE(errno == EINTR);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -WTERMSIG(status);
}

static void test_interruptions(void)
{
    /* The VM sent a part and then nothing more. */
    size_t part = 24 + UNIT + 100;
    vm_put("hang", "", 0);
    vm_script(stream, part, "", 0, 0);
    current = "deadline";
    uint64_t started = service_image_deadline(0);
    REQUIRE(service_image_convert("docker", &fixture, 1, started + 1500, error,
                                  sizeof(error)) == SERVICE_IMAGE_TIMEOUT);
    REQUIRE(service_image_deadline(0) >= started + 1500);
    REQUIRE(count_entries(cache, "service-root-") == 0);
    REQUIRE(strcmp(vm_log(), "convert [" ID_A "] 1\nclean\n") == 0);
    REQUIRE(service_image_convert("docker", &fixture, 1, started, error,
                                  sizeof(error)) == SERVICE_IMAGE_TIMEOUT);

    current = "cancellation";
    vm_drop("hanging");
    vm_script(stream, part, "", 0, 0);
    pid_t child = start_conversion();
    wait_for("hanging");
    REQUIRE(kill(child, SIGTERM) == 0 &&
            exit_of(child) == SERVICE_IMAGE_CANCELLED);
    REQUIRE(count_entries(cache, "service-root-") == 0);
    REQUIRE(strcmp(vm_log(), "convert [" ID_A "] 1\nclean\n") == 0);

    /* A killed process leaves its stage and its SSH client, which must not
     * hold the lock. The next conversion, of any image, removes the stage. */
    current = "kill";
    vm_drop("hanging");
    vm_script(stream, part, "", 0, 0);
    child = start_conversion();
    wait_for("hanging");
    REQUIRE(kill(child, SIGKILL) == 0 && exit_of(child) == -SIGKILL);
    REQUIRE(count_entries(cache, "service-root-") == 1);
    vm_drop("hang");
    vm_script(stream, stream_size, "", 0, 0);
    struct service_image other = fixture;
    memcpy(other.id, ID_B, sizeof(other.id));
    /* The VM is told which conversion nothing has ended, once. */
    char killed[17];
    snprintf(killed, sizeof(killed), "%s", vm_read("token"));
    REQUIRE(convert(&other) == SERVICE_IMAGE_OK);
    REQUIRE(killed[0] && strcmp(vm_read("before"), killed) == 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK &&
            strcmp(vm_read("before"), "") == 0);
    clear_cache();
    REQUIRE(convert(&other) == SERVICE_IMAGE_OK);
    REQUIRE(count_entries(cache, "service-root-") == 1);
    REQUIRE(file_is_disk(bundle(ID_B, 1, "disk.raw")));
    clear_cache();
    current = "";
}

/* A damaged disk does not take from a service what its image says about
 * running it: that is there until a new conversion is complete. */
static void test_failed_repairs(void)
{
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    damage_disk();
#define STILL_LOADS(entries)                                                  \
    REQUIRE(loads() && count_entries(cache, "service-root-") == (entries) &&  \
            disk_is_damaged())
    current = "repair with the Docker VM off";
    probe_answer = VM_PROCESS_STALE;
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_DOCKER_OFF);
    probe_answer = VM_PROCESS_VERIFIED;
    STILL_LOADS(1);
    current = "repair without the image";
    vm_script(stream, 0, "No such image: x\n", 1, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_MISSING);
    STILL_LOADS(1);
    current = "repair with a cut stream";
    vm_script(stream, stream_size - 1, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_FAILED);
    STILL_LOADS(1);
    for (int kind = 0; kind < 3; kind++) {
        current = kind == 0 ? "repair, deadline" :
                  kind == 1 ? "repair, cancellation" : "repair, kill";
        vm_put("hang", "", 0);
        vm_drop("hanging");
        vm_script(stream, 24 + UNIT + 100, "", 0, 0);
        if (kind == 0) {
            REQUIRE(service_image_convert("docker", &fixture, 1,
                                          service_image_deadline(0) + 1500, error,
                                          sizeof(error)) == SERVICE_IMAGE_TIMEOUT);
        } else {
            pid_t child = start_conversion();
            wait_for("hanging");
            REQUIRE(kill(child, kind == 1 ? SIGTERM : SIGKILL) == 0);
            REQUIRE(exit_of(child) ==
                    (kind == 1 ? (int)SERVICE_IMAGE_CANCELLED : -SIGKILL));
        }
        STILL_LOADS(kind == 2 ? 2 : 1);
        vm_drop("hang");
    }
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK && loads());
    REQUIRE(file_is_disk(bundle(ID_A, 1, "disk.raw")));
    REQUIRE(count_entries(cache, "service-root-") == 1);
#undef STILL_LOADS
    clear_cache();
    current = "";
}

/* A script of the module with the paths of this test instead of the VM's. */
static char *guest_script(const char *script)
{
    static const struct { const char *from, *to; } paths[] = {
        { "PATH=/usr/sbin:", "PATH=$GUEST/bin:" },
        { "marks=/run/hamn-service-image", "marks=$GUEST/marks" },
        { "dir=/var/lib/hamn/service-image", "dir=$GUEST/work" },
        { " --one-file-system", "" }, /* macOS has no such option */
    };
    char *text = strdup(script);
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        char *at = strstr(text, paths[i].from), *changed = NULL;
        REQUIRE(at);
        REQUIRE(asprintf(&changed, "%.*s%s%s", (int)(at - text), text,
                         paths[i].to, at + strlen(paths[i].from)) > 0);
        free(text);
        text = changed;
    }
    return text;
}

/* Runs script_clean, or with work script_start, for a token; before is that of
 * a conversion whose hamn was killed. */
static pid_t guest_start_after(const char *before, const char *token,
                               const char *work, const char *gate)
{
    char *script = guest_script(work ? script_start : script_clean);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        if (gate)
            setenv("GATE", gate, 1);
        execl("/bin/bash", "bash", "-c", script, "hamn", token,
              work ? before : NULL, "60", "exit", work, (char *)NULL);
        _exit(127);
    }
    free(script);
    return child;
}

static pid_t guest_start(const char *token, const char *work, const char *gate)
{
    return guest_start_after("", token, work, gate);
}

static int guest_has(const char *name)
{
    char path[PATH_MAX];
    guest_path(path, name);
    return exists(path);
}

static void guest_wait_for(const char *name)
{
    for (uint64_t deadline = soon(); !guest_has(name);) {
        REQUIRE(service_image_deadline(0) < deadline);
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
    }
}

static void guest_file(const char *name, int there)
{
    char path[PATH_MAX];
    guest_path(path, name);
    if (there)
        close(open(path, O_WRONLY | O_CREAT, 0600));
    else
        REQUIRE(fs_unlink_if_exists(path) == 0);
}

/* How often the log says what. */
static int guest_logged(const char *what)
{
    static char text[4096];
    char path[PATH_MAX];
    guest_path(path, "log");
    int fd = open(path, O_RDONLY);
    ssize_t n = fd < 0 ? 0 : read(fd, text, sizeof(text) - 1);
    if (fd >= 0)
        close(fd);
    REQUIRE(n >= 0);
    text[n] = '\0';
    int count = 0;
    for (const char *at = text; (at = strstr(at, what)); at++)
        count++;
    return count;
}

/* When script_clean has returned, no unit of its conversion is there and none
 * comes, wherever the script_start of that conversion was. */
static void test_scripts(void)
{
    static const char *const gates[] = {
        NULL,          /* the unit is active */
        "docker",      /* still removing what an earlier one left */
        "systemd-run", /* past its last look at the marks */
    };
    char path[PATH_MAX];
    for (size_t i = 0; i < 3; i++) {
        current = gates[i] ? gates[i] : "active";
        guest_file("log", 0);
        guest_file("at-gate", 0);
        guest_file("gate", gates[i] != NULL);
        pid_t start = guest_start("a", "work-a", gates[i]);
        guest_wait_for(gates[i] ? "at-gate" : "unit");
        pid_t clean = guest_start("a", NULL, NULL);
        /* Two are script_start's own. */
        for (uint64_t deadline = soon(); guest_logged("stop\n") < 3;) {
            REQUIRE(service_image_deadline(0) < deadline);
            nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
        }
        guest_file("gate", 0);
        REQUIRE(exit_of(clean) == 0 && !guest_has("unit"));
        REQUIRE(exit_of(start) != 0 && !guest_has("unit"));
        REQUIRE(guest_logged("run ") == (i != 1));
        REQUIRE(guest_has("marks/a") == (i != 1));
        guest_file("marks/a", 0);
    }

    /* One that begins only after its cleanup leaves the next one alone. */
    current = "late";
    REQUIRE(exit_of(guest_start("a", NULL, NULL)) == 0);
    pid_t next = guest_start("b", "work-b", NULL);
    guest_wait_for("unit");
    guest_file("log", 0);
    REQUIRE(exit_of(guest_start("a", "work-a", NULL)) != 0);
    REQUIRE(!guest_logged("stop\n") && !guest_logged("run "));
    REQUIRE(guest_has("unit") && !guest_has("marks/a"));
    /* Without a cleanup, since hamn was killed, the next one ends it. */
    current = "left by a killed hamn";
    pid_t last = guest_start("c", "work-c", NULL);
    REQUIRE(exit_of(next) == 143);
    guest_wait_for("unit");
    REQUIRE(guest_logged("run work-c\n") == 1);
    REQUIRE(exit_of(guest_start("c", NULL, NULL)) == 0 && !guest_has("unit"));
    REQUIRE(exit_of(last) == 143);
    /* Nor does one of a killed hamn that comes late end the next one. */
    current = "late, of a killed hamn";
    next = guest_start_after("d", "e", "work-e", NULL);
    guest_wait_for("unit");
    guest_file("log", 0);
    REQUIRE(exit_of(guest_start("d", "work-d", NULL)) != 0);
    REQUIRE(!guest_logged("stop\n") && !guest_logged("run "));
    REQUIRE(guest_has("unit") && !guest_has("marks/d"));
    REQUIRE(exit_of(guest_start("e", NULL, NULL)) == 0 && !guest_has("unit"));
    REQUIRE(exit_of(next) == 143);
    /* Nor does the cleanup of one. */
    current = "late cleanup, of a killed hamn";
    next = guest_start_after("f", "g", "work-g", NULL);
    guest_wait_for("unit");
    guest_file("log", 0);
    REQUIRE(exit_of(guest_start("f", NULL, NULL)) == 0);
    REQUIRE(!guest_logged("stop\n") && guest_has("unit"));
    REQUIRE(exit_of(guest_start("g", NULL, NULL)) == 0 && !guest_has("unit"));
    REQUIRE(exit_of(next) == 143);
    guest_path(path, "work");
    REQUIRE(!exists(path));
    current = "";
}

/* A cleanup removes the container of a conversion, and none of the user, also
 * when it has the label. */
static void test_containers_of_the_user(void)
{
#define LEFT "1ef7000000000000000000000000000000000000000000000000000000000000"
    static const char containers[] =
        "user-1 db dev\n"
        "user-2 db \n"
        "user-3 db 0123456789abcdef\n"
        "user-4 hamn-service-image- \n"
        "user-5 hamn-service-image-0123456789abcdee 0123456789abcdef\n"
        "user-6 hamn-service-image-x x\n"
        LEFT " hamn-service-image-0123456789abcdef 0123456789abcdef\n"
        /* One label with a line of its own that names a container. */
        "user-7 cache x\n"
        "db hamn-service-image-0123456789abcdef 0123456789abcdef\n"
        "user-8 db,web/db 0123456789abcdef";
    char path[PATH_MAX];
    guest_path(path, "containers");
    int fd = open(path, O_WRONLY | O_CREAT, 0600);
    REQUIRE(fd >= 0 && write(fd, containers, sizeof(containers) - 1) > 0 &&
            close(fd) == 0);
    guest_file("log", 0);
    REQUIRE(exit_of(guest_start("a", NULL, NULL)) == 0);
    REQUIRE(guest_logged("rm " LEFT "\n") == 1 && guest_logged("rm ") == 1);
#undef LEFT
    guest_file("containers", 0);
    guest_file("marks/a", 0);
}

/* Hamn leaves 1 GiB free on the Mac: less at any of its checks ends the work
 * with the reason and without a file. */
static void test_full_volume(void)
{
    char name[SERVICE_IMAGE_ROOT_NAME_CAP];
    int checks = 0;
    for (int kind = 0; kind < 3; kind++) {
        current = kind == 0 ? "conversion" : kind == 1 ? "data disk" :
                  "root disk that cannot be cloned";
        for (int nth = 1;; nth++) {
            vm_script(stream, stream_size, "", 0, 0);
            if (kind == 2)
                REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
            if (kind == 2)
                fault = (struct fault){ "fclonefileat", 1, ENOTSUP, 0 };
            int disks = count_entries(web, "root-");
            room.nth = nth;
            room.left = GIB - 1;
            enum service_image_status status =
                kind == 0 ? convert(&fixture) :
                kind == 1 ? service_image_data_disk("docker", web, 1, soon(), error,
                                                    sizeof(error)) :
                            service_image_root_disk(ID_A, 1, web, soon(), name,
                                                    error, sizeof(error));
            int reached = room.nth == 0;
            room.nth = 0;
            if (!reached) {
                REQUIRE(status == SERVICE_IMAGE_OK);
                printf("%s: %d checks of the free space\n", current, nth - 1);
                break;
            }
            checks++;
            REQUIRE(status == SERVICE_IMAGE_HOST_SPACE && strstr(error, "space"));
            REQUIRE(kind != 0 || count_entries(cache, "service-root-") == 0);
            REQUIRE(kind != 1 || count_entries(web, "data.img") == 0);
            REQUIRE(kind != 2 ||
                    (!name[0] && count_entries(web, "root-") == disks));
        }
        if (kind == 0)
            clear_cache();
    }
    REQUIRE(checks >= 3);
    /* Exactly the reserve is enough. */
    clear_cache();
    room.nth = 1;
    room.left = GIB;
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK && room.nth == 0);
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/data.img", web);
    REQUIRE(unlink(path) == 0);
    current = "";
    clear_cache();
}

static void test_two_conversions_at_once(void)
{
    vm_script(stream, stream_size, "", 0, 0);
    pid_t children[3];
    for (int i = 0; i < 3; i++)
        children[i] = start_conversion();
    for (int i = 0; i < 3; i++)
        REQUIRE(exit_of(children[i]) == SERVICE_IMAGE_OK);
    REQUIRE(strcmp(vm_log(), "convert [" ID_A "] 1\n") == 0);
    REQUIRE(file_is_disk(bundle(ID_A, 1, "disk.raw")));
    /* The lock is waited for no longer than the deadline. */
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/.service-root.lock", cache);
    int lock = open(path, O_RDWR);
    REQUIRE(lock >= 0 && flock(lock, LOCK_EX) == 0);
    REQUIRE(service_image_convert("docker", &fixture, 1,
                                  service_image_deadline(0) + 200, error,
                                  sizeof(error)) == SERVICE_IMAGE_TIMEOUT);
    /* Nor past a signal. The
     * alarm of the child bounds a wait that ignores it. */
    vm_drop("log");
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        proc_cancel_install();
        alarm(30);
        raise(SIGTERM);
        _exit(convert(&fixture) == SERVICE_IMAGE_CANCELLED ? 0 : 99);
    }
    REQUIRE(exit_of(child) == 0 && strcmp(vm_log(), "") == 0);
    close(lock);
    clear_cache();
}

/* Each call of each system call fails once. Whatever happens, the final name
 * is a complete image or does not exist, and the next call repairs all. With
 * damaged, there was a damaged one before, and what it says about running the
 * image can be read at any time. */
static void test_faults(int damaged)
{
    static const struct { const char *name; int error; } faults[] = {
        { "openat", EMFILE }, { "mkdirat", ENOSPC }, { "ftruncate", EFBIG },
        { "fstatfs", EIO }, { "pwrite", ENOSPC }, { "pread", EIO },
        { "fchmod", EIO }, { "fsync", EIO }, { "renameatx_np", EIO },
        { "unlinkat", EIO }, /* only a damaged one is removed */
    };
    int total = 0;
    for (size_t i = 0; i < sizeof(faults) / sizeof(faults[0]) - !damaged; i++) {
        current = faults[i].name;
        for (int nth = 1;; nth++) {
            vm_script(stream, stream_size, "", 0, 0);
            if (damaged) {
                REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
                damage_disk();
            }
            fault = (struct fault){ faults[i].name, nth, faults[i].error, 0 };
            enum service_image_status status = convert(&fixture);
            int fired = fault.fired;
            fault = (struct fault){ 0 };
            if (!fired) {
                printf("%s%s: %d calls, each failed once\n", current,
                       damaged ? " (repair)" : "", nth - 1);
                REQUIRE(status == SERVICE_IMAGE_OK && nth > 1);
                clear_cache();
                break;
            }
            total++;
            REQUIRE(status == SERVICE_IMAGE_OK || error[0]);
            if (faults[i].error == ENOSPC)
                REQUIRE(status == SERVICE_IMAGE_HOST_SPACE);
            if (exists(bundle(ID_A, 1, ""))) {
                REQUIRE(loads());
                REQUIRE(damaged ? status != SERVICE_IMAGE_OK || !disk_is_damaged()
                                : file_is_disk(bundle(ID_A, 1, "disk.raw")));
            } else {
                REQUIRE(status != SERVICE_IMAGE_OK && !damaged);
            }
            REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
            REQUIRE(count_entries(cache, "service-root-") == 1);
            REQUIRE(!disk_is_damaged());
            clear_cache();
        }
    }
    if (damaged) {
        printf("%d injected failures of a repair\n", total);
        current = "";
        return;
    }
    /* A failure, and then one of the cleanup after it. */
    current = "failed cleanup";
    vm_script(stream, 100, "", 0, 0);
    fault = (struct fault){ "unlinkat", 1, EIO, 0 };
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_FAILED && fault.fired);
    REQUIRE(count_entries(cache, "service-root-") == 1);
    REQUIRE(!exists(bundle(ID_A, 1, "")));
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    REQUIRE(count_entries(cache, "service-root-") == 1);

    /* The same for a root disk, first a clone and then a copy: a failure
     * leaves no name behind. */
    static const char *const steps[] = { "fclonefileat", "fchmodat", "fsync",
                                         "openat", "pread", "fstatfs",
                                         "ftruncate", "pwrite", "pread", "fsync",
                                         "openat" };
    for (size_t i = 0; i < sizeof(steps) / sizeof(steps[0]); i++) {
        current = steps[i];
        no_clone = i >= 5;
        for (int nth = 1;; nth++) {
            char name[SERVICE_IMAGE_ROOT_NAME_CAP];
            int before = count_entries(web, "root-");
            fault = (struct fault){ steps[i], nth, EIO, 0 };
            enum service_image_status status = service_image_root_disk(
                ID_A, 1, web, soon(), name, error, sizeof(error));
            int fired = fault.fired;
            fault = (struct fault){ 0 };
            REQUIRE((status == SERVICE_IMAGE_OK) == !fired);
            REQUIRE(count_entries(web, "root-") == before + !fired);
            REQUIRE(!fired == !!name[0]);
            if (!fired) {
                printf("%s (root disk, %s): %d calls\n", current,
                       no_clone ? "copied" : "cloned", nth - 1);
                REQUIRE(nth > 1);
                break;
            }
            total++;
        }
    }
    no_clone = 0;
    clear_cache();
    current = "";
    printf("%d injected failures\n", total);
}

static void test_data_disk(void)
{
    char path[PATH_MAX], stage[PATH_MAX + 8];
    snprintf(path, sizeof(path), "%s/data.img", web);
    snprintf(stage, sizeof(stage), "%s.stage", path);
#define DATA(gib) \
    service_image_data_disk("docker", web, gib, soon(), error, sizeof(error))
    /* An unfinished one is no data disk. */
    vm_script(stream, 100, "", 0, 0);
    REQUIRE(DATA(1) == SERVICE_IMAGE_FAILED && !exists(path) && !exists(stage));
    int fd = open(stage, O_WRONLY | O_CREAT, 0600);
    REQUIRE(fd >= 0 && close(fd) == 0);
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(DATA(1) == SERVICE_IMAGE_OK && !exists(stage));
    REQUIRE(strcmp(vm_log(), "convert [] 1\n") == 0);
    REQUIRE(file_is_disk(path) && mode_of(path) == 0600);
    /* An existing one is used or refused as it is, without the VM. */
    struct stat before, after;
    REQUIRE(stat(path, &before) == 0);
    vm_drop("log");
    probe_answer = VM_PROCESS_STALE;
    REQUIRE(DATA(1) == SERVICE_IMAGE_OK);
    REQUIRE(DATA(2) == SERVICE_IMAGE_DATA_SIZE && strstr(error, "1 GiB"));
    probe_answer = VM_PROCESS_VERIFIED;
    REQUIRE(stat(path, &after) == 0 && before.st_ino == after.st_ino);
    REQUIRE(before.st_mtimespec.tv_sec == after.st_mtimespec.tv_sec &&
            before.st_mtimespec.tv_nsec == after.st_mtimespec.tv_nsec &&
            before.st_size == after.st_size);
    REQUIRE(DATA(0) == SERVICE_IMAGE_FAILED && DATA(1025) == SERVICE_IMAGE_FAILED);
    REQUIRE(strcmp(vm_log(), "") == 0);
    /* A link is neither followed nor replaced. */
    REQUIRE(unlink(path) == 0 && symlink("/dev/null", path) == 0);
    REQUIRE(DATA(1) == SERVICE_IMAGE_REFUSED && exists(path));
    REQUIRE(unlink(path) == 0 && strcmp(vm_log(), "") == 0);
#undef DATA
}

static void make_file(const char *path)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    REQUIRE(fd >= 0 && close(fd) == 0);
}

static void test_sweep(void)
{
    char path[PATH_MAX], api[PATH_MAX];
    struct service_image other = fixture;
    snprintf(api, sizeof(api), "%s/.hamn/api", root);
    REQUIRE(mkdir(api, 0700) == 0 || errno == EEXIST);
    memcpy(other.id, ID_B, sizeof(other.id));
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    REQUIRE(convert(&other) == SERVICE_IMAGE_OK);
    static const struct { const char *directory, *name; int kept; } files[] = {
        { "web", "root-0000000000000001.img", 1 },
        { "web", "root-0000000000000002.img", 0 },
        { "web", "root-0000000000000003.img", 1 },
        /* The same name in another service is another disk. */
        { "api", "root-0000000000000001.img", 0 },
        { "api", "data.img.stage", 0 },
        /* Not this module's. */
        { "api", "data.img", 1 },
        { "api", "config.yaml", 1 },
        { "api", "root-1.img", 1 },
        { "api", "root-0000000000000001.img.old", 1 },
        { "api", "disk.img", 1 },
        { "cache", "hamn-guest-x.img", 1 },
        { "cache", "service-root-x", 1 },
        { "cache", "service-boot-x", 1 },
    };
    const size_t count = sizeof(files) / sizeof(files[0]);
    for (size_t i = 0; i < count; i++) {
        snprintf(path, sizeof(path), "%s/.hamn/%s/%s", root, files[i].directory,
                 files[i].name);
        make_file(path);
    }
    REQUIRE(mkdir(bundle(ID_A, 2, ""), 0700) == 0);
    REQUIRE(mkdir(bundle(ID_A, 1, "") , 0700) != 0);
    snprintf(path, sizeof(path), "%s.stage", bundle(ID_A, 1, ""));
    REQUIRE(mkdir(path, 0700) == 0);
    const struct service_image_use used[] = {
        { "web", ID_A, 1, "root-0000000000000001.img" },
        { "web", ID_A, 1, "root-0000000000000003.img" },
        { "gone", ID_A, 1, NULL },
    };
    REQUIRE(service_image_sweep(used, 3, soon(), error, sizeof(error)) == 0);
    for (size_t i = 0; i < count; i++) {
        snprintf(path, sizeof(path), "%s/.hamn/%s/%s", root, files[i].directory,
                 files[i].name);
        current = files[i].name;
        REQUIRE(exists(path) == files[i].kept);
        REQUIRE(!files[i].kept || unlink(path) == 0);
    }
    current = "";
    REQUIRE(file_is_disk(bundle(ID_A, 1, "disk.raw")));
    REQUIRE(count_entries(cache, "service-root-") == 1);
    /* A directory with something else in it is reported and kept, and the
     * rest is still removed. */
    REQUIRE(convert(&other) == SERVICE_IMAGE_OK);
    make_file(bundle(ID_A, 1, "note"));
    REQUIRE(service_image_sweep(NULL, 0, soon(), error, sizeof(error)) ==
            SERVICE_IMAGE_FAILED);
    REQUIRE(exists(bundle(ID_A, 1, "note")) && !exists(bundle(ID_B, 1, "")));
    REQUIRE(unlink(bundle(ID_A, 1, "note")) == 0);
    clear_cache();
    /* A link in the place of a converted image is not followed. */
    REQUIRE(symlink(api, bundle(ID_A, 1, "")) == 0);
    vm_drop("log");
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_REFUSED && strcmp(vm_log(), "") == 0);
    REQUIRE(unlink(bundle(ID_A, 1, "")) == 0);
}

/* ---- A registration beside the cleaning ---- */

static void stand(void)
{
    vm_put("stands", "", 0);
    wait_for("go");
}

/* A command of the service name in a process of its own, which stands still at
 * the given place unless its nth is 0. What it says goes to
 * FAKE_VM/said-<name>. */
static pid_t begin(int (*command)(const char *name), const char *name,
                   struct place where)
{
    char path[PATH_MAX], file[32];
    snprintf(file, sizeof(file), "said-%s", name);
    vm_put(file, "", 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        vm_path(path, file);
        int log = open(path, O_WRONLY | O_APPEND);
        REQUIRE(log >= 0 && dup2(log, STDOUT_FILENO) >= 0 &&
                dup2(log, STDERR_FILENO) >= 0);
        stand_at = where;
        int rc = command(name);
        /* Not the way through atexit, which is for the main process. */
        _exit(rc);
    }
    return child;
}

/* Until the command of the service waits for the one that stands still. */
static void wait_for_waiting(const char *name)
{
    char path[PATH_MAX], file[32], text[4096];
    snprintf(file, sizeof(file), "said-%s", name);
    vm_path(path, file);
    uint64_t deadline = soon();
    for (;;) {
        int fd = open(path, O_RDONLY);
        ssize_t n = fd < 0 ? -1 : read(fd, text, sizeof(text) - 1);
        REQUIRE(n >= 0 && close(fd) == 0);
        text[n] = '\0';
        if (strstr(text, "waiting for another change of a service to finish"))
            return;
        REQUIRE(service_image_deadline(0) < deadline);
        nanosleep(&(struct timespec){ .tv_nsec = 5000000 }, NULL);
    }
}

/* The image that the next registration is for. */
static const char *wanted_id;

static int run_register(const char *name)
{
    char path[PATH_MAX], text[512], *result = NULL;
    snprintf(path, sizeof(path), "%s/%s.yaml", root, name);
    int length = snprintf(text, sizeof(text), "apiVersion: hamn/v1\n"
        "kind: Service\nmetadata: {name: %s}\nspec:\n"
        "  image: {profile: docker, reference: nginx}\n  port: 80\n"
        "  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n", name);
    if (fs_write_file_atomic(path, text, (size_t)length, 0600) != 0)
        return 99;
    return service_register(&(struct service_apply_request){
        .profile = name, .path = path, .image_id = wanted_id }, &result);
}

/* A converted image is in use before a definition names it: from the moment a
 * registration has found or made it. The cleaning at the end of another
 * command must not come between. */
static void test_registration_beside_cleaning(void)
{
    static const char answer[] = "{\"id\":\"" ID_A "\",\"os\":\"linux\","
        "\"architecture\":\"arm64\",\"config\":{\"Entrypoint\":[\"/bin/run\"],"
        "\"User\":\"app:app\"}}\n";
    static const struct place nowhere;
    char config[PATH_MAX];
    struct service_image other = fixture;
    memcpy(other.id, ID_B, sizeof(other.id));
    snprintf(config, sizeof(config), "%s/config.yaml", web);
    vm_script(stream, stream_size, "", 0, 0);
    REQUIRE(convert(&other) == SERVICE_IMAGE_OK);
    wanted_id = ID_B;
    REQUIRE(exit_of(begin(run_register, "api", nowhere)) == 0);
    /* Not before: that registration has cleaned as well. */
    REQUIRE(convert(&fixture) == SERVICE_IMAGE_OK);
    /* From here on nobody needs the Docker VM. */
    vm_drop("log");

    /* web has found its image and is about to make its root disk from it. It
     * holds no lock of the converted images then, and no definition names the
     * image, so the deletion of api would remove it. */
    wanted_id = ID_A;
    pid_t registration = begin(run_register, "web",
                               (struct place){ "flock", 2 });
    wait_for("stands");
    REQUIRE(!exists(config) && count_entries(web, "root-") == 0);
    pid_t deletion = begin(service_control_delete, "api", nowhere);
    wait_for_waiting("api");
    REQUIRE(exists(bundle(ID_A, 1, "")) && exists(bundle(ID_B, 1, "")));
    vm_put("go", "", 0);
    REQUIRE(exit_of(registration) == 0 && exit_of(deletion) == 0);
    /* It has cleaned, but only what was api's. */
    REQUIRE(!exists(bundle(ID_B, 1, "")) && loads());
    REQUIRE(exists(config) && count_entries(web, "root-") == 1);
    REQUIRE(strcmp(vm_log(), "") == 0);

    /* The other way round: the cleaning has found that nobody uses the image,
     * and api asks for it. It gets a whole one, converted once more. */
    vm_drop("stands");
    vm_drop("go");
    vm_put("answer", answer, strlen(answer));
    deletion = begin(service_control_delete, "web",
                     (struct place){ "unlinkat", 1 });
    wait_for("stands");
    registration = begin(run_register, "api", nowhere);
    wait_for_waiting("api");
    REQUIRE(strcmp(vm_log(), "") == 0);
    vm_put("go", "", 0);
    REQUIRE(exit_of(deletion) == 0 && exit_of(registration) == 0);
    REQUIRE(strcmp(vm_log(), "inspect " ID_A "\nconvert [" ID_A "] 1\n") == 0);
    REQUIRE(loads() && file_is_disk(bundle(ID_A, 1, "disk.raw")));
    vm_drop("answer");
    vm_drop("stands");
    vm_drop("go");
    clear_cache();
}

static enum service_image_status resolve(const char *reference,
                                         struct service_image *image)
{
    return service_image_resolve("docker", reference, &no_list, &no_list, soon(),
                                 image, error, sizeof(error));
}

static void test_resolve(void)
{
#define ANSWER(id, os, arch, config)                                          \
    "{\"id\":" id ",\"os\":\"" os "\",\"architecture\":\"" arch               \
    "\",\"config\":" config "}\n"
#define GOOD "\"" ID_A "\""
    static const struct {
        const char *what, *answer;
        enum service_image_status status;
    } cases[] = {
        { "amd64", ANSWER(GOOD, "linux", "amd64", "{\"Cmd\":[\"a\"]}"),
          SERVICE_IMAGE_PLATFORM },
        { "windows", ANSWER(GOOD, "windows", "arm64", "{\"Cmd\":[\"a\"]}"),
          SERVICE_IMAGE_PLATFORM },
        { "no command", ANSWER(GOOD, "linux", "arm64", "{}"),
          SERVICE_IMAGE_NO_COMMAND },
        { "null command",
          ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":null,\"Entrypoint\":null}"),
          SERVICE_IMAGE_NO_COMMAND },
        { "empty name", ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":[\"\"]}"),
          SERVICE_IMAGE_NO_COMMAND },
        { "nothing", "", SERVICE_IMAGE_FAILED },
        { "no object", "[]", SERVICE_IMAGE_FAILED },
        { "cut", "{\"id\":" GOOD ",\"os\":\"linux\"", SERVICE_IMAGE_FAILED },
        { "short ID", ANSWER("\"sha256:aa\"", "linux", "arm64", "{\"Cmd\":[\"a\"]}"),
          SERVICE_IMAGE_FAILED },
        { "ID as a path",
          ANSWER("\"sha256:../aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
                 "linux", "arm64", "{\"Cmd\":[\"a\"]}"), SERVICE_IMAGE_FAILED },
        { "command as text", ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":\"a\"}"),
          SERVICE_IMAGE_FAILED },
        { "number in a command", ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":[1]}"),
          SERVICE_IMAGE_FAILED },
        { "user as a number",
          ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":[\"a\"],\"User\":1}"),
          SERVICE_IMAGE_FAILED },
        { "NUL", ANSWER(GOOD, "linux", "arm64", "{\"Cmd\":[\"a\\u0000b\"]}"),
          SERVICE_IMAGE_FAILED },
    };
    struct service_image image;
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        current = cases[i].what;
        vm_script(cases[i].answer, strlen(cases[i].answer), "", 0, 0);
        REQUIRE(resolve("web:latest", &image) == cases[i].status && error[0]);
        REQUIRE(!image.id[0] && !image.user && !image.env.items);
        REQUIRE(strcmp(vm_log(), "inspect web:latest\n") == 0);
    }
    current = "";
    static const char full[] = ANSWER(GOOD, "linux", "arm64",
        "{\"Entrypoint\":[\"/run\"],\"Cmd\":[\"a\\\\u0000\",\"\"],\"Env\":[\"A=\\u00e9\"],"
        "\"User\":\"1:2\",\"WorkingDir\":\"/w\",\"Volumes\":{\"/v\":{},\"/w\":{}},"
        "\"StopSignal\":\"SIGINT\",\"Labels\":{\"x\":\"y\"}}");
    vm_script(full, sizeof(full) - 1, "a warning\n", 0, 0);
    REQUIRE(resolve("reg.example:5000/a/web@" ID_B, &image) == SERVICE_IMAGE_OK);
    REQUIRE(strcmp(image.id, ID_A) == 0 && image.command.count == 2);
    REQUIRE(strcmp(image.command.items[0], "a\\u0000") == 0);
    REQUIRE(strcmp(image.env.items[0], "A=\xc3\xa9") == 0);
    REQUIRE(image.volumes.count == 2 && strcmp(image.stop_signal, "SIGINT") == 0);

    /* The rule of Kubernetes, for every combination. */
    char *own[] = { "own", "arg" };
    const struct service_list lists[] = { { 0 }, { own, 1 }, { own + 1, 1 } };
    static const struct { int command, args; const char *expected; } rule[] = {
        { 0, 0, "/run a\\u0000 " }, { 1, 0, "own" }, { 0, 2, "/run arg" },
        { 1, 2, "own arg" },
    };
    for (size_t i = 0; i < 4; i++) {
        struct service_list argv;
        char text[64] = "";
        REQUIRE(service_image_argv(&image, &lists[rule[i].command],
                                   &lists[rule[i].args], &argv, error,
                                   sizeof(error)) == SERVICE_IMAGE_OK);
        for (size_t j = 0; j < argv.count; j++)
            snprintf(text + strlen(text), sizeof(text) - strlen(text), "%s%s",
                     j ? " " : "", argv.items[j]);
        REQUIRE(strcmp(text, rule[i].expected) == 0);
        service_list_free(&argv);
    }
    service_image_free(&image);
    /* An image without a command is fine when the definition has one. */
    static const char bare[] = ANSWER(GOOD, "linux", "arm64", "{}");
    vm_script(bare, sizeof(bare) - 1, "", 0, 0);
    REQUIRE(service_image_resolve("docker", "x", &lists[1], &no_list, soon(),
                                  &image, error, sizeof(error)) == SERVICE_IMAGE_OK);
    service_image_free(&image);

    vm_script("", 0, "Error response from daemon: No such image: x:latest\n", 1, 0);
    REQUIRE(resolve("x", &image) == SERVICE_IMAGE_MISSING);
    static char endless[3 << 20];
    memset(endless, ' ', sizeof(endless));
    vm_script(endless, sizeof(endless), "", 0, 0);
    REQUIRE(resolve("x", &image) == SERVICE_IMAGE_FAILED);

    /* No reference can become an option or a shell word. */
    vm_drop("log");
    static const char *const invalid[] = { "", "--help", "a b", "a;b", "$(a)",
                                           "a'b", "a\nb" };
    for (size_t i = 0; i < sizeof(invalid) / sizeof(invalid[0]); i++)
        REQUIRE(resolve(invalid[i], &image) == SERVICE_IMAGE_MISSING);
    probe_answer = VM_PROCESS_STALE;
    REQUIRE(resolve("x", &image) == SERVICE_IMAGE_DOCKER_OFF &&
            strstr(error, "vm start --profile docker"));
    probe_answer = VM_PROCESS_VERIFIED;
    REQUIRE(service_image_resolve("absent", "x", &no_list, &no_list, soon(),
                                  &image, error, sizeof(error)) ==
            SERVICE_IMAGE_DOCKER_OFF);
    REQUIRE(strcmp(vm_log(), "") == 0);
}

static const char *const guest_tools[] = { "systemctl", "systemd-run", "flock",
                                           "docker" };

int main(int argc, char **argv)
{
    const char *name = strrchr(argv[0], '/');
    name = name ? name + 1 : argv[0];
    if (strcmp(name, "ssh") == 0)
        return play_ssh(argc, argv);
    /* launchd has none of these services. */
    if (strcmp(name, "launchctl") == 0)
        return argc > 1 && strcmp(argv[1], "print") == 0 ? 113 : 99;
    for (size_t i = 0; i < sizeof(guest_tools) / sizeof(guest_tools[0]); i++)
        if (strcmp(name, guest_tools[i]) == 0)
            return play_guest_tool(name, argc, argv);
    uint32_t seed = argc > 1 ? (uint32_t)strtoul(argv[1], NULL, 0) : arc4random();
    state = seed ? seed : 1;
    printf("test_service_image: seed %u\n", state);
    fflush(stdout);

    char program[PATH_MAX], self[PATH_MAX], path[PATH_MAX], search[PATH_MAX + 64];
    const char *base = getenv("TMPDIR");
    snprintf(root, sizeof(root), "%s/hamn-image.XXXXXX", base ? base : "/tmp");
    main_process = getpid();
    REQUIRE(proc_self_path(program, sizeof(program)) && realpath(program, self));
    REQUIRE(mkdtemp(root) && atexit(remove_root) == 0);
    snprintf(path, sizeof(path), "%s/vm", root);
    REQUIRE(mkdir(path, 0700) == 0 && setenv("FAKE_VM", path, 1) == 0);
    snprintf(path, sizeof(path), "%s/bin", root);
    REQUIRE(mkdir(path, 0700) == 0);
    snprintf(search, sizeof(search), "%s:/usr/bin:/bin", path);
    snprintf(path, sizeof(path), "%s/bin/ssh", root);
    REQUIRE(symlink(self, path) == 0 && setenv("PATH", search, 1) == 0);
    snprintf(path, sizeof(path), "%s/bin/launchctl", root);
    REQUIRE(symlink(self, path) == 0);
    REQUIRE(setenv("HOME", root, 1) == 0);
    snprintf(path, sizeof(path), "%s/guest", root);
    REQUIRE(setenv("GUEST", path, 1) == 0);
    snprintf(path, sizeof(path), "%s/guest/bin", root);
    REQUIRE(fs_mkdirs(path, 0700) == 0);
    for (size_t i = 0; i < sizeof(guest_tools) / sizeof(guest_tools[0]); i++) {
        snprintf(path, sizeof(path), "%s/guest/bin/%s", root, guest_tools[i]);
        REQUIRE(symlink(self, path) == 0);
    }
    snprintf(cache, sizeof(cache), "%s/.hamn/cache", root);
    snprintf(web, sizeof(web), "%s/.hamn/web", root);

    struct profile docker;
    REQUIRE(profile_load(&docker, "docker") == 0 && profile_save(&docker) == 0);
    REQUIRE(state_save(&docker, &(struct vm_state){ .state = "running",
                                                    .ip = "192.0.2.1" }) == 0);
    REQUIRE(fs_mkdirs(web, 0700) == 0);

    make_disk();
    test_conversion();
    test_damaged_metadata();
    test_metadata_of_another_user();
    test_streams();
    test_interruptions();
    test_two_conversions_at_once();
    test_full_volume();
    test_scripts();
    test_containers_of_the_user();
    test_failed_repairs();
    test_faults(0);
    test_faults(1);
    test_data_disk();
    test_sweep();
    test_registration_beside_cleaning();
    test_resolve();
    puts("test_service_image: ok");
    return 0;
}
