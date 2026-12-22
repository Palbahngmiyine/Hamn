/*
 * The commands that change a service (service/control.h, service/start.h and
 * service/prepare.h) without launchd, a VM or an image.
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
    static char texts[4][32768];
    static int next;
    next = (next + 1) % 4;
    int fd = open(path, O_RDONLY);
    ssize_t length = fd < 0 ? 0 : read(fd, texts[next], sizeof(texts[0]) - 1);
    texts[next][length < 0 ? 0 : length] = '\0';
    if (fd >= 0)
        close(fd);
    return texts[next];
}

static void die_here(int line, const char *what)
{
    fprintf(stderr, "%s:%d: %s: %s\nerrno: %s\nlast error: %s\nlog:\n%s\n"
            "launchctl:\n%s\n", __FILE__, line, current, what, strerror(errno),
            log_last_error(), text_of(at("log")), text_of(at("calls")));
    abort();
}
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
 * started belongs to root, as it does for some ms on a real Mac. */
int fake_proc_start_identity(pid_t pid, uint64_t *sec, uint64_t *usec)
{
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

/* service-run NAME, started by launchd with FAKE_ALWAYS for a service that
 * never sleeps. The plan is one word:
 *   ready    answers, and runs until it is stopped
 *   refused  refuses, and stays as after a refusal
 *   failed   fails, and ends
 *   silent   ends without a result
 *   late     waits for FAKE/go before it asks for the lifecycle lock
 *   hold     waits for FAKE/go with the lock, then answers
 *   asked    ends without a result when it was asked, and else is ready */
static int play_service(const char *name)
{
    char reason[SERVICE_REASON_CAP], token[SERVICE_START_TOKEN_CAP], plan[32];
    struct service_definition definition;
    struct vm_lifecycle_lock lock;
    snprintf(plan, sizeof(plan), "%s", text_of(at("plan-%s", name)));
    setenv("FAKE_VM_FILE", vm_file(name), 1);
    REQUIRE(service_definition_read(name, &definition, NULL, reason) == 0);
    int asked = service_start_request_present(definition.dir) == 1;
    put(at("began-%s", name), asked ? "asked" : "not asked");
    if (!asked && !getenv("FAKE_ALWAYS"))
        return 0;
    if (strcmp(plan, "late") == 0) {
        /* The next one is an ordinary one. */
        put(at("plan-%s", name), "ready");
        put(at("late-%s", name), "");
        wait_for(at("go"), 1);
    }
    REQUIRE(vm_lifecycle_lock_acquire(name, &lock) == 0);
    REQUIRE(service_start_request_take(definition.dir, token) >= 0);
    put(at("holds-%s", name), "");
    if (strcmp(plan, "hold") == 0)
        wait_for(at("go"), 1);
    if (strcmp(plan, "silent") == 0)
        return 1;
    struct service_outcome outcome = {
        .result = SERVICE_RESULT_READY, .time_ms = 1 };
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
    int code = asked_code(command);
    if (strcmp(command, "bootstrap") == 0) {
        char label[128];
        const char *plist = text_of(argv[3]);
        if (code)
            return code;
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
    enum service_image_status status = docker_vm(error, cap);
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
    enum service_image_status status = docker_vm(error, cap);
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
    (void)deadline_ms, (void)error, (void)cap;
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
    (void)docker_profile, (void)deadline_ms, (void)error, (void)cap;
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, directory);
    if (!there(path)) {
        put(path, "data");
        REQUIRE(truncate(path, (off_t)data_gib << 30) == 0);
    }
    return SERVICE_IMAGE_OK;
}

/* Notes what is used, and removes the disks of the services that are not. */
enum service_image_status service_image_sweep(
    const struct service_image_use *used, size_t count, uint64_t deadline_ms,
    char *error, size_t cap)
{
    char text[4096] = "";
    (void)deadline_ms, (void)error, (void)cap;
    for (size_t i = 0; i < count; i++) {
        char line[256];
        snprintf(line, sizeof(line), "%s %c %s\n", used[i].service,
                 used[i].image_id[70], used[i].root_disk);
        strlcat(text, line, sizeof(text));
    }
    put(at("swept"), text);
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
    int rc = service_control_start(name, &report);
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

static int run_uninstall(const char *unused)
{
    (void)unused;
    return hamn_control_uninstall(1);
}

static int run_sweep(const char *unused)
{
    (void)unused;
    log_set_error("the reason of another command");
    purge_sweep();
    REQUIRE(strcmp(log_last_error(), "the reason of another command") == 0);
    return OK;
}

static int run_count(const char *unused)
{
    (void)unused;
    return service_control_count();
}

static int run_end_all(const char *unused)
{
    (void)unused;
    struct service_list ended;
    int rc = service_control_end_all(&ended);
    service_list_free(&ended);
    return rc;
}

/* FAKE/definition-<name>, with the image ID in FAKE/given for a caller that
 * built the image. */
static int run_apply(const char *name)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s", at("definition-%s", name));
    if (!there(at("given")))
        return hamn_control_apply(name, path, 0, &command_output);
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
static char said[8192], why[4096];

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

static void apply(const char *name, const char *extra)
{
    write_definition(name, extra);
    REQUIRE(finish(begin(run_apply, name)) == OK);
    put(at("plan-%s", name), "ready");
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

static int calls(const char *command)
{
    int count = 0;
    char start[64];
    snprintf(start, sizeof(start), "%s ", command);
    const char *text = text_of(at("calls"));
    for (const char *line = text; line && *line;
         line = strchr(line, '\n') ? strchr(line, '\n') + 1 : NULL)
        count += strncmp(line, start, strlen(start)) == 0;
    return count;
}

static void forget_calls(void)
{
    unlink(at("calls"));
}

/* ---- vm start ---- */

static void a_new_service_is_registered_and_answers(void)
{
    char listen[128];
    snprintf(listen, sizeof(listen), "  listen: 127.0.0.1:%d\n  protocol: tcp\n"
             SLEEPS, port);
    apply("web", listen);
    setenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "77", 1);
    EXPECT(run_start, "web", OK, NULL);
    unsetenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB");
    REQUIRE(registered("web") && listed("web"));
    REQUIRE(strstr(text_of(HAMN("web/service-admission.json")), "\"77\""));
    REQUIRE(!there(HAMN("web/service-start.json")));
    REQUIRE(strstr(text_of(HAMN("web/operation.json")), "\"completed\""));
    REQUIRE(strstr(text_of(at("job-%s", job("web").label)), program));
    REQUIRE(calls("bootstrap") == 1 && calls("bootout") == 0);
    /* It runs: nothing changes, not even the limits. */
    forget_calls();
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(calls("print") == 1 && calls("kickstart") == 0);
    REQUIRE(there(HAMN("web/service-admission.json")));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    NOT_OPEN("web");
    /* Stopping again is fine, and starting works again. */
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(!there(HAMN("web/service-admission.json")));
}

static int listener(void)
{
    struct sockaddr_in address = { .sin_family = AF_INET,
        .sin_port = htons((uint16_t)port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int fd = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    REQUIRE(setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on)) == 0);
    REQUIRE(bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0 &&
            listen(fd, 1) == 0);
    return fd;
}

static void an_address_in_use_is_refused_only_at_the_registration(void)
{
    char listen[128];
    snprintf(listen, sizeof(listen), "  listen: 127.0.0.1:%d\n  protocol: tcp\n"
             SLEEPS, port);
    apply("web", listen);
    int fd = listener();
    EXPECT(run_start, "web", FAILED, "another program uses 127.0.0.1:");
    NOT_OPEN("web");
    REQUIRE(calls("bootstrap") == 0);
    close(fd);
    EXPECT(run_start, "web", OK, NULL);
    /* The service sleeps; now launchd has the address. */
    pid_t pid = atoi(text_of(at("pid-%s", job("web").label)));
    REQUIRE(kill(pid, SIGTERM) == 0);
    wait_for(vm_file("web"), 0);
    fd = listener();
    forget_calls();
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(calls("bootstrap") == 0 && calls("kickstart -k") == 1);
    close(fd);
}

/* A service that is registered, without a process. */
static void asleep(const char *name)
{
    EXPECT(run_start, name, OK, NULL);
    pid_t pid = atoi(text_of(at("pid-%s", job(name).label)));
    REQUIRE(kill(pid, SIGTERM) == 0);
    wait_for(vm_file(name), 0);
    forget_calls();
}

static void a_vm_that_is_stopping_is_waited_for(void)
{
    apply("web", SLEEPS);
    asleep("web");
    put(vm_file("web"), "stopping 5 off");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(calls("kickstart -k") == 1);
    /* A connection came, and it runs on. */
    forget_calls();
    put(vm_file("web"), "stopping 5 running");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(calls("kickstart") == 0);
    /* Neither: nothing is changed. */
    put(vm_file("web"), "unverified");
    EXPECT(run_start, "web", FAILED, "neither runs nor stops");
    REQUIRE(calls("kickstart") == 0 && registered("web"));
    REQUIRE(!there(HAMN("web/service-start.json")));
}

static void a_failure_ends_only_the_own_registration(void)
{
    static const struct { const char *plan; int rc; const char *reason; }
    ends[] = {
        { "refused", REFUSED, "the Mac has no room for it" },
        { "failed", FAILED, "its port did not open in time (exit 3): nothing "
                            "on port 80; open in the VM: 3000" },
        { "silent", FAILED, "ended without a result" },
    };
    apply("web", SLEEPS);
    for (int i = 0; i < 3; i++) {
        put(at("plan-web"), ends[i].plan);
        EXPECT(run_start, "web", ends[i].rc, ends[i].reason);
        NOT_OPEN("web");
        REQUIRE(i > 0 || strstr(said, "\"admission\":\"refused\""));
    }
    put(at("plan-web"), "ready");
    asleep("web"); /* and leaves a good result, which must not count now */
    for (int i = 0; i < 3; i++) {
        put(at("plan-web"), ends[i].plan);
        EXPECT(run_start, "web", ends[i].rc, ends[i].reason);
        REQUIRE(registered("web") && listed("web") &&
                !there(HAMN("web/service-start.json")));
    }
    REQUIRE(calls("bootout") == 0 && calls("bootstrap") == 0);
}

/* What reads the start of the process must not take it for one that has ended:
 * the start would fail, and end the registration under the living process. */
static void a_process_that_still_belongs_to_root_is_waited_for(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "late");
    put(at("foreign"), "3");
    pid_t start = begin(run_start, "web");
    wait_for(at("late-web"), 1);
    wait_for(at("foreign"), 0);
    put(at("go"), "");
    REQUIRE(finish(start) == OK && registered("web"));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    /* One that never can be read is no process to wait for. */
    put(at("foreign"), "1000000");
    EXPECT(run_start, "web", FAILED, "cannot tell whether process");
    unlink(at("foreign"));
    NOT_OPEN("web");
}

static void a_step_that_fails_leaves_nothing_open(void)
{
    apply("web", SLEEPS);
    setenv("HAMN_ADMISSION_MEMORY_PRESSURE", "none", 1);
    EXPECT(run_start, "web", FAILED, "HAMN_ADMISSION_MEMORY_PRESSURE");
    unsetenv("HAMN_ADMISSION_MEMORY_PRESSURE");
    NOT_OPEN("web");
    put(at("no-kit"), "");
    EXPECT(run_start, "web", FAILED, "without a boot kit");
    unlink(at("no-kit"));
    NOT_OPEN("web");
    REQUIRE(unlink(converted(ID_A)) == 0);
    EXPECT(run_start, "web", FAILED, "run vm apply");
    NOT_OPEN("web");
    REQUIRE(calls("bootstrap") == 0);
    /* The same definition brings the image back. */
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strstr(said, "\"none\"") && there(converted(ID_A)));
    put(at("print-rc"), "1");
    EXPECT(run_start, "web", FAILED, "cannot tell whether service web");
    unlink(at("print-rc"));
    NOT_OPEN("web");
    put(at("bootstrap-rc"), "125");
    EXPECT(run_start, "web", FAILED, "graphical login session");
    unlink(at("bootstrap-rc"));
    NOT_OPEN("web");
    put(at("kickstart-rc"), "9");
    EXPECT(run_start, "web", FAILED, "launchd did not start");
    unlink(at("kickstart-rc"));
    NOT_OPEN("web");
    /* A request that cannot be written. */
    REQUIRE(mkdir(HAMN("web/service-start.json"), 0700) == 0);
    EXPECT(run_start, "web", FAILED, "of service web");
    REQUIRE(rmdir(HAMN("web/service-start.json")) == 0);
    NOT_OPEN("web");
    EXPECT(run_start, "web", OK, NULL);
}

