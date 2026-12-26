#ifndef HAMN_TEST_SERVICE_WORLD_H
#define HAMN_TEST_SERVICE_WORLD_H

/*
 * What the commands of a service meet, for tests without launchd, a VM or an
 * image: the whole of a test program but for its cases. Included once, by the
 * test's only source.
 *
 * This program plays launchd too: as `launchctl`, found through PATH, it keeps
 * a job per label in FAKE, and starts itself as the service's process, which
 * keeps the rules of design 6.2: take the lifecycle lock, take the request,
 * write the result, release the lock. What that process does with a service is
 * in the file FAKE/plan-<name>. A VM is the file HOME/vm-<name> with its state,
 * which the probe of start.c and control.c reads (see the Makefile), so all
 * processes of a case agree. The functions of service/image.h and
 * service/bootkit.h are here as well.
 *
 * Nobody sleeps for a guess: a case waits for a file (wait_for), and a process
 * that is to stand still waits for one.
 */
#undef vm_process_probe
#undef vm_live_state
#undef vm_process_wait_gone
#undef proc_start_identity

#include <arpa/inet.h>
#include <copyfile.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <libproc.h>
#include <limits.h>
#include <netinet/in.h>
#include <removefile.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "cli.h"
#include "core/apply.h"
#include "core/control.h"
#include "core/installation.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/mutation_lock.h"
#include "core/purge.h"
#include "service/bootkit.h"
#include "service/control.h"
#include "service/definition.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/prepare.h"
#include "service/record.h"
#include "service/start.h"
#include "util/fs.h"
#include "util/proc.h"

/*
 * The admission check of these tests is the real one, and it refuses a start
 * while the Mac is short of memory. The cases are not about the Mac that they
 * run on, so its pressure is always normal here; the rest is the real answer.
 */
#ifndef WORLD_MEMORY_PRESSURE
#define WORLD_MEMORY_PRESSURE 1 /* ADMISSION_PRESSURE_NORMAL */
#endif
int sysctlbyname(const char *name, void *value, size_t *length,
                 void *new_value, size_t new_length)
{
    if (strcmp(name, "kern.memorystatus_vm_pressure_level") == 0 &&
        value && length && *length == sizeof(int)) {
        *(int *)value = WORLD_MEMORY_PRESSURE;
        return 0;
    }
    int mib[CTL_MAXNAME];
    size_t names = CTL_MAXNAME;
    return sysctlnametomib(name, mib, &names) != 0 ? -1 :
           sysctl(mib, (u_int)names, value, length, new_value, new_length);
}

/* vm apply without --start. */
static int apply_file(const char *profile, const char *path, int dry_run,
                      char **result)
{
    return hamn_control_apply(&(struct hamn_control_apply_request){
        .profile = profile, .path = path, .dry_run = dry_run }, result);
}

#define ID_A "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
#define ID_B "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
enum { OK = 0, FAILED = 1, INVALID = 2, CONFLICT = 4, UNCERTAIN = 5,
       REFUSED = 7, CANCELLED = 130 };

static char root[128], program[PATH_MAX];
static const char *current = "";

/* ---- Files that every process of a case sees ---- */

__attribute__((format(printf, 1, 2)))
static const char *at(const char *format, ...)
{
    static char paths[8][PATH_MAX];
    static int next;
    next = (next + 1) % 8;
    int used = snprintf(paths[next], PATH_MAX, "%s/", root);
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(paths[next] + used, PATH_MAX - (size_t)used, format, arguments);
    va_end(arguments);
    return paths[next];
}

static int there(const char *path)
{
    struct stat status;
    return lstat(path, &status) == 0;
}

static const char *text_of(const char *path)
{
    static char texts[4][128 * 1024];
    static int next;
    next = (next + 1) % 4;
    int fd = open(path, O_RDONLY);
    ssize_t length = fd < 0 ? 0 : read(fd, texts[next], sizeof(texts[0]) - 1);
    texts[next][length < 0 ? 0 : length] = '\0';
    if (fd >= 0)
        close(fd);
    return texts[next];
}

static void die_at(const char *file, int line, const char *what)
{
    fprintf(stderr, "%s:%d: %s: %s\nerrno: %s\nlast error: %s\nlog:\n%s\n"
            "launchctl:\n%s\n", file, line, current, what, strerror(errno),
            log_last_error(), text_of(at("log")), text_of(at("calls")));
    abort();
}
#define die_here(line, what) die_at(__FILE__, line, what)
#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition))                                                     \
            die_here(__LINE__, #condition);                                   \
    } while (0)

