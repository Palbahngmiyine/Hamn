#include "vmrun/owner.h"

#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include <dispatch/dispatch.h>

#include "core/guest_panic.h"
#include "core/log.h"
#include "util/fs.h"
#include "util/proc.h"

/* After the panic banner the kernel prints its report (registers, call
 * trace) and ends it with "---[ end Kernel panic"; a CPU wedged by the damage
 * may never print the end, so the wait for it is bounded. */
#define PANIC_REPORT_GRACE_SEC 2

/* Every reason the console relay can report fits the panic record. */
_Static_assert(CONSOLE_PANIC_REASON_CAP <= GUEST_PANIC_DETAIL_CAP,
               "a console panic reason must fit the guest panic record");

/* Whether path is a regular file that holds exactly the text expected. */
static int regular_file_matches(const char *path, const char *expected)
{
    size_t expected_len = strlen(expected);
    if (expected_len >= 256)
        return 0;
    int fd = open(path, O_RDONLY | O_NOFOLLOW);
    if (fd < 0)
        return 0;
    struct stat open_sb, path_sb;
    char buf[256];
    ssize_t n = pread(fd, buf, expected_len + 1, 0);
    int matches = fstat(fd, &open_sb) == 0 && S_ISREG(open_sb.st_mode) &&
                  lstat(path, &path_sb) == 0 && S_ISREG(path_sb.st_mode) &&
                  open_sb.st_dev == path_sb.st_dev &&
                  open_sb.st_ino == path_sb.st_ino &&
                  n == (ssize_t)expected_len &&
                  memcmp(buf, expected, expected_len) == 0;
    close(fd);
    return matches;
}

int vm_owner_write_identity(struct vm_owner *owner, const char *pidfile,
                            const char *identity_file)
{
    uint64_t sec = 0, usec = 0;
    unsigned char executable_uuid[16];
    if (proc_start_identity(getpid(), &sec, &usec) != 0 ||
        proc_executable_identity(getpid(), executable_uuid) != 0)
        return -1;
    char executable_uuid_hex[33];
    proc_executable_uuid_format(executable_uuid, executable_uuid_hex);
    int identity_len = snprintf(owner->identity_text,
                                sizeof(owner->identity_text),
                                "%d %llu %llu %s\n", getpid(),
                                (unsigned long long)sec,
                                (unsigned long long)usec,
                                executable_uuid_hex);
    int pid_len = snprintf(owner->pid_text, sizeof(owner->pid_text), "%d\n",
                           getpid());
    if (identity_len <= 0 ||
        identity_len >= (int)sizeof(owner->identity_text) ||
        pid_len <= 0 || pid_len >= (int)sizeof(owner->pid_text))
        return -1;
    /* Before each write: one that fails can still have put the file in place,
     * and release compares the contents anyway. */
    owner->identity_file = identity_file;
    if (fs_write_file_atomic(identity_file, owner->identity_text,
                             (size_t)identity_len, 0600) != 0)
        return -1;
    owner->pidfile = pidfile;
    if (fs_write_file_atomic(pidfile, owner->pid_text, (size_t)pid_len,
                             0600) != 0)
        return -1;
    owner->start_sec = sec;
    owner->start_usec = usec;
    return 0;
}

int vm_owner_serve_control(struct vm_owner *owner, const char *path,
                           vz_vm *vm, ctl_stop_fn on_stop)
{
    if (ctlsock_serve(path, vm, owner->start_sec, owner->start_usec, on_stop,
                      &owner->control_dev, &owner->control_ino) != 0)
        return -1;
    owner->control_socket = path;
    return 0;
}

/* Main queue only: the first of the panic's two events is the one handled, and
 * neither once the owner is released. */
static void handle_panic(void *context)
{
    struct vm_owner_panic *panic = context;
    struct vm_owner *owner = panic->owner;
    if (!atomic_exchange(&owner->panic_armed, 0))
        return;
    if (owner->panic_record &&
        guest_panic_record(owner->panic_record, panic->reason,
                           (long long)time(NULL)) != 0)
        logerr("vmrun: cannot record the guest kernel panic in %s: %s",
               owner->panic_record, strerror(errno));
    owner->on_panic(panic->reason);
}