static void a_start_that_is_cancelled_undoes_itself(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "hold");
    pid_t start = begin(run_start, "web");
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(start, SIGTERM) == 0);
    REQUIRE(finish(start) == CANCELLED);
    NOT_OPEN("web");
    /* One that was registered before goes on waking. */
    put(at("plan-web"), "ready");
    asleep("web");
    put(at("plan-web"), "hold");
    unlink(at("holds-web"));
    start = begin(run_start, "web");
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(start, SIGINT) == 0);
    REQUIRE(finish(start) == CANCELLED);
    REQUIRE(registered("web"));
    put(at("go"), "");
    wait_for(vm_file("web"), 1);
}

static void a_second_start_shares_the_result_of_the_first(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "hold");
    pid_t first = begin(run_start, "web");
    wait_for(at("holds-web"), 1);
    pid_t second = begin(run_start, "web");
    put(at("go"), "");
    REQUIRE(finish(first) == OK && finish(second) == OK);
    REQUIRE(calls("kickstart") == 1);
}

/* The second one gets the lock before the process of the first one, which it
 * ends. The first one must not end the registration then. */
static void a_start_that_was_taken_over_does_not_undo_the_other(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "late");
    pid_t first = begin(run_start, "web");
    wait_for(at("late-web"), 1);
    pid_t second = begin(run_start, "web");
    int second_rc = finish(second), first_rc = finish(first);
    REQUIRE(second_rc == OK && first_rc == OK);
    REQUIRE(registered("web") && listed("web") && there(vm_file("web")));
    REQUIRE(calls("bootout") == 0);
}

