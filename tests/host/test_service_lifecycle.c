/* What a service needs of core/lifecycle.h: a lifecycle lock that is waited
 * for within a limit and until cancelled, the end of a VM whose process lives
 * on, and the cleanup that leaves alone what is not its own. The owner of a VM
 * is a child of this test with a real struct vm_owner and no VM. The test
 * includes lifecycle.c, to stop it between two steps. */
#include <assert.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <libproc.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "core/state.h"
#include "util/fs.h"
#include "vmrun/owner.h"

/* lifecycle.c writes the identity files with this one, so that a case can end
 * a VM or fail at an exact write, and takes every process for a hamn, as whose
 * identity alone it writes one again. */
static int write_identity_file(const char *path, const char *data, size_t len,
                               mode_t mode);

static int hamn_pidpath(int pid, void *path, uint32_t cap)
{
    (void)pid;
    return snprintf(path, cap, "/opt/bin/hamn");
}

#define fs_write_file_atomic write_identity_file
#define proc_pidpath hamn_pidpath
#include "../../host/core/lifecycle.c"
#undef fs_write_file_atomic
#undef proc_pidpath

#define FAILURE_DEADLINE_MS 10000

static struct profile profile = { .name = "web" };

static const char *at(const char *name)
{
    static char path[2][PATH_MAX];
    static int next;
    next = !next;
    return profile_path(&profile, name, path[next], sizeof(path[next]));
}

static int exists(const char *name)
{
    struct stat sb;
    return lstat(at(name), &sb) == 0;
}

static long long awake_ms(void)
{
    return (long long)(clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000);
}

static void expect_byte(int fd, char expected)
{
    struct pollfd ready = { .fd = fd, .events = POLLIN };
    char byte = 0;
    assert(poll(&ready, 1, FAILURE_DEADLINE_MS) == 1 &&
           read(fd, &byte, 1) == 1 && byte == expected);
}

static void send_byte(int fd, char byte)
{
    assert(write(fd, &byte, 1) == 1);
}

/* A child that talks with the test over a socket pair. */
struct child {
    pid_t pid;
    int fd;
};

