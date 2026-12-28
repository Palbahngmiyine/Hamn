/* What vmrun/owner.h promises a process that owns a VM: only what the process
 * put there is removed, and once; the control socket reports the start time
 * of the identity files, and a client of one VM can neither stop nor describe
 * the next one, whichever thread released the first; a console that cannot be
 * opened is an error with nothing left open; and a guest kernel panic is
 * recorded and then handed
 * over once, on the main queue, whether or not its report ends, unless the
 * owner was released first; and the end of the consoles is reported once their
 * logs are complete.
 *
 * No VM is involved. The cases run beside
 * the main queue and wait for its callbacks, not for time, except to show
 * that a second callback does not happen. */
#include <assert.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "vmrun/owner.h"

#define FAILURE_DEADLINE_SEC 10

static char root[PATH_MAX];
static dispatch_semaphore_t stopped;

/* For the sources of the program too: how often a descriptor was closed that
 * was not open, and could have been another thread's by then. */
static atomic_int closed_twice;
int real_close(int fd) __asm__("_close$NOCANCEL");
int close(int fd)
{
    int rc = real_close(fd);
    if (rc != 0 && errno == EBADF)
        atomic_fetch_add(&closed_twice, 1);
    return rc;
}

static const char *running(void *context)
{
    (void)context;
    dispatch_assert_queue(dispatch_get_main_queue());
    return "running";
}

static void on_stop(void *context)
{
    (void)context;
    dispatch_assert_queue(dispatch_get_main_queue());
    dispatch_semaphore_signal(stopped);
}

static const struct ctlsock_handlers HANDLERS = { .state = running,
                                                  .stop = on_stop };

/* A path of one case; the owner keeps it, so it is never freed. */
static char *at(const char *name)
{
    char *path = NULL;
    assert(asprintf(&path, "%s/%s", root, name) > 0);
    return path;
}

static int exists(const char *path)
{
    struct stat sb;
    return lstat(path, &sb) == 0;
}

static void write_file(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    ssize_t length = (ssize_t)strlen(text);
    assert(fd >= 0 && write(fd, text, (size_t)length) == length &&
           close(fd) == 0);
}

static void read_file(const char *path, char *text, size_t cap)
{
    int fd = open(path, O_RDONLY);
    assert(fd >= 0);
    ssize_t length = read(fd, text, cap - 1);
    assert(length >= 0 && close(fd) == 0);
    text[length] = '\0';
}

static void bind_socket(const char *path)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    assert(strlen(path) < sizeof(address.sun_path));
    strcpy(address.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    assert(fd >= 0 && bind(fd, (struct sockaddr *)&address,
                           sizeof(address)) == 0 && close(fd) == 0);
}

static void wait_for(dispatch_semaphore_t event)
{
    assert(dispatch_semaphore_wait(
               event, dispatch_time(DISPATCH_TIME_NOW,
                                    FAILURE_DEADLINE_SEC * NSEC_PER_SEC)) ==
           0);
}

static const char STOP[] = "{\"cmd\":\"stop\"}\n";

static int connect_to(const char *path)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    assert(strlen(path) < sizeof(address.sun_path));
    strcpy(address.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    struct timeval deadline = { .tv_sec = FAILURE_DEADLINE_SEC };
    assert(fd >= 0 && setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &deadline,
                                 sizeof(deadline)) == 0 &&
           connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0);
    return fd;
}

/* An answer to a later connection shows that every earlier one at path was
 * accepted and what it had sent by then was read. */
static void expect_state(const char *path, const char *state)
{
    char reply[256], expected[64];
    snprintf(expected, sizeof(expected), "{\"state\":\"%s\",", state);
    assert(ctlsock_query_status(path, reply, sizeof(reply),
                                FAILURE_DEADLINE_SEC * 1000) ==
           CTLSOCK_QUERY_OK);
    assert(strncmp(reply, expected, strlen(expected)) == 0);
}