/* Until a process has given the lifecycle lock of name back, which then is this
 * one's. */
static struct vm_lifecycle_lock take_lock(const char *name)
{
    struct vm_lifecycle_lock lock;
    REQUIRE(vm_lifecycle_lock_acquire_within(name, &lock,
                &(struct vm_wait){ .timeout_ms = 30000 }) == 0);
    return lock;
}

/* db is stopped and opened again, as a target that sleeps, while its first
 * start stands still. Nothing but the property list tells the two
 * registrations apart: an idle target has neither a request nor a result. */
static void a_start_does_not_undo_a_later_registration(void)
{
    apply("db", SLEEPS);
    apply("web", SLEEPS "  connects: [db]\n");
    put(at("plan-db"), "late");
    pid_t first = begin(run_start, "db");
    wait_for(at("late-db"), 1);
    /* From then on it waits for the result. */
    struct vm_lifecycle_lock lock = take_lock("db");
    REQUIRE(kill(first, SIGSTOP) == 0);
    int status;
    REQUIRE(waitpid(first, &status, WUNTRACED) == first && WIFSTOPPED(status));
    vm_lifecycle_lock_release(&lock);
    EXPECT(hamn_control_stop, "db", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(strstr(said, "{\"name\":\"db\",\"result\":\"registered\""));
    REQUIRE(kill(first, SIGCONT) == 0);
    REQUIRE(finish(first) == FAILED &&
            strstr(why, "was stopped while it started"));
    REQUIRE(registered("db") && listed("db") && there(job("db").plist));
}

/* Also for the commands that were begun meanwhile and inherited it. */
static void unlock(int lock)
{
    REQUIRE(flock(lock, LOCK_UN) == 0 && close(lock) == 0);
}

static int run_whole_start(const char *name)
{
    return hamn_control_start(name, 0, 0, 0, &command_output);
}

static void targets_are_opened_first_and_stay(void)
{
    apply("redis", SLEEPS);
    apply("db", "  connects: [redis]\n");
    apply("store", "");
    apply("web", SLEEPS "  connects: [db, store]\n");
    put(at("plan-store"), "failed");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(strstr(said, "{\"targets\":[{\"name\":\"redis\",\"result\":"
                         "\"registered\",\"message\":null},{\"name\":\"db\","
                         "\"result\":\"ready\",\"message\":null},{\"name\":"
                         "\"store\",\"result\":\"failed\",\"message\":"
                         "\"service store did not answer"));
    REQUIRE(!there(at("holds-redis")) && !there(vm_file("redis")));
    REQUIRE(registered("redis") && registered("db") && registered("store"));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(registered("redis") && there(vm_file("db")));
    /* They are open: their limits stay, and web alone fails. */
    put(at("plan-web"), "failed");
    setenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "5", 1);
    EXPECT(run_start, "web", FAILED, "did not answer");
    unsetenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB");
    REQUIRE(!there(HAMN("db/service-admission.json")));
    NOT_OPEN("web");
    REQUIRE(registered("redis") && registered("db") && registered("store"));
    /* What became of them is told in every case. */
    EXPECT(run_whole_start, "web", FAILED, "did not answer");
    REQUIRE(strstr(said, "{\"startedTargets\":[{\"name\":\"redis\",") == said);
    put(at("plan-web"), "refused");
    EXPECT(run_whole_start, "web", REFUSED, "no room");
    REQUIRE(strstr(said, "\"admission\":\"refused\"") &&
            strstr(said, "\"startedTargets\":[{"));
    put(at("plan-web"), "ready");
    EXPECT(run_whole_start, "web", OK, NULL);
    REQUIRE(strstr(said, "\"kind\":\"Service\"") &&
            strstr(said, "\"startedTargets\":[{"));
}

static void memory_that_cannot_be_there_at_once_is_a_warning(void)
{
    apply("db", SLEEPS "  memoryMiB: 1048576\n");
    apply("web", SLEEPS "  memoryMiB: 1048576\n  connects: [db]\n");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(strstr(said, "\"warnings\":[\"service web and the services it "
                         "connects to have 2097152 MiB"));
}

static int run_begin_replacement(const char *name)
{
    char reason[SERVICE_REASON_CAP];
    return service_replacement_begin(name, 0, reason) == 0 ? OK : FAILED;
}

static void an_interrupted_replacement_ends_when_the_service_answers(void)
{
    apply("web", SLEEPS);
    EXPECT(run_begin_replacement, "web", OK, NULL);
    put(at("plan-web"), "failed");
    EXPECT(run_start, "web", FAILED, NULL);
    REQUIRE(there(HAMN("web/service-replacement.json")));
    put(at("plan-web"), "ready");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(!there(HAMN("web/service-replacement.json")));
}

/* ---- vm stop ---- */

static void a_stop_ends_a_wake(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "hold");
    pid_t start = begin(run_start, "web");
    wait_for(at("holds-web"), 1);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(finish(start) == FAILED &&
            strstr(why, "was stopped while it started"));
    NOT_OPEN("web");
}

