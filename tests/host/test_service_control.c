/*
 * The commands that change a service (service/control.h, service/start.h and
 * service/prepare.h) without launchd, a VM or an image: helpers/service_world.h
 * plays those.
 */
#include "helpers/service_world.h"

/* The commands of this test look at a disk through this one, linked instead of
 * the system's: with FAKE/no-look nobody can tell what is at a root disk. */
int lstat(const char *path, struct stat *status)
{
    const char *name = strrchr(path, '/');
    if (name && strncmp(name, "/root-", 6) == 0 &&
        access(at("no-look"), F_OK) == 0) {
        errno = EIO;
        return -1;
    }
    return fstatat(AT_FDCWD, path, status, AT_SYMLINK_NOFOLLOW);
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

static void apply(const char *name, const char *extra)
{
    write_definition(name, extra);
    REQUIRE(finish(begin(run_apply, name)) == OK);
    put(at("plan-%s", name), "ready");
}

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
    /* launchd cannot start a program that is gone, and logs nothing. */
    char list[8192], *program;
    snprintf(list, sizeof(list), "%s", text_of(job("web").plist));
    REQUIRE((program = strstr(list, "<array>")) &&
            (program = strstr(program, "<string>/")));
    program[strlen("<string>/")] = '!'; /* a folder that is not there */
    put(job("web").plist, list);
    EXPECT(run_start, "web", FAILED, "which is not there; put it back");
    REQUIRE(registered("web"));
    put(at("plan-web"), "ready");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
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

/* vm start tells the status besides, in the same process. */
static int run_start_and_look(const char *name)
{
    int rc = run_start(name);
    char *status;
    REQUIRE(hamn_control_query(name, &status) == 0);
    free(command_output);
    command_output = status;
    log_set_error("the reason of the start");
    return rc;
}

static void a_start_that_is_cancelled_undoes_itself(void)
{
    apply("web", SLEEPS);
    put(at("plan-web"), "hold");
    pid_t start = begin(run_start_and_look, "web");
    wait_for(at("holds-web"), 1);
    REQUIRE(kill(start, SIGTERM) == 0);
    REQUIRE(finish(start) == CANCELLED);
    NOT_OPEN("web");
    /* The status was asked for after the cancellation, and is one. */
    REQUIRE(!strstr(text_of(at("log")), "cannot ask launchctl"));
    REQUIRE(strstr(said, "\"phase\":\"launched\""));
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

/* A vm start of name that stands still while it waits for the result, until it
 * gets SIGCONT. */
static pid_t a_start_that_stands(const char *name)
{
    put(at("plan-%s", name), "late");
    pid_t start = begin(run_start, name);
    wait_for(at("late-%s", name), 1);
    /* From then on it waits for the result. */
    struct vm_lifecycle_lock lock = take_lock(name);
    REQUIRE(kill(start, SIGSTOP) == 0);
    int status;
    REQUIRE(waitpid(start, &status, WUNTRACED) == start && WIFSTOPPED(status));
    vm_lifecycle_lock_release(&lock);
    return start;
}

/* db is stopped and opened again, as a target that sleeps, while its first
 * start stands still. Nothing but the property list tells the two
 * registrations apart: an idle target has neither a request nor a result. */
static void a_start_does_not_undo_a_later_registration(void)
{
    apply("db", SLEEPS);
    apply("web", SLEEPS "  connects: [db]\n");
    pid_t first = a_start_that_stands("db");
    EXPECT(hamn_control_stop, "db", OK, NULL);
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(strstr(said, "{\"name\":\"db\",\"result\":\"registered\""));
    REQUIRE(kill(first, SIGCONT) == 0);
    REQUIRE(finish(first) == FAILED &&
            strstr(why, "was stopped while it started"));
    REQUIRE(registered("db") && listed("db") && there(job("db").plist));
}

/* web is stopped, changed and started again meanwhile: the answer is that of
 * a version which the first start did not start. */
static void an_answer_of_another_version_is_not_that_of_the_start(void)
{
    apply("web", SLEEPS);
    pid_t first = a_start_that_stands("web");
    EXPECT(hamn_control_stop, "web", OK, NULL);
    apply("web", SLEEPS "  args: [other]\n");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(kill(first, SIGCONT) == 0);
    REQUIRE(finish(first) == FAILED &&
            strstr(why, "was stopped while it started"));
    REQUIRE(registered("web") && listed("web") && there(vm_file("web")));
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

/* Regression: web was started, and store was not even registered. */
static void targets_that_change_meanwhile_are_not_passed_over(void)
{
    apply("db", "");
    apply("store", SLEEPS);
    apply("web", SLEEPS "  connects: [db]\n");
    put(at("plan-db"), "hold");
    pid_t start = begin(run_start, "web");
    wait_for(at("holds-db"), 1);
    apply("web", SLEEPS "  connects: [store]\n");
    put(at("go"), "");
    REQUIRE(finish(start) == FAILED && strstr(why, "run vm start again"));
    NOT_OPEN("web");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(registered("web") && registered("store"));
    /* Any other change is just what is started. */
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(hamn_control_stop, "db", OK, NULL);
    apply("web", SLEEPS "  connects: [db]\n");
    put(at("plan-db"), "hold");
    unlink(at("go"));
    unlink(at("holds-db"));
    start = begin(run_start, "web");
    wait_for(at("holds-db"), 1);
    apply("web", SLEEPS "  connects: [db]\n  args: [other]\n");
    put(at("go"), "");
    REQUIRE(finish(start) == OK && registered("web"));
}

/* The same one step further: db was opened without store, and the start said
 * that everything was. */
static void targets_of_a_target_that_change_meanwhile_are_told(void)
{
    apply("redis", "");
    apply("store", SLEEPS);
    apply("db", SLEEPS "  connects: [redis]\n");
    apply("web", SLEEPS "  connects: [db]\n");
    put(at("plan-redis"), "hold");
    pid_t start = begin(run_start, "web");
    wait_for(at("holds-redis"), 1);
    apply("db", SLEEPS "  connects: [store]\n");
    put(at("go"), "");
    REQUIRE(finish(start) == OK && registered("web"));
    REQUIRE(strstr(said, "{\"name\":\"db\",\"result\":\"failed\",\"message\":"
                         "\"the services that db connects to were changed"));
    NOT_OPEN("db");
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(registered("db") && registered("store"));
}

static pid_t process_of(const char *name)
{
    return atoi(text_of(at("pid-%s", job(name).label)));
}

/* Design 5.6: a target gets its own answer from admission, and one that the Mac
 * has no room for is told, but the service that was asked for starts. */
static void a_target_that_is_refused_does_not_stop_the_start(void)
{
    apply("db", "");
    apply("store", "");
    apply("web", SLEEPS "  connects: [db, store]\n");
    put(at("plan-db"), "refused");
    EXPECT(run_whole_start, "web", OK, NULL);
    REQUIRE(strstr(said, "\"kind\":\"Service\"") &&
            strstr(said, "\"startedTargets\":[{\"name\":\"db\",\"result\":"
                         "\"refused\",\"message\":\"service db did not answer: "
                         "the Mac has no room for it\"},{\"name\":\"store\","
                         "\"result\":\"ready\",\"message\":null}]"));
    REQUIRE(there(vm_file("web")) && there(vm_file("store")));
    /* db waits for room: it is registered, and has neither a VM nor a request
     * that another process could take for its own. */
    REQUIRE(registered("db") && listed("db") && !there(vm_file("db")) &&
            !there(HAMN("db/service-start.json")));
    put(at("plan-db"), "ready");
    EXPECT(run_whole_start, "db", OK, NULL);
    REQUIRE(there(vm_file("db")));
}

/* Begins vm start of web while its target db holds its own wake up, and returns
 * once the command has looked for the result of db many times. */
static pid_t begin_with_a_slow_target(void)
{
    unlink(at("go"));
    unlink(at("holds-db"));
    put(at("plan-db"), "hold");
    forget_calls();
    pid_t start = begin(run_whole_start, "web");
    wait_for(at("holds-db"), 1);
    put(at("looks"), "20");
    for (int i = 0; there(at("looks")); i++) {
        int status;
        REQUIRE(i < 3000 && waitpid(start, &status, WNOHANG) == 0);
        usleep(10 * 1000);
    }
    return start;
}

static void a_start_waits_for_a_target_that_wakes_slowly(void)
{
    static const char ready[] = "\"startedTargets\":[{\"name\":\"db\","
        "\"result\":\"ready\",\"message\":null}]";
    apply("db", "");
    apply("web", SLEEPS "  connects: [db]\n");
    pid_t start = begin_with_a_slow_target();
    /* One after the other: web is not open yet, and its lock is free. */
    struct vm_lifecycle_lock lock = take_lock("web");
    REQUIRE(!registered("web"));
    vm_lifecycle_lock_release(&lock);
    put(at("go"), "");
    REQUIRE(finish(start) == OK && strstr(said, ready));
    REQUIRE(there(vm_file("db")) && there(vm_file("web")));

    /* web runs, and only db has to wake: nobody touches web, and the command
     * does not end before db is up. */
    EXPECT(hamn_control_stop, "db", OK, NULL);
    pid_t earlier = process_of("web");
    char result[4096];
    snprintf(result, sizeof(result), "%s",
             text_of(HAMN("web/service-result.json")));
    start = begin_with_a_slow_target();
    REQUIRE(!there(vm_file("db")) && registered("db"));
    put(at("go"), "");
    REQUIRE(finish(start) == OK && strstr(said, ready));
    REQUIRE(there(vm_file("db")) && there(vm_file("web")));
    REQUIRE(process_of("web") == earlier && kill(earlier, 0) == 0 &&
            strcmp(text_of(HAMN("web/service-result.json")), result) == 0);
    /* The one registration and the one launch are those of db. */
    REQUIRE(calls("bootstrap") == 1 && calls("kickstart") == 1 &&
            calls("bootout") == 0);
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

/* On a volume that ignores case, DB finds the directory of db, but nothing
 * that connects to db. */
static void a_service_is_not_changed_under_another_spelling(void)
{
    apply("db", SLEEPS);
    apply("web", SLEEPS "  connects: [db]\n");
    EXPECT(run_start, "web", OK, NULL);
    if (!there(HAMN("DB"))) /* a volume that tells them apart */
        return;
    static int (*const commands[])(const char *) = {
        hamn_control_delete, run_purge, hamn_control_stop, hamn_control_reset,
        run_start };
    for (size_t i = 0; i < sizeof(commands) / sizeof(commands[0]); i++) {
        forget_calls();
        EXPECT(commands[i], "DB", FAILED, "differs only in case");
        REQUIRE(calls("bootout") == 0 && registered("db") &&
                there(root_disk("db")) && !there(HAMN("db/deleted")));
    }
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

/* A new one in its place would lose what the service wrote. */
static void a_root_disk_that_cannot_be_looked_at_is_not_replaced(void)
{
    char before[PATH_MAX], config[8192];
    apply("web", SLEEPS);
    put(root_disk("web"), "written by the service");
    snprintf(before, sizeof(before), "%s", root_disk("web"));
    snprintf(config, sizeof(config), "%s", text_of(HAMN("web/config.yaml")));
    write_definition("web", SLEEPS "  env: {A: b}\n");
    put(at("no-look"), "");
    EXPECT(run_apply, "web", FAILED, "cannot look at the root disk");
    unlink(at("no-look"));
    REQUIRE(strcmp(text_of(HAMN("web/config.yaml")), config) == 0 &&
            strcmp(text_of(before), "written by the service") == 0 &&
            root_disks("web") == 1);
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(strcmp(text_of(root_disk("web")), "written by the service") == 0);
    /* The disk of the version to go back to, which only the record names. */
    EXPECT(run_begin_replacement, "web", OK, NULL);
    apply("web", SLEEPS "  image: {profile: docker, reference: other}\n");
    put(HAMN("web/service-replacement.json"), "{");
    write_definition("web", SLEEPS "  env: {A: b}\n");
    EXPECT(run_apply, "web", FAILED, "replacement record");
}

/* The property list for the next login is there while launchd has no job: a vm
 * start was killed between the two, or nobody is logged in. Regression: the
 * change was made, and the next login opened what the list says. */
static void a_service_that_the_next_login_opens_is_not_stopped(void)
{
    apply("web", SLEEPS "  atLogin: true\n");
    asleep("web");
    REQUIRE(unlink(at("job-%s", job("web").label)) == 0);
    write_definition("web", SLEEPS);
    EXPECT(run_apply, "web", CONFLICT, "use vm stop --profile web first");
    REQUIRE(there(job("web").login_plist));
    struct service_definition web = stored("web");
    REQUIRE(web.at_login);
    service_definition_free(&web);
    /* Whether the list is there cannot be told. */
    REQUIRE(chmod(in_home("Library/LaunchAgents"), 0) == 0);
    pid_t blind = begin(run_apply, "web");
    int rc = finish(blind);
    REQUIRE(chmod(in_home("Library/LaunchAgents"), 0700) == 0);
    REQUIRE(rc == FAILED && strstr(why, "cannot tell whether service web is "
                                        "stopped"));
    EXPECT(hamn_control_stop, "web", OK, NULL);
    EXPECT(run_apply, "web", OK, NULL);
    REQUIRE(!there(job("web").login_plist));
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
    EXPECT(run_apply, "web", INVALID, "no image was built for this call");
    REQUIRE(!there(HAMN("web")));
    /* What vm apply --start says too (12.11). */
    cJSON *details = cJSON_Parse(said);
    REQUIRE(strcmp(cJSON_GetStringValue(cJSON_GetObjectItem(details, "stage")),
                   "convert") == 0 &&
            cJSON_IsNull(cJSON_GetObjectItem(details, "rolledBack")) &&
            cJSON_GetArraySize(cJSON_GetObjectItem(details, "output")) == 0);
    cJSON_Delete(details);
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
    EXPECT(run_uninstall, "", FAILED, "cannot safely stop every service; "
           "nothing was removed: launchctl cannot tell whether service");
    unlink(at("print-rc"));
    REQUIRE(registered("web") && registered("db"));
    EXPECT(run_end_all, "", OK, NULL);
    REQUIRE(!registered("web") && !registered("db") &&
            !there(job("web").login_plist) && there(other) &&
            !there(vm_file("web")));
}

/* Its folder was removed by hand, and a service of another case came after it:
 * on a volume that ignores case both names have one lock. */
static void a_registration_in_another_case_does_not_stop_an_uninstall(void)
{
    char reason[SERVICE_REASON_CAP];
    apply("web", SLEEPS);
    EXPECT(run_start, "web", OK, NULL);
    REQUIRE(service_registered_add("Web", reason) == 0);
    put(at("job-%s", job("Web").label), "");
    EXPECT(run_end_all, "", OK, NULL);
    REQUIRE(!registered("web") && !there(at("job-%s", job("Web").label)) &&
            !listed("web") && !listed("Web"));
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
    /* launchd takes no path that depends on a folder. */
    REQUIRE(chdir(root) == 0 && setenv("PATH", "bin", 1) == 0);
    snprintf(expected, sizeof(expected), "0 %s", link);
    program_is(one, "hamn", expected);
    REQUIRE(setenv("PATH", at("path"), 1) == 0);
    snprintf(expected, sizeof(expected), "1 %s", one);
    /* A link that leads elsewhere is not the installation's. */
    REQUIRE(unlink(link) == 0 && symlink(program, link) == 0);
    program_is(one, link, expected);
}

/* ---- vm diagnostics ---- */

static int run_diagnostics(const char *archive)
{
    /* One that waits for a writer would wait for ever. */
    alarm(20);
    return hamn_control_diagnostics("web", archive, &command_output);
}

/* A log that is another name of config.yaml would bring its secrets along, also
 * once a vm apply has put a new config.yaml in place, and a pipe is no log. */
static void only_a_file_of_its_own_is_a_log(void)
{
    static char bytes[256 * 1024];
    REQUIRE(setenv("PIN", "violet42", 1) == 0);
    apply("web", SLEEPS "  secretEnv: [PIN]\n");
    unsetenv("PIN");
    REQUIRE(fs_mkdirs(HAMN("web/logs"), 0700) == 0);
    REQUIRE(link(HAMN("web/config.yaml"), HAMN("web/logs/service-run.log")) ==
            0);
    for (int pipe = 0; pipe < 2; pipe++) {
        char archive[PATH_MAX];
        snprintf(archive, sizeof(archive), "%s", at("%d.tar", pipe));
        if (pipe)
            REQUIRE(mkfifo(HAMN("web/logs/serial.log"), 0600) == 0);
        EXPECT(run_diagnostics, archive, OK, NULL);
        int fd = open(archive, O_RDONLY);
        ssize_t length = read(fd, bytes, sizeof(bytes));
        close(fd);
        REQUIRE(length > 0 && !memmem(bytes, (size_t)length, "violet42", 8));
        REQUIRE(memmem(bytes, (size_t)length, "(log unavailable)", 17));
    }
    char archive[PATH_MAX];
    snprintf(archive, sizeof(archive), "%s", at("replaced.tar"));
    apply("web", SLEEPS "  env: {A: b}\n");
    REQUIRE(strstr(text_of(HAMN("web/logs/service-run.log")), "violet42"));
    EXPECT(run_diagnostics, archive, OK, NULL);
    int fd = open(archive, O_RDONLY);
    ssize_t length = read(fd, bytes, sizeof(bytes));
    close(fd);
    REQUIRE(length > 0 && !memmem(bytes, (size_t)length, "violet42", 8));
    REQUIRE(memmem(bytes, (size_t)length, "kind: Service", 13));
}

static const struct world_case cases[] = {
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
    CASE(an_answer_of_another_version_is_not_that_of_the_start),
    CASE(targets_are_opened_first_and_stay),
    CASE(targets_that_change_meanwhile_are_not_passed_over),
    CASE(targets_of_a_target_that_change_meanwhile_are_told),
    CASE(a_target_that_is_refused_does_not_stop_the_start),
    CASE(a_start_waits_for_a_target_that_wakes_slowly),
    CASE(memory_that_cannot_be_there_at_once_is_a_warning),
    CASE(an_interrupted_replacement_ends_when_the_service_answers),
    CASE(a_stop_ends_a_wake),
    CASE(a_stop_ends_a_registration_that_came_after_its_first_look),
    CASE(what_is_not_known_to_be_stopped_is_not_touched),
    CASE(a_service_that_others_use_is_not_deleted),
    CASE(a_service_is_not_changed_under_another_spelling),
    CASE(a_deleted_service_keeps_its_data_and_comes_back),
    CASE(a_service_that_cannot_be_read_can_be_stopped_and_purged),
    CASE(a_service_is_known_without_its_kind),
    CASE(a_damaged_service_keeps_its_disks),
    CASE(the_second_of_two_purges_finds_nothing_left),
    CASE(a_command_looks_again_once_it_has_waited),
    CASE(a_purge_waits_for_no_other_change),
    CASE(a_reset_changes_only_the_root_disk),
    CASE(a_change_copies_the_root_disk_and_a_new_image_does_not),
    CASE(a_root_disk_that_cannot_be_looked_at_is_not_replaced),
    CASE(a_service_that_the_next_login_opens_is_not_stopped),
    CASE(a_service_that_ran_during_the_copy_is_not_replaced),
    CASE(images_that_cannot_be_used_change_nothing),
    CASE(folders_that_would_be_lost_are_a_warning),
    CASE(two_changes_cannot_make_a_cycle_together),
    CASE(registrations_without_a_service_end_with_the_next_list),
    CASE(all_services_end_before_an_uninstall),
    CASE(a_registration_in_another_case_does_not_stop_an_uninstall),
    CASE(a_damaged_list_is_named_and_can_be_removed),
    CASE(nothing_is_opened_again_during_an_uninstall),
    CASE(two_homes_do_not_touch_each_other),
    CASE(docker_profiles_never_ask_launchd),
    CASE(a_size_for_a_service_is_refused),
    CASE(the_registered_program_is_the_link_that_an_upgrade_changes),
    CASE(only_a_file_of_its_own_is_a_log),
#undef CASE
};

int main(int argc, char **argv)
{
    return world_main(argc, argv, cases, sizeof(cases) / sizeof(cases[0]),
                      "service control");
}