static void releasing_twice_leaves_a_successors_files(void)
{
    static struct vm_owner owner;
    vm_owner_release(&owner);
    char *pidfile = at("twice.pid"), *identity = at("twice.identity"),
         *control = at("twice.sock");
    assert(vm_owner_write_identity(&owner, pidfile, identity) == 0);
    assert(vm_owner_serve_control(&owner, control, &HANDLERS) == 0);
    char identity_text[256], pid_text[64];
    read_file(identity, identity_text, sizeof(identity_text));
    read_file(pidfile, pid_text, sizeof(pid_text));
    vm_owner_release(&owner);
    assert(!exists(identity) && !exists(pidfile) && !exists(control));

    /* Even the same bytes are no longer this owner's. */
    write_file(identity, identity_text);
    write_file(pidfile, pid_text);
    bind_socket(control);
    vm_owner_release(&owner);
    assert(exists(identity) && exists(pidfile) && exists(control));
    assert(unlink(identity) == 0 && unlink(pidfile) == 0 &&
           unlink(control) == 0);
}

static void what_another_process_put_there_stays(void)
{
    static struct vm_owner first, second;
    char *pidfile = at("replaced.pid"), *identity = at("replaced.identity"),
         *control = at("replaced.sock");
    assert(vm_owner_write_identity(&first, pidfile, identity) == 0);
    assert(vm_owner_serve_control(&first, control, &HANDLERS) == 0);
    write_file(identity, "1 2 3 another\n");
    /* Kept aside, so that the new socket cannot get its inode number. */
    char *aside = at("aside.sock");
    assert(rename(control, aside) == 0);
    bind_socket(control);
    vm_owner_release(&first);
    assert(exists(identity) && exists(pidfile) && exists(control));
    assert(unlink(control) == 0 && unlink(aside) == 0);

    assert(vm_owner_write_identity(&second, pidfile, identity) == 0);
    write_file(pidfile, "1\n");
    vm_owner_release(&second);
    assert(!exists(identity) && exists(pidfile));
    assert(unlink(pidfile) == 0);
}

/* A process that lives on without its VM has neither file, also when the other
 * was lost before. */
static void what_is_left_of_an_identity_goes(void)
{
    static struct vm_owner without_identity, without_pidfile;
    char *pidfile = at("left.pid"), *identity = at("left.identity");
    assert(vm_owner_write_identity(&without_identity, pidfile, identity) ==
           0);
    assert(unlink(identity) == 0);
    vm_owner_release(&without_identity);
    assert(!exists(identity) && !exists(pidfile));
    assert(vm_owner_write_identity(&without_pidfile, pidfile, identity) == 0);
    assert(unlink(pidfile) == 0);
    vm_owner_release(&without_pidfile);
    assert(!exists(identity) && !exists(pidfile));
    /* Nor does it take the pid file of another process. */
    static struct vm_owner replaced;
    assert(vm_owner_write_identity(&replaced, pidfile, identity) == 0);
    assert(unlink(identity) == 0);
    write_file(pidfile, "1\n");
    vm_owner_release(&replaced);
    assert(exists(pidfile) && unlink(pidfile) == 0);
}

/* The main queue runs the release: a file that nobody writes to must not hold
 * it, or the end of the VM is never seen. */
static void a_release_does_not_wait_for_a_pipe(void)
{
    static struct vm_owner owner;
    char *pidfile = at("pipe.pid"), *identity = at("pipe.identity");
    assert(vm_owner_write_identity(&owner, pidfile, identity) == 0);
    assert(unlink(identity) == 0 && mkfifo(identity, 0600) == 0);
    vm_owner_release(&owner);
    assert(exists(identity) && exists(pidfile));
    assert(unlink(identity) == 0 && unlink(pidfile) == 0);
}

static void a_half_written_identity_is_released(void)
{
    static struct vm_owner owner;
    char *identity = at("half.identity");
    assert(vm_owner_write_identity(&owner, at("absent/half.pid"),
                                   identity) == -1);
    assert(exists(identity));
    vm_owner_release(&owner);
    assert(!exists(identity));
}

/* Makes the next writes of path fail: at "open" with nothing written, at
 * "fsync" with the new file already in place. */
static void fail_writes_of(const char *path, const char *stage)
{
    assert(setenv("HAMN_TEST_FAIL_ATOMIC_PARENT_PATH", path, 1) == 0 &&
           setenv("HAMN_TEST_FAIL_ATOMIC_PARENT_STAGE", stage, 1) == 0);
}