static void put(const char *path, const char *text)
{
    REQUIRE(fs_write_file_atomic(path, text, strlen(text), 0600) == 0);
}

/* A bound for a broken program, not a delay that a case counts on. */
static void wait_for(const char *path, int present)
{
    for (int i = 0; there(path) != present; i++) {
        if (i > 3000)
            die_here(__LINE__, path);
        usleep(10 * 1000);
    }
}

static const char *in_home(const char *file)
{
    static char paths[8][PATH_MAX];
    static int next;
    next = (next + 1) % 8;
    snprintf(paths[next], PATH_MAX, "%s/%s", getenv("HOME"), file);
    return paths[next];
}
#define HAMN(file) in_home(".hamn/" file)

/* For a test that lets something go wrong at every step of a command: called
 * with the name of each one in the images below, 1 to let it fail. */
static int (*world_step)(const char *what);
/* These two are not in the images: the wait for the end of a VM, and the
 * cleaning of what no service uses. */
#define WORLD_VM_GONE "the end of the VM"
#define WORLD_SWEEP "the sweep"
static int step_fails(const char *what)
{
    return world_step && world_step(what);
}

/* ---- The VM ---- */

static const char *vm_file(const char *name)
{
    char file[96];
    snprintf(file, sizeof(file), "vm-%s", name);
    return in_home(file);
}

/* HOME/vm-<name>: "<state>", or "stopping <looks> <next>": after so many looks
 * the next state, "off" for none. */
static const char *vm_state(const struct profile *profile, int look)
{
    static char state[32];
    char next[32] = "";
    int left = 0;
    const char *path = vm_file(profile->name);
    state[0] = '\0';
    if (sscanf(text_of(path), "%31s %d %31s", state, &left, next) == 3 &&
        look) {
        char text[96];
        if (left > 0)
            snprintf(text, sizeof(text), "%s %d %s", state, left - 1, next);
        else
            snprintf(text, sizeof(text), "%s", next);
        if (strcmp(text, "off") == 0)
            REQUIRE(unlink(path) == 0);
        else
            put(path, text);
    }
    return state;
}

enum vm_process_state fake_vm_process_probe(const struct profile *profile,
                                            int *pid)
{
    (void)pid;
    REQUIRE(profile->dir[0] && profile->kind == PROFILE_KIND_SERVICE);
    const char *state = vm_state(profile, 1);
    return !state[0] ? VM_PROCESS_STALE : strcmp(state, "unverified") == 0 ?
        VM_PROCESS_UNVERIFIED : VM_PROCESS_VERIFIED;
}

const char *fake_vm_live_state(const struct profile *profile, char *buf,
                               size_t cap)
{
    snprintf(buf, cap, "%s", vm_state(profile, 0));
    return buf;
}

int fake_vm_process_wait_gone(const struct profile *profile,
                              const struct vm_wait *wait)
{
    if (step_fails(WORLD_VM_GONE)) {
        errno = ETIMEDOUT;
        return -1;
    }
    for (int waited = 0;; waited += 10) {
        if (fake_vm_process_probe(profile, NULL) == VM_PROCESS_STALE)
            return 0;
        if (waited >= wait->timeout_ms || proc_cancelled()) {
            errno = proc_cancelled() ? ECANCELED : ETIMEDOUT;
            return -1;
        }
        usleep(10 * 1000);
    }
}

/* ---- launchd ---- */

/* FAKE/foreign is for how many more looks a process that launchd has just
 * started belongs to root, as it does for some ms on a real Mac. FAKE/looks goes
 * after that many looks at a process, whatever they find: a command that waits
 * for the result of one looks again and again. */
int fake_proc_start_identity(pid_t pid, uint64_t *sec, uint64_t *usec)
{
    int looks = atoi(text_of(at("looks")));
    if (looks > 1) {
        char count[16];
        snprintf(count, sizeof(count), "%d", looks - 1);
        put(at("looks"), count);
    } else if (looks == 1) {
        (void)unlink(at("looks"));
    }
    int left = atoi(text_of(at("foreign")));
    if (left <= 0)
        return proc_start_identity(pid, sec, usec);
    char text[16];
    snprintf(text, sizeof(text), "%d", left - 1);
    if (left > 1)
        put(at("foreign"), text);
    else
        REQUIRE(unlink(at("foreign")) == 0);
    errno = EPERM;
    return -1;
}

static void end_service(int number)
{
    (void)number;
    unlink(getenv("FAKE_VM_FILE"));
    _exit(0);
}

