/*
 * vm apply --start (service/replace.h, requirement 12) without launchd, a VM
 * or an image: helpers/service_world.h plays those. And vm stop, vm delete and
 * vm reset, for what design 6.5 says of each of their steps.
 *
 * The versions of a service are called one, two and three (VERSION in env):
 * one runs before the command under test, two is what that applies, and three
 * never answers, so that it shows which version a later command goes back to.
 * Each leaves its first letter on the disks it ran with.
 *
 * at_every_step_* let a failure, SIGTERM or SIGKILL happen at each step of a
 * command, the steps of going back included. The steps are the calls below
 * that change something outside of the process or wait for a lock, those of
 * service/image.h, and each write of operation.json; the Makefile gives the
 * calls other names in the sources under test. For vm stop, vm delete and vm
 * reset each file that they remove is a step as well. A run looks at every
 * fourth step, from a random one on, since each takes some seconds; with
 * HAMN_TEST_ALL_STEPS set at all of them. HAMN_TEST_SEED repeats the random
 * choices of a run.
 */
#undef fs_write_file_atomic
#undef operation_begin
#undef service_definition_save
#undef service_registration_lock_acquire
#undef vm_lifecycle_lock_acquire_within
#undef profile_mutation_lock
#undef service_job_register
#undef service_job_unregister
#undef service_job_registered
#undef service_job_start
#undef service_disk_wait_free

#include "helpers/service_world.h"

#include <malloc/malloc.h>

#include "core/operation.h"
#include "service/failure.h"
#include "service/run_steps.h"

static uint32_t seed; /* printed when a run begins */

static unsigned choose(unsigned bound)
{
    seed = seed * 1664525u + 1013904223u;
    return (seed >> 16) % bound;
}

/* ---- Steps ---- */

static int went_back; /* by the command under test */

enum fault { FAULT_NONE, FAULT_FAILS, FAULT_TERM, FAULT_KILL,
             FAULT_WAITS /* for FAKE/go, and then goes on */ };

static struct {
    pid_t process; /* the command under test */
    int count;     /* of the steps it has made */
    int chosen;    /* where the fault is, from 1 */
    /* Unless NULL: only steps with the first name count, and only after one with
     * the second. */
    const char *only, *after;
    const char *until; /* what FAULT_WAITS waits for, FAKE/go when NULL */
    enum fault fault;
    /* The command is a vm stop, vm delete or vm reset: the steps that only
     * those have count too, and FAKE/reached gets a line for each step. */
    int ends;
} steps;

/* No process runs the service, and launchd does not know it: only then may a
 * command touch what the service is made of (design 6.5, 4 and 5). */
static void must_be_down(void)
{
    REQUIRE(!registered("web") && !there(vm_file("web")) &&
            !there(HAMN("web/service.plist")));
}

static void note_reached(const char *what)
{
    int fd = open(at("reached"), O_WRONLY | O_CREAT | O_APPEND, 0600);
    REQUIRE(fd >= 0 && dprintf(fd, "%s\n", what) > 0 && close(fd) == 0);
    if (strcmp(what, "/deleted") == 0 ||
        strcmp(what, "service_definition_save") == 0)
        must_be_down();
}

/* FAKE/step says which step the fault was at: without that file the command
 * ended before. */
static int step(const char *what)
{
    char text[128];
    if (getpid() != steps.process)
        return 0;
    if (steps.ends)
        note_reached(what);
    else if (strcmp(what, WORLD_VM_GONE) == 0 || strcmp(what, WORLD_SWEEP) == 0)
        return 0;
    if (steps.after) {
        if (strcmp(what, steps.after) == 0)
            steps.after = NULL;
        return 0;
    }
    if ((steps.only && strcmp(what, steps.only) != 0) ||
        ++steps.count != steps.chosen)
        return 0;
    snprintf(text, sizeof(text), "%d %s", steps.count, what);
    put(at("step"), text);
    if (steps.fault == FAULT_WAITS) {
        wait_for(at("%s", steps.until ? steps.until : "go"), 1);
        return 0;
    }
    if (steps.fault == FAULT_FAILS)
        logerr("injected");
    else
        kill(getpid(), steps.fault == FAULT_TERM ? SIGTERM : SIGKILL);
    errno = EIO;
    return steps.fault == FAULT_FAILS;
}

int step_fs_write_file_atomic(const char *path, const char *data, size_t length,
                              mode_t mode)
{
    const char *name = strrchr(path, '/');
    /* Only the way back writes this one itself. */
    went_back |= strcmp(name, "/config.yaml") == 0;
    return step(name) ? -1 : fs_write_file_atomic(path, data, length, mode);
}

int step_operation_begin(const struct profile *profile, const char *name)
{
    return step("operation_begin") ? -1 : operation_begin(profile, name);
}

int step_service_definition_save(const struct service_definition *definition,
                                 char version[SERVICE_VERSION_CAP],
                                 char reason[SERVICE_REASON_CAP])
{
    if (!step("service_definition_save"))
        return service_definition_save(definition, version, reason);
    version[0] = '\0';
    snprintf(reason, SERVICE_REASON_CAP, "injected");
    return -1;
}

int step_service_registration_lock_acquire(
    struct service_registration_lock *lock)
{
    lock->fd = -1;
    return step("service_registration_lock_acquire") ? -1 :
        service_registration_lock_acquire(lock);
}

int step_vm_lifecycle_lock_acquire_within(const char *name,
                                          struct vm_lifecycle_lock *lock,
                                          const struct vm_wait *wait)
{
    lock->fd = -1;
    return step("vm_lifecycle_lock_acquire_within") ? -1 :
        vm_lifecycle_lock_acquire_within(name, lock, wait);
}

int step_profile_mutation_lock(const struct profile *profile)
{
    return step("profile_mutation_lock") ? -1 : profile_mutation_lock(profile);
}

int step_service_disk_wait_free(const char *path, int timeout_ms,
                                char reason[SERVICE_REASON_CAP])
{
    if (!steps.ends || !step("service_disk_wait_free"))
        return service_disk_wait_free(path, timeout_ms, reason);
    snprintf(reason, SERVICE_REASON_CAP, "injected");
    return -1;
}

/* When FAKE/<file> is there, once: what a vm stop does before it has the
 * lifecycle lock, for which it then waits while the command goes on. */
static void stop_without_the_lock(const char *file,
                                  const struct service_job *job)
{
    if (unlink(at("%s", file)) != 0)
        return;
    pid_t command = getpid();
    fflush(NULL);
    pid_t stop = fork();
    REQUIRE(stop >= 0);
    if (stop == 0) {
        struct profile handle = { .name = "web" };
        /* Not the locks that the command holds. */
        for (int fd = 3; fd < 64; fd++)
            close(fd);
        REQUIRE(profile_locate(&handle) == 0 &&
                service_stop_begin(handle.dir) >= 0 &&
                service_job_unregister(job) == 0);
        put(at("stop-stands"), "");
        while (getppid() == command)
            usleep(5 * 1000);
        _exit(0);
    }
    wait_for(at("stop-stands"), 1);
}

int step_service_job_register(const struct service_job *job,
                              const struct service_job_settings *settings)
{
    if (step("service_job_register") ||
        service_job_register(job, settings) != 0)
        return -1;
    stop_without_the_lock("ended-at-once", job);
    return 0;
}

int step_service_job_unregister(const struct service_job *job)
{
    return step("service_job_unregister") ? -1 : service_job_unregister(job);
}

int step_service_job_registered(const struct service_job *job)
{
    return step("service_job_registered") ? -1 : service_job_registered(job);
}

int step_service_job_start(const struct service_job *job, int restart,
                           pid_t *pid)
{
    if (step("service_job_start"))
        return -1;
    stop_without_the_lock("ended-before-start", job);
    /* The same by a vm start that failed, and stands before that. */
    if (strcmp(job->name, "web") == 0 && unlink(at("undone-before-start")) == 0) {
        put(at("undo"), "");
        wait_for(at("job-%s", job->label), 0);
    }
    return service_job_start(job, restart, pid);
}

/* ---- Memory ---- */

/* From 1: the allocation of cJSON that fails, counted from the sweep after the
 * version before is back, where only the details are left to be made. */
static int lost_allocation;
static int is_lost, allocations;

static void *allocate(size_t size)
{
    return is_lost && ++allocations == lost_allocation ? NULL : malloc(size);
}

/* Keeps the memory, but not what was in it, so that whoever reads it after its
 * end is found out. */
static void release(void *memory)
{
    if (memory)
        memset(memory, 0x5a, malloc_size(memory));
}

/* ---- Writes that no name in the Makefile reaches ---- */

/* The renameat of fs_write_file_atomic in all of this program: core/operation.c
 * is the real one, and its writes are steps. */
int renameat(int from_directory, const char *from, int directory,
             const char *name)
{
    if ((strcmp(name, "operation.json") == 0 ||
         (steps.ends && strcmp(name, "state.json") == 0)) && step(name))
        return -1;
    if (strcmp(name, "swept") == 0 && went_back)
        is_lost = 1;
    return renameatx_np(from_directory, from, directory, name, 0);
}

#define LOGIN_PLIST "the property list for the login"
#define ROOT_DISK "the root disk"

/* Every removal of one file by name, as fs_unlink_if_exists does it. */
int unlink(const char *path)
{
    const char *name = strrchr(path, '/') ? strrchr(path, '/') + 1 : path;
    int is_login = strstr(path, "/LaunchAgents/") != NULL;
    int is_disk = strncmp(name, "root-", 5) == 0;
    if (steps.ends && getpid() == steps.process &&
        (is_login || strstr(path, "/.hamn/"))) {
        /* The one in use goes after the mark, and with nobody on it. */
        if (is_disk && strcmp(path, root_disk("web")) == 0) {
            must_be_down();
            REQUIRE(there(HAMN("web/deleted")));
        }
        if (step(is_login ? LOGIN_PLIST : is_disk ? ROOT_DISK : name))
            return -1;
    }
    return unlinkat(AT_FDCWD, path, 0);
}

#define LOOK_AT_PLIST "a look at the property list"

/* Counts as a step only for a case that asks for it. */
int lstat(const char *path, struct stat *status)
{
    const char *name = strrchr(path, '/');
    if (steps.only && strcmp(steps.only, LOOK_AT_PLIST) == 0 && name &&
        strcmp(name, "/service.plist") == 0)
        (void)step(LOOK_AT_PLIST);
    return fstatat(AT_FDCWD, path, status, AT_SYMLINK_NOFOLLOW);
}

/* ---- Commands ---- */

static unsigned remaining = 600;
static const char *built; /* the image that was built for the call, or NULL */

/* vm apply --start, with the fault that was chosen. */
static int run_replace(const char *name)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s", at("definition-%s", name));
    if (steps.fault)
        steps.process = getpid();
    world_step = step;
    if (lost_allocation)
        cJSON_InitHooks(&(cJSON_Hooks){ allocate, release });
    return hamn_control_apply(&(struct hamn_control_apply_request){
        .profile = name, .path = path, .start = 1, .image_id = built,
        .remaining_seconds = remaining }, &command_output);
}

/* vm start, with the fault that was chosen. */
static int run_start_with_steps(const char *name)
{
    steps.process = getpid();
    return run_start(name);
}

/* vm stop, with the fault that was chosen. */
static int run_stop_with_steps(const char *name)
{
    steps.process = getpid();
    return hamn_control_stop(name);
}

/* vm stop, vm delete or vm reset, with the fault that was chosen. */
static int (*ending)(const char *name);
static int run_ending(const char *name)
{
    steps.process = getpid();
    steps.ends = 1;
    world_step = step;
    return ending(name);
}

/* The next command with steps stands still before the step only, the nth of that
 * name after the step after, until FAKE/go is there. */
static void stand_before(const char *only, const char *after, int nth)
{
    unlink(at("step"));
    unlink(at("go"));
    steps.fault = FAULT_WAITS;
    steps.chosen = nth;
    steps.only = only;
    steps.after = after;
}

static pid_t begin_standing(int (*command)(const char *))
{
    pid_t pid = begin(command, "web");
    memset(&steps, 0, sizeof(steps));
    return pid;
}

static int run_dry(const char *name)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s", at("definition-%s", name));
    return hamn_control_apply(&(struct hamn_control_apply_request){
        .profile = name, .path = path, .dry_run = 1, .start = 1 },
        &command_output);
}

/* The definition of a version of web, with a data disk. It sleeps unless extra
 * mentions idleSeconds. */
static void define(const char *version, const char *extra)
{
    char text[512];
    snprintf(text, sizeof(text), "%s  data: {mountPoint: /data, sizeGiB: 1}\n"
             "  env: {VERSION: %s}\n%s",
             strstr(extra, "idleSeconds") ? "" : SLEEPS, version, extra);
    write_definition("web", text);
}
#define OTHER_IMAGE "  image: {profile: docker, reference: other}\n"