static void stop_failing_writes(void)
{
    assert(unsetenv("HAMN_TEST_FAIL_ATOMIC_PARENT_PATH") == 0 &&
           unsetenv("HAMN_TEST_FAIL_ATOMIC_PARENT_STAGE") == 0);
}

static void files_in_place_after_a_failed_write_are_released(void)
{
    static struct vm_owner by_identity, by_pidfile;
    char *pidfile = at("unsynced.pid"), *identity = at("unsynced.identity");
    fail_writes_of(identity, "fsync");
    assert(vm_owner_write_identity(&by_identity, pidfile, identity) == -1);
    assert(exists(identity) && !exists(pidfile));
    vm_owner_release(&by_identity);
    assert(!exists(identity));

    fail_writes_of(pidfile, "fsync");
    assert(vm_owner_write_identity(&by_pidfile, pidfile, identity) == -1);
    assert(exists(identity) && exists(pidfile));
    vm_owner_release(&by_pidfile);
    assert(!exists(identity) && !exists(pidfile));
    stop_failing_writes();
}

static void files_that_a_failed_write_did_not_replace_stay(void)
{
    static struct vm_owner by_identity, by_pidfile;
    char *pidfile = at("kept.pid"), *identity = at("kept.identity");
    write_file(identity, "1 2 3 another\n");
    write_file(pidfile, "1\n");
    fail_writes_of(identity, "open");
    assert(vm_owner_write_identity(&by_identity, pidfile, identity) == -1);
    vm_owner_release(&by_identity);
    assert(exists(identity) && exists(pidfile));

    fail_writes_of(pidfile, "open");
    assert(vm_owner_write_identity(&by_pidfile, pidfile, identity) == -1);
    vm_owner_release(&by_pidfile);
    assert(!exists(identity) && exists(pidfile));
    stop_failing_writes();
    assert(unlink(pidfile) == 0);
}

static void the_control_socket_reports_the_identitys_start_time(void)
{
    static struct vm_owner identified, anonymous;
    char *identity = at("control.identity"), *control = at("control.sock"),
         *bare = at("bare.sock");
    assert(vm_owner_write_identity(&identified, at("control.pid"),
                                   identity) == 0);
    assert(vm_owner_serve_control(&identified, control, &HANDLERS) == 0);
    char text[256], expected[256], reply[256];
    int pid;
    uint64_t sec, usec;
    read_file(identity, text, sizeof(text));
    assert(sscanf(text, "%d %" SCNu64 " %" SCNu64, &pid, &sec, &usec) == 3 &&
           pid == getpid() && sec > 0);
    snprintf(expected, sizeof(expected),
             "{\"state\":\"running\",\"pid\":%d,\"start_sec\":%" PRIu64
             ",\"start_usec\":%" PRIu64 "}\n", pid, sec, usec);
    assert(ctlsock_query_status(control, reply, sizeof(reply),
                                FAILURE_DEADLINE_SEC * 1000) ==
           CTLSOCK_QUERY_OK);
    assert(strcmp(reply, expected) == 0);

    assert(vm_owner_serve_control(&anonymous, bare, &HANDLERS) == 0);
    assert(ctlsock_query_status(bare, reply, sizeof(reply),
                                FAILURE_DEADLINE_SEC * 1000) ==
           CTLSOCK_QUERY_OK);
    assert(strstr(reply, "\"start_sec\":0,\"start_usec\":0}"));

    int fd = connect_to(control);
    assert(write(fd, STOP, sizeof(STOP) - 1) == sizeof(STOP) - 1);
    wait_for(stopped);
    close(fd);

    /* A socket this call did not make is an error and stays. */
    static struct vm_owner refused;
    assert(vm_owner_serve_control(&refused, bare, &HANDLERS) == -1);
    vm_owner_release(&refused);
    assert(exists(bare));
    vm_owner_release(&identified);
    vm_owner_release(&anonymous);
    assert(!exists(control) && !exists(bare));
}