/* A vm start registers after the stop has looked, and its process has the lock
 * that the stop waits for. Nothing but a second end of the registration gets
 * the stop any further. */
static void a_stop_ends_a_registration_that_came_after_its_first_look(void)
{
    apply("web", SLEEPS);
    struct vm_lifecycle_lock lock;
    REQUIRE(vm_lifecycle_lock_acquire("web", &lock) == 0);
    /* The process: it has inherited the lock, and dies by SIGTERM. */
    pid_t holder = fork();
    REQUIRE(holder >= 0);
    if (holder == 0) {
        for (;;)
            pause();
    }
    close(lock.fd);
    pid_t stop = begin(hamn_control_stop, "web");
    wait_for(at("calls"), 1);
    int lookers = open(at("launchd.lock"), O_RDWR);
    REQUIRE(lookers >= 0 && flock(lookers, LOCK_EX) == 0);
    char text[16];
    snprintf(text, sizeof(text), "%d", (int)holder);
    put(at("pid-%s", job("web").label), text);
    put(at("job-%s", job("web").label), "");
    close(lookers);
    int status;
    REQUIRE(waitpid(holder, &status, 0) == holder && WIFSIGNALED(status));
    REQUIRE(finish(stop) == OK && calls("bootout") >= 1);
    NOT_OPEN("web");
}

static void what_is_not_known_to_be_stopped_is_not_touched(void)
{
    char before[PATH_MAX];
    apply("web", SLEEPS "  data: {mountPoint: /data, sizeGiB: 1}\n");
    snprintf(before, sizeof(before), "%s", root_disk("web"));
    put(vm_file("web"), "unverified");
    EXPECT(hamn_control_stop, "web", FAILED, "not known to have ended");
    EXPECT(hamn_control_delete, "web", FAILED, "not known to have ended");
    EXPECT(run_purge, "web", UNCERTAIN, "not known to have ended");
    EXPECT(hamn_control_reset, "web", FAILED, "not known to have ended");
    REQUIRE(there(before) && strcmp(before, root_disk("web")) == 0 &&
            !there(HAMN("web/deleted")) && there(HAMN("web/data.img")));
    /* The disk that the reset had made is gone again. */
    REQUIRE(root_disks("web") == 1);
    /* The owner is gone, but the process of macOS still writes to a disk. */
    unlink(vm_file("web"));
    const char *const disks[] = { before, HAMN("web/data.img") };
    for (int i = 0; i < 2; i++) {
        int disk = open(disks[i], O_RDWR);
        REQUIRE(disk >= 0 && flock(disk, LOCK_EX) == 0);
        EXPECT(hamn_control_stop, "web", FAILED, "is still in use");
        EXPECT(hamn_control_reset, "web", FAILED, "is still in use");
        EXPECT(run_purge, "web", UNCERTAIN, "is still in use");
        REQUIRE(there(before) && root_disks("web") == 1);
        close(disk);
        EXPECT(hamn_control_stop, "web", OK, NULL);
    }
    /* launchd does not let go. */
    EXPECT(run_start, "web", OK, NULL);
    put(at("print-rc"), "1");
    EXPECT(hamn_control_delete, "web", FAILED, "cannot tell");
    unlink(at("print-rc"));
    REQUIRE(there(before) && !there(HAMN("web/deleted")));
}

/* ---- vm delete and vm reset ---- */

static void a_service_that_others_use_is_not_deleted(void)
{
    apply("db", SLEEPS);
    apply("web", SLEEPS "  connects: [db]\n");
    EXPECT(run_start, "web", OK, NULL);
    forget_calls();
    EXPECT(hamn_control_delete, "db", CONFLICT, "connect to it: web");
    EXPECT(run_purge, "db", CONFLICT, "connect to it: web");
    REQUIRE(calls("bootout") == 0 && registered("db") &&
            there(root_disk("db")));
    /* A stop is allowed, and says who will miss it. */
    EXPECT(hamn_control_stop, "db", OK, NULL);
    REQUIRE(strstr(text_of(at("log")), "these services connect to it: web"));
    EXPECT(hamn_control_delete, "web", OK, NULL);
    EXPECT(hamn_control_delete, "db", OK, NULL);
}

static void a_deleted_service_keeps_its_data_and_comes_back(void)
{
    char disk[PATH_MAX];
    apply("web", SLEEPS "  data: {mountPoint: /data, sizeGiB: 1}\n");
    EXPECT(run_begin_replacement, "web", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    snprintf(disk, sizeof(disk), "%s", root_disk("web"));
    put(disk, "written by the service");
    EXPECT(hamn_control_delete, "web", OK, NULL);
    NOT_OPEN("web");
    REQUIRE(!there(disk) && there(HAMN("web/deleted")) &&
            there(HAMN("web/data.img")) && there(HAMN("web/config.yaml")) &&
            !there(HAMN("web/service-replacement.json")));
    REQUIRE(strcmp(text_of(at("swept")), "") == 0);
    REQUIRE(strstr(text_of(at("log")), HAMN("web/data.img")));
    EXPECT(run_start, "web", FAILED, "is deleted");
    EXPECT(hamn_control_reset, "web", FAILED, "is deleted");
    EXPECT(hamn_control_delete, "web", OK, NULL);
    put(HAMN("web/data.img"), "kept");
    REQUIRE(truncate(HAMN("web/data.img"), 1 << 30) == 0);
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strstr(said, "\"create\"") && !there(HAMN("web/deleted")));
    REQUIRE(strcmp(text_of(root_disk("web")), "from the image") == 0 &&
            strcmp(text_of(HAMN("web/data.img")), "kept") == 0);
    EXPECT(run_start, "web", OK, NULL);
    EXPECT(run_purge, "web", OK, NULL);
    REQUIRE(!there(HAMN("web")) && !registered("web") && !listed("web"));
    REQUIRE(strcmp(text_of(at("swept")), "") == 0);
}