static void plan(const char *version, const char *what)
{
    put(at("plan-web-%s", version), what);
}

/* ---- What a command left ---- */

/* The member of the last command's output, NULL for none. It lives until the
 * next call. */
static const cJSON *told(const char *member)
{
    static cJSON *value;
    cJSON_Delete(value);
    value = cJSON_Parse(said);
    REQUIRE(cJSON_IsObject(value));
    return cJSON_GetObjectItemCaseSensitive(value, member);
}
#define TOLD(member, text)                                                    \
    do {                                                                      \
        char *print = cJSON_PrintUnformatted(told(member));                   \
        if (strcmp(print ? print : "absent", text) != 0) {                    \
            fprintf(stderr, "%s: %s\n", member, print ? print : "absent");    \
            die_here(__LINE__, text);                                         \
        }                                                                     \
        cJSON_free(print);                                                    \
    } while (0)

static int is_awake(void)
{
    return strcmp(text_of(vm_file("web")), "running") == 0;
}

static pid_t process_of(const char *name)
{
    return atoi(text_of(at("pid-%s", job(name).label)));
}

/* A connection has ended and the service is idle: its process stays with
 * launchd as a job, but the VM is gone. */
static void fall_asleep(void)
{
    REQUIRE(kill(process_of("web"), SIGTERM) == 0);
    wait_for(vm_file("web"), 0);
    for (int i = 0; kill(process_of("web"), 0) == 0; i++) {
        REQUIRE(i < 3000);
        usleep(5 * 1000);
    }
}

static int has_record(void)
{
    return there(HAMN("web/service-replacement.json"));
}

static char data_at(int offset)
{
    char byte = 0;
    int fd = open(HAMN("web/data.img"), O_RDONLY);
    REQUIRE(fd >= 0 && pread(fd, &byte, 1, offset) == 1);
    close(fd);
    return byte;
}

/* config.yaml and the bytes of its root disk belong together (12.7): no later
 * version ran on the disk of an earlier one. */
static void pair_is_whole(void)
{
    struct service_definition definition = stored("web");
    const char *version = service_map_get(&definition.env, "VERSION");
    const char *disk = text_of(root_disk("web"));
    REQUIRE(there(root_disk("web")) &&
            strncmp(disk, "from the image", 14) == 0);
    disk += 14;
    if (strcmp(version, "one") == 0)
        REQUIRE(disk[strspn(disk, "o")] == '\0');
    else if (strcmp(version, "two") == 0)
        REQUIRE(!strchr(disk, 't') || disk[strlen(disk) - 1] == 't');
    /* Nothing takes back what was written to the data disk, or loses it. */
    REQUIRE(data_at(0) == 'd' && data_at('o') == 'o');
    service_definition_free(&definition);
}

/* one, applied and in the given state. */
enum state { STATE_AWAKE, STATE_ASLEEP, STATE_STOPPED, STATES };
static char config_one[8192];

static void begin_with_one(enum state state)
{
    define("one", "");
    REQUIRE(finish(begin(run_replace, "web")) == OK);
    put(at("plan-web"), "ready");
    if (state == STATE_ASLEEP)
        fall_asleep();
    if (state == STATE_STOPPED)
        EXPECT(hamn_control_stop, "web", OK, NULL);
    snprintf(config_one, sizeof(config_one), "%s",
             text_of(HAMN("web/config.yaml")));
}

static int is_in_state(enum state state)
{
    return registered("web") == (state != STATE_STOPPED) &&
        is_awake() == (state == STATE_AWAKE);
}

static int is_one(void)
{
    return strcmp(text_of(HAMN("web/config.yaml")), config_one) == 0;
}

/* The version before is whole, in the state it had, and nothing else is left. */
static void one_is_back(enum state state)
{
    REQUIRE(is_one() && is_in_state(state) && !has_record() &&
            root_disks("web") == 1);
    pair_is_whole();
}

/* ---- Every step ---- */

/* After SIGKILL the service goes on by itself: until its process has answered
 * or ended. */
static void let_it_settle(void)
{
    pid_t pid = process_of("web");
    for (int i = 0; pid > 1 && kill(pid, 0) == 0 && !is_awake(); i++) {
        REQUIRE(i < 3000);
        usleep(5 * 1000);
    }
    /* Its VM runs a moment before the answer is recorded. */
    if (is_awake())
        wait_for(HAMN("web/service-result.json"), 1);
}

/* What the user does next. three fails, and the last version that answered
 * must be there again, in the state it was in. */
static void go_on(enum state state, int two_answered)
{
    char config[8192];
    snprintf(config, sizeof(config), "%s", text_of(HAMN("web/config.yaml")));
    int is_new = !is_one();
    if (choose(2) == 0) {
        /* 12.19: also when a later vm start of the new version fails. */
        int works = !is_new || strcmp(text_of(at("plan-web-two")), "ready") == 0;
        EXPECT(run_start, "web", works ? OK : FAILED, NULL);
        REQUIRE(has_record() == !works);
        REQUIRE(!works || root_disks("web") == 1);
        REQUIRE(strcmp(text_of(HAMN("web/config.yaml")), config) == 0);
        pair_is_whole();
        two_answered = is_new && works;
        /* The user asked for it to run. A start that failed counts as well
         * when it left the service registered, as the command that was killed
         * had; without that registration it undid itself. */
        if (works || registered("web"))
            state = STATE_AWAKE;
    } else if (two_answered) {
        state = STATE_AWAKE;
    }
    define("three", choose(2) ? OTHER_IMAGE : "");
    EXPECT(run_replace, "web", FAILED, "did not answer");
    TOLD("rolledBack", "true");
    TOLD("previousRunning", state == STATE_STOPPED ? "false" : "true");
    REQUIRE(two_answered ? strcmp(text_of(HAMN("web/config.yaml")), config) == 0
                         : is_one());
    REQUIRE(!has_record() && root_disks("web") == 1);
    REQUIRE(registered("web") == (state != STATE_STOPPED));
    /* A process that was killed forgot that the service was only asleep. */
    REQUIRE(state != STATE_AWAKE || is_awake());
    pair_is_whole();
}

static char last[1024]; /* what the command under test came to */
#define HOLDS(condition)                                                      \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s\n", last);                                    \
            REQUIRE(condition);                                               \
        }                                                                     \
    } while (0)

static int half_way; /* how many commands under test left the service so */

/* One command with a fault at the step chosen; 0 when it had fewer. */
static int once(int chosen, enum fault fault, enum state state,
                const char *plan_two, const char *image)
{
    int answers = strcmp(plan_two, "ready") == 0;
    begin_with_one(state);
    pid_t earlier = process_of("web");
    plan("two", plan_two);
    plan("three", "failed");
    define("two", image);
    steps.chosen = chosen;
    steps.fault = fault;
    pid_t command = begin(run_replace, "web");
    steps.fault = FAULT_NONE;
    if (fault == FAULT_KILL) {
        int status;
        REQUIRE(waitpid(command, &status, 0) == command);
        if (WIFSIGNALED(status)) {
            REQUIRE(WTERMSIG(status) == SIGKILL);
            let_it_settle();
            pair_is_whole();
            REQUIRE(is_one() || has_record());
            go_on(state, !is_one() && is_awake());
            return 1;
        }
        REQUIRE(!there(at("step")));
        REQUIRE(WIFEXITED(status) &&
                WEXITSTATUS(status) == (answers ? OK : FAILED));
        return 0;
    }
    int rc = finish(command);
    snprintf(last, sizeof(last), "step %s, state %d: %d: %.600s",
             text_of(at("step")), (int)state, rc, why);
    if (!there(at("step"))) {
        REQUIRE(rc == (answers ? OK : FAILED));
        return 0;
    }
    pair_is_whole();
    if (rc == OK) {
        /* What failed was not needed for the result. */
        REQUIRE(answers && !is_one() && is_awake() && !has_record() &&
                root_disks("web") == 1);
        TOLD("started", "true");
        return 1;
    }
    REQUIRE(why[0]);
    REQUIRE(cJSON_IsTrue(told("dataDiskNotRolledBack")) || !data_at('t'));
    if (rc == UNCERTAIN) {
        /* Only a second failure, never a signal, leaves it half way. */
        HOLDS(fault == FAULT_FAILS && !answers && has_record());
        half_way++;
        TOLD("rolledBack", "false");
        TOLD("previousRunning", "null");
        go_on(state, 0);
        return 1;
    }
    if (fault == FAULT_TERM)
        HOLDS(rc == CANCELLED || (!answers && rc == FAILED));
    else
        HOLDS(rc == FAILED);
    HOLDS(is_one() && is_in_state(state) && !has_record());
    one_is_back(state);
    if (cJSON_IsNull(told("rolledBack"))) {
        TOLD("previousRunning", "null");
        REQUIRE(state != STATE_AWAKE || process_of("web") == earlier);
    } else {
        TOLD("rolledBack", "true");
        TOLD("previousRunning", state == STATE_STOPPED ? "false" : "true");
    }
    if (choose(4) == 0)
        go_on(state, 0);
    return 1;
}

static void remove_service(void)
{
    EXPECT(run_purge, "web", OK, NULL);
    static const char *const files[] = { "step", "plan-web-two",
                                         "plan-web-three", "converted-b" };
    for (size_t i = 0; i < sizeof(files) / sizeof(files[0]); i++)
        unlink(at("%s", files[i]));
}

static void every_step(enum fault fault, const char *plan_two)
{
    alarm(600);
    int stride = getenv("HAMN_TEST_ALL_STEPS") ? 1 : 4;
    int chosen = 1 + (int)choose((unsigned)stride);
    for (int reached = 1; reached; chosen += stride) {
        enum state state = (enum state)choose(STATES);
        reached = once(chosen, fault, state, plan_two,
                       choose(2) ? OTHER_IMAGE : "");
        remove_service();
    }
    /* A command has some twenty steps, and as many in going back. */
    REQUIRE(chosen > 16);
}

static void at_every_step_a_failure(void)
{
    every_step(FAULT_FAILS, "ready");
}

static void at_every_step_a_failure_while_going_back(void)
{
    every_step(FAULT_FAILS, "failed");
}

static void at_every_step_a_cancellation(void)
{
    every_step(FAULT_TERM, "ready");
}

static void at_every_step_a_cancellation_while_going_back(void)
{
    every_step(FAULT_TERM, "failed");
}

static void at_every_step_the_end_of_the_process(void)
{
    every_step(FAULT_KILL, "ready");
}

static void at_every_step_the_end_of_the_process_while_going_back(void)
{
    every_step(FAULT_KILL, "failed");
}

/* The operation record as well, each write of it in turn: whatever fails, the
 * command can begin its next operation. So the service is left half way only
 * when the version before cannot be started again: that needs the begin and
 * the phase of its own start, and nothing when it was stopped. */
static void every_write_of_the_operation(const char *plan_two)
{
    alarm(600);
    for (int state = 0; state < STATES; state++) {
        int nth = 0, reached;
        half_way = 0;
        do {
            steps.only = "operation.json";
            reached = once(++nth, FAULT_FAILS, (enum state)state, plan_two, "");
            steps.only = NULL;
            remove_service();
        } while (reached);
        /* Begin, phase and finish of the start alone. */
        REQUIRE(nth > 3);
        REQUIRE(half_way == (strcmp(plan_two, "ready") == 0 ||
                             state == STATE_STOPPED ? 0 : 2));
    }
}

static void at_every_write_of_the_operation_a_failure(void)
{
    every_write_of_the_operation("ready");
}

static void at_every_write_of_the_operation_a_failure_while_going_back(void)
{
    every_write_of_the_operation("failed");
}

/* ---- Every step of vm stop, vm delete and vm reset ---- */

static int is_deleted(void)
{
    return there(HAMN("web/deleted"));
}

/* Whether the command under test came to a step of that name. */
static int reached(const char *what)
{
    char line[128], text[8192];
    snprintf(line, sizeof(line), "\n%s\n", what);
    snprintf(text, sizeof(text), "\n%s", text_of(at("reached")));
    return strstr(text, line) != NULL;
}

static int failed_at(const char *what)
{
    const char *text = strchr(text_of(at("step")), ' ');
    return text && strcmp(text + 1, what) == 0;
}

/* Whether it got past the only step of that name. */
static int did(const char *what)
{
    return reached(what) && !failed_at(what);
}

/* Whatever became of the command: the definition and the data are whole, and
 * the root disk that the definition names is there unless the service is
 * marked as deleted: the one of before, or after a reset a fresh one, and since
 * then so many starts have left their letter on it. */