static void leave_traces(const struct service_definition *definition,
                         const char *version)
{
    char path[PATH_MAX];
    const char *text = text_of(at("print-%s", version));
    snprintf(path, sizeof(path), "%s/logs", definition->dir);
    REQUIRE(fs_mkdirs(path, 0700) == 0);
    strlcat(path, "/service.log", sizeof(path));
    int log = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    REQUIRE(log >= 0 && proc_write_all(log, text, strlen(text)) == 0);
    close(log);
    snprintf(path, sizeof(path), "%s/%s", definition->dir,
             definition->root_disk);
    int disk = open(path, O_WRONLY | O_APPEND);
    REQUIRE(disk >= 0 && proc_write_all(disk, version, 1) == 0);
    close(disk);
    if (!definition->data_mount_point)
        return;
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, definition->dir);
    disk = open(path, O_WRONLY);
    REQUIRE(disk >= 0 && pwrite(disk, version, 1, version[0]) == 1);
    close(disk);
}

/* service-run NAME, started by launchd with FAKE_ALWAYS for a service that
 * never sleeps. The plan is one word:
 *   ready    answers, and runs until it is stopped
 *   refused  refuses, and stays as after a refusal
 *   failed   fails, and ends
 *   silent   ends without a result
 *   late     waits for FAKE/go before it asks for the lifecycle lock; "late
 *            refused" and so on: does the other thing then
 *   hold     waits for FAKE/go with the lock, then answers
 *   asked    ends without a result when it was asked, and else is ready
 *   killed   ends at once by signal 9, without memory
 * A definition with VERSION in its env has the plan of FAKE/plan-<name>-<that>
 * when there is one. Such a version also leaves traces: it prints the file
 * FAKE/print-<VERSION> to its log, and writes its first letter to the root disk,
 * and to the data disk at an offset of that letter's own. */
static int play_service(const char *name)
{
    char reason[SERVICE_REASON_CAP], token[SERVICE_START_TOKEN_CAP], plan[32];
    struct service_definition definition;
    struct vm_lifecycle_lock lock;
    setenv("FAKE_VM_FILE", vm_file(name), 1);
    REQUIRE(service_definition_read(name, &definition, NULL, reason) == 0);
    const char *version = service_map_get(&definition.env, "VERSION");
    const char *own = version ? at("plan-%s-%s", name, version) : "";
    snprintf(plan, sizeof(plan), "%s",
             text_of(there(own) ? own : at("plan-%s", name)));
    int asked = service_start_request_present(definition.dir) == 1;
    put(at("began-%s", name), asked ? "asked" : "not asked");
    if (!asked && !getenv("FAKE_ALWAYS"))
        return 0;
    if (strncmp(plan, "late", 4) == 0) {
        /* The next one is an ordinary one. */
        put(at("plan-%s", name), "ready");
        put(at("late-%s", name), "");
        wait_for(at("go"), 1);
        if (plan[4])
            memmove(plan, plan + 5, strlen(plan + 5) + 1);
    }
    REQUIRE(vm_lifecycle_lock_acquire(name, &lock) == 0);
    REQUIRE(service_start_request_take(definition.dir, token) >= 0);
    put(at("holds-%s", name), "");
    if (strcmp(plan, "hold") == 0)
        wait_for(at("go"), 1);
    if (strcmp(plan, "silent") == 0)
        return 1;
    if (version)
        leave_traces(&definition, version);
    struct service_outcome outcome = {
        .result = SERVICE_RESULT_READY,
        .time_ms = (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000) };
    REQUIRE(service_process_self(&outcome.process) == 0);
    strcpy(outcome.request, token);
    if (strcmp(plan, "refused") == 0) {
        outcome.result = SERVICE_RESULT_REFUSED;
        outcome.reason = SERVICE_REASON_ADMISSION;
        outcome.refusal = "{\"admission\":\"refused\"}";
    } else if (strcmp(plan, "failed") == 0) {
        outcome.result = SERVICE_RESULT_FAILED;
        outcome.reason = SERVICE_REASON_NOT_READY;
        outcome.listening[0] = 3000;
        outcome.listening_count = 1;
        outcome.exited = 1;
        outcome.exit_code = 3;
        strcpy(outcome.detail, "nothing on port 80");
    } else if (strcmp(plan, "killed") == 0) {
        outcome.result = SERVICE_RESULT_FAILED;
        outcome.reason = SERVICE_REASON_EXITED;
        outcome.exited = outcome.oom = 1;
        outcome.exit_signal = SIGKILL;
    } else {
        signal(SIGTERM, end_service);
        put(vm_file(name), "running");
    }
    REQUIRE(service_outcome_write(definition.dir, &outcome, 0) == 0);
    vm_lifecycle_lock_release(&lock);
    while (outcome.result != SERVICE_RESULT_FAILED)
        pause();
    return 0;
}