static struct child child_start(void (*run)(int fd))
{
    int pair[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    struct child child = { .pid = fork(), .fd = pair[0] };
    assert(child.pid >= 0);
    if (child.pid == 0) {
        close(pair[0]);
        alarm(60);
        run(pair[1]);
        _exit(1);
    }
    close(pair[1]);
    return child;
}

static void child_kill(struct child *child)
{
    int status;
    assert(kill(child->pid, SIGKILL) == 0 &&
           waitpid(child->pid, &status, 0) == child->pid &&
           WIFSIGNALED(status));
    close(child->fd);
}

/* Cancels at the count-th question; 0 never does. */
struct cancel_at {
    int count;
    int asked;
    int release_fd; /* gets a byte at the first question, unless -1 */
};

static int cancelled(void *context)
{
    struct cancel_at *at_count = context;
    at_count->asked++;
    if (at_count->asked == 1 && at_count->release_fd >= 0)
        send_byte(at_count->release_fd, 'x');
    return at_count->asked == at_count->count;
}

static void hold_the_lock(int fd)
{
    struct vm_lifecycle_lock lock;
    assert(vm_lifecycle_lock_acquire("web", &lock) == 0);
    send_byte(fd, 'l');
    expect_byte(fd, 'x');
    vm_lifecycle_lock_release(&lock);
    expect_byte(fd, 'e');
}

static void a_held_lock_is_waited_for_within_limits(void)
{
    struct child holder = child_start(hold_the_lock);
    expect_byte(holder.fd, 'l');
    struct vm_lifecycle_lock lock;
    struct cancel_at never = { .release_fd = -1 };
    long long started = awake_ms();
    assert(vm_lifecycle_lock_acquire_within(
               "web", &lock, &(struct vm_wait){ .timeout_ms = 120,
                                                .cancelled = cancelled,
                                                .context = &never }) == -1);
    assert(errno == ETIMEDOUT && lock.fd == -1);
    assert(awake_ms() - started >= 120 && never.asked >= 2);

    struct cancel_at second = { .count = 2, .release_fd = -1 };
    assert(vm_lifecycle_lock_acquire_within(
               "web", &lock, &(struct vm_wait){
                                 .timeout_ms = FAILURE_DEADLINE_MS,
                                 .cancelled = cancelled,
                                 .context = &second }) == -1);
    assert(errno == ECANCELED && lock.fd == -1 && second.asked == 2);

    assert(vm_lifecycle_lock_try("web", &lock) == -1 && errno == EWOULDBLOCK);
    assert(vm_lifecycle_lock_acquire_within("../web", &lock,
                                            &(struct vm_wait){ 0 }) == -1 &&
           errno == EINVAL);

    /* The holder gives it up once the wait has begun. */
    struct cancel_at releasing = { .release_fd = holder.fd };
    assert(vm_lifecycle_lock_acquire_within(
               "web", &lock, &(struct vm_wait){
                                 .timeout_ms = FAILURE_DEADLINE_MS,
                                 .cancelled = cancelled,
                                 .context = &releasing }) == 0);
    struct vm_lifecycle_lock again;
    assert(vm_lifecycle_lock_try("web", &again) == -1);
    vm_lifecycle_lock_release(&lock);
    /* A free lock is taken without a wait. */
    assert(vm_lifecycle_lock_acquire_within("web", &lock,
                                            &(struct vm_wait){ 0 }) == 0);
    vm_lifecycle_lock_release(&lock);
    child_kill(&holder);
}

static const char *running(void *context)
{
    (void)context;
    return "running";
}

/* A service process: owns a VM until it is told 'x', and lives on. */
static void own_a_vm(int fd)
{
    static struct vm_owner owner;
    static char pidfile[PATH_MAX], identity[PATH_MAX], control[PATH_MAX];
    snprintf(pidfile, sizeof(pidfile), "%s", at("vmrun.pid"));
    snprintf(identity, sizeof(identity), "%s", at("vmrun.identity"));
    snprintf(control, sizeof(control), "%s", at("vmrun.sock"));
    assert(vm_owner_write_identity(&owner, pidfile, identity) == 0 &&
           vm_owner_serve_control(
               &owner, control,
               &(struct ctlsock_handlers){ .state = running }) == 0);
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        send_byte(fd, 'o');
        expect_byte(fd, 'x');
        /* The waiting test has looked at least once by now. */
        vm_owner_release(&owner);
        send_byte(fd, 'r');
        pause();
    });
    dispatch_main();
}

static void the_end_of_a_vm_does_not_need_the_end_of_its_process(void)
{
    struct vm_state st = { .state = "running", .ip = "192.0.2.7" };
    assert(state_save(&profile, &st) == 0);
    struct child owner = child_start(own_a_vm);
    expect_byte(owner.fd, 'o');
    int pid = 0;
    assert(vm_process_probe(&profile, &pid) == VM_PROCESS_VERIFIED &&
           pid == owner.pid);
    assert(vm_process_wait_gone(&profile, &(struct vm_wait){ 0 }) == -1 &&
           errno == ETIMEDOUT);
    struct cancel_at first = { .count = 1, .release_fd = -1 };
    assert(vm_process_wait_gone(
               &profile, &(struct vm_wait){ .timeout_ms = FAILURE_DEADLINE_MS,
                                            .cancelled = cancelled,
                                            .context = &first }) == -1 &&
           errno == ECANCELED);

    /* What a living owner has is not cleaned up. */
    assert(vm_cleanup_stale_service(&profile) == -1);
    assert(exists("vmrun.pid") && exists("vmrun.identity") &&
           exists("vmrun.sock"));
    assert(state_load(&profile, &st) == 0 && strcmp(st.state, "running") == 0);

    struct cancel_at releasing = { .release_fd = owner.fd };
    assert(vm_process_wait_gone(
               &profile, &(struct vm_wait){ .timeout_ms = FAILURE_DEADLINE_MS,
                                            .cancelled = cancelled,
                                            .context = &releasing }) == 0);
    assert(waitpid(owner.pid, NULL, WNOHANG) == 0);
    assert(vm_process_probe(&profile, NULL) == VM_PROCESS_STALE);
    assert(!exists("vmrun.pid") && !exists("vmrun.identity") &&
           !exists("vmrun.sock"));
    child_kill(&owner);
}