/* One VM of a process that owns several, one after another. */
struct tenant {
    struct vm_owner owner;
    const char *state;
    atomic_int stops;
    /* When set, the state callback reports here and waits for the next. */
    dispatch_semaphore_t asked;
    dispatch_semaphore_t answer;
};

static const char *tenant_state(void *context)
{
    struct tenant *tenant = context;
    if (tenant->asked) {
        dispatch_semaphore_signal(tenant->asked);
        wait_for(tenant->answer);
    }
    return tenant->state;
}

static void tenant_stop(void *context)
{
    struct tenant *tenant = context;
    atomic_fetch_add(&tenant->stops, 1);
}

static char *tenant_observation(void *context)
{
    struct tenant *tenant = context;
    char *text = NULL;
    assert(asprintf(&text, "{\"of\":\"%s\"}", tenant->state) > 0);
    return text;
}

static void serve_tenant(struct tenant *tenant, const char *control)
{
    assert(vm_owner_serve_control(
               &tenant->owner, control,
               &(struct ctlsock_handlers){ .state = tenant_state,
                                           .stop = tenant_stop,
                                           .observe = tenant_observation,
                                           .context = tenant }) == 0);
}

static void release_on_the_main_queue(void *owner)
{
    vm_owner_release(owner);
}

/* Sends request on a connection that was made to a VM that has ended. */
static void expect_no_answer(int fd, const char *request)
{
    char byte;
    (void)write(fd, request, strlen(request));
    assert(read(fd, &byte, 1) <= 0 && errno != EAGAIN);
    close(fd);
}

static void a_client_of_an_ended_vm_does_not_reach_the_next(void)
{
    static struct tenant first = { .state = "first" },
                         second = { .state = "second" };
    char *control = at("next.sock"), reply[256];
    serve_tenant(&first, control);
    int silent = connect_to(control), halfway = connect_to(control),
        asking = connect_to(control);
    assert(write(halfway, STOP, 8) == 8);
    expect_state(control, "first");
    assert(ctlsock_query_service(control, reply, sizeof(reply),
                                 FAILURE_DEADLINE_SEC * 1000) ==
               CTLSOCK_QUERY_OK && strcmp(reply, "{\"of\":\"first\"}") == 0);

    dispatch_sync_f(dispatch_get_main_queue(), &first.owner,
                    release_on_the_main_queue);
    assert(!exists(control));
    serve_tenant(&second, control);
    errno = 0;
    expect_no_answer(silent, STOP);
    expect_no_answer(halfway, STOP + 8);
    expect_no_answer(asking, "{\"cmd\":\"service\"}\n");
    expect_state(control, "second");
    assert(atomic_load(&first.stops) == 0 && atomic_load(&second.stops) == 0);
    vm_owner_release(&second.owner);
    assert(!exists(control));
}

/* vmrun ends on its VM's queue: the release must not wait for the main queue,
 * which may itself be waiting for the VM's queue inside the state callback. */
static void a_release_does_not_wait_for_the_main_queue(void)
{
    static struct tenant busy = { .state = "busy" }, next = { .state = "next" };
    char *control = at("busy.sock");
    busy.asked = dispatch_semaphore_create(0);
    busy.answer = dispatch_semaphore_create(0);
    serve_tenant(&busy, control);
    int asking = connect_to(control), stopping = connect_to(control);
    static const char status[] = "{\"cmd\":\"status\"}\n";
    assert(write(stopping, STOP, 1) == 1 &&
           write(asking, status, sizeof(status) - 1) == sizeof(status) - 1);
    wait_for(busy.asked);
    /* The main queue is held; what is released now ends what it serves. */
    assert(write(stopping, STOP + 1, sizeof(STOP) - 2) == sizeof(STOP) - 2);
    vm_owner_release(&busy.owner);
    assert(!exists(control));
    serve_tenant(&next, control);
    dispatch_semaphore_signal(busy.answer);
    expect_state(control, "next");
    expect_no_answer(stopping, "");
    close(asking);
    assert(atomic_load(&busy.stops) == 0 && atomic_load(&next.stops) == 0);
    vm_owner_release(&next.owner);
}

static int open_descriptors(void);

static void do_nothing(void *unused)
{
    (void)unused;
}