static void nothing_is_lost(int starts)
{
    char expected[32] = "from the imageooo";
    REQUIRE(data_at(0) == 'd' && data_at('o') == 'o');
    REQUIRE(is_one() || ending == hamn_control_reset);
    REQUIRE(!is_deleted() || ending == hamn_control_delete);
    struct service_definition definition = stored("web");
    REQUIRE(strcmp(service_map_get(&definition.env, "VERSION"), "one") == 0);
    service_definition_free(&definition);
    expected[strlen("from the image") + (size_t)(starts + is_one())] = '\0';
    if (there(root_disk("web")))
        REQUIRE(strcmp(text_of(root_disk("web")), expected) == 0);
    else
        REQUIRE(is_deleted());
}

/* What the command left when it had a fault, by the step that it was at. */
static void what_is_left(enum fault fault, enum state state)
{
    nothing_is_lost(0);
    if (is_deleted() || !is_one())
        must_be_down();
    if (reached("vm_lifecycle_lock_acquire_within"))
        must_be_down();
    else if (fault == FAULT_FAILS && reached(LOGIN_PLIST))
        /* Also when a property list could not be removed. */
        REQUIRE(!registered("web") && !there(vm_file("web")));
    else
        REQUIRE(is_in_state(state) && there(HAMN("web/service.plist")) ==
                (state != STATE_STOPPED));
    int disks = root_disks("web");
    if (ending == hamn_control_stop)
        REQUIRE(disks == 1);
    if (ending == hamn_control_delete) {
        /* First the mark, then the record, then the disk, which is not left to
         * the sweep: that does nothing while a profile cannot be read. */
        REQUIRE(is_deleted() == did("/deleted"));
        REQUIRE(has_record() == !did("service-replacement.json"));
        REQUIRE(there(root_disk("web")) == !did(ROOT_DISK));
        REQUIRE(disks == !did(ROOT_DISK));
    }
    if (ending == hamn_control_reset)
        REQUIRE(is_one() == !did("service_definition_save"));
    /* A reset removes the disk that is not used, but the one of before stays
     * for the next command when the last write or the sweep failed. A process
     * that was killed can leave either of them. */
    if (ending == hamn_control_reset && fault == FAULT_FAILS)
        REQUIRE(disks == (failed_at(WORLD_SWEEP) ||
                          (failed_at("operation.json") && !is_one()) ? 2 : 1));
    if (ending == hamn_control_reset && fault == FAULT_KILL)
        REQUIRE(disks == 1 || disks == 2);
    /* Nobody waits for a stop whose process is gone. */
    struct service_definition definition = stored("web");
    REQUIRE(service_stop_under_way(definition.dir) == 0);
    service_definition_free(&definition);
}

/* What the command is for, whole. */
static void it_is_done(int starts)
{
    nothing_is_lost(starts);
    NOT_OPEN("web");
    must_be_down();
    REQUIRE(is_deleted() == (ending == hamn_control_delete));
    REQUIRE(root_disks("web") == (ending == hamn_control_delete ? 0 : 1));
    REQUIRE(is_one() == (ending != hamn_control_reset));
    REQUIRE(ending != hamn_control_delete || !has_record());
}

/* A vm start before the work is finished finds a service that works, or one
 * that is deleted. Returns how often the service was started. */
static int start_in_between(void)
{
    if (is_deleted()) {
        EXPECT(run_start, "web", FAILED, "deleted");
        must_be_down();
        return 0;
    }
    int was_awake = is_awake();
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(is_awake() && registered("web"));
    return !was_awake;
}

/* Something that vm delete has to remove: what a vm apply --start that was
 * killed left. */
static void leave_a_record(void)
{
    fflush(NULL);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        char reason[SERVICE_REASON_CAP];
        _exit(service_replacement_begin("web", 0, reason) != 0);
    }
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && status == 0 && has_record());
}

/* The command under test with a fault at the step chosen, and then the next
 * command, which finishes the work. 0 when it had fewer steps. */
static int end_once(int chosen, enum fault fault, enum state state)
{
    begin_with_one(state);
    if (ending == hamn_control_delete)
        leave_a_record();
    unlink(at("reached"));
    steps.chosen = chosen;
    steps.fault = fault;
    pid_t command = begin(run_ending, "web");
    steps.fault = FAULT_NONE;
    int status, rc = -1;
    if (fault == FAULT_KILL) {
        REQUIRE(waitpid(command, &status, 0) == command);
        REQUIRE(there(at("step")) ?
                WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL :
                WIFEXITED(status) && WEXITSTATUS(status) == OK);
    } else {
        rc = finish(command);
    }
    snprintf(last, sizeof(last), "step %s, state %d: %d: %.600s",
             text_of(at("step")), (int)state, rc, rc < 0 ? "" : why);
    if (!there(at("step"))) {
        HOLDS(rc <= OK);
        it_is_done(0);
        return 0;
    }
    what_is_left(fault, state);
    if (rc == OK) {
        /* What nobody needs for the result does not fail it: the list of the
         * services that launchd may know, the note beside a replacement record
         * that is gone, and the disks for the next sweep. */
        HOLDS(failed_at("/.services.json") || failed_at(".services.json") ||
              failed_at("service-answered.json") || failed_at(WORLD_SWEEP));
        must_be_down();
        REQUIRE(is_one() == (ending != hamn_control_reset));
        REQUIRE(is_deleted() == (ending == hamn_control_delete));
    } else if (rc >= 0) {
        HOLDS(rc == FAILED && why[0]);
        if (failed_at("service-replacement.json") || failed_at(ROOT_DISK))
            HOLDS(strstr(why, "run vm delete again"));
        if (failed_at(WORLD_VM_GONE) || failed_at("service_disk_wait_free"))
            HOLDS(strstr(why, "is not registered any more, but its VM"));
    }
    int starts = choose(2) ? start_in_between() : 0;
    nothing_is_lost(starts);
    EXPECT(ending, "web", OK, NULL);
    it_is_done(ending == hamn_control_stop ? starts : 0);
    return 1;
}

static void every_step_of(int (*command)(const char *), enum fault fault)
{
    static const char *const both[] = { LOGIN_PLIST, "service.plist",
        "vm_lifecycle_lock_acquire_within", "service-start.json", WORLD_VM_GONE,
        "service_disk_wait_free", "vmrun.pid", "state.json", ".services.json",
        "profile_mutation_lock" };
    static const char *const of_stop[] = { "operation_begin", "operation.json",
                                           NULL };
    static const char *const of_delete[] = {
        "service_registration_lock_acquire", "/deleted",
        "service-replacement.json", ROOT_DISK, WORLD_SWEEP, NULL };
    static const char *const of_reset[] = {
        "service_registration_lock_acquire", "root disk", "operation_begin",
        "service_definition_save", "operation.json", WORLD_SWEEP, NULL };
    alarm(600);
    ending = command;
    /* All of the steps come in all of the states: some leave nothing to see
     * when the service was stopped before. */
    int all = getenv("HAMN_TEST_ALL_STEPS") != NULL, stride = all ? 1 : 4;
    for (int state = 0; state < (all ? STATES : 1); state++) {
        int chosen = 1 + (int)choose((unsigned)stride);
        while (end_once(chosen, fault,
                        (enum state)(all ? state : (int)choose(STATES)))) {
            remove_service();
            chosen += stride;
        }
        remove_service();
    }
    /* Without a fault a command goes through everything that design 6.5 names,
     * so none of that was left out before. */
    REQUIRE(end_once(INT_MAX, fault, STATE_AWAKE) == 0);
    const char *const *own = command == hamn_control_stop ? of_stop :
        command == hamn_control_delete ? of_delete : of_reset;
    for (size_t i = 0; i < sizeof(both) / sizeof(both[0]); i++)
        if (!reached(both[i]))
            die_here(__LINE__, both[i]);
    for (; *own; own++)
        if (!reached(*own))
            die_here(__LINE__, *own);
}

static void at_every_step_of_vm_stop_a_failure(void)
{
    every_step_of(hamn_control_stop, FAULT_FAILS);
}

static void at_every_step_of_vm_stop_the_end_of_the_process(void)
{
    every_step_of(hamn_control_stop, FAULT_KILL);
}

static void at_every_step_of_vm_delete_a_failure(void)
{
    every_step_of(hamn_control_delete, FAULT_FAILS);
}

static void at_every_step_of_vm_delete_the_end_of_the_process(void)
{
    every_step_of(hamn_control_delete, FAULT_KILL);
}

static void at_every_step_of_vm_reset_a_failure(void)
{
    every_step_of(hamn_control_reset, FAULT_FAILS);
}

static void at_every_step_of_vm_reset_the_end_of_the_process(void)
{
    every_step_of(hamn_control_reset, FAULT_KILL);
}

/* Between the property list, which is gone, and the end of the job: launchd
 * still has the service, and it still runs. */
static void a_command_that_dies_while_launchd_ends_the_service_is_repeated(void)
{
    static int (*const commands[])(const char *) = {
        hamn_control_stop, hamn_control_delete, hamn_control_reset };
    for (size_t i = 0; i < sizeof(commands) / sizeof(commands[0]); i++) {
        int status;
        ending = commands[i];
        begin_with_one(STATE_AWAKE);
        unlink(at("go"));
        unlink(at("bootout-stands"));
        put(at("bootout-waits"), "");
        pid_t command = begin(ending, "web");
        wait_for(at("bootout-stands"), 1);
        REQUIRE(kill(command, SIGKILL) == 0 &&
                waitpid(command, &status, 0) == command && WIFSIGNALED(status));
        REQUIRE(is_in_state(STATE_AWAKE) && !is_deleted() && is_one() &&
                !there(HAMN("web/service.plist")));
        nothing_is_lost(0);
        put(at("go"), "");
        /* launchctl may outlive the command: until it is done, or gone. */
        int lock = open(at("launchd.lock"), O_RDWR);
        REQUIRE(lock >= 0 && flock(lock, LOCK_EX) == 0 && close(lock) == 0);
        int starts = choose(2) ? start_in_between() : 0;
        nothing_is_lost(starts);
        EXPECT(ending, "web", OK, NULL);
        it_is_done(ending == hamn_control_stop ? starts : 0);
        remove_service();
    }
}

/* ---- What a replacement does ---- */

static void the_old_version_answers_until_the_new_one_is_ready_to_start(void)
{
    begin_with_one(STATE_AWAKE);
    pid_t earlier = process_of("web");
    put(at("convert-waits"), "");
    define("two", OTHER_IMAGE);
    pid_t command = begin(run_replace, "web");
    wait_for(at("converting"), 1);
    REQUIRE(is_awake() && process_of("web") == earlier && !has_record() &&
            is_one());
    put(at("go"), "");
    REQUIRE(finish(command) == OK);
    TOLD("started", "true");
    TOLD("action", "\"configure\"");
    REQUIRE(is_awake() && process_of("web") != earlier && !has_record() &&
            root_disks("web") == 1);
    REQUIRE(strcmp(text_of(root_disk("web")), "from the imaget") == 0);
    REQUIRE(strstr(cJSON_GetStringValue(cJSON_GetArrayItem(told("warnings"), 0)),
                   "web/data.img stays there"));
    /* The same image goes on with a copy of the disk. */
    define("three", OTHER_IMAGE);
    EXPECT(run_replace, "web", OK, NULL);
    REQUIRE(strcmp(text_of(root_disk("web")), "from the imagett") == 0);
}

static void what_is_unchanged_is_only_started(void)
{
    begin_with_one(STATE_AWAKE);
    pid_t earlier = process_of("web");
    define("one", "");
    EXPECT(run_replace, "web", OK, NULL);
    TOLD("action", "\"none\"");
    TOLD("started", "false");
    TOLD("warnings", "absent");
    REQUIRE(process_of("web") == earlier);
    fall_asleep();
    EXPECT(run_replace, "web", OK, NULL);
    TOLD("started", "true");
    REQUIRE(is_awake());
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_replace, "web", OK, NULL);
    TOLD("action", "\"none\"");
    TOLD("started", "true");
    one_is_back(STATE_AWAKE);
    /* It is not a replacement, so there is nothing to go back to. */
    fall_asleep();
    plan("one", "failed");
    EXPECT(run_replace, "web", FAILED, "did not answer");
    TOLD("rolledBack", "null");
    TOLD("stage", "\"start\"");
    REQUIRE(is_one() && registered("web") && !has_record());
}