/* Ends with the process of the job, as launchctl bootout does not, but its
 * caller waits for that. */
static void stop_process(const char *label)
{
    pid_t pid = atoi(text_of(at("pid-%s", label)));
    if (pid <= 1)
        return;
    kill(pid, SIGTERM);
    for (int i = 0; kill(pid, 0) == 0; i++) {
        REQUIRE(i < 3000);
        usleep(5 * 1000);
    }
    unlink(at("pid-%s", label));
}

/* The process of the job, started if there is none. */
static pid_t start_process(const char *label)
{
    pid_t pid = atoi(text_of(at("pid-%s", label)));
    if (pid > 1 && kill(pid, 0) == 0)
        return pid;
    const char *name = strrchr(label, '.') + 1;
    if (strstr(text_of(at("job-%s", label)), "KeepAlive"))
        setenv("FAKE_ALWAYS", "1", 1);
    fflush(NULL);
    pid = fork();
    REQUIRE(pid >= 0);
    if (pid == 0) {
        setsid();
        /* Nothing of the command that asked launchd reaches the process. */
        sigset_t none;
        sigemptyset(&none);
        sigprocmask(SIG_SETMASK, &none, NULL);
        int log = open(at("log"), O_WRONLY | O_CREAT | O_APPEND, 0600);
        dup2(log, STDOUT_FILENO);
        dup2(log, STDERR_FILENO);
        for (int fd = 3; fd < 64; fd++)
            close(fd);
        execl(program, "hamn", "service-run", name, NULL);
        _exit(126);
    }
    char text[16];
    snprintf(text, sizeof(text), "%d", (int)pid);
    put(at("pid-%s", label), text);
    return pid;
}

/* The path of the mesh socket in a property list. */
static void open_mesh(const char *plist)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    const char *key = strstr(plist, "SockPathName");
    REQUIRE(key);
    REQUIRE(sscanf(strstr(key, "<string>"), "<string>%103[^<]",
                   address.sun_path) == 1);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    REQUIRE(fd >= 0 && bind(fd, (struct sockaddr *)&address,
                            sizeof(address)) == 0);
    close(fd);
}

static int asked_code(const char *command)
{
    return atoi(text_of(at("%s-rc", command)));
}

static int play_launchctl(int argc, char **argv)
{
    int calls = open(at("calls"), O_WRONLY | O_CREAT | O_APPEND, 0600);
    char line[1024] = "";
    for (int i = 1; i < argc; i++) {
        strlcat(line, argv[i], sizeof(line));
        strlcat(line, i + 1 < argc ? " " : "\n", sizeof(line));
    }
    /* One change of the jobs at a time, as in launchd. */
    int lock = open(at("launchd.lock"), O_RDWR | O_CREAT, 0600);
    REQUIRE(lock >= 0 && flock(lock, LOCK_EX) == 0);
    REQUIRE(write(calls, line, strlen(line)) == (ssize_t)strlen(line));
    const char *command = argv[1];
    /* Once: a command that stands still with launchd. */
    if (there(at("%s-waits", command))) {
        unlink(at("%s-waits", command));
        put(at("%s-stands", command), "");
        wait_for(at("go"), 1);
    }
    int code = asked_code(command);
    if (strcmp(command, "bootstrap") == 0) {
        char label[128];
        const char *plist = text_of(argv[3]);
        if (code)
            return code;
        if (!there(argv[3]))
            return 5; /* a stop has removed it */
        const char *key = strstr(plist, "<key>Label</key>");
        REQUIRE(key && sscanf(strstr(key, "<string>"), "<string>%127[^<]",
                              label) == 1);
        put(at("job-%s", label), plist);
        open_mesh(plist);
        start_process(label);
        return 0;
    }
    const char *label = strrchr(argv[argc - 1], '/') + 1;
    int known = there(at("job-%s", label));
    if (strcmp(command, "print") == 0)
        return code ? code : known ? 0 : 113;
    if (strcmp(command, "bootout") == 0) {
        if (known && !code) {
            stop_process(label);
            unlink(at("job-%s", label));
        }
        return known ? code : 3;
    }
    REQUIRE(strcmp(command, "kickstart") == 0);
    if (code || !known)
        return code ? code : 113;
    if (strcmp(argv[2], "-k") == 0)
        stop_process(label);
    printf("%d\n", (int)start_process(label));
    return 0;
}

/* ---- rm ---- */

/* `rm -rf -- PATH` in the worst order it can take: the lock files of ~/.hamn go
 * first, and the next command makes new ones that nobody holds. FAKE/opened
 * says that a service could still be read then. */