static void served_sockets_do_not_add_up(void)
{
    static struct tenant tenants[20];
    char *control = at("many.sock");
    int before = 0;
    for (int i = 0; i < 20; i++) {
        tenants[i].state = "one";
        serve_tenant(&tenants[i], control);
        int waiting = connect_to(control);
        expect_state(control, "one");
        vm_owner_release(&tenants[i].owner);
        expect_no_answer(waiting, "");
        /* The listener has closed its descriptor once a later block runs. */
        dispatch_sync_f(dispatch_get_main_queue(), NULL, do_nothing);
        if (i == 0)
            before = open_descriptors();
    }
    assert(open_descriptors() == before);
}

static void an_owner_without_observations_says_so(void)
{
    static struct vm_owner owner;
    char *control = at("plain.sock"), reply[256];
    assert(vm_owner_serve_control(&owner, control, &HANDLERS) == 0);
    assert(ctlsock_query_service(control, reply, sizeof(reply),
                                 FAILURE_DEADLINE_SEC * 1000) ==
               CTLSOCK_QUERY_OK &&
           strcmp(reply, "{\"error\":\"unknown command\"}") == 0);
    vm_owner_release(&owner);
}

static void never_panics(const char *reason, void *context)
{
    (void)reason;
    (void)context;
    abort();
}

static int open_descriptors(void)
{
    int count = 0;
    for (int fd = 0; fd < 256; fd++)
        count += fcntl(fd, F_GETFD) >= 0;
    return count;
}

/* Before the main queue is used: the descriptors of this process are counted
 * and moved. */
static void a_console_that_cannot_be_opened_leaves_nothing_open(void)
{
    static struct vm_owner owner = { .name = "test" };
    char *log = at("unopened.log"), *missing = at("absent/serial.log"),
         *expected = NULL, *err = NULL;
    int before = open_descriptors();

    assert(vm_owner_open_console(&owner, missing, NULL, never_panics,
                                 NULL, &err) == -1);
    assert(asprintf(&expected, "cannot open serial log %s: %s", missing,
                    strerror(ENOENT)) > 0);
    assert(err && strcmp(err, expected) == 0);
    free(err);
    free(expected);
    assert(open_descriptors() == before);

    /* Room for the log, and none for the pipe. */
    struct rlimit limit, tight;
    assert(getrlimit(RLIMIT_NOFILE, &limit) == 0);
    int next = open("/dev/null", O_RDONLY);
    assert(next >= 0 && close(next) == 0);
    tight = limit;
    tight.rlim_cur = (rlim_t)next + 1;
    assert(setrlimit(RLIMIT_NOFILE, &tight) == 0);
    int console = vm_owner_open_console(&owner, log, NULL, never_panics,
                                 NULL, &err);
    assert(setrlimit(RLIMIT_NOFILE, &limit) == 0);
    assert(console == -1);
    assert(err && strstr(err, "cannot create the guest console pipe: "));
    free(err);
    assert(open_descriptors() == before);

    /* The pipe would get descriptor 1. */
    int input = dup(STDIN_FILENO), output = dup(STDOUT_FILENO);
    assert(input > 2 && output > 2);
    close(STDIN_FILENO);
    close(STDOUT_FILENO);
    console = vm_owner_open_console(&owner, log, NULL, never_panics,
                                 NULL, &err);
    int left = fcntl(STDIN_FILENO, F_GETFD) >= 0 ||
               fcntl(STDOUT_FILENO, F_GETFD) >= 0;
    assert(dup2(input, STDIN_FILENO) == STDIN_FILENO &&
           dup2(output, STDOUT_FILENO) == STDOUT_FILENO);
    close(input);
    close(output);
    assert(console == -1 && !left && !closed_twice);
    assert(err && strcmp(err, "the guest console pipe got a standard "
                              "descriptor") == 0);
    free(err);
    assert(open_descriptors() == before);
    assert(unlink(log) == 0);
}

#define PANIC "Kernel panic - not syncing: Oops: Fatal exception\n"
#define PANIC_END "---[ end Kernel panic - not syncing: Oops ]---\n"

/* One guest console each: whose report ends, whose does not, whose record
 * cannot be written, and whose owner is released before the report ends. */