static void a_new_service_that_does_not_answer_stays_stopped(void)
{
    define("two", "");
    plan("two", "killed");
    EXPECT(run_replace, "web", FAILED, "stays defined and stopped");
    TOLD("rolledBack", "null");
    TOLD("previousRunning", "null");
    TOLD("exitCode", "null");
    TOLD("exitSignal", "9");
    TOLD("oom", "true");
    TOLD("waitedForPort", "null");
    TOLD("dataDiskNotRolledBack", "true");
    REQUIRE(strstr(cJSON_GetStringValue(cJSON_GetArrayItem(told("warnings"), 0)),
                   "its size is fixed until vm delete --purge"));
    NOT_OPEN("web");
    REQUIRE(!has_record() && root_disks("web") == 1 && data_at('t') == 't');
    /* A deleted one has nothing to go back to either, but its data. */
    EXPECT(hamn_control_delete, "web", OK, NULL);
    define("three", "");
    plan("three", "failed");
    EXPECT(run_replace, "web", FAILED, NULL);
    TOLD("rolledBack", "null");
    NOT_OPEN("web");
    plan("three", "ready");
    EXPECT(run_replace, "web", OK, NULL);
    TOLD("started", "true");
    REQUIRE(is_awake() && data_at('t') == 't');
}

#define OLD_SECRET "old-secret-value"
#define NEW_SECRET "new-secret-value-with-old-secret-value-inside"

static void a_failure_tells_what_the_new_version_printed(void)
{
    char text[8192] = "", line[64];
    put(at("print-one"), "a line of one\n");
    setenv("PASSWORD", OLD_SECRET, 1);
    begin_with_one(STATE_ASLEEP);
    REQUIRE(finish(begin(run_replace, "web")) == OK);
    define("one", "  secretEnv: [PASSWORD]\n");
    EXPECT(run_replace, "web", OK, NULL);
    snprintf(config_one, sizeof(config_one), "%s",
             text_of(HAMN("web/config.yaml")));
    for (int i = 0; i < 60; i++) {
        snprintf(line, sizeof(line), "line %d\n", i);
        strlcat(text, line, sizeof(text));
    }
    strlcat(text, "old " OLD_SECRET "\r\nnew " NEW_SECRET "\n"
            "\x1b[31mred\xff \xed\x95\x9c\n", sizeof(text));
    put(at("print-two"), text);
    setenv("PASSWORD", NEW_SECRET, 1);
    define("two", OTHER_IMAGE "  secretEnv: [PASSWORD]\n");
    plan("two", "failed");
    fall_asleep();
    EXPECT(run_replace, "web", FAILED, "waits for connections");
    unsetenv("PASSWORD");
    TOLD("stage", "\"start\"");
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "true");
    TOLD("waitedForPort", "80");
    TOLD("listening", "[3000]");
    TOLD("exitCode", "3");
    TOLD("exitSignal", "null");
    TOLD("oom", "false");
    TOLD("dataDiskNotRolledBack", "true");
    REQUIRE(!strstr(said, "secret-value") && !strstr(why, "secret-value") &&
            !strstr(said, "a line of one"));
    REQUIRE(cJSON_GetArraySize(told("output")) == 50);
#define OUTPUT(index) \
    cJSON_GetStringValue(cJSON_GetArrayItem(told("output"), index))
    REQUIRE(strcmp(OUTPUT(0), "line 13") == 0);
    REQUIRE(strcmp(OUTPUT(47), "old [redacted]") == 0);
    REQUIRE(strcmp(OUTPUT(48), "new [redacted]") == 0);
    REQUIRE(strcmp(OUTPUT(49), "?[31mred? \xed\x95\x9c") == 0);
    one_is_back(STATE_ASLEEP);
}

/* A step of the build can leave its secret in the image, and the service print
 * it. */
static void a_failure_hides_the_secrets_of_the_build_too(void)
{
    begin_with_one(STATE_AWAKE);
    REQUIRE(mkdir(at("context"), 0700) == 0);
    put(at("context/Dockerfile"), "FROM scratch\n");
    define("two", "  image: {profile: docker, build: {context: context, "
           "secrets: [NPM_KEY, UNSET]}}\n");
    put(at("print-two"), "npm uses build-secret-value\n");
    plan("two", "failed");
    setenv("NPM_KEY", "build-secret-value", 1);
    unsetenv("UNSET");
    built = ID_B;
    EXPECT(run_replace, "web", FAILED, "is back and answers");
    built = NULL;
    unsetenv("NPM_KEY");
    TOLD("output", "[\"npm uses [redacted]\"]");
    REQUIRE(!strstr(said, "secret-value") && !strstr(why, "secret-value"));
    one_is_back(STATE_AWAKE);
}

static void a_second_failure_is_not_called_a_return(void)
{
    begin_with_one(STATE_AWAKE);
    plan("one", "failed");
    plan("two", "failed");
    define("two", OTHER_IMAGE);
    EXPECT(run_replace, "web", UNCERTAIN, "in place again but did not start");
    TOLD("rolledBack", "false");
    TOLD("previousRunning", "null");
    REQUIRE(is_one() && has_record() && !registered("web"));
    pair_is_whole();
    /* The next one still knows where to go back to. */
    plan("one", "ready");
    EXPECT(run_replace, "web", FAILED, "is back and answers");
    TOLD("rolledBack", "true");
    one_is_back(STATE_AWAKE);
}

static void a_mac_without_room_is_told(void)
{
    begin_with_one(STATE_AWAKE);
    pid_t earlier = process_of("web");
    /* Before the stop: nothing happens to the service. */
    define("two", "");
    setenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "1000000000", 1);
    EXPECT(run_replace, "web", REFUSED, NULL);
    unsetenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB");
    TOLD("stage", "\"stop\"");
    TOLD("rolledBack", "null");
    REQUIRE(told("admission") && process_of("web") == earlier);
    one_is_back(STATE_AWAKE);
    /* In the process of the new version, and then in that of the old one. */
    plan("two", "refused");
    EXPECT(run_replace, "web", REFUSED, "is back and answers");
    TOLD("stage", "\"start\"");
    TOLD("admission", "\"refused\"");
    one_is_back(STATE_AWAKE);
    plan("one", "refused");
    EXPECT(run_replace, "web", REFUSED, "the Mac has no room for it now");
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
}

static void without_enough_time_nothing_is_stopped(void)
{
    begin_with_one(STATE_AWAKE);
    pid_t earlier = process_of("web");
    define("two", "");
    remaining = 200;
    EXPECT(run_replace, "web", FAILED, "can take 220 s");
    TOLD("stage", "\"stop\"");
    TOLD("rolledBack", "null");
    REQUIRE(process_of("web") == earlier);
    one_is_back(STATE_AWAKE);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    /* Nothing would have to be started again. */
    EXPECT(run_replace, "web", OK, NULL);
    remaining = 600;
}

static void a_change_during_the_conversion_is_noticed(void)
{
    begin_with_one(STATE_AWAKE);
    pid_t earlier = process_of("web");
    put(at("convert-waits"), "");
    define("two", "");
    pid_t command = begin(run_replace, "web");
    wait_for(at("converting"), 1);
    define("three", "");
    put(at("go"), "");
    REQUIRE(finish(command) == CONFLICT);
    TOLD("rolledBack", "null");
    REQUIRE(strstr(why, "was changed in the meantime") &&
            process_of("web") == earlier);
    one_is_back(STATE_AWAKE);
}

static void a_second_replacement_is_refused_and_a_stop_is_obeyed(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "hold");
    define("two", "");
    pid_t command = begin(run_replace, "web");
    wait_for(at("holds-web"), 1);
    unlink(at("holds-web"));
    wait_for(at("holds-web"), 1);
    REQUIRE(has_record());
    EXPECT(run_replace, "web", CONFLICT, "is replacing service web");
    /* 5.1: the last word of the user is that it must not run. */
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(finish(command) == FAILED);
    REQUIRE(strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
}

static void a_stop_after_an_interrupted_replacement_is_obeyed(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "hold");
    define("two", "");
    unlink(at("holds-web"));
    pid_t command = begin(run_replace, "web");
    int status;
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(command, SIGKILL) == 0 &&
            waitpid(command, &status, 0) == command);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(has_record());
    plan("three", "failed");
    define("three", "");
    EXPECT(run_replace, "web", FAILED, "stopped, as it was");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
}

static void the_other_commands_leave_or_remove_the_record(void)
{
    begin_with_one(STATE_AWAKE);
    char disk[PATH_MAX];
    snprintf(disk, sizeof(disk), "%s", root_disk("web"));
    plan("one", "failed");
    plan("two", "failed");
    define("two", OTHER_IMAGE);
    EXPECT(run_replace, "web", UNCERTAIN, NULL);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(has_record());
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(has_record() && !is_one() && there(disk));
    EXPECT(hamn_control_reset, "web", OK, NULL);
    REQUIRE(has_record() && there(disk));
    /* Back to the settings of one: its disk is the one to go on with. */
    define("one", "");
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strcmp(text_of(root_disk("web")), text_of(disk)) == 0);
    plan("one", "ready");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(!has_record() && root_disks("web") == 1);
    /* vm delete ends it, with the disks that it names. */
    plan("one", "failed");
    define("two", OTHER_IMAGE);
    EXPECT(run_replace, "web", UNCERTAIN, NULL);
    EXPECT(hamn_control_delete, "web", OK, NULL);
    REQUIRE(!has_record() && root_disks("web") == 0);
    EXPECT(run_purge, "web", OK, NULL);
    REQUIRE(!there(HAMN("web")));
}

/* 12.19 with a process that was killed after the new version had answered. */
static void two_answers_after_its_command_died(int (*next)(const char *name))
{
    begin_with_one(STATE_AWAKE);
    plan("two", "hold");
    define("two", OTHER_IMAGE);
    unlink(at("holds-web"));
    unlink(at("go"));
    pid_t command = begin(run_replace, "web");
    int status;
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(command, SIGKILL) == 0 &&
            waitpid(command, &status, 0) == command);
    put(at("go"), "");
    let_it_settle();
    REQUIRE(is_awake() && has_record() && !is_one());
    if (next) {
        /* It has nothing else to do, and leaves nothing of one. */
        pid_t earlier = process_of("web");
        EXPECT(next, "web", OK, NULL);
        REQUIRE(!has_record() && root_disks("web") == 1 &&
                process_of("web") == earlier);
    }
    plan("three", "failed");
    define("three", "");
    EXPECT(run_replace, "web", FAILED, NULL);
    struct service_definition definition = stored("web");
    REQUIRE(strcmp(service_map_get(&definition.env, "VERSION"), "two") == 0);
    service_definition_free(&definition);
    REQUIRE(is_awake() && !has_record());
}

static void a_version_that_answered_after_the_command_died_counts(void)
{
    two_answers_after_its_command_died(NULL);
    remove_service();
    two_answers_after_its_command_died(run_replace);
    remove_service();
    two_answers_after_its_command_died(run_start);
}

/* The signal goes to the program that runs then, whatever is being cleaned up,
 * so it must not arrive while launchctl works on the way back. */
static void a_signal_does_not_stop_going_back(void)
{
    static const char *const commands[] = { "bootout", "bootstrap",
                                            "kickstart" };
    for (size_t i = 0; i < sizeof(commands) / sizeof(commands[0]); i++) {
        begin_with_one(STATE_AWAKE);
        plan("two", "hold");
        define("two", OTHER_IMAGE);
        unlink(at("holds-web"));
        unlink(at("go"));
        pid_t command = begin(run_replace, "web");
        wait_for(at("holds-web"), 1);
        /* Cancelled while it waits for the answer; this ends the start. */
        put(at("%s-waits", commands[i]), "");
        REQUIRE(kill(command, SIGTERM) == 0);
        wait_for(at("%s-stands", commands[i]), 1);
        for (int more = 0; more < 3; more++)
            REQUIRE(kill(command, SIGTERM) == 0);
        plan("two", "ready");
        put(at("go"), "");
        REQUIRE(finish(command) == CANCELLED);
        TOLD("rolledBack", "true");
        TOLD("previousRunning", "true");
        one_is_back(STATE_AWAKE);
        unlink(at("%s-stands", commands[i]));
        remove_service();
    }
}

static void a_service_that_never_sleeps_is_replaced_too(void)
{
    define("one", "  # idleSeconds\n");
    EXPECT(run_replace, "web", OK, NULL);
    snprintf(config_one, sizeof(config_one), "%s",
             text_of(HAMN("web/config.yaml")));
    plan("two", "failed");
    define("two", "  # idleSeconds\n");
    EXPECT(run_replace, "web", FAILED, "is back and answers");
    one_is_back(STATE_AWAKE);
}

/* ---- Other commands between an interrupted replacement and the next ---- */

/* two is in place, but its command was killed while it started, and it goes on
 * waiting for FAKE/go. */
static void two_is_interrupted(const char *extra)
{
    int status;
    plan("two", "hold");
    define("two", extra);
    unlink(at("holds-web"));
    unlink(at("go"));
    pid_t command = begin(run_replace, "web");
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(command, SIGKILL) == 0 &&
            waitpid(command, &status, 0) == command && has_record());
}

