#include "vmrun/owner.h"

#include <assert.h>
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
#include "vmrun/capped_log.h"
#include "vmrun/pipe_relay.h"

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
    /* A pipe that somebody put there must not hold the end of a VM. */
    int fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0)
        return 0;
    struct stat open_sb, path_sb;
    char buf[256];
    int matches = fstat(fd, &open_sb) == 0 && S_ISREG(open_sb.st_mode) &&
                  lstat(path, &path_sb) == 0 && S_ISREG(path_sb.st_mode) &&
                  open_sb.st_dev == path_sb.st_dev &&
                  open_sb.st_ino == path_sb.st_ino &&
                  pread(fd, buf, expected_len + 1, 0) ==
                      (ssize_t)expected_len &&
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
                           const struct ctlsock_handlers *handlers)
{
    if (ctlsock_serve(path, handlers, owner->start_sec, owner->start_usec,
                      &owner->control) != 0)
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
        logerr("%s: cannot record the guest kernel panic in %s: %s",
               owner->name, owner->panic_record, strerror(errno));
    owner->on_panic(panic->reason, owner->panic_context);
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
        logmsg("%s: guest kernel panic on the console", owner->name);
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

/* The two descriptors of a pipe for one of the VM's consoles, both
 * close-on-exec and above 2: vz_vm_spec reads descriptor 0 as "no console",
 * and with the process's standard descriptors open the pipe never gets it. */
static int console_pipe(int fds[2], char **err)
{
    fds[0] = fds[1] = -1;
    int rc = 0;
    if (pipe(fds) != 0 || fcntl(fds[0], F_SETFD, FD_CLOEXEC) != 0 ||
        fcntl(fds[1], F_SETFD, FD_CLOEXEC) != 0)
        rc = fail(err, "cannot create the guest console pipe: %s",
                  strerror(errno));
    else if (fds[0] <= STDERR_FILENO || fds[1] <= STDERR_FILENO)
        rc = fail(err, "the guest console pipe got a standard descriptor");
    if (rc == 0)
        return 0;
    if (fds[0] >= 0)
        close(fds[0]);
    if (fds[1] >= 0)
        close(fds[1]);
    fds[0] = fds[1] = -1; /* the caller closes what is open */
    return rc;
}

/* One console more to wait for in vm_owner_when_logs_end. */
static int log_begins(struct vm_owner *owner, char **err)
{
    if (!owner->logs && !(owner->logs = dispatch_group_create()))
        return fail(err, "out of memory");
    dispatch_group_enter(owner->logs);
    return 0;
}

static void log_ended(void *context)
{
    struct vm_owner *owner = context;
    dispatch_group_leave(owner->logs);
}

/* path as an empty file with no other name, open for writing. Whatever else has
 * its name, such as a link to a disk, loses only the name: emptying that would
 * lose a file of the user's. */
static int open_serial_log(const char *path)
{
    const int flags = O_WRONLY | O_CREAT | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
    struct stat sb;
    int fd = open(path, flags, 0644);
    if (fd < 0 && errno != ELOOP && errno != ENXIO && errno != EOPNOTSUPP)
        return -1;
    if (fd >= 0) {
        if (fstat(fd, &sb) == 0 && S_ISREG(sb.st_mode) && sb.st_nlink == 1 &&
            ftruncate(fd, 0) == 0)
            return fd;
        close(fd);
    }
    return unlink(path) == 0 ? open(path, flags | O_EXCL, 0644) : -1;
}

int vm_owner_open_console(struct vm_owner *owner, const char *serial_log,
                          const char *panic_record, vm_owner_panic_fn on_panic,
                          void *context, char **err)
{
    return vm_owner_open_filtered_console(owner, serial_log, NULL, panic_record,
                                          on_panic, context, err);
}

int vm_owner_open_filtered_console(struct vm_owner *owner,
                                   const char *serial_log,
                                   const struct console_filter *filter,
                                   const char *panic_record,
                                   vm_owner_panic_fn on_panic, void *context,
                                   char **err)
{
    assert(owner->name);
    int pipe_fds[2] = { -1, -1 };
    int log_fd = open_serial_log(serial_log);
    if (log_fd < 0)
        fail(err, "cannot open serial log %s: %s", serial_log, strerror(errno));
    if (log_fd < 0 || console_pipe(pipe_fds, err) != 0 ||
        log_begins(owner, err) != 0) {
        for (int i = 0; i < 2; i++)
            if (pipe_fds[i] >= 0)
                close(pipe_fds[i]);
        if (log_fd >= 0)
            close(log_fd);
        if (filter && filter->next)
            filter->free(filter->self);
        return -1;
    }
    owner->panic_record = panic_record;
    owner->panic_context = context;
    owner->on_panic = on_panic;
    atomic_store(&owner->panic_armed, 1);
    /* The relay owns its two descriptors from here on, started or not. */
    if (console_relay_start(pipe_fds[0], log_fd, owner->name, filter,
                            on_console_panic, log_ended, owner) != 0) {
        log_ended(owner);
        close(pipe_fds[1]);
        return fail(err, "cannot relay the guest console to %s", serial_log);
    }
    return pipe_fds[1];
}

static void write_service_log(void *context, const void *bytes, size_t length)
{
    struct vm_owner *owner = context;
    capped_log_write(owner->service_log, bytes, length);
}

static void service_output(void *context, const void *bytes, size_t length)
{
    struct vm_owner *owner = context;
    if (owner->filter.next)
        owner->filter.next(owner->filter.self, bytes, length,
                           write_service_log, owner);
    else
        write_service_log(owner, bytes, length);
}

static void close_service_log(struct vm_owner *owner)
{
    capped_log_close(owner->service_log);
    owner->service_log = NULL;
    if (owner->filter.next)
        owner->filter.free(owner->filter.self);
    owner->filter = (struct console_filter){ .self = NULL };
}

static void service_output_ended(void *context)
{
    struct vm_owner *owner = context;
    if (owner->filter.next)
        owner->filter.end(owner->filter.self, write_service_log, owner);
    close_service_log(owner);
    log_ended(owner);
}

int vm_owner_open_service_log(struct vm_owner *owner, const char *path,
                              const char *previous,
                              const struct console_filter *filter, char **err)
{
    assert(owner->name && !owner->service_log);
    owner->service_log = capped_log_open(path, previous,
                                         VM_OWNER_SERVICE_LOG_CAP,
                                         owner->name);
    if (!owner->service_log) {
        fail(err, "cannot open the service log %s: %s", path, strerror(errno));
        if (filter && filter->next)
            filter->free(filter->self);
        return -1;
    }
    if (filter)
        owner->filter = *filter;
    int pipe_fds[2];
    if (console_pipe(pipe_fds, err) != 0)
        goto close_log;
    if (log_begins(owner, err) != 0) {
        close(pipe_fds[0]);
        close(pipe_fds[1]);
        goto close_log;
    }
    if (pipe_relay_start(pipe_fds[0], owner->name,
                         &(struct pipe_relay_sink){
                             .bytes = service_output,
                             .ended = service_output_ended,
                             .context = owner }) != 0) {
        log_ended(owner);
        close(pipe_fds[1]);
        fail(err, "cannot relay the service's output to %s", path);
        goto close_log;
    }
    return pipe_fds[1];

close_log:
    close_service_log(owner);
    return -1;
}

void vm_owner_when_logs_end(struct vm_owner *owner, void (*ended)(void *),
                            void *context)
{
    if (owner->logs)
        dispatch_group_notify_f(owner->logs, dispatch_get_main_queue(),
                                context, ended);
    else
        dispatch_async_f(dispatch_get_main_queue(), context, ended);
}

void vm_owner_release(struct vm_owner *owner)
{
    /* No lock: on_panic itself may end the process, which releases. */
    atomic_store(&owner->panic_armed, 0);
    /* Before the identity files: a probe that writes them again asks the
     * socket once more, and an answer tells it that they are still to be
     * removed here (core/lifecycle.c, identity_recover). */
    ctlsock_close(&owner->control);
    if (owner->control_socket)
        (void)ctlsock_unlink_owned(owner->control_socket, owner->control.dev,
                                   owner->control.ino);
    owner->control_socket = NULL;
    /* A pid file whose identity file is lost would keep every probe from
     * telling that this process has no VM. */
    struct stat sb;
    if (owner->identity_file &&
        (regular_file_matches(owner->identity_file, owner->identity_text) ||
         (lstat(owner->identity_file, &sb) != 0 && errno == ENOENT))) {
        if (owner->pidfile &&
            regular_file_matches(owner->pidfile, owner->pid_text))
            (void)unlink(owner->pidfile);
        (void)unlink(owner->identity_file);
    }
    owner->identity_file = NULL;
    owner->pidfile = NULL;
}