static int play_rm(const char *path)
{
    if (strcmp(path, in_home(".hamn")) == 0) {
        (void)removefileat(AT_FDCWD, HAMN(".locks"), NULL,
                           REMOVEFILE_RECURSIVE);
        if (there(HAMN("web/config.yaml")) || there(HAMN("odd/config.yaml")))
            put(at("opened"), "");
    }
    execl("/bin/rm", "rm", "-rf", "--", path, NULL);
    return 126;
}

/* ---- Images and the boot kit ---- */

/* FAKE/image-off, when it is there, is "<status> <reason>" for the Docker VM;
 * a converted image is the file FAKE/converted-<its last digit>. */
static enum service_image_status docker_vm(char *error, size_t cap)
{
    int status = 0;
    const char *text = text_of(at("image-off"));
    if (sscanf(text, "%d", &status) == 1)
        snprintf(error, cap, "%s", strchr(text, ' ') + 1);
    return (enum service_image_status)status;
}

static enum service_image_status injected(char *error, size_t cap)
{
    snprintf(error, cap, "injected");
    return SERVICE_IMAGE_FAILED;
}

static const char *converted(const char *id)
{
    return at("converted-%c", id[strlen(id) - 1]);
}

void service_image_free(struct service_image *image)
{
    service_list_free(&image->volumes);
    memset(image, 0, sizeof(*image));
}

uint64_t service_image_deadline(unsigned seconds)
{
    return clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000 + seconds * 1000ull;
}

static void image_fill(struct service_image *image, const char *id)
{
    memset(image, 0, sizeof(*image));
    strcpy(image->id, id);
    const char *volume = text_of(at("volume"));
    if (volume[0]) {
        image->volumes.items = calloc(1, sizeof(char *));
        image->volumes.items[0] = strdup(volume);
        image->volumes.count = 1;
    }
}

enum service_image_status service_image_resolve(
    const char *docker_profile, const char *reference,
    const struct service_list *command, const struct service_list *args,
    uint64_t deadline_ms, struct service_image *image, char *error, size_t cap)
{
    (void)command, (void)args;
    REQUIRE(strcmp(docker_profile, "docker") == 0 &&
            deadline_ms > service_image_deadline(0));
    memset(image, 0, sizeof(*image));
    put(at("resolved"), reference);
    enum service_image_status status = step_fails("resolve") ?
        injected(error, cap) : docker_vm(error, cap);
    if (status == SERVICE_IMAGE_OK)
        image_fill(image, strcmp(reference, "other") == 0 ||
                       strcmp(reference, ID_B) == 0 ? ID_B : ID_A);
    return status;
}

enum service_image_status service_image_argv(
    const struct service_image *image, const struct service_list *command,
    const struct service_list *args, struct service_list *argv, char *error,
    size_t cap)
{
    (void)image, (void)command, (void)args, (void)error, (void)cap;
    memset(argv, 0, sizeof(*argv));
    return SERVICE_IMAGE_OK;
}

enum service_image_status service_image_load(
    const char *image_id, unsigned root_gib, struct service_image *image,
    char *error, size_t cap)
{
    REQUIRE(root_gib == 1);
    memset(image, 0, sizeof(*image));
    if (!there(converted(image_id))) {
        snprintf(error, cap, "no converted image");
        return SERVICE_IMAGE_MISSING;
    }
    image_fill(image, image_id);
    return SERVICE_IMAGE_OK;
}

enum service_image_status service_image_convert(
    const char *docker_profile, const struct service_image *image,
    unsigned root_gib, uint64_t deadline_ms, char *error, size_t cap)
{
    REQUIRE(strcmp(docker_profile, "docker") == 0 && root_gib == 1 &&
            deadline_ms > service_image_deadline(0));
    if (there(at("convert-waits"))) {
        put(at("converting"), "");
        wait_for(at("go"), 1);
    }
    enum service_image_status status = step_fails("convert") ?
        injected(error, cap) : docker_vm(error, cap);
    if (status == SERVICE_IMAGE_OK)
        put(converted(image->id), "");
    return status;
}

static void new_disk(const char *directory, const char *contents,
                     char name[SERVICE_IMAGE_ROOT_NAME_CAP])
{
    char path[PATH_MAX];
    snprintf(name, SERVICE_IMAGE_ROOT_NAME_CAP, "root-%08x%08x.img",
             arc4random(), arc4random());
    snprintf(path, sizeof(path), "%s/%s", directory, name);
    put(path, contents);
}