static int is_version(const char *version)
{
    struct service_definition definition = stored("web");
    int same = strcmp(service_map_get(&definition.env, "VERSION"),
                      version) == 0;
    service_definition_free(&definition);
    return same;
}

static void define_db(const char *extra)
{
    char text[256];
    snprintf(text, sizeof(text), SLEEPS "%s", extra);
    write_definition("db", text);
}

/* All that is stored obeys the rules between services (P8). */
static void everything_fits(void)
{
    static const char *const names[] = { "web", "db" };
    struct service_set set;
    char reason[SERVICE_REASON_CAP];
    REQUIRE(service_set_read(&set, reason) == 0);
    for (size_t i = 0; i < 2; i++) {
        struct service_definition definition = stored(names[i]);
        if (service_set_check(&set, &definition, reason) != 0)
            die_here(__LINE__, reason);
        service_definition_free(&definition);
    }
    service_set_free(&set);
}

/* one, whose definition has extra, and two in its place, which has not. Both
 * services are stopped, so that they can change. */
static void one_is_only_recorded(const char *extra)
{
    define("one", extra);
    put(at("plan-web"), "ready");
    plan("one", "ready");
    EXPECT(run_replace, "web", OK, NULL);
    snprintf(config_one, sizeof(config_one), "%s",
             text_of(HAMN("web/config.yaml")));
    two_is_interrupted("");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(hamn_control_stop, "db", OK, NULL);
    plan("three", "failed");
}

/* three would have to go back to one, which must not be stored again. */
static void three_is_refused(const char *reason)
{
    char config[8192];
    snprintf(config, sizeof(config), "%s", text_of(HAMN("web/config.yaml")));
    define("three", "");
    EXPECT(run_replace, "web", CONFLICT, reason);
    TOLD("stage", "\"stop\"");
    TOLD("rolledBack", "null");
    REQUIRE(strstr(why, "is not finished") && has_record() &&
            strcmp(text_of(HAMN("web/config.yaml")), config) == 0);
    everything_fits();
}

static void a_version_that_does_not_fit_any_more_is_not_brought_back(void)
{
    char listen[96];
    /* The other service connects to web now. */
    define_db("");
    EXPECT(run_apply, "db", OK, NULL);
    one_is_only_recorded("  connects: [db]\n");
    define_db("  connects: [web]\n");
    EXPECT(run_apply, "db", OK, NULL);
    three_is_refused("connects makes a cycle: web -> db -> web");
    /* When it does not, one fits again. */
    define_db("");
    EXPECT(run_apply, "db", OK, NULL);
    EXPECT(run_replace, "web", FAILED, "is back and stopped");
    one_is_back(STATE_STOPPED);
    everything_fits();
    remove_service();
    /* It is gone. */
    one_is_only_recorded("  connects: [db]\n");
    EXPECT(hamn_control_delete, "db", OK, NULL);
    define("three", "");
    EXPECT(run_replace, "web", CONFLICT, "db is deleted");
    REQUIRE(has_record() && !registered("web"));
    EXPECT(run_apply, "db", OK, NULL);
    remove_service();
    /* It has the address. The way out that the sentence names. */
    snprintf(listen, sizeof(listen),
             "  listen: 127.0.0.1:%d\n  protocol: tcp\n", port);
    one_is_only_recorded(listen);
    define_db(listen);
    EXPECT(run_apply, "db", OK, NULL);
    three_is_refused("service db already has 127.0.0.1:");
    plan("three", "ready");
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(has_record());
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(!has_record() && is_version("three") && is_awake());
    everything_fits();
}

/* What service-run records when the service ends later. */
static void web_fails_later(void)
{
    struct service_outcome outcome = { .result = SERVICE_RESULT_FAILED,
        .reason = SERVICE_REASON_EXITED, .exited = 1, .exit_code = 1,
        .time_ms = (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000),
        .failures = 1 };
    REQUIRE(service_process_self(&outcome.process) == 0 &&
            service_outcome_write(HAMN("web"), &outcome, 1) == 0);
}

static void two_is_the_one_to_go_back_to(void)
{
    plan("two", "ready");
    plan("three", "failed");
    define("three", "");
    EXPECT(run_replace, "web", FAILED, NULL);
    TOLD("rolledBack", "true");
    REQUIRE(is_version("two") && !has_record() && root_disks("web") == 1);
    remove_service();
}

/* 12.19: nothing that comes after the answer takes it back. */
static void a_version_that_answered_once_counts_whatever_came_later(void)
{
    /* By itself, after its command died. */
    begin_with_one(STATE_AWAKE);
    two_is_interrupted(OTHER_IMAGE);
    put(at("go"), "");
    let_it_settle();
    REQUIRE(is_awake());
    fall_asleep();
    web_fails_later();
    two_is_the_one_to_go_back_to();
    /* As a service that another one connects to, which resets the result. */
    define("one", "  # idleSeconds\n");
    EXPECT(run_replace, "web", OK, NULL);
    two_is_interrupted(OTHER_IMAGE "  # idleSeconds\n");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    plan("two", "ready");
    put(at("plan-db"), "ready");
    define_db("  connects: [web]\n");
    EXPECT(run_apply, "db", OK, NULL);
    EXPECT(run_start, "db", OK, NULL);
    REQUIRE(is_awake());
    EXPECT(hamn_control_stop, "db", OK, NULL);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    plan("two", "failed");
    EXPECT(run_start, "db", OK, NULL);
    REQUIRE(!is_awake());
    EXPECT(run_purge, "db", OK, NULL);
    two_is_the_one_to_go_back_to();
    /* While the next one converts its image. */
    begin_with_one(STATE_AWAKE);
    two_is_interrupted(OTHER_IMAGE);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    plan("two", "ready");
    plan("three", "failed");
    define("three", "");
    unlink(at("converting"));
    put(at("convert-waits"), "");
    pid_t command = begin(run_replace, "web");
    wait_for(at("converting"), 1);
    /* It has read that two answered, and next waits for the lock of the other
     * command. Before that, the result of three could take the place of it. */
    stand_before("service_registration_lock_acquire", "service_job_start", 1);
    pid_t start = begin_standing(run_start_with_steps);
    wait_for(at("step"), 1);
    put(at("go"), "");
    REQUIRE(finish(command) == FAILED);
    TOLD("previousRunning", "true");
    REQUIRE(finish(start) == OK);
    REQUIRE(is_version("two") && is_awake() && !has_record());
}

/* ---- vm stop, wherever a replacement is ---- */

/* A replacement of one by two that stands still with the copied root disk: one
 * is stopped, and nothing has begun to start two. */
static pid_t two_is_copied(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "ready");
    define("two", "");
    unlink(at("copied"));
    unlink(at("go"));
    put(at("copy-waits"), "");
    pid_t command = begin(run_replace, "web");
    wait_for(at("copied"), 1);
    unlink(at("copy-waits"));
    return command;
}

/* vm stop while a replacement of one by two waits before the step only, the
 * first of that name after the step after. */
static void a_stop_at(enum state state, const char *only, const char *after)
{
    begin_with_one(state);
    plan("two", "failed");
    define("two", "");
    unlink(at("step"));
    unlink(at("go"));
    steps.fault = FAULT_WAITS;
    steps.chosen = 1;
    steps.only = only;
    steps.after = after;
    pid_t command = begin(run_replace, "web");
    memset(&steps, 0, sizeof(steps));
    wait_for(at("step"), 1);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(command) == FAILED && strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
    remove_service();
}

static void a_stop_between_the_steps_is_obeyed(void)
{
    /* Right before the old version is stopped, and before it is opened again. */
    a_stop_at(STATE_AWAKE, "/service-replacement.json", NULL);
    a_stop_at(STATE_ASLEEP, "vm_lifecycle_lock_acquire_within", "/config.yaml");
    /* Before the new version is started. */
    pid_t command = two_is_copied();
    EXPECT(hamn_control_stop, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(command) == FAILED && strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
    remove_service();
    /* When the replacement ends for another reason. */
    command = two_is_copied();
    EXPECT(hamn_control_stop, "web", OK, NULL);
    REQUIRE(kill(command, SIGTERM) == 0);
    put(at("go"), "");
    REQUIRE(finish(command) == CANCELLED);
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
    remove_service();
    /* A vm start after it is the last word. */
    command = two_is_copied();
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(command) == CONFLICT);
    TOLD("previousRunning", "true");
    one_is_back(STATE_AWAKE);
    remove_service();
    /* On the way back, while what one connects to wakes. */
    write_definition("db", "  # idleSeconds\n");
    EXPECT(run_apply, "db", OK, NULL);
    put(at("plan-db"), "ready");
    define("one", "  connects: [db]\n");
    EXPECT(run_replace, "web", OK, NULL);
    snprintf(config_one, sizeof(config_one), "%s",
             text_of(HAMN("web/config.yaml")));
    EXPECT(hamn_control_stop, "db", OK, NULL);
    put(at("plan-db"), "hold");
    unlink(at("holds-db"));
    unlink(at("go"));
    plan("two", "failed");
    define("two", "");
    command = begin(run_replace, "web");
    wait_for(at("holds-db"), 1);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(command) == FAILED && strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
}

/* ---- vm stop, before it can say that it was here ----
 *
 * It ends the registration first and only then waits for the lifecycle lock,
 * under which it writes its record. The replacement can see the end of its
 * start and have the lock before it. */

/* vm stop has ended the registration, and stands still before the lock. */
static pid_t a_stop_without_the_lock(void)
{
    stand_before("vm_lifecycle_lock_acquire_within", NULL, 1);
    pid_t stop = begin_standing(run_stop_with_steps);
    wait_for(at("step"), 1);
    REQUIRE(!registered("web"));
    return stop;
}

static void ends_as_the_stop_asked(pid_t command)
{
    REQUIRE(finish(command) == FAILED);
    REQUIRE(strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "false");
    one_is_back(STATE_STOPPED);
}

/* Regression: the version before was started again, and said to answer. */
static void a_stop_that_ended_the_start_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "hold");
    define("two", "");
    unlink(at("holds-web"));
    pid_t command = begin(run_replace, "web");
    wait_for(at("holds-web"), 1);
    pid_t stop = a_stop_without_the_lock();
    ends_as_the_stop_asked(command);
    put(at("go"), "");
    REQUIRE(finish(stop) == OK);
    one_is_back(STATE_STOPPED);
}

/* Two stops at once, of which one ends before it has a record: the other is
 * still under way. */
static void one_of_two_stops_is_enough(void)
{
    for (int killed = 0; killed < 2; killed++) {
        begin_with_one(STATE_AWAKE);
        plan("two", "hold");
        define("two", "");
        unlink(at("holds-web"));
        unlink(at("go"));
        pid_t command = begin(run_replace, "web"), stops[2];
        wait_for(at("holds-web"), 1);
        /* The replacement looks for the result only after both have begun. */
        REQUIRE(kill(command, SIGSTOP) == 0);
        for (int i = 0; i < 2; i++)
            stops[i] = a_stop_without_the_lock();
        int status;
        REQUIRE(kill(stops[killed], SIGKILL) == 0 &&
                waitpid(stops[killed], &status, 0) == stops[killed]);
        REQUIRE(kill(command, SIGCONT) == 0);
        ends_as_the_stop_asked(command);
        put(at("go"), "");
        REQUIRE(finish(stops[!killed]) == OK);
        one_is_back(STATE_STOPPED);
        remove_service();
    }
}

/* Regression: the same while launchd is asked to register the new version. */
static void a_stop_that_ended_the_registration_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "ready");
    define("two", "");
    put(at("bootstrap-waits"), "");
    pid_t command = begin(run_replace, "web");
    wait_for(at("bootstrap-stands"), 1);
    /* It removes the property list, and then waits for launchd. */
    pid_t stop = begin(hamn_control_stop, "web");
    wait_for(HAMN("web/service.plist"), 0);
    REQUIRE(kill(stop, SIGSTOP) == 0);
    put(at("go"), "");
    ends_as_the_stop_asked(command);
    REQUIRE(kill(stop, SIGCONT) == 0);
    REQUIRE(finish(stop) == OK);
    one_is_back(STATE_STOPPED);
}

static void a_stop_right_after_the_registration_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "ready");
    define("two", "");
    put(at("ended-at-once"), "");
    ends_as_the_stop_asked(begin(run_replace, "web"));
}

/* Regression: it counted as a version before that could not be started. */
static void a_stop_of_the_version_before_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "failed");
    define("two", "");
    stand_before("service_job_register", "/config.yaml", 1);
    pid_t command = begin_standing(run_replace);
    wait_for(at("step"), 1);
    put(at("ended-at-once"), "");
    put(at("go"), "");
    ends_as_the_stop_asked(command);
}