static void a_service_that_cannot_be_read_can_be_stopped_and_purged(void)
{
    apply("web", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    apply("db", SLEEPS);
    put(HAMN("web/config.yaml"), "kind: Service\nport: [\n");
    EXPECT(hamn_control_delete, "web", FAILED, "vm delete --purge");
    REQUIRE(registered("web"));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    NOT_OPEN("web");
    /* It may connect to db; two of them do not block each other. */
    EXPECT(run_purge, "db", FAILED, "profile web may be a service");
    EXPECT(hamn_control_delete, "db", FAILED, "profile web may be a service");
    put(HAMN("db/config.yaml"), "kind: Service\nport: [\n");
    EXPECT(run_purge, "web", OK, NULL);
    EXPECT(run_purge, "db", OK, NULL);
    REQUIRE(!there(HAMN("web")) && !there(HAMN("db")));
}

/* What is left of a config.yaml after it was cut off, or edited by hand. */
static const char *const damaged[] = {
    "apiVersion: hamn/v1\n", "[", "", "\n", "# web\n",
    "kind: Service\nport: [\n",
};
enum { DAMAGED = sizeof(damaged) / sizeof(damaged[0]) };

static void a_service_is_known_without_its_kind(void)
{
    for (int i = 0; i < DAMAGED; i++) {
        apply("web", SLEEPS "  data: {mountPoint: /data, sizeGiB: 1}\n");
        EXPECT(run_start, "web", OK, NULL);
        put(HAMN("web/config.yaml"), damaged[i]);
        EXPECT(run_sweep, "", OK, NULL);
        REQUIRE(registered("web") && there(vm_file("web")));
        EXPECT(run_start, "web", FAILED, "profile web");
        EXPECT(run_apply, "web", FAILED, "cannot read the configuration of");
        EXPECT(hamn_control_reset, "web", FAILED, "profile web");
        EXPECT(hamn_control_stop, "web", OK, NULL);
        NOT_OPEN("web");
        REQUIRE(!there(vm_file("web")));
        /* It says so as often as it is asked, and nothing else tells. */
        EXPECT(hamn_control_stop, "web", OK, NULL);
        EXPECT(run_purge, "web", OK, NULL);
        REQUIRE(!there(HAMN("web")));
    }
}

/* The sweep that follows a change of another service has no use for its disk,
 * but the user may repair the file. */
static void a_damaged_service_keeps_its_disks(void)
{
    char disk[PATH_MAX];
    for (int i = 0; i < DAMAGED; i++) {
        apply("db", SLEEPS);
        apply("web", SLEEPS);
        snprintf(disk, sizeof(disk), "%s", root_disk("web"));
        unlink(at("swept"));
        put(HAMN("web/config.yaml"), damaged[i]);
        EXPECT(run_purge, "db", FAILED, "profile web may be a service");
        put(HAMN("db/config.yaml"), damaged[i]);
        EXPECT(run_purge, "db", OK, NULL);
        REQUIRE(there(disk) && !there(at("swept")));
        EXPECT(run_purge, "web", OK, NULL);
    }
}

static int logged(const char *text)
{
    int count = 0;
    for (const char *from = text_of(at("log")); (from = strstr(from, text));
         from++)
        count++;
    return count;
}

/* Until so many commands wait for the registration lock. */
static void wait_until_waiting(int commands)
{
    for (int i = 0; logged("waiting for another change of a service") <
                    commands; i++) {
        REQUIRE(i < 3000);
        usleep(10 * 1000);
    }
}

/* Both have seen the service before they wait for each other. */
static void the_second_of_two_purges_finds_nothing_left(void)
{
    apply("web", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    struct service_registration_lock lock;
    REQUIRE(service_registration_lock_acquire(&lock) == 0);
    pid_t one = begin(run_purge, "web"), two = begin(run_purge, "web");
    wait_until_waiting(2);
    unlock(lock.fd);
    REQUIRE(finish(one) == OK);
    int absent = strcmp(said, "absent") == 0;
    REQUIRE(finish(two) == OK);
    absent += strcmp(said, "absent") == 0;
    REQUIRE(absent == 1 && logged("does not exist; nothing to delete") == 1);
    REQUIRE(!there(HAMN("web")));
}

static void remove_folder(const char *path)
{
    REQUIRE(removefileat(AT_FDCWD, path, NULL, REMOVEFILE_RECURSIVE) == 0);
}

/* What another purge does while a command waits, in the order that the waiting
 * one would not notice. */
static void a_command_looks_again_once_it_has_waited(void)
{
    struct service_registration_lock registration;
    apply("web", SLEEPS);
    struct vm_lifecycle_lock lock = take_lock("web");
    pid_t stop = begin(hamn_control_stop, "web");
    wait_for(at("calls"), 1);
    remove_folder(HAMN("web"));
    unlock(lock.fd);
    REQUIRE(finish(stop) == FAILED &&
            strstr(why, "profile web does not exist"));
    REQUIRE(!there(HAMN("web")));
    /* A Docker VM took the name. */
    apply("web", SLEEPS);
    unlink(at("log"));
    REQUIRE(service_registration_lock_acquire(&registration) == 0);
    pid_t purge = begin(run_purge, "web");
    wait_until_waiting(1);
    remove_folder(HAMN("web"));
    REQUIRE(fs_mkdirs(HAMN("web"), 0700) == 0);
    put(HAMN("web/config.yaml"), "cpus: 2\n");
    unlock(registration.fd);
    REQUIRE(finish(purge) == FAILED && strstr(why, "not a service any more"));
    REQUIRE(there(HAMN("web/config.yaml")));
}

static void a_purge_waits_for_no_other_change(void)
{
    apply("web", SLEEPS);
    struct profile handle = { .name = "web", .kind = PROFILE_KIND_SERVICE };
    REQUIRE(profile_locate(&handle) == 0);
    int mutation = profile_mutation_lock(&handle);
    REQUIRE(mutation >= 0);
    EXPECT(run_purge, "web", FAILED, "mutation is running");
    REQUIRE(there(HAMN("web/config.yaml")));
    profile_mutation_unlock(mutation);
}

static void a_reset_changes_only_the_root_disk(void)
{
    char before[PATH_MAX], config[8192];
    apply("web", SLEEPS "  data: {mountPoint: /data, sizeGiB: 1}\n");
    EXPECT(run_start, "web", OK, NULL);
    snprintf(before, sizeof(before), "%s", root_disk("web"));
    snprintf(config, sizeof(config), "%s", text_of(HAMN("web/config.yaml")));
    put(before, "written by the service");
    put(HAMN("web/data.img"), "kept");
    /* Without the image nothing happens, and the service runs on. */
    REQUIRE(rename(converted(ID_A), at("aside")) == 0);
    EXPECT(hamn_control_reset, "web", FAILED, "vm apply with its definition");
    REQUIRE(registered("web") && there(vm_file("web")) &&
            strcmp(config, text_of(HAMN("web/config.yaml"))) == 0);
    REQUIRE(rename(at("aside"), converted(ID_A)) == 0);
    EXPECT(hamn_control_reset, "web", OK, NULL);
    NOT_OPEN("web");
    REQUIRE(strcmp(before, root_disk("web")) != 0 &&
            strcmp(text_of(root_disk("web")), "from the image") == 0 &&
            strcmp(text_of(HAMN("web/data.img")), "kept") == 0);
    REQUIRE(strstr(text_of(HAMN("web/operation.json")), "\"vm reset\""));
    /* The sweep knows the new one only. */
    REQUIRE(strstr(text_of(at("swept")), strrchr(root_disk("web"), '/') + 1) &&
            !strstr(text_of(at("swept")), strrchr(before, '/') + 1));
}

/* ---- vm apply ---- */

static void a_change_copies_the_root_disk_and_a_new_image_does_not(void)
{
    apply("web", SLEEPS);
    REQUIRE(strcmp(text_of(at("resolved")), "nginx") == 0);
    put(root_disk("web"), "written by the service");
    char before[PATH_MAX];
    snprintf(before, sizeof(before), "%s", root_disk("web"));
    apply("web", SLEEPS "  env: {A: b}\n");
    REQUIRE(strcmp(before, root_disk("web")) != 0 &&
            strcmp(text_of(root_disk("web")), "written by the service") == 0);
    apply("web", SLEEPS "  image: {profile: docker, reference: other}\n");
    REQUIRE(strcmp(text_of(root_disk("web")), "from the image") == 0);
    struct service_definition definition = stored("web");
    REQUIRE(strcmp(definition.image_id, ID_B) == 0);
    service_definition_free(&definition);
    /* Both sides of a replacement are in use. */
    EXPECT(run_begin_replacement, "web", OK, NULL);
    apply("web", SLEEPS);
    REQUIRE(strstr(text_of(at("swept")), "web a root-") &&
            strstr(text_of(at("swept")), "web b root-"));
}

static void a_service_that_ran_during_the_copy_is_not_replaced(void)
{
    char config[8192];
    apply("web", SLEEPS);
    snprintf(config, sizeof(config), "%s", text_of(HAMN("web/config.yaml")));
    write_definition("web", SLEEPS "  env: {A: b}\n");
    put(at("copy-waits"), "");
    pid_t change = begin(run_apply, "web");
    wait_for(at("copied"), 1);
    EXPECT(run_start, "web", OK, NULL);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(change) == CONFLICT &&
            strstr(why, "ran while its root disk was copied"));
    REQUIRE(strcmp(config, text_of(HAMN("web/config.yaml"))) == 0);
}

static void images_that_cannot_be_used_change_nothing(void)
{
    char off[128];
    write_definition("web", SLEEPS);
    snprintf(off, sizeof(off), "%d the Docker VM docker is not running",
             SERVICE_IMAGE_DOCKER_OFF);
    put(at("image-off"), off);
    EXPECT(run_apply, "web", FAILED, "docker is not running");
    snprintf(off, sizeof(off), "%d stopped", SERVICE_IMAGE_CANCELLED);
    put(at("image-off"), off);
    EXPECT(run_apply, "web", CANCELLED, NULL);
    unlink(at("image-off"));
    REQUIRE(!there(HAMN("web")));
    /* image.build needs an image that was built. */
    REQUIRE(mkdir(at("app"), 0700) == 0);
    put(at("app/Dockerfile"), "FROM scratch\n");
    write_definition("web", SLEEPS
                     "  image: {profile: docker, build: {context: app}}\n");
    EXPECT(run_apply, "web", INVALID, "cannot build an image yet");
    REQUIRE(!there(HAMN("web")));
    put(at("given"), ID_B);
    EXPECT(run_apply, "web", OK, NULL);
    struct service_definition definition = stored("web");
    REQUIRE(strcmp(definition.image_id, ID_B) == 0 && definition.build_context);
    service_definition_free(&definition);
}

static void folders_that_would_be_lost_are_a_warning(void)
{
    put(at("volume"), "/var/lib/data");
    write_definition("web", SLEEPS);
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strstr(said, "\"warnings\":[\"the image keeps data in "
                         "/var/lib/data (VOLUME)"));
    write_definition("web", SLEEPS "  data: {mountPoint: /var/lib/data2, "
                     "sizeGiB: 1}\n");
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strstr(said, "warnings"));
    write_definition("db", SLEEPS "  data: {mountPoint: /var/lib, "
                     "sizeGiB: 1}\n");
    EXPECT(run_apply, "db", OK, NULL);
    REQUIRE(!strstr(said, "warnings"));
}