static struct console_case {
    struct vm_owner owner;
    char *log;
    char *record;
    int console;
    atomic_int calls;
    int recorded;
    char reason[CONSOLE_PANIC_REASON_CAP];
    struct timespec at;
    dispatch_semaphore_t called;
} ended, cut_off, unrecorded, released;

static void panicked(const char *reason, void *context)
{
    struct console_case *one = context;
    dispatch_assert_queue(dispatch_get_main_queue());
    if (atomic_fetch_add(&one->calls, 1) > 0)
        return;
    clock_gettime(CLOCK_MONOTONIC, &one->at);
    one->recorded = exists(one->record);
    snprintf(one->reason, sizeof(one->reason), "%s", reason);
    dispatch_semaphore_signal(one->called);
}

static void print(struct console_case *one, const char *text)
{
    ssize_t length = (ssize_t)strlen(text);
    assert(write(one->console, text, (size_t)length) == length);
}

static void open_console(struct console_case *one, const char *log,
                         const char *record)
{
    char *err = NULL;
    one->owner.name = "test";
    one->log = at(log);
    one->record = at(record);
    one->called = dispatch_semaphore_create(0);
    one->console = vm_owner_open_console(&one->owner, one->log, one->record,
                                         panicked, one, &err);
    assert(one->console > STDERR_FILENO && !err);
    assert(fcntl(one->console, F_GETFD) & FD_CLOEXEC);
}

static double seconds_between(struct timespec from, struct timespec to)
{
    return (double)(to.tv_sec - from.tv_sec) +
           (double)(to.tv_nsec - from.tv_nsec) / 1e9;
}

/* Until the relay has copied text, its console's whole output, to the log. */
static void wait_for_log(const struct console_case *one, const char *text)
{
    char log[512];
    for (int ms = 0; ms < FAILURE_DEADLINE_SEC * 1000; ms++) {
        read_file(one->log, log, sizeof(log));
        if (strcmp(log, text) == 0)
            return;
        usleep(1000);
    }
    assert(!"the console's output did not reach its log");
}

static void a_panic_is_recorded_and_handed_over_once(void)
{
    /* With nothing open yet, a release does not keep the panic from being
     * handed over. */
    vm_owner_release(&ended.owner);
    open_console(&ended, "ended.log", "ended.json");
    open_console(&cut_off, "cut-off.log", "cut-off.json");
    open_console(&unrecorded, "unrecorded.log", "absent/record.json");
    open_console(&released, "released.log", "released.json");
    /* The relay reads on only after it has handled what it copied: once the
     * second line is in the log, the 2 s after the banner have started. */
    print(&released, PANIC);
    wait_for_log(&released, PANIC);
    print(&released, "Call trace:\n");
    wait_for_log(&released, PANIC "Call trace:\n");
    dispatch_sync_f(dispatch_get_main_queue(), &released.owner,
                    release_on_the_main_queue);
    print(&released, PANIC_END);

    struct timespec started;
    clock_gettime(CLOCK_MONOTONIC, &started);
    print(&cut_off, PANIC);
    print(&ended, PANIC PANIC_END);
    print(&unrecorded, PANIC PANIC_END);
    wait_for(ended.called);
    wait_for(unrecorded.called);
    wait_for(cut_off.called);
    /* The end that comes after all changes nothing. */
    print(&cut_off, PANIC_END);

    struct console_case *const all[] = { &ended, &cut_off, &unrecorded };
    for (size_t i = 0; i < 3; i++)
        assert(strcmp(all[i]->reason, "Oops: Fatal exception") == 0);
    assert(ended.recorded && cut_off.recorded && !unrecorded.recorded);
    /* The wait without an end is 2 s, and none with one. */
    assert(seconds_between(started, cut_off.at) >= 2.0);
    assert(seconds_between(ended.at, cut_off.at) > 0);
    char text[512];
    read_file(ended.record, text, sizeof(text));
    assert(strstr(text, "\"detail\":\"Oops: Fatal exception\""));

    /* Longer than the 2 s that the ended panics' own banners started, and
     * the released owner's before them. */
    sleep(3);
    assert(atomic_load(&released.calls) == 0 && !exists(released.record));
    wait_for_log(&released, PANIC "Call trace:\n" PANIC_END);
    close(released.console);
    assert(unlink(released.log) == 0);
    for (size_t i = 0; i < 3; i++) {
        assert(atomic_load(&all[i]->calls) == 1);
        close(all[i]->console);
        (void)unlink(all[i]->record);
    }
    read_file(cut_off.log, text, sizeof(text));
    assert(strcmp(text, PANIC PANIC_END) == 0);
    for (size_t i = 0; i < 3; i++)
        assert(unlink(all[i]->log) == 0);
}