/* While the replacement wakes what two connects to, the user starts two, which
 * falls asleep again. So the replacement finds a registration, and the stop ends
 * that one. */
static void a_stop_of_a_registration_that_was_found_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    write_definition("db", "  # idleSeconds\n");
    EXPECT(run_apply, "db", OK, NULL);
    put(at("plan-db"), "hold");
    plan("two", "ready");
    define("two", "  connects: [db]\n");
    unlink(at("holds-db"));
    unlink(at("go"));
    pid_t command = begin(run_replace, "web");
    wait_for(at("holds-db"), 1);
    EXPECT(run_start, "web", OK, NULL);
    fall_asleep();
    put(at("ended-before-start"), "");
    put(at("go"), "");
    ends_as_the_stop_asked(command);
}

/* two is on its way up without the lock when the user starts it again, and then
 * stops it: only the start has a record, and it is not the last word. */
static void a_stop_after_a_start_needs_no_record(void)
{
    begin_with_one(STATE_AWAKE);
    plan("two", "late");
    define("two", "");
    unlink(at("late-web"));
    pid_t command = begin(run_replace, "web");
    wait_for(at("late-web"), 1);
    unlink(at("late-web"));
    pid_t start = begin(run_start, "web");
    wait_for(at("late-web"), 1);
    struct profile handle = { .name = "web" };
    REQUIRE(profile_locate(&handle) == 0);
    for (int i = 0; service_control_wish(&handle) != SERVICE_WISH_AWAKE; i++) {
        REQUIRE(i < 3000);
        usleep(5 * 1000);
    }
    pid_t stop = a_stop_without_the_lock();
    REQUIRE(finish(start) == FAILED);
    /* That start tries only once to have the lock and to take its request back,
     * and the stop, which would remove it, stands before the lock. */
    unlink(HAMN("web/service-start.json"));
    ends_as_the_stop_asked(command);
    put(at("go"), "");
    REQUIRE(finish(stop) == OK);
    one_is_back(STATE_STOPPED);
}

/* Regression: vm apply said that the version before waits for connections. */
static void a_stop_of_a_version_that_only_sleeps_needs_no_record(void)
{
    begin_with_one(STATE_ASLEEP);
    plan("two", "failed");
    define("two", "");
    stand_before("service_job_register", "/config.yaml", 1);
    pid_t command = begin_standing(run_replace);
    wait_for(at("step"), 1);
    put(at("ended-at-once"), "");
    put(at("go"), "");
    ends_as_the_stop_asked(command);
}

/* ---- A vm start that fails, and is no vm stop ---- */

/* A vm start of web, whose process is late, has given the lock back and waits
 * for the result. */
static void it_waits_for_the_result(void)
{
    struct vm_lifecycle_lock lock;
    wait_for(at("late-web"), 1);
    REQUIRE(vm_lifecycle_lock_acquire("web", &lock) == 0);
    vm_lifecycle_lock_release(&lock);
}

/* While the replacement, or another vm start, wakes what two connects to, the
 * user starts two. That vm start is cancelled before two has answered, and
 * stands before it ends the registration that it made, which the first command
 * can find. The Mac has no room for two. */
static void two_connects(void)
{
    write_definition("db", "  # idleSeconds\n  atLogin: true\n");
    EXPECT(run_apply, "db", OK, NULL);
    put(at("plan-db"), "hold");
    plan("two", "late refused");
    define("two", "  connects: [db]\n  atLogin: true\n");
}

static pid_t a_failed_start_that_ends_later(pid_t *command,
                                            int (*first)(const char *))
{
    unlink(at("holds-db"));
    unlink(at("go"));
    *command = begin(first, "web");
    wait_for(at("holds-db"), 1);
    stand_before("service_job_unregister", "service_job_start", 1);
    steps.until = "undo";
    pid_t start = begin_standing(run_start_with_steps);
    it_waits_for_the_result();
    REQUIRE(kill(start, SIGTERM) == 0);
    wait_for(at("step"), 1);
    return start;
}

static void two_failed_and_one_answers(pid_t command)
{
    REQUIRE(finish(command) == FAILED);
    REQUIRE(!strstr(why, "as vm stop asked"));
    TOLD("rolledBack", "true");
    TOLD("previousRunning", "true");
    one_is_back(STATE_AWAKE);
}

/* Regression: the version before stayed off, "as vm stop asked". */
static void the_undoing_of_another_start_is_no_stop(void)
{
    begin_with_one(STATE_AWAKE);
    two_connects();
    pid_t command, start = a_failed_start_that_ends_later(&command, run_replace);
    put(at("undone-before-start"), "");
    put(at("go"), "");
    two_failed_and_one_answers(command);
    REQUIRE(finish(start) != OK);
    one_is_back(STATE_AWAKE);
}

/* The same when it ends the process that the replacement has started, and has
 * the lock before the replacement looks why. */
static void the_undoing_before_the_look_for_a_result_is_no_stop(void)
{
    begin_with_one(STATE_AWAKE);
    two_connects();
    /* After the start of db: the locks for web, and for the look. */
    stand_before("vm_lifecycle_lock_acquire_within", "service_job_start", 2);
    steps.until = "look";
    pid_t command, start = a_failed_start_that_ends_later(&command, run_replace);
    unlink(at("step"));
    plan("two", "silent");
    put(at("go"), "");
    wait_for(at("step"), 1);
    REQUIRE(!there(HAMN("web/service-start.json")));
    put(at("undo"), "");
    REQUIRE(finish(start) != OK);
    put(at("look"), "");
    two_failed_and_one_answers(command);
}

/* Two vm starts of one registration fail: nothing of it stays. */
static void the_last_failed_start_leaves_nothing_registered(void)
{
    begin_with_one(STATE_STOPPED);
    two_connects();
    EXPECT(run_apply, "web", OK, NULL);
    pid_t command, start = a_failed_start_that_ends_later(&command, run_start);
    put(at("undone-before-start"), "");
    put(at("go"), "");
    REQUIRE(finish(command) != OK && finish(start) != OK);
    REQUIRE(!registered("web") && !there(HAMN("web/service.plist")) &&
            !there(job("web").login_plist));
}

/* The first vm start is cancelled before its process has the lock. The second
 * one restarts that when the first is about to end the registration. */
static void a_failed_start_leaves_the_next_one_alone(void)
{
    begin_with_one(STATE_STOPPED);
    plan("one", "late");
    /* After its own registration it looks again to undo that. */
    stand_before(LOOK_AT_PLIST, NULL, 2);
    steps.until = "look";
    pid_t first = begin_standing(run_start_with_steps);
    it_waits_for_the_result();
    REQUIRE(kill(first, SIGTERM) == 0);
    wait_for(at("step"), 1);
    plan("one", "ready");
    put(at("kickstart-waits"), "");
    pid_t second = begin(run_start, "web");
    wait_for(at("kickstart-stands"), 1);
    put(at("look"), "");
    put(at("go"), "");
    REQUIRE(finish(first) == CANCELLED);
    REQUIRE(finish(second) == OK);
    REQUIRE(is_awake() && registered("web") && listed("web") &&
            there(HAMN("web/service.plist")));
}

/* The Mac had no room for the first vm start. The second one has the lock by
 * then, and nothing says so yet. */
static void a_failed_start_waits_for_the_one_with_the_lock(void)
{
    int status;
    begin_with_one(STATE_STOPPED);
    plan("one", "late refused");
    stand_before("vm_lifecycle_lock_acquire_within", "service_job_start", 1);
    steps.until = "undo";
    pid_t first = begin_standing(run_start_with_steps);
    it_waits_for_the_result();
    REQUIRE(kill(first, SIGSTOP) == 0);
    REQUIRE(waitpid(first, &status, WUNTRACED) == first && WIFSTOPPED(status));
    put(at("go"), "");
    wait_for(HAMN("web/service-result.json"), 1);
    plan("one", "ready");
    stand_before("operation_begin", NULL, 1);
    steps.until = "second";
    pid_t second = begin_standing(run_start_with_steps);
    wait_for(at("step"), 1);
    unlink(at("step"));
    REQUIRE(kill(first, SIGCONT) == 0);
    wait_for(at("step"), 1);
    REQUIRE(registered("web") && there(HAMN("web/service.plist")));
    put(at("second"), "");
    REQUIRE(finish(second) == OK);
    put(at("undo"), "");
    REQUIRE(finish(first) == REFUSED && strstr(why, "no room"));
    REQUIRE(is_awake() && registered("web") && listed("web"));
}