enum service_image_status service_image_root_disk(
    const char *image_id, unsigned root_gib, const char *directory,
    uint64_t deadline_ms, char name[SERVICE_IMAGE_ROOT_NAME_CAP], char *error,
    size_t cap)
{
    struct service_image image;
    (void)deadline_ms;
    if (step_fails("root disk"))
        return injected(error, cap);
    enum service_image_status status =
        service_image_load(image_id, root_gib, &image, error, cap);
    service_image_free(&image);
    if (status == SERVICE_IMAGE_OK)
        new_disk(directory, "from the image", name);
    return status;
}

enum service_image_status service_image_root_copy(
    const char *directory, const char *from, uint64_t deadline_ms,
    char name[SERVICE_IMAGE_ROOT_NAME_CAP], char *error, size_t cap)
{
    char path[PATH_MAX];
    (void)deadline_ms;
    if (step_fails("root copy"))
        return injected(error, cap);
    snprintf(path, sizeof(path), "%s/%s", directory, from);
    REQUIRE(there(path));
    new_disk(directory, text_of(path), name);
    if (there(at("copy-waits"))) {
        put(at("copied"), "");
        wait_for(at("go"), 1);
    }
    return SERVICE_IMAGE_OK;
}

enum service_image_status service_image_data_disk(
    const char *docker_profile, const char *directory, unsigned data_gib,
    uint64_t deadline_ms, char *error, size_t cap)
{
    char path[PATH_MAX];
    (void)docker_profile, (void)deadline_ms;
    if (step_fails("data disk"))
        return injected(error, cap);
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, directory);
    if (!there(path)) {
        put(path, "data");
        REQUIRE(truncate(path, (off_t)data_gib << 30) == 0);
    }
    return SERVICE_IMAGE_OK;
}

/* The root disks in a folder of ~/.hamn that none of the uses names. */
static void remove_unused(const char *service,
                          const struct service_image_use *used, size_t count)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/%s", in_home(".hamn"), service);
    DIR *directory = opendir(path);
    if (!directory)
        return;
    for (struct dirent *entry; (entry = readdir(directory));) {
        int is_used = strncmp(entry->d_name, "root-", 5) != 0;
        for (size_t i = 0; i < count; i++)
            is_used |= strcmp(used[i].service, service) == 0 &&
                strcmp(used[i].root_disk, entry->d_name) == 0;
        if (!is_used)
            REQUIRE(unlinkat(dirfd(directory), entry->d_name, 0) == 0);
    }
    closedir(directory);
}

/* Notes what is used, and removes the root disks that are not. */
enum service_image_status service_image_sweep(
    const struct service_image_use *used, size_t count, uint64_t deadline_ms,
    char *error, size_t cap)
{
    char text[4096] = "";
    (void)deadline_ms;
    if (step_fails(WORLD_SWEEP))
        return injected(error, cap);
    for (size_t i = 0; i < count; i++) {
        char line[256];
        snprintf(line, sizeof(line), "%s %c %s\n", used[i].service,
                 used[i].image_id[70], used[i].root_disk);
        strlcat(text, line, sizeof(text));
    }
    put(at("swept"), text);
    DIR *folders = opendir(in_home(".hamn"));
    REQUIRE(folders);
    for (struct dirent *entry; (entry = readdir(folders));)
        if (entry->d_name[0] != '.')
            remove_unused(entry->d_name, used, count);
    closedir(folders);
    return SERVICE_IMAGE_OK;
}

enum service_bootkit_status service_bootkit_prepare(struct service_bootkit *kit,
                                                    char *error, size_t cap)
{
    memset(kit, 0, sizeof(*kit));
    if (!there(at("no-kit")))
        return SERVICE_BOOTKIT_READY;
    snprintf(error, cap, "built without a boot kit");
    return SERVICE_BOOTKIT_ABSENT;
}

void service_bootkit_sweep(int (*in_use)(void *context), void *context)
{
    if (there(at("old-kit")))
        put(at("old-kit"), in_use(context) ? "in use" : "removed");
}

/* ---- Commands, each in a process of its own as in the product ---- */

static char *command_output;

static int run_start(const char *name)
{
    struct service_start_report report = { 0 };
    int rc = service_control_start(name, NULL, &report);
    cJSON *said = cJSON_CreateObject();
    if (report.targets)
        cJSON_AddItemReferenceToObject(said, "targets", report.targets);
    if (report.warnings)
        cJSON_AddItemReferenceToObject(said, "warnings", report.warnings);
    command_output = report.refusal ? strdup(report.refusal) :
        cJSON_PrintUnformatted(said);
    cJSON_Delete(said);
    service_start_report_release(&report);
    REQUIRE((rc == REFUSED) == (command_output && command_output[2] == 'a'));
    return rc;
}