/* An owner that answers and whose identity files are gone, as while it
 * releases its VM: a waiter that wrote them again would name a process
 * without a VM. */
static void waiting_does_not_write_an_identity(void)
{
    struct child owner = child_start(own_a_vm);
    expect_byte(owner.fd, 'o');
    assert(unlink(at("vmrun.pid")) == 0 && unlink(at("vmrun.identity")) == 0);
    struct cancel_at third = { .count = 3, .release_fd = -1 };
    assert(vm_process_wait_gone(
               &profile, &(struct vm_wait){ .timeout_ms = FAILURE_DEADLINE_MS,
                                            .cancelled = cancelled,
                                            .context = &third }) == -1 &&
           errno == ECANCELED);
    assert(vm_cleanup_stale_service(&profile) == -1);
    assert(!exists("vmrun.pid") && !exists("vmrun.identity") &&
           exists("vmrun.sock"));
    child_kill(&owner);
}

/* What happens at the writes of a recovering probe. Counted from 1. */
static struct {
    int count;
    int release_before; /* the owner releases its VM before this write */
    int fail;           /* this write puts its file there and fails */
    int owner_fd;
} writes;

static void release_the_vm(void)
{
    send_byte(writes.owner_fd, 'x');
    expect_byte(writes.owner_fd, 'r');
}

static int write_identity_file(const char *path, const char *data, size_t len,
                               mode_t mode)
{
    writes.count++;
    if (writes.count == writes.release_before)
        release_the_vm();
    int rc = fs_write_file_atomic(path, data, len, mode);
    /* The second write is the last. */
    if (writes.count == 2 && writes.release_before == 3)
        release_the_vm();
    if (writes.count != writes.fail)
        return rc;
    errno = EIO;
    return -1;
}

/* A probe that had its answer before the release and writes after it: the
 * process lives on, and nothing may say that it still has a VM. */
static void a_release_during_a_recovery_leaves_no_identity(void)
{
    /* Without vmrun.pid, vmrun.identity, or both. */
    for (int lost = 1; lost <= 3; lost++) {
        int needed = lost == 3 ? 2 : 1;
        for (int before = 1; before <= (needed == 2 ? 3 : 1); before++) {
            struct child owner = child_start(own_a_vm);
            expect_byte(owner.fd, 'o');
            assert((!(lost & 1) || unlink(at("vmrun.pid")) == 0) &&
                   (!(lost & 2) || unlink(at("vmrun.identity")) == 0));
            memset(&writes, 0, sizeof(writes));
            writes.release_before = before;
            writes.owner_fd = owner.fd;
            int pid = 0;
            enum vm_process_state state = vm_process_probe(&profile, &pid);
            if (exists("vmrun.pid") || exists("vmrun.identity") ||
                state != VM_PROCESS_UNVERIFIED || pid != -1) {
                fprintf(stderr, "lost %d, release before write %d: state "
                        "%d, pid %d, vmrun.pid %d, vmrun.identity %d\n",
                        lost, before, state, pid, exists("vmrun.pid"),
                        exists("vmrun.identity"));
                abort();
            }
            assert(writes.count == needed);
            memset(&writes, 0, sizeof(writes));
            assert(waitpid(owner.pid, NULL, WNOHANG) == 0);
            assert(vm_process_probe(&profile, NULL) == VM_PROCESS_STALE);
            assert(vm_process_wait_gone(&profile, &(struct vm_wait){ 0 }) ==
                   0);
            assert(vm_cleanup_stale_service(&profile) == 0);
            child_kill(&owner);
        }
    }
}

/* An owner that still has its VM gets its files back, also after a write that
 * failed once the file was there; that one leaves nothing by halves. */
static void a_lost_identity_of_a_living_vm_is_written_again(void)
{
    struct child owner = child_start(own_a_vm);
    expect_byte(owner.fd, 'o');
    int pid = 0;
    for (int fail = 1; fail <= 2; fail++) {
        assert(unlink(at("vmrun.pid")) == 0 &&
               unlink(at("vmrun.identity")) == 0);
        memset(&writes, 0, sizeof(writes));
        writes.fail = fail;
        assert(vm_process_probe(&profile, &pid) == VM_PROCESS_UNVERIFIED &&
               pid == -1);
        assert(!exists("vmrun.pid") && !exists("vmrun.identity"));
        memset(&writes, 0, sizeof(writes));
        assert(vm_process_probe(&profile, &pid) == VM_PROCESS_VERIFIED &&
               pid == owner.pid && writes.count == 2);
        assert(vm_process_probe(&profile, &pid) == VM_PROCESS_VERIFIED &&
               writes.count == 2);
    }
    /* They are the owner's: its release removes them. */
    writes.owner_fd = owner.fd;
    release_the_vm();
    assert(!exists("vmrun.pid") && !exists("vmrun.identity"));
    assert(vm_process_probe(&profile, NULL) == VM_PROCESS_STALE);
    child_kill(&owner);
}