/* vm apply without --start refuses this one, and says to use --start. */
static void a_service_that_only_the_login_opens_is_replaced(void)
{
    define("one", "  atLogin: true\n");
    EXPECT(run_apply, "web", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    fall_asleep();
    REQUIRE(unlink(at("job-%s", job("web").label)) == 0);
    REQUIRE(there(job("web").login_plist));
    define("two", "");
    EXPECT(run_apply, "web", CONFLICT, "the next login opens it");
    EXPECT(run_replace, "web", OK, NULL);
    REQUIRE(is_version("two") && !there(job("web").login_plist));
}

/* A vm start after the stop that ended the start is the last word, unless it
 * fails. */
static void a_start_after_the_stop_counts_if_it_succeeds(void)
{
    for (int answers = 0; answers < 2; answers++) {
        begin_with_one(answers ? STATE_STOPPED : STATE_AWAKE);
        plan("two", "hold");
        define("two", "");
        unlink(at("holds-web"));
        /* The first lock after the start of two is that of the look for a
         * result, and the second that of its undoing. */
        stand_before("vm_lifecycle_lock_acquire_within", "service_job_start",
                     2);
        pid_t command = begin_standing(run_replace);
        wait_for(at("holds-web"), 1);
        EXPECT(hamn_control_stop, "web", OK, NULL);
        wait_for(at("step"), 1);
        plan("two", answers ? "ready" : "failed");
        EXPECT(run_start, "web", answers ? OK : FAILED, NULL);
        put(at("go"), "");
        if (!answers) {
            ends_as_the_stop_asked(command);
        } else {
            REQUIRE(finish(command) == FAILED);
            TOLD("rolledBack", "true");
            TOLD("previousRunning", "true");
            one_is_back(STATE_AWAKE);
        }
        remove_service();
    }
}

static void a_reset_does_not_take_back_a_stop(void)
{
    static int (*const last[])(const char *) = { hamn_control_reset,
                                                 hamn_control_stop };
    for (size_t i = 0; i < 2; i++) {
        begin_with_one(STATE_AWAKE);
        two_is_interrupted("");
        EXPECT(last[1 - i], "web", OK, NULL);
        EXPECT(last[i], "web", OK, NULL);
        REQUIRE(has_record() && !registered("web"));
        plan("three", "failed");
        define("three", "");
        EXPECT(run_replace, "web", FAILED, "stopped, as it was");
        TOLD("previousRunning", "false");
        one_is_back(STATE_STOPPED);
        remove_service();
    }
}

/* two answers while vm reset makes the new root disk, and only the version that
 * is stored then has that answer. */
static void an_answer_during_a_reset_counts(void)
{
    begin_with_one(STATE_AWAKE);
    two_is_interrupted("");
    ending = hamn_control_reset;
    stand_before("root disk", NULL, 1);
    steps.until = "made";
    pid_t reset = begin_standing(run_ending);
    wait_for(at("step"), 1);
    put(at("go"), "");
    let_it_settle();
    REQUIRE(is_awake() && has_record());
    put(at("made"), "");
    REQUIRE(finish(reset) == OK);
    REQUIRE(!has_record() && root_disks("web") == 1);
    plan("three", "failed");
    define("three", "");
    EXPECT(run_replace, "web", FAILED, "stopped, as it was");
    REQUIRE(is_version("two") && !has_record());
}

/* launchd starts the process at the registration, and does not say which one it
 * is afterwards. The process has the lifecycle lock as soon as the start gives
 * it back, and keeps it until the service has answered. */
static void a_start_that_knows_no_process_undoes_itself(void)
{
    define("one", "  # idleSeconds\n");
    EXPECT(run_apply, "web", OK, NULL);
    plan("one", "hold");
    put(at("kickstart-rc"), "5");
    /* If the start asks for the lock again, the process has it by then. */
    stand_before("vm_lifecycle_lock_acquire_within", "service_job_start", 1);
    steps.until = "holds-web";
    pid_t start = begin_standing(run_start_with_steps);
    REQUIRE(finish(start) == FAILED &&
            strstr(why, "launchd did not start service web"));
    NOT_OPEN("web");
}

/* A service that never sleeps, and has no VM all the same, gets back what it
 * had: launchd, which tries it again and again. */
static void a_version_that_did_not_answer_before_is_no_failed_return(void)
{
    static const char *const plans[] = { "failed", "refused" };
    for (size_t i = 0; i < 2; i++) {
        plan("one", "ready");
        define("one", "  # idleSeconds\n");
        EXPECT(run_replace, "web", OK, NULL);
        plan("one", plans[i]);
        fall_asleep();
        snprintf(config_one, sizeof(config_one), "%s",
                 text_of(HAMN("web/config.yaml")));
        plan("two", "failed");
        define("two", "  # idleSeconds\n");
        EXPECT(run_replace, "web", FAILED, "did not answer before either");
        REQUIRE(!strstr(why, "stopped"));
        TOLD("rolledBack", "true");
        TOLD("previousRunning", "null");
        REQUIRE(is_one() && registered("web") && !has_record() &&
                root_disks("web") == 1);
        remove_service();
    }
}

static void a_dry_run_tells_what_becomes_of_the_root_disk(void)
{
#define IMAGE(id, checked)                                                    \
    "{\"id\":" id ",\"checked\":" checked ",\"reason\":null}"
    define("one", "");
    EXPECT(run_dry, "web", OK, NULL);
    TOLD("rootDisk", "\"created\"");
    TOLD("image", IMAGE("\"" ID_A "\"", "true"));
    REQUIRE(!there(HAMN("web")) && !there(HAMN(".locks")));
    begin_with_one(STATE_AWAKE);
    define("two", "");
    EXPECT(run_dry, "web", OK, NULL);
    TOLD("rootDisk", "\"kept\"");
    define("two", OTHER_IMAGE);
    EXPECT(run_dry, "web", OK, NULL);
    TOLD("rootDisk", "\"replaced\"");
    TOLD("image", IMAGE("\"" ID_B "\"", "true"));
    char off[64];
    snprintf(off, sizeof(off), "%d the Docker VM is off",
             (int)SERVICE_IMAGE_FAILED);
    put(at("image-off"), off);
    EXPECT(run_dry, "web", OK, NULL);
    TOLD("rootDisk", "\"unknown\"");
    TOLD("image", "{\"id\":null,\"checked\":false,\"reason\":"
         "\"the Docker VM is off\"}");
    put(at("path/Dockerfile"), "FROM scratch\n");
    define("two", "  image: {profile: docker, build: {context: path}}\n");
    EXPECT(run_dry, "web", OK, NULL);
    TOLD("rootDisk", "\"unknown\"");
    REQUIRE(strstr(cJSON_PrintUnformatted(told("image")), "built first"));
    EXPECT(run_replace, "web", INVALID, NULL);
    TOLD("rolledBack", "null");
    one_is_back(STATE_AWAKE);
}

/* ---- What others do at the same time ---- */

static int times_in_log(const char *line)
{
    int times = 0;
    for (const char *at_line = text_of(at("log"));
         (at_line = strstr(at_line, line)); at_line++)
        times++;
    return times;
}

/* vm start sees that two answered, which an interrupted replacement had put in
 * place, and then waits for the registration lock, while the next replacement
 * stores three and is killed. The record names two since. */
static void a_start_ends_only_the_replacement_that_it_looked_at(void)
{
    char disk[PATH_MAX];
    int status;
    begin_with_one(STATE_AWAKE);
    two_is_interrupted(OTHER_IMAGE);
    EXPECT(hamn_control_stop, "web", OK, NULL);
    plan("two", "ready");
    plan("three", "failed");
    define("three", "");
    snprintf(disk, sizeof(disk), "%s", root_disk("web"));
    unlink(at("converting"));
    unlink(at("go"));
    put(at("convert-waits"), "");
    steps.fault = FAULT_KILL;
    steps.chosen = 1;
    steps.only = "service_job_start";
    steps.after = "service_definition_save";
    pid_t command = begin(run_replace, "web");
    memset(&steps, 0, sizeof(steps));
    wait_for(at("converting"), 1);
    int before = times_in_log("service web answered");
    pid_t start = begin(run_start, "web");
    for (int i = 0; times_in_log("service web answered") == before; i++) {
        REQUIRE(i < 6000);
        usleep(5 * 1000);
    }
    put(at("go"), "");
    REQUIRE(waitpid(command, &status, 0) == command && WIFSIGNALED(status));
    REQUIRE(finish(start) == OK);
    REQUIRE(is_version("three") && has_record() && there(disk));
    unlink(at("convert-waits"));
    let_it_settle();
    two_is_the_one_to_go_back_to();
}

/* The command stands still before the step only, the first of that name after
 * the step after; meanwhile the user gives another one. */
static void another_command_at(enum state state, const char *only,
                               const char *after,
                               int (*other)(const char *name),
                               const char *plan_two, int expected)
{
    begin_with_one(state);
    plan("two", plan_two);
    define("two", "");
    unlink(at("step"));
    unlink(at("go"));
    steps.fault = FAULT_WAITS;
    steps.chosen = 1;
    steps.only = only;
    steps.after = after;
    pid_t command = begin(run_replace, "web");
    memset(&steps, 0, sizeof(steps));
    wait_for(at("step"), 1);
    EXPECT(other, "web", OK, NULL);
    put(at("go"), "");
    REQUIRE(finish(command) == expected);
    TOLD("rolledBack", "true");
    int starts = other == run_start;
    TOLD("previousRunning", starts ? "true" : "false");
    one_is_back(starts ? STATE_AWAKE : STATE_STOPPED);
    remove_service();
}

/* What the user asked for after the state was read is the last word, whatever
 * that state was. */
static void a_start_since_the_state_was_read_wins(void)
{
    another_command_at(STATE_STOPPED, "/service-replacement.json", NULL,
                       run_start, "failed", FAILED);
}

static void a_start_after_the_old_version_was_stopped_wins(void)
{
    another_command_at(STATE_STOPPED, "root copy", NULL, run_start, "ready",
                       CONFLICT);
}

/* Regression: the vm start works already when the state is read, and has not
 * registered the service yet. Its operation is known by then, but not its end. */
static void a_start_that_is_under_way_wins(const char *plan_two, int expected)
{
    begin_with_one(STATE_STOPPED);
    plan("two", plan_two);
    define("two", "");
    unlink(at("step"));
    unlink(at("go"));
    steps.fault = FAULT_WAITS;
    steps.chosen = 1;
    steps.only = "service_job_register";
    pid_t start = begin(run_start_with_steps, "web");
    memset(&steps, 0, sizeof(steps));
    wait_for(at("step"), 1);
    /* The record comes after the state was read. The command cannot have the
     * lifecycle lock before the start ends, and goes on once that succeeded. */
    pid_t command = begin(run_replace, "web");
    wait_for(HAMN("web/service-replacement.json"), 1);
    REQUIRE(kill(command, SIGSTOP) == 0);
    put(at("go"), "");
    REQUIRE(finish(start) == OK && is_awake());
    REQUIRE(kill(command, SIGCONT) == 0);
    REQUIRE(finish(command) == expected);
    if (expected == OK) {
        TOLD("started", "true");
        REQUIRE(is_version("two") && is_awake() && !has_record());
    } else {
        TOLD("rolledBack", "true");
        TOLD("previousRunning", "true");
        one_is_back(STATE_AWAKE);
    }
    remove_service();
}

static void a_start_under_way_when_the_state_is_read_wins(void)
{
    a_start_that_is_under_way_wins("failed", FAILED);
    a_start_that_is_under_way_wins("ready", OK);
}

/* The service was stopped already, and is not to be started now either. */
static void a_stop_of_a_service_that_was_stopped_wins(void)
{
    another_command_at(STATE_STOPPED, NULL, "/service-replacement.json",
                       hamn_control_stop, "ready", FAILED);
}

/* The image of the same definition is looked for again, and two answers in the
 * meantime: it is the version to go on with, and not to go back from. */
static void a_version_that_answers_before_it_is_applied_again_stays(void)
{
    begin_with_one(STATE_AWAKE);
    two_is_interrupted(OTHER_IMAGE);
    unlink(at("step"));
    steps.fault = FAULT_WAITS;
    steps.chosen = 1;
    steps.only = "resolve";
    pid_t command = begin(run_replace, "web");
    memset(&steps, 0, sizeof(steps));
    wait_for(at("step"), 1);
    /* FAKE/go is for both: the command is to go on after two has answered. */
    REQUIRE(kill(command, SIGSTOP) == 0);
    plan("two", "ready");
    put(at("go"), "");
    let_it_settle();
    REQUIRE(is_awake() && has_record());
    pid_t answered = process_of("web");
    plan("two", "failed"); /* its next start, if there is one */
    REQUIRE(kill(command, SIGCONT) == 0);
    REQUIRE(finish(command) == OK);
    TOLD("started", "false");
    REQUIRE(is_version("two") && is_awake() && !has_record() &&
            process_of("web") == answered && root_disks("web") == 1);
}

/* The version before is back, and the memory for telling so is short: the
 * details get fewer, but none is read after its end. */
static void without_memory_for_the_details_the_return_is_told(void)
{
    static const int lost[] = { 1, 2, 3, 7, 20 };
    begin_with_one(STATE_AWAKE);
    plan("two", "failed");
    put(at("print-two"), "a line of two\n");
    for (size_t i = 0; i < sizeof(lost) / sizeof(lost[0]); i++) {
        define("two", "");
        lost_allocation = lost[i];
        pid_t command = begin(run_replace, "web");
        lost_allocation = 0;
        REQUIRE(finish(command) == FAILED);
        TOLD("rolledBack", "true");
        TOLD("previousRunning", "true");
        one_is_back(STATE_AWAKE);
    }
}

/* The first write for web, which db connects to: db starts all the same, and
 * its own operation can begin. */
static void a_target_without_an_operation_record_does_not_stop_a_start(void)
{
    begin_with_one(STATE_STOPPED);
    put(at("plan-db"), "ready");
    define_db("  connects: [web]\n");
    EXPECT(run_apply, "db", OK, NULL);
    steps.fault = FAULT_FAILS;
    steps.chosen = 1;
    steps.only = "operation.json";
    pid_t start = begin(run_start_with_steps, "db");
    memset(&steps, 0, sizeof(steps));
    REQUIRE(finish(start) == OK && there(at("step")));
    const cJSON *target = cJSON_GetArrayItem(told("targets"), 0);
    REQUIRE(strcmp(cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(target, "result")), "failed") == 0);
}

/* ---- What it tells ---- */

static int run_status(const char *name)
{
    return hamn_control_query(name, &command_output);
}

/* The last command as vm status has it: how far it came, and nothing about a
 * VM, which a command on a service does not start. */
static void last_command_is(const char *operation, const char *phase)
{
    EXPECT(run_status, "web", OK, NULL);
    const cJSON *last = told("lastOperation");
#define LAST(member) \
    cJSON_GetStringValue(cJSON_GetObjectItemCaseSensitive(last, member))
    if (strcmp(LAST("operation"), operation) != 0 ||
        strcmp(LAST("phase"), phase) != 0 ||
        strcmp(LAST("status"), "completed") != 0 ||
        cJSON_HasObjectItem(last, "startedVm"))
        die_here(__LINE__, said);
}

static void the_last_command_has_a_phase_that_is_true(void)
{
    begin_with_one(STATE_AWAKE);
    last_command_is("vm start", "launched");
    define("two", "");
    plan("two", "ready");
    EXPECT(run_replace, "web", OK, NULL);
    last_command_is("vm apply", "launched");
    EXPECT(run_start, "web", OK, NULL);
    last_command_is("vm start", "running");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    last_command_is("vm stop", "stopped");
    EXPECT(hamn_control_reset, "web", OK, NULL);
    last_command_is("vm reset", "root-disk-replaced");
    EXPECT(run_start, "web", OK, NULL);
    last_command_is("vm start", "launched");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    /* It sleeps until a connection comes. */
    put(at("plan-db"), "ready");
    define_db("  connects: [web]\n");
    EXPECT(run_apply, "db", OK, NULL);
    EXPECT(run_start, "db", OK, NULL);
    last_command_is("vm start", "registered");
    /* Back in the state it had, which needs no command of its own. */
    EXPECT(hamn_control_stop, "web", OK, NULL);
    plan("three", "failed");
    define("three", "");
    EXPECT(run_replace, "web", FAILED, "stopped, as it was");
    last_command_is("vm apply", "previous-version-restored");
}