/* Says "absent" for a profile that another command had deleted. */
static int run_purge(const char *name)
{
    int absent = 0;
    int rc = hamn_control_purge(name, &absent);
    if (absent)
        command_output = strdup("absent");
    return rc;
}

/* FAKE/definition-<name>, with the image ID in FAKE/given for a caller that
 * built the image. */
static int run_apply(const char *name)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s", at("definition-%s", name));
    if (!there(at("given")))
        return apply_file(name, path, 0, &command_output);
    return service_register(&(struct service_apply_request){
        .profile = name, .path = path, .image_id = text_of(at("given")) },
        &command_output);
}

static pid_t begin(int (*command)(const char *), const char *argument)
{
    fflush(NULL);
    pid_t pid = fork();
    REQUIRE(pid >= 0);
    if (pid == 0) {
        int log = open(at("log"), O_WRONLY | O_CREAT | O_APPEND, 0600);
        dup2(log, STDOUT_FILENO);
        dup2(log, STDERR_FILENO);
        log_clear_error();
        REQUIRE(proc_cancel_install() == 0);
        int rc = command(argument);
        put(at("said-%d", getpid()), command_output ? command_output : "");
        put(at("why-%d", getpid()), log_last_error());
        _exit(rc);
    }
    return pid;
}

/* The last command's output and reason. */
static char said[80 * 1024], why[4096];

static int finish(pid_t pid)
{
    int status;
    pid_t ended;
    do {
        ended = waitpid(pid, &status, 0);
    } while (ended < 0 && errno == EINTR);
    REQUIRE(ended == pid && WIFEXITED(status));
    snprintf(said, sizeof(said), "%s", text_of(at("said-%d", pid)));
    snprintf(why, sizeof(why), "%s", text_of(at("why-%d", pid)));
    return WEXITSTATUS(status);
}

static void expect(int line, int (*command)(const char *), const char *argument,
                   int rc, const char *reason)
{
    int found = finish(begin(command, argument));
    /* A failure always says why. */
    if (found != rc || (reason && !strstr(why, reason)) ||
        (rc != OK && !why[0])) {
        fprintf(stderr, "line %d: %d (%s) instead of %d (%s)\n", line, found,
                why, rc, reason ? reason : "");
        die_here(line, "the expected end");
    }
}
#define EXPECT(...) expect(__LINE__, __VA_ARGS__)

/* ---- What a case starts from and looks at ---- */

static int port; /* free when the case began */

static void write_definition(const char *name, const char *extra)
{
    char text[4096];
    snprintf(text, sizeof(text),
             "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: %s}\nspec:\n"
             "%s  port: 80\n  cpus: 1\n  rootGiB: 1\n%s%s", name,
             strstr(extra, "image:") ? "" :
                 "  image: {profile: docker, reference: nginx}\n",
             strstr(extra, "memoryMiB") ? "" : "  memoryMiB: 128\n", extra);
    put(at("definition-%s", name), text);
}

#define SLEEPS "  idleSeconds: 60\n"

static struct service_job job(const char *name)
{
    struct service_job value;
    REQUIRE(service_job_init(&value, name) == 0);
    return value;
}

static int registered(const char *name)
{
    return there(at("job-%s", job(name).label));
}

static int listed(const char *name)
{
    struct service_list names;
    char reason[SERVICE_REASON_CAP];
    int found = 0;
    REQUIRE(service_registered_read(&names, reason) >= 0);
    for (size_t i = 0; i < names.count; i++)
        found |= strcmp(names.items[i], name) == 0;
    service_list_free(&names);
    return found;
}

static struct service_definition stored(const char *name)
{
    struct service_definition definition;
    char reason[SERVICE_REASON_CAP];
    REQUIRE(service_definition_read(name, &definition, NULL, reason) == 0);
    return definition;
}

static const char *root_disk(const char *name)
{
    static char path[2][PATH_MAX];
    static int next;
    next = !next;
    struct service_definition definition = stored(name);
    snprintf(path[next], PATH_MAX, "%s/%s", definition.dir,
             definition.root_disk);
    service_definition_free(&definition);
    return path[next];
}

static int root_disks(const char *name)
{
    int count = 0;
    DIR *directory = opendir(in_home(".hamn"));
    REQUIRE(directory);
    int fd = openat(dirfd(directory), name, O_RDONLY | O_DIRECTORY);
    closedir(directory);
    REQUIRE(fd >= 0 && (directory = fdopendir(fd)));
    for (struct dirent *entry; (entry = readdir(directory));)
        count += strncmp(entry->d_name, "root-", 5) == 0;
    closedir(directory);
    return count;
}