/* Each of the two is fine beside what was there before. */
static void two_changes_cannot_make_a_cycle_together(void)
{
    apply("a", SLEEPS);
    apply("b", SLEEPS);
    write_definition("a", SLEEPS "  connects: [b]\n");
    write_definition("b", SLEEPS "  connects: [a]\n");
    put(at("convert-waits"), "");
    pid_t first = begin(run_apply, "a");
    wait_for(at("converting"), 1);
    pid_t second = begin(run_apply, "b");
    put(at("go"), "");
    int one = finish(first), two = finish(second);
    REQUIRE(one == OK && two == CONFLICT && strstr(why, "cycle"));
}

/* ---- What is left behind ---- */

static void registrations_without_a_service_end_with_the_next_list(void)
{
    char reason[SERVICE_REASON_CAP];
    /* Without services launchd is not asked, and nothing is created. */
    EXPECT(run_sweep, "", OK, NULL);
    REQUIRE(!there(at("calls")) && !there(HAMN(".locks")));
    apply("web", SLEEPS);
    apply("gone", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    EXPECT(run_start, "gone", OK, NULL);
    REQUIRE(removefileat(AT_FDCWD, HAMN("gone"), NULL,
                         REMOVEFILE_RECURSIVE) == 0);
    /* One that only its file shows, and one of another HOME. */
    struct service_job lost = job("lost");
    REQUIRE(fs_mkdirs(in_home("Library/LaunchAgents"), 0700) == 0);
    put(lost.login_plist, "");
    put(at("job-%s", lost.label), "");
    const char *other =
        in_home("Library/LaunchAgents/dev.hamn.service.00000000.web.plist");
    put(other, "");
    /* A try that fails has removed the file, but keeps the name. */
    put(at("print-rc"), "1");
    EXPECT(run_sweep, "", OK, NULL);
    unlink(at("print-rc"));
    REQUIRE(!there(lost.login_plist) && listed("lost") &&
            there(at("job-%s", lost.label)));
    put(at("old-kit"), "");
    EXPECT(run_sweep, "", OK, NULL);
    REQUIRE(registered("web") && listed("web") && there(vm_file("web")));
    REQUIRE(!there(at("job-%s", job("gone").label)) && !listed("gone"));
    REQUIRE(!there(at("job-%s", lost.label)) && !there(lost.login_plist));
    REQUIRE(there(other) && strcmp(text_of(at("old-kit")), "removed") == 0);
    /* A wake may use an old kit: its lock is held. */
    struct vm_lifecycle_lock lock;
    REQUIRE(vm_lifecycle_lock_acquire("web", &lock) == 0);
    EXPECT(run_sweep, "", OK, NULL);
    REQUIRE(strcmp(text_of(at("old-kit")), "in use") == 0);
    vm_lifecycle_lock_release(&lock);
    /* A definition that cannot be read may be a service's. */
    REQUIRE(service_registered_add("odd", reason) == 0);
    REQUIRE(fs_mkdirs(HAMN("odd"), 0700) == 0);
    put(HAMN("odd/config.yaml"), "[");
    forget_calls();
    EXPECT(run_sweep, "", OK, NULL);
    REQUIRE(listed("odd") && calls("bootout") == 0);
}

static void all_services_end_before_an_uninstall(void)
{
    EXPECT(run_count, "", OK, NULL);
    EXPECT(run_end_all, "", OK, NULL);
    REQUIRE(!there(at("calls")));
    apply("web", SLEEPS "  atLogin: true\n");
    apply("db", "");
    EXPECT(run_start, "web", OK, NULL);
    EXPECT(run_start, "db", OK, NULL);
    REQUIRE(there(job("web").login_plist));
    /* The list may be lost: a stopped or running service has its folder. */
    unlink(HAMN(".services.json"));
    const char *other =
        in_home("Library/LaunchAgents/dev.hamn.service.00000000.web.plist");
    put(other, "");
    REQUIRE(finish(begin(run_count, "")) == 2);
    REQUIRE(registered("web"));
    put(at("print-rc"), "1");
    EXPECT(run_end_all, "", FAILED, "cannot tell whether service");
    unlink(at("print-rc"));
    REQUIRE(registered("web") && registered("db"));
    EXPECT(run_end_all, "", OK, NULL);
    REQUIRE(!registered("web") && !registered("db") &&
            !there(job("web").login_plist) && there(other) &&
            !there(vm_file("web")));
}

/* It is written atomically, so only something else can have damaged it. Then it
 * may have named a job that nothing else names, which is the user's to know. */
static void a_damaged_list_is_named_and_can_be_removed(void)
{
    apply("web", SLEEPS);
    apply("db", SLEEPS);
    EXPECT(run_start, "db", OK, NULL);
    put(HAMN(".services.json"), "{");
    EXPECT(run_start, "web", FAILED, "remove ~/.hamn/.services.json");
    REQUIRE(!registered("web") && calls("bootstrap") == 1);
    EXPECT(run_uninstall, "", FAILED, "remove ~/.hamn/.services.json");
    REQUIRE(registered("db") && there(HAMN("web/config.yaml")));
    REQUIRE(unlink(HAMN(".services.json")) == 0);
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(unlink(HAMN(".services.json")) == 0);
    REQUIRE(symlink(program, at("path/rm")) == 0);
    EXPECT(run_uninstall, "", OK, NULL);
    REQUIRE(!registered("web") && !registered("db") && !there(in_home(".hamn")));
}

/* The services have ended, and a Docker VM is still being stopped: a vm start
 * must not open one of them again before the files go. */
static void nothing_is_opened_again_during_an_uninstall(void)
{
    apply("web", SLEEPS);
    apply("odd", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    EXPECT(run_start, "odd", OK, NULL);
    put(HAMN("odd/config.yaml"), "apiVersion: hamn/v1\n");
    REQUIRE(fs_mkdirs(HAMN("dev"), 0700) == 0);
    put(HAMN("dev/config.yaml"), "cpus: 2\n");
    REQUIRE(symlink(program, at("path/rm")) == 0);
    struct vm_lifecycle_lock dev = take_lock("dev"), web;
    pid_t uninstall = begin(run_uninstall, "");
    wait_for(HAMN(".services.json"), 0);
    int taken = vm_lifecycle_lock_try("web", &web) == 0;
    if (taken)
        vm_lifecycle_lock_release(&web);
    forget_calls();
    pid_t start = begin(run_start, "web");
    if (taken)
        REQUIRE(finish(start) == OK && registered("web"));
    unlock(dev.fd);
    REQUIRE(finish(uninstall) == OK);
    REQUIRE(!there(in_home(".hamn")) && !registered("web") &&
            !registered("odd"));
    REQUIRE(!taken && finish(start) == FAILED && calls("bootstrap") == 0);
    REQUIRE(!there(at("opened")));
}

static void two_homes_do_not_touch_each_other(void)
{
    char first[PATH_MAX], label[128];
    apply("web", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    snprintf(label, sizeof(label), "%s", job("web").label);
    snprintf(first, sizeof(first), "%s", getenv("HOME"));
    REQUIRE(mkdir(at("i"), 0700) == 0);
    setenv("HOME", at("i"), 1);
    REQUIRE(fs_mkdirs(HAMN(""), 0700) == 0);
    apply("web", SLEEPS);
    REQUIRE(strcmp(label, job("web").label) != 0 && !registered("web"));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_purge, "web", OK, NULL);
    REQUIRE(there(at("job-%s", label)));
    setenv("HOME", first, 1);
    REQUIRE(registered("web"));
}

static void docker_profiles_never_ask_launchd(void)
{
    int fd;
    REQUIRE(fs_mkdirs(HAMN("dev"), 0700) == 0);
    put(HAMN("dev/config.yaml"), "cpus: 2\n");
    EXPECT(hamn_control_stop, "dev", OK, NULL);
    EXPECT(hamn_control_reset, "dev", OK, NULL);
    EXPECT(hamn_control_delete, "dev", OK, NULL);
    EXPECT(run_purge, "dev", OK, NULL);
    /* Not even when its file is damaged. */
    for (int i = 0; i < DAMAGED - 1; i++) {
        REQUIRE(fs_mkdirs(HAMN("dev"), 0700) == 0);
        put(HAMN("dev/config.yaml"), damaged[i]);
        put(HAMN("dev/disk.img"), "");
        EXPECT(hamn_control_stop, "dev", FAILED, "configuration");
        EXPECT(run_purge, "dev", FAILED, "configuration");
    }
    REQUIRE((fd = open(at("calls"), O_RDONLY)) < 0);
    REQUIRE(!there(HAMN(".services.json")) &&
            !there(HAMN(".locks/.services.lock")));
}

static int run_start_sized(const char *name)
{
    return hamn_control_start(name, 2, 0, 0, &command_output);
}

static void a_size_for_a_service_is_refused(void)
{
    apply("web", SLEEPS);
    EXPECT(run_start_sized, "web", FAILED,
           "is a service, not a Docker VM; its settings are in its definition");
    REQUIRE(!there(HAMN("web/operation.json")) && !there(at("began-web")));
}

/* ---- Where launchd finds hamn ---- */

/* Runs path as `hamn program INVOCATION` and compares what it prints. */
static void program_is(const char *path, const char *invocation,
                       const char *expected)
{
    char output[PATH_MAX + 8];
    int truncated;
    REQUIRE(proc_run_bounded_checked((const char *const[]){ path, "program",
                                                            invocation, NULL },
                                     output, sizeof(output), &truncated,
                                     10000) == 0);
    /* A sanitizer may have written something before it. */
    size_t length = strlen(output), end = strlen(expected);
    if (length < end || strcmp(output + length - end, expected) != 0) {
        fprintf(stderr, "%s instead of %s\n", output, expected);
        REQUIRE(!"the expected program");
    }
}

static void the_registered_program_is_the_link_that_an_upgrade_changes(void)
{
    char one[PATH_MAX], two[PATH_MAX], link[PATH_MAX], expected[PATH_MAX + 8];
    static const char digits[] = "0123456789abcdef0123456789abcdef"
        "0123456789abcdef0123456789abcdef";
    REQUIRE(fs_mkdirs(at("d/.hamn-generations/%s-aaaaaa/bin", digits),
                      0755) == 0);
    REQUIRE(fs_mkdirs(at("d/.hamn-generations/%s-bbbbbb/bin", digits),
                      0755) == 0 && fs_mkdirs(at("bin"), 0755) == 0);
    snprintf(one, sizeof(one), "%s",
             at("d/.hamn-generations/%s-aaaaaa/bin/hamn", digits));
    snprintf(two, sizeof(two), "%s",
             at("d/.hamn-generations/%s-bbbbbb/bin/hamn", digits));
    snprintf(link, sizeof(link), "%s", at("bin/hamn"));
    REQUIRE(copyfile(program, one, NULL, COPYFILE_ALL) == 0 &&
            copyfile(program, two, NULL, COPYFILE_ALL) == 0);
    REQUIRE(symlink(two, link) == 0);
    /* The older one asks, as a TUI that was open during an upgrade does. */
    snprintf(expected, sizeof(expected), "0 %s", link);
    program_is(one, link, expected);
    program_is(two, link, expected);
    snprintf(expected, sizeof(expected), "1 %s", one);
    program_is(one, one, expected);
    /* A link that leads elsewhere is not the installation's. */
    REQUIRE(unlink(link) == 0 && symlink(program, link) == 0);
    program_is(one, link, expected);
}

/* ---- */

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

static const struct {
    const char *name;
    void (*run)(void);
} cases[] = {
#define CASE(function) { #function, function }
    CASE(a_new_service_is_registered_and_answers),
    CASE(an_address_in_use_is_refused_only_at_the_registration),
    CASE(a_vm_that_is_stopping_is_waited_for),
    CASE(a_failure_ends_only_the_own_registration),
    CASE(a_process_that_still_belongs_to_root_is_waited_for),
    CASE(a_step_that_fails_leaves_nothing_open),
    CASE(a_start_that_is_cancelled_undoes_itself),
    CASE(a_second_start_shares_the_result_of_the_first),
    CASE(a_start_that_was_taken_over_does_not_undo_the_other),
    CASE(a_start_does_not_undo_a_later_registration),
    CASE(targets_are_opened_first_and_stay),
    CASE(memory_that_cannot_be_there_at_once_is_a_warning),
    CASE(an_interrupted_replacement_ends_when_the_service_answers),
    CASE(a_stop_ends_a_wake),
    CASE(a_stop_ends_a_registration_that_came_after_its_first_look),
    CASE(what_is_not_known_to_be_stopped_is_not_touched),
    CASE(a_service_that_others_use_is_not_deleted),
    CASE(a_deleted_service_keeps_its_data_and_comes_back),
    CASE(a_service_that_cannot_be_read_can_be_stopped_and_purged),
    CASE(a_service_is_known_without_its_kind),
    CASE(a_damaged_service_keeps_its_disks),
    CASE(the_second_of_two_purges_finds_nothing_left),
    CASE(a_command_looks_again_once_it_has_waited),
    CASE(a_purge_waits_for_no_other_change),
    CASE(a_reset_changes_only_the_root_disk),
    CASE(a_change_copies_the_root_disk_and_a_new_image_does_not),
    CASE(a_service_that_ran_during_the_copy_is_not_replaced),
    CASE(images_that_cannot_be_used_change_nothing),
    CASE(folders_that_would_be_lost_are_a_warning),
    CASE(two_changes_cannot_make_a_cycle_together),
    CASE(registrations_without_a_service_end_with_the_next_list),
    CASE(all_services_end_before_an_uninstall),
    CASE(a_damaged_list_is_named_and_can_be_removed),
    CASE(nothing_is_opened_again_during_an_uninstall),
    CASE(two_homes_do_not_touch_each_other),
    CASE(docker_profiles_never_ask_launchd),
    CASE(a_size_for_a_service_is_refused),
    CASE(the_registered_program_is_the_link_that_an_upgrade_changes),
#undef CASE
};

/* In a child, so that a failure still leads to the end of its processes. */
static int run_case(size_t index)
{
    current = cases[index].name;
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
        cases[index].run();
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

int main(int argc, char **argv)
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
    int failed = 0;
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++)
        if (argc < 2 || strstr(cases[i].name, argv[1]))
            failed += run_case(i);
    if (!failed)
        puts("service control: all cases passed");
    return failed != 0;
}