static void wait_for_the_end(int fd)
{
    (void)fd;
    for (;;)
        pause();
}

static void a_dead_owners_traces_are_removed_and_nothing_else(void)
{
    struct child owner = child_start(own_a_vm);
    expect_byte(owner.fd, 'o');
    child_kill(&owner);
    /* Its socket is still there. */
    assert(exists("vmrun.sock"));
    owner = child_start(wait_for_the_end);
    char line[128];
    int n = snprintf(line, sizeof(line),
                     "%d 1 2 00112233445566778899aabbccddeeff\n", owner.pid);
    child_kill(&owner);
    assert(fs_write_file_atomic(at("vmrun.identity"), line, (size_t)n, 0600) ==
           0);
    n = snprintf(line, sizeof(line), "%d\n", owner.pid);
    assert(fs_write_file_atomic(at("vmrun.pid"), line, (size_t)n, 0600) == 0);
    static const char *const others[] = {
        "mesh.sock", "ssh.sock", "docker.sock", "agent.sock", "plist",
        "vmrun.spawning.old", NULL
    };
    for (int i = 0; others[i]; i++)
        assert(fs_write_file_atomic(at(others[i]), "", 0, 0600) == 0);
    assert(fs_write_file_atomic(at("vmrun.pid.tmp"), "", 0, 0600) == 0 &&
           fs_write_file_atomic(at("vmrun.identity.tmp"), "", 0, 0600) == 0);

    assert(vm_process_wait_gone(&profile, &(struct vm_wait){ 0 }) == 0);
    assert(vm_cleanup_stale_service(&profile) == 0);
    assert(!exists("vmrun.pid") && !exists("vmrun.identity") &&
           !exists("vmrun.pid.tmp") && !exists("vmrun.identity.tmp") &&
           !exists("vmrun.sock"));
    struct vm_state st;
    assert(state_load(&profile, &st) == 0 && strcmp(st.state, "stopped") == 0);
    for (int i = 0; others[i]; i++)
        assert(exists(others[i]));

    /* Nothing left to remove is not an error; something that stays is. */
    assert(vm_cleanup_stale_service(&profile) == 0);
    assert(mkdir(at("vmrun.pid.tmp"), 0700) == 0);
    assert(vm_cleanup_stale_service(&profile) == -1);
    assert(rmdir(at("vmrun.pid.tmp")) == 0);
}

int main(void)
{
    char home[] = "/tmp/hamn-service-lifecycle-XXXXXX";
    assert(mkdtemp(home) && setenv("HOME", home, 1) == 0);
    snprintf(profile.dir, sizeof(profile.dir), "%s/.hamn/web", home);
    /* The cases run in a child, in a process group with their own
     * children, so that a failed one leaves neither files nor processes. */
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        assert(setpgid(0, 0) == 0 && fs_mkdirs(profile.dir, 0700) == 0);
        alarm(60);
        a_held_lock_is_waited_for_within_limits();
        the_end_of_a_vm_does_not_need_the_end_of_its_process();
        waiting_does_not_write_an_identity();
        assert(unlink(at("vmrun.sock")) == 0);
        a_release_during_a_recovery_leaves_no_identity();
        a_lost_identity_of_a_living_vm_is_written_again();
        a_dead_owners_traces_are_removed_and_nothing_else();
        _exit(0);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0)
        assert(errno == EINTR);
    (void)killpg(pid, SIGKILL);
    char command[sizeof(home) + 32];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", home);
    assert(system(command) == 0);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service lifecycle ended with status %d\n",
                status);
        return 1;
    }
    puts("service lifecycle: all cases passed");
    return 0;
}