static void signal_event(void *event)
{
    dispatch_assert_queue(dispatch_get_main_queue());
    dispatch_semaphore_signal(event);
}

static size_t file_size(const char *path)
{
    struct stat sb;
    assert(lstat(path, &sb) == 0);
    return (size_t)sb.st_size;
}

/* The consoles are read to their end after the release, as the guest prints
 * its last lines while the VM is torn down, and the end is told only when
 * both logs are complete. */
static void the_logs_are_complete_when_their_end_is_told(void)
{
    static struct vm_owner owner = { .name = "test" }, none;
    dispatch_semaphore_t ended = dispatch_semaphore_create(0);
    vm_owner_when_logs_end(&none, signal_event, ended);
    wait_for(ended);

    char *serial = at("last.log"), *output = at("service.log"),
         *previous = at("service.log.1"), *err = NULL;
    write_file(output, "an earlier wake\n");
    int console = vm_owner_open_console(&owner, serial, NULL, never_panics,
                                        NULL, &err);
    int service = vm_owner_open_service_log(&owner, output, previous, NULL,
                                            &err);
    assert(console > STDERR_FILENO && service > STDERR_FILENO && !err);
    assert(fcntl(service, F_GETFD) & FD_CLOEXEC);
    vm_owner_when_logs_end(&owner, signal_event, ended);
    vm_owner_release(&owner);

    static char block[1 << 16];
    memset(block, 'x', sizeof(block));
    for (int i = 0; i < 160; i++) {
        size_t written = 0;
        while (written < sizeof(block)) {
            ssize_t n = write(service, block + written,
                              sizeof(block) - written);
            assert(n > 0);
            written += (size_t)n;
        }
    }
    close(service);
    assert(dispatch_semaphore_wait(
               ended, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC / 5)) !=
           0);
    assert(write(console, "last\n", 5) == 5);
    close(console);
    wait_for(ended);
    char text[64];
    read_file(serial, text, sizeof(text));
    assert(strcmp(text, "last\n") == 0);
    /* 160 blocks are the cap, and the earlier wake pushed 16 bytes over. */
    assert(file_size(previous) == VM_OWNER_SERVICE_LOG_CAP &&
           file_size(output) == 16);
    read_file(previous, text, 17);
    assert(strcmp(text, "an earlier wake\n") == 0);
    assert(unlink(serial) == 0 && unlink(output) == 0 &&
           unlink(previous) == 0);
}

/* The console begins its log anew, and must not empty another file for it. */
static void a_serial_log_that_is_another_file_is_replaced(void)
{
    enum { HARD, SYMBOLIC, FIFO, KINDS };
    char *serial = at("linked.log"), *disk = at("data.img"), text[64];
    for (int kind = 0; kind < KINDS; kind++) {
        struct vm_owner *owner = calloc(1, sizeof(*owner));
        dispatch_semaphore_t ended = dispatch_semaphore_create(0);
        char *err = NULL;
        assert(owner);
        owner->name = "test";
        write_file(disk, "of the user\n");
        assert((kind == HARD ? link(disk, serial) :
                kind == SYMBOLIC ? symlink(disk, serial) :
                mkfifo(serial, 0600)) == 0);
        int console = vm_owner_open_console(owner, serial, NULL, never_panics,
                                            NULL, &err);
        assert(console > STDERR_FILENO && !err);
        assert(write(console, "boot\n", 5) == 5);
        close(console);
        vm_owner_when_logs_end(owner, signal_event, ended);
        wait_for(ended);
        read_file(disk, text, sizeof(text));
        assert(strcmp(text, "of the user\n") == 0);
        read_file(serial, text, sizeof(text));
        assert(strcmp(text, "boot\n") == 0);
        assert(unlink(serial) == 0 && unlink(disk) == 0);
    }
}