/* Console relay queue. Each stage has its own copy of the reason, in the
 * owner so that no memory is needed to stop a VM whose kernel is gone. */
static void on_console_panic(enum console_panic_stage stage,
                             const char *reason, void *context)
{
    struct vm_owner *owner = context;
    struct vm_owner_panic *panic = stage == CONSOLE_PANIC_STARTED
                                       ? &owner->panic_started
                                       : &owner->panic_ended;
    panic->owner = owner;
    snprintf(panic->reason, sizeof(panic->reason), "%s", reason);
    if (stage == CONSOLE_PANIC_STARTED) {
        logmsg("vmrun: guest kernel panic on the console");
        dispatch_after_f(dispatch_time(DISPATCH_TIME_NOW,
                                       PANIC_REPORT_GRACE_SEC * NSEC_PER_SEC),
                         dispatch_get_main_queue(), panic, handle_panic);
        return;
    }
    dispatch_async_f(dispatch_get_main_queue(), panic, handle_panic);
}

/* Sets *err to the formatted message and returns -1. */
static int fail(char **err, const char *fmt, ...)
    __attribute__((format(printf, 2, 3)));
static int fail(char **err, const char *fmt, ...)
{
    va_list ap;
    va_start(ap, fmt);
    if (vasprintf(err, fmt, ap) < 0)
        *err = NULL;
    va_end(ap);
    return -1;
}

int vm_owner_open_console(struct vm_owner *owner, const char *serial_log,
                          const char *panic_record, vm_owner_panic_fn on_panic,
                          char **err)
{
    int log_fd = open(serial_log, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC,
                      0644);
    if (log_fd < 0)
        return fail(err, "cannot open serial log %s: %s", serial_log,
                    strerror(errno));
    int pipe_fds[2] = { -1, -1 };
    int rc;
    if (pipe(pipe_fds) != 0 ||
        fcntl(pipe_fds[0], F_SETFD, FD_CLOEXEC) != 0 ||
        fcntl(pipe_fds[1], F_SETFD, FD_CLOEXEC) != 0) {
        rc = fail(err, "cannot create the guest console pipe: %s",
                  strerror(errno));
        goto close_all;
    }
    /* vz_vm_spec reads descriptor 0 as "no console"; the process's standard
     * descriptors are open, so the pipe never gets it. */
    if (pipe_fds[0] <= STDERR_FILENO || pipe_fds[1] <= STDERR_FILENO) {
        rc = fail(err, "the guest console pipe got a standard descriptor");
        goto close_all;
    }
    owner->panic_record = panic_record;
    owner->on_panic = on_panic;
    atomic_store(&owner->panic_armed, 1);
    /* The relay owns its two descriptors from here on, started or not. */
    if (console_relay_start(pipe_fds[0], log_fd, on_console_panic,
                            owner) != 0) {
        close(pipe_fds[1]);
        return fail(err, "cannot relay the guest console to %s", serial_log);
    }
    return pipe_fds[1];

close_all:
    close(log_fd);
    if (pipe_fds[0] >= 0)
        close(pipe_fds[0]);
    if (pipe_fds[1] >= 0)
        close(pipe_fds[1]);
    return rc;
}

void vm_owner_release(struct vm_owner *owner)
{
    /* No lock: on_panic itself may end the process, which releases. */
    atomic_store(&owner->panic_armed, 0);
    if (owner->identity_file &&
        regular_file_matches(owner->identity_file, owner->identity_text)) {
        if (owner->pidfile &&
            regular_file_matches(owner->pidfile, owner->pid_text))
            (void)unlink(owner->pidfile);
        (void)unlink(owner->identity_file);
    }
    owner->identity_file = NULL;
    owner->pidfile = NULL;
    if (owner->control_socket)
        (void)ctlsock_unlink_owned(owner->control_socket, owner->control_dev,
                                   owner->control_ino);
    owner->control_socket = NULL;
}