static void a_start_tells_where_the_service_is(void)
{
    char listen[96], line[128], address[64];
    begin_with_one(STATE_AWAKE);
    TOLD("address", "null");
    /* The look at the definition before it says nothing of its own. */
    REQUIRE(times_in_log("would be") == 0 &&
            times_in_log("service web: created") == 1);
    REQUIRE(times_in_log("service web answers; only services that connect to "
                         "it reach it") == 1);
    snprintf(address, sizeof(address), "\"127.0.0.1:%d\"", port);
    static const char *const protocols[] = { "http", "tcp" };
    for (size_t i = 0; i < 2; i++) {
        snprintf(listen, sizeof(listen),
                 "  listen: 127.0.0.1:%d\n  protocol: %s\n", port,
                 protocols[i]);
        define("two", listen);
        plan("two", "ready");
        EXPECT(run_replace, "web", OK, NULL);
        TOLD("address", address);
        snprintf(line, sizeof(line), "service web answers on %s127.0.0.1:%d\n",
                 i == 0 ? "http://" : "", port);
        REQUIRE(times_in_log(line) == 1);
        /* Also when it ran so before. */
        EXPECT(run_replace, "web", OK, NULL);
        TOLD("started", "false");
        TOLD("address", address);
        REQUIRE(times_in_log("service web: unchanged") == (int)i + 1);
    }
}

/* ---- The output and the size of the details ---- */

static void append(const char *path, const char *text, size_t length)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0600);
    REQUIRE(fd >= 0 && proc_write_all(fd, text, length) == 0);
    close(fd);
}

/* Whatever a service prints around its secrets, and wherever its log is cut:
 * no secret, nor the end of one, is in the result. */
static void no_secret_survives_being_cut(void)
{
    static char secret[512], text[300 * 1024];
    char log[PATH_MAX], previous[PATH_MAX];
    REQUIRE(fs_mkdirs(at("dir/logs"), 0700) == 0);
    snprintf(log, sizeof(log), "%s", at("dir/logs/service.log"));
    snprintf(previous, sizeof(previous), "%s",
             at("dir/logs/service.previous.log"));
    for (int round = 0; round < 60; round++) {
        struct service_definition owner = { 0 };
        struct service_map *secrets = &owner.secrets;
        struct service_log_mark mark;
        size_t length = 1 + choose(sizeof(secret) - 1), used = 0;
        /* Letters that the rest of the text does not have, unless it is so
         * short that the text has it by chance. */
        for (size_t i = 0; i < length; i++)
            secret[i] = (char)('A' + choose(26));
        secret[length] = '\0';
        REQUIRE(service_map_set(secrets, "SECRET", secret) == 0 &&
                service_map_set(secrets, "EMPTY", "") == 0);
        unlink(log);
        unlink(previous);
        append(log, "EARLIER\n", 8);
        service_log_mark(at("dir"), &mark);
        size_t size = choose(2) ? sizeof(text) : 1 + choose(4000);
        while (used < size) {
            size_t left = size - used;
            unsigned what = choose(8);
            if (what == 0 && left >= length) {
                memcpy(text + used, secret, length);
                used += length;
            } else {
                text[used++] = what == 1 ? '\n' : what == 2 ? '\x01' :
                    what == 3 ? '\xe3' : (char)('a' + choose(26));
            }
        }
        /* The log can become the previous one in the middle of a secret. */
        size_t first = choose(2) ? choose((unsigned)size) : size;
        append(log, text, first);
        if (first < size) {
            REQUIRE(rename(log, previous) == 0);
            append(log, text + first, size - first);
        }
        cJSON *lines = service_output_since(
            at("dir"), &mark, (const struct service_map *const[]){ secrets },
            1);
        REQUIRE(lines && cJSON_GetArraySize(lines) <= SERVICE_OUTPUT_LINES);
        size_t bytes = 0;
        for (cJSON *line = lines->child; line; line = line->next) {
            bytes += strlen(line->valuestring);
            for (const char *c = line->valuestring; *c; c++)
                REQUIRE((unsigned char)*c >= 0x20 && *c != 0x7f &&
                        !(*c >= 'A' && *c <= 'Z'));
        }
        REQUIRE(bytes <= SERVICE_OUTPUT_BYTES && bytes > 0);
        cJSON_Delete(lines);
        service_definition_free(&owner);
    }
}

/* What the service prints when its secret has the given value. */
static char *printed_with(const char *value, const char *output)
{
    struct service_definition owner = { 0 };
    struct service_log_mark mark;
    REQUIRE(fs_mkdirs(at("dir/logs"), 0700) == 0 &&
            service_map_set(&owner.secrets, "SECRET", value) == 0);
    service_log_mark(at("dir"), &mark);
    append(at("dir/logs/service.log"), output, strlen(output));
    cJSON *lines = service_output_since(
        at("dir"), &mark,
        (const struct service_map *const[]){ &owner.secrets }, 1);
    char *text = cJSON_PrintUnformatted(lines);
    REQUIRE(text);
    cJSON_Delete(lines);
    service_definition_free(&owner);
    return text;
}

/* A program puts text of its own before each line, or ends them with CR LF. */
static void every_line_of_a_secret_is_hidden(void)
{
#define PRINTS(value, output, expected)                                       \
    do {                                                                      \
        char *text = printed_with(value, output);                             \
        if (strcmp(text, expected) != 0)                                      \
            die_here(__LINE__, text);                                         \
        cJSON_free(text);                                                     \
    } while (0)
#define KEY "-----BEGIN KEY-----\nabc\n\n  x \n-----END KEY-----\n"
#define HIDDEN "[redacted]"
    PRINTS(KEY, "| -----BEGIN KEY-----\n| abc\n|\n|   x \n| -----END KEY----- .\n",
           "[\"| " HIDDEN "\",\"| " HIDDEN "\",\"|\",\"|   " HIDDEN
           " \",\"| " HIDDEN " .\"]");
    PRINTS(KEY, "abc\r\n-----END KEY-----\r\nab c\n",
           "[\"" HIDDEN "\",\"" HIDDEN "\",\"ab c\"]");
    /* One that was stored with CR LF, or CR alone. */
    PRINTS("first\r\nsecond\r\n", "1 first\n2 second\n",
           "[\"1 " HIDDEN "\",\"2 " HIDDEN "\"]");
    PRINTS("first\rsecond", "1 first\n2 second\n",
           "[\"1 " HIDDEN "\",\"2 " HIDDEN "\"]");
    /* The value without the blanks around it, also when it has one line. */
    PRINTS(" \tone word\n", "got <one word>\n", "[\"got <" HIDDEN ">\"]");
    /* Lines of brackets and commas are in most output, and tell nothing. */
    PRINTS("{\n  \"key\": \"k1\"\n},\n[]\n",
           "{\n  \"key\": \"k1\"\n},\nf(a[], {b})\n",
           "[\"{\",\"  " HIDDEN "\",\"},\",\"f(a[], {b})\"]");
    /* But a value of nothing else is one. */
    PRINTS("[[{{", "x [[{{ y\n", "[\"x " HIDDEN " y\"]");
    PRINTS("\n \r\n", "nothing is hidden\n", "[\"nothing is hidden\"]");
}

static void the_details_stay_in_their_bounds(void)
{
    char *copy;
    /* The whole object stays in its bounds, and keeps what matters most. */
    struct service_failure failure = { .stage = SERVICE_STAGE_START,
                                        .rolled_back = SERVICE_YES };
    REQUIRE((copy = malloc(SERVICE_FAILURE_MAX + 1)));
    memset(copy, 'w', SERVICE_FAILURE_MAX);
    copy[SERVICE_FAILURE_MAX] = '\0';
    cJSON *warnings = cJSON_CreateArray(), *output = cJSON_CreateArray();
    cJSON_AddItemToArray(warnings, cJSON_CreateString(copy));
    cJSON_AddItemToArray(output, cJSON_CreateString("the last line"));
    failure.warnings = warnings;
    failure.output = output;
    char *object = service_failure_text(&failure);
    REQUIRE(object && strlen(object) <= SERVICE_FAILURE_MAX &&
            strstr(object, "the last line") && strstr(object, "rolledBack") &&
            !strstr(object, "www"));
    cJSON_free(object);
    cJSON_Delete(warnings);
    cJSON_Delete(output);
    free(copy);
}

static const struct world_case cases[] = {
#define CASE(function) { #function, function }
    CASE(the_old_version_answers_until_the_new_one_is_ready_to_start),
    CASE(what_is_unchanged_is_only_started),
    CASE(a_new_service_that_does_not_answer_stays_stopped),
    CASE(a_failure_tells_what_the_new_version_printed),
    CASE(a_failure_hides_the_secrets_of_the_build_too),
    CASE(a_second_failure_is_not_called_a_return),
    CASE(a_mac_without_room_is_told),
    CASE(without_enough_time_nothing_is_stopped),
    CASE(a_change_during_the_conversion_is_noticed),
    CASE(a_second_replacement_is_refused_and_a_stop_is_obeyed),
    CASE(a_stop_after_an_interrupted_replacement_is_obeyed),
    CASE(the_other_commands_leave_or_remove_the_record),
    CASE(a_version_that_answered_after_the_command_died_counts),
    CASE(a_signal_does_not_stop_going_back),
    CASE(a_service_that_never_sleeps_is_replaced_too),
    CASE(a_version_that_does_not_fit_any_more_is_not_brought_back),
    CASE(a_version_that_answered_once_counts_whatever_came_later),
    CASE(a_stop_between_the_steps_is_obeyed),
    CASE(a_stop_that_ended_the_start_needs_no_record),
    CASE(one_of_two_stops_is_enough),
    CASE(a_stop_that_ended_the_registration_needs_no_record),
    CASE(a_stop_right_after_the_registration_needs_no_record),
    CASE(a_stop_of_the_version_before_needs_no_record),
    CASE(a_stop_of_a_registration_that_was_found_needs_no_record),
    CASE(a_stop_after_a_start_needs_no_record),
    CASE(a_stop_of_a_version_that_only_sleeps_needs_no_record),
    CASE(the_undoing_of_another_start_is_no_stop),
    CASE(the_undoing_before_the_look_for_a_result_is_no_stop),
    CASE(the_last_failed_start_leaves_nothing_registered),
    CASE(a_failed_start_leaves_the_next_one_alone),
    CASE(a_failed_start_waits_for_the_one_with_the_lock),
    CASE(a_service_that_only_the_login_opens_is_replaced),
    CASE(a_start_after_the_stop_counts_if_it_succeeds),
    CASE(a_reset_does_not_take_back_a_stop),
    CASE(an_answer_during_a_reset_counts),
    CASE(a_start_that_knows_no_process_undoes_itself),
    CASE(a_version_that_did_not_answer_before_is_no_failed_return),
    CASE(a_dry_run_tells_what_becomes_of_the_root_disk),
    CASE(a_start_ends_only_the_replacement_that_it_looked_at),
    CASE(a_start_since_the_state_was_read_wins),
    CASE(a_start_after_the_old_version_was_stopped_wins),
    CASE(a_start_under_way_when_the_state_is_read_wins),
    CASE(a_stop_of_a_service_that_was_stopped_wins),
    CASE(a_version_that_answers_before_it_is_applied_again_stays),
    CASE(without_memory_for_the_details_the_return_is_told),
    CASE(a_target_without_an_operation_record_does_not_stop_a_start),
    CASE(the_last_command_has_a_phase_that_is_true),
    CASE(a_start_tells_where_the_service_is),
    CASE(no_secret_survives_being_cut),
    CASE(every_line_of_a_secret_is_hidden),
    CASE(the_details_stay_in_their_bounds),
    CASE(at_every_write_of_the_operation_a_failure),
    CASE(at_every_write_of_the_operation_a_failure_while_going_back),
    CASE(at_every_step_a_failure),
    CASE(at_every_step_a_failure_while_going_back),
    CASE(at_every_step_a_cancellation),
    CASE(at_every_step_a_cancellation_while_going_back),
    CASE(at_every_step_the_end_of_the_process),
    CASE(at_every_step_the_end_of_the_process_while_going_back),
    CASE(at_every_step_of_vm_stop_a_failure),
    CASE(at_every_step_of_vm_stop_the_end_of_the_process),
    CASE(at_every_step_of_vm_delete_a_failure),
    CASE(at_every_step_of_vm_delete_the_end_of_the_process),
    CASE(at_every_step_of_vm_reset_a_failure),
    CASE(at_every_step_of_vm_reset_the_end_of_the_process),
    CASE(a_command_that_dies_while_launchd_ends_the_service_is_repeated),
#undef CASE
};

int main(int argc, char **argv)
{
    const char *wanted = getenv("HAMN_TEST_SEED");
    seed = wanted ? (uint32_t)strtoul(wanted, NULL, 10) : arc4random();
    if (!getenv("FAKE"))
        fprintf(stderr, "HAMN_TEST_SEED=%u\n", seed);
    return world_main(argc, argv, cases, sizeof(cases) / sizeof(cases[0]),
                      "service replacement");
}
