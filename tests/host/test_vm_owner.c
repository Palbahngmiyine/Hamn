/* What vmrun/owner.h promises a process that owns a VM: only what the process
 * put there is removed, and once; the control socket reports the start time
 * of the identity files; a console that cannot be opened is an error with
 * nothing left open; and a guest kernel panic is recorded and then handed
 * over once, on the main queue, whether or not its report ends, unless the
 * owner was released first.
 *
 * ctlsock.c is compiled into this test a second time (Makefile) with
 * vz_vm_state renamed to the test's; no VM is involved. The cases run beside
 * the main queue and wait for its callbacks, not for time, except to show
 * that a second callback does not happen. */
#include <assert.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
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
#include "vz/vz_shim.h"

#define FAILURE_DEADLINE_SEC 10

static char root[PATH_MAX];
static int vm;
static dispatch_semaphore_t stopped;

/* The Makefile renames this and ctlsock.c's call of it. */
enum vz_state vz_vm_state(vz_vm *asked)
{
    assert(asked == (vz_vm *)&vm);
    return VZ_ST_RUNNING;
}

static void on_stop(void)
{
    dispatch_assert_queue(dispatch_get_main_queue());
    dispatch_semaphore_signal(stopped);
}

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

static void releasing_twice_leaves_a_successors_files(void)
{
    static struct vm_owner owner;
    vm_owner_release(&owner);
    char *pidfile = at("twice.pid"), *identity = at("twice.identity"),
         *control = at("twice.sock");
    assert(vm_owner_write_identity(&owner, pidfile, identity) == 0);
    assert(vm_owner_serve_control(&owner, control, (vz_vm *)&vm,
                                  on_stop) == 0);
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
    assert(vm_owner_serve_control(&first, control, (vz_vm *)&vm,
                                  on_stop) == 0);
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
    assert(vm_owner_serve_control(&identified, control, (vz_vm *)&vm,
                                  on_stop) == 0);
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

    assert(vm_owner_serve_control(&anonymous, bare, (vz_vm *)&vm,
                                  on_stop) == 0);
    assert(ctlsock_query_status(bare, reply, sizeof(reply),
                                FAILURE_DEADLINE_SEC * 1000) ==
           CTLSOCK_QUERY_OK);
    assert(strstr(reply, "\"start_sec\":0,\"start_usec\":0}"));

    struct sockaddr_un address = { .sun_family = AF_UNIX };
    strcpy(address.sun_path, control);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    static const char stop[] = "{\"cmd\":\"stop\"}\n";
    assert(fd >= 0 && connect(fd, (struct sockaddr *)&address,
                              sizeof(address)) == 0 &&
           write(fd, stop, sizeof(stop) - 1) == sizeof(stop) - 1);
    wait_for(stopped);
    close(fd);

    /* A socket this call did not make is an error and stays. */
    static struct vm_owner refused;
    assert(vm_owner_serve_control(&refused, bare, (vz_vm *)&vm,
                                  on_stop) == -1);
    vm_owner_release(&refused);
    assert(exists(bare));
    vm_owner_release(&identified);
    vm_owner_release(&anonymous);
    assert(!exists(control) && !exists(bare));
}

static void never_panics(const char *reason)
{
    (void)reason;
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
    static struct vm_owner owner;
    char *log = at("unopened.log"), *missing = at("absent/serial.log"),
         *expected = NULL, *err = NULL;
    int before = open_descriptors();

    assert(vm_owner_open_console(&owner, missing, NULL, never_panics,
                                 &err) == -1);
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
    int console = vm_owner_open_console(&owner, log, NULL, never_panics, &err);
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
    console = vm_owner_open_console(&owner, log, NULL, never_panics, &err);
    int left = fcntl(STDIN_FILENO, F_GETFD) >= 0 ||
               fcntl(STDOUT_FILENO, F_GETFD) >= 0;
    assert(dup2(input, STDIN_FILENO) == STDIN_FILENO &&
           dup2(output, STDOUT_FILENO) == STDOUT_FILENO);
    close(input);
    close(output);
    assert(console == -1 && !left);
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

static void panicked(struct console_case *one, const char *reason)
{
    dispatch_assert_queue(dispatch_get_main_queue());
    if (atomic_fetch_add(&one->calls, 1) > 0)
        return;
    clock_gettime(CLOCK_MONOTONIC, &one->at);
    one->recorded = exists(one->record);
    snprintf(one->reason, sizeof(one->reason), "%s", reason);
    dispatch_semaphore_signal(one->called);
}

static void ended_panicked(const char *reason) { panicked(&ended, reason); }
static void cut_off_panicked(const char *reason) { panicked(&cut_off, reason); }
static void unrecorded_panicked(const char *reason)
{
    panicked(&unrecorded, reason);
}
static void released_panicked(const char *reason)
{
    panicked(&released, reason);
}

static void print(struct console_case *one, const char *text)
{
    ssize_t length = (ssize_t)strlen(text);
    assert(write(one->console, text, (size_t)length) == length);
}

static void open_console(struct console_case *one, const char *log,
                         const char *record, vm_owner_panic_fn on_panic)
{
    char *err = NULL;
    one->log = at(log);
    one->record = at(record);
    one->called = dispatch_semaphore_create(0);
    one->console = vm_owner_open_console(&one->owner, one->log, one->record,
                                         on_panic, &err);
    assert(one->console > STDERR_FILENO && !err);
    assert(fcntl(one->console, F_GETFD) & FD_CLOEXEC);
}

static double seconds_between(struct timespec from, struct timespec to)
{
    return (double)(to.tv_sec - from.tv_sec) +
           (double)(to.tv_nsec - from.tv_nsec) / 1e9;
}

static void release_on_the_main_queue(void *owner)
{
    vm_owner_release(owner);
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
    open_console(&ended, "ended.log", "ended.json", ended_panicked);
    open_console(&cut_off, "cut-off.log", "cut-off.json", cut_off_panicked);
    open_console(&unrecorded, "unrecorded.log", "absent/record.json",
                 unrecorded_panicked);
    open_console(&released, "released.log", "released.json",
                 released_panicked);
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

static void run_beside_the_main_queue(void *unused)
{
    (void)unused;
    releasing_twice_leaves_a_successors_files();
    what_another_process_put_there_stays();
    a_half_written_identity_is_released();
    files_in_place_after_a_failed_write_are_released();
    files_that_a_failed_write_did_not_replace_stay();
    the_control_socket_reports_the_identitys_start_time();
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