/* Nothing of a failed start is left. */
#define NOT_OPEN(name)                                                        \
    REQUIRE(!registered(name) && !listed(name) &&                             \
            !there(HAMN(name "/service.plist")) &&                            \
            !there(HAMN(name "/service-start.json")))


/* ---- The end of a case ---- */

/* Kills what a failed case left running: the numbers are in its folder, and the
 * program must be this one, so no other process is meant by an old number. */
static void end_processes(void)
{
    DIR *directory = opendir(root);
    if (!directory)
        return;
    for (struct dirent *entry; (entry = readdir(directory));) {
        char path[PROC_PIDPATHINFO_MAXSIZE] = "";
        pid_t pid = strncmp(entry->d_name, "pid-", 4) == 0 ?
            atoi(text_of(at("%s", entry->d_name))) : 0;
        if (pid <= 1 || proc_pidpath(pid, path, sizeof(path)) <= 0 ||
            strcmp(path, program) != 0)
            continue;
        kill(pid, SIGKILL);
        for (int i = 0; kill(pid, 0) == 0 && i < 1000; i++)
            usleep(5 * 1000);
    }
    closedir(directory);
}

static void remove_root(void)
{
    if (root[0])
        (void)removefileat(AT_FDCWD, root, NULL, REMOVEFILE_RECURSIVE);
}

static int free_port(void)
{
    struct sockaddr_in address = { .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t length = sizeof(address);
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    REQUIRE(bind(fd, (struct sockaddr *)&address, length) == 0 &&
            getsockname(fd, (struct sockaddr *)&address, &length) == 0);
    close(fd);
    return ntohs(address.sin_port);
}

/* ---- Running the cases ---- */

struct world_case {
    const char *name;
    void (*run)(void);
};

/* In a child, so that a failure still leads to the end of its processes. */
static int run_case(const struct world_case *wanted)
{
    current = wanted->name;
    snprintf(root, sizeof(root), "/private/tmp/hamn-control-XXXXXX");
    if (!mkdtemp(root)) {
        perror("mkdtemp");
        root[0] = '\0';
        return 1;
    }
    REQUIRE(fs_mkdirs(at("h/.hamn"), 0700) == 0 &&
            fs_mkdirs(at("path"), 0700) == 0 &&
            symlink(program, at("path/launchctl")) == 0);
    setenv("FAKE", root, 1);
    setenv("HOME", at("h"), 1);
    /* Nothing else: the real launchctl must never be found. */
    setenv("PATH", at("path"), 1);
    port = free_port();
    fflush(NULL);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        alarm(120); /* a broken program, not a slow Mac */
        wanted->run();
        _exit(0);
    }
    int status;
    REQUIRE(waitpid(child, &status, 0) == child);
    end_processes();
    remove_root();
    if (status != 0)
        fprintf(stderr, "failed: %s (status %d)\n", current, status);
    return status != 0;
}

/* The main program of a test: all cases, or those whose name has argv[1]. */
static int world_main(int argc, char **argv, const struct world_case *cases,
                      size_t count, const char *title)
{
    const char *base = strrchr(argv[0], '/');
    char self[PATH_MAX];
    if (!proc_self_path(self, sizeof(self)) || !realpath(self, program))
        return 126;
    cli_set_invocation_path(argc > 2 && strcmp(argv[1], "program") == 0 ?
                                argv[2] : argv[0]);
    if (argc > 2 && strcmp(argv[1], "program") == 0) {
        char path[PATH_MAX];
        printf("%d ", (int)installation_program(path));
        printf("%s", path);
        return 0;
    }
    if (getenv("FAKE")) {
        snprintf(root, sizeof(root), "%s", getenv("FAKE"));
        if (strcmp(base ? base + 1 : argv[0], "launchctl") == 0)
            return play_launchctl(argc, argv);
        if (strcmp(base ? base + 1 : argv[0], "rm") == 0)
            return play_rm(argv[argc - 1]);
        if (argc == 3 && strcmp(argv[1], "service-run") == 0)
            return play_service(argv[2]);
    }
    int failed = 0, ran = 0;
    for (size_t i = 0; i < count; i++)
        if (argc < 2 || strstr(cases[i].name, argv[1])) {
            failed += run_case(&cases[i]);
            ran++;
        }
    if (ran == 0) {
        fprintf(stderr, "%s: no case has %s in its name\n", title, argv[1]);
        return 2;
    }
    if (!failed)
        printf("%s: all cases passed\n", title);
    return failed != 0;
}

#endif