struct counting {
    int pieces, ends, frees;
};
static void in_brackets(void *self, const void *bytes, size_t length,
                        void (*write)(void *, const void *, size_t),
                        void *context)
{
    struct counting *counting = self;
    assert(!counting->ends && !counting->frees);
    counting->pieces++;
    write(context, "<", 1);
    write(context, bytes, length);
    write(context, ">", 1);
}
static void with_a_last_word(void *self,
                             void (*write)(void *, const void *, size_t),
                             void *context)
{
    struct counting *counting = self;
    assert(!counting->frees);
    counting->ends++;
    write(context, "end", 3);
}
static void count_free(void *self)
{
    ((struct counting *)self)->frees++;
}

static void a_filter_has_the_last_word_and_is_freed_once(void)
{
    static struct counting used, unused;
    static struct vm_owner owner = { .name = "test" }, none = { .name = "no" };
    struct console_filter filter = { &used, in_brackets, with_a_last_word,
                                      count_free };
    char *output = at("service.log"), *previous = at("service.log.1");
    char *err = NULL, text[64];
    int service = vm_owner_open_service_log(&owner, output, previous, &filter,
                                            &err);
    assert(service > STDERR_FILENO && write(service, "one", 3) == 3);
    close(service);
    dispatch_semaphore_t ended = dispatch_semaphore_create(0);
    vm_owner_when_logs_end(&owner, signal_event, ended);
    wait_for(ended);
    read_file(output, text, sizeof(text));
    assert(strcmp(text, "<one>end") == 0);
    assert(used.pieces == 1 && used.ends == 1 && used.frees == 1);
    assert(unlink(output) == 0);

    filter.self = &unused;
    assert(vm_owner_open_service_log(&none, at("no/service.log"), previous,
                                     &filter, &err) == -1 && err);
    free(err);
    assert(unused.pieces == 0 && unused.ends == 0 && unused.frees == 1);
}

static void run_beside_the_main_queue(void *unused)
{
    (void)unused;
    releasing_twice_leaves_a_successors_files();
    what_another_process_put_there_stays();
    what_is_left_of_an_identity_goes();
    a_release_does_not_wait_for_a_pipe();
    a_half_written_identity_is_released();
    files_in_place_after_a_failed_write_are_released();
    files_that_a_failed_write_did_not_replace_stay();
    the_control_socket_reports_the_identitys_start_time();
    an_owner_without_observations_says_so();
    a_client_of_an_ended_vm_does_not_reach_the_next();
    a_release_does_not_wait_for_the_main_queue();
    served_sockets_do_not_add_up();
    the_logs_are_complete_when_their_end_is_told();
    a_filter_has_the_last_word_and_is_freed_once();
    a_serial_log_that_is_another_file_is_replaced();
    a_panic_is_recorded_and_handed_over_once();
    if (rmdir(root) != 0) {
        fprintf(stderr, "FAIL: %s is not empty\n", root);
        exit(1);
    }
    printf("vm owner: all cases passed\n");
    exit(0);
}

int main(void)
{
    char temporary[] = "/tmp/hamn-vm-owner-XXXXXX";
    assert(mkdtemp(temporary) && realpath(temporary, root));
    /* The cases run in a child, so that a failed one leaves no files. */
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        alarm(60);
        assert(signal(SIGPIPE, SIG_IGN) != SIG_ERR);
        a_console_that_cannot_be_opened_leaves_nothing_open();
        stopped = dispatch_semaphore_create(0);
        dispatch_async_f(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0),
                         NULL, run_beside_the_main_queue);
        dispatch_main();
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0)
        assert(errno == EINTR);
    if (WIFEXITED(status) && WEXITSTATUS(status) == 0)
        return 0;
    fprintf(stderr, "FAIL: vm owner cases ended with status %d\n", status);
    char command[PATH_MAX + 32];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", root);
    (void)system(command);
    return 1;
}
