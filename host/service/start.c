#include "service/start.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <time.h>
#include <unistd.h>

#include "core/admission.h"
#include "core/control.h"
#include "core/installation.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/mutation_lock.h"
#include "core/operation.h"
#include "service/bootkit.h"
#include "service/control.h"
#include "service/definition.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/prepare.h"
#include "service/record.h"
#include "util/proc.h"

/* A test that includes this file chooses shorter ones. */
#ifndef START_SERVICE_MS
/* The lock wait, the ready deadline and the two of a stop in service/machine.h
 * are 110 s together. */
#define START_SERVICE_MS (120 * 1000)
#define START_MARGIN_MS (60 * 1000)
/* A VM that is stopping has gone by then, or launchd kills its process. */
#define STOPPING_MS ((SERVICE_JOB_EXIT_SEC + 5) * 1000)
#define CONNECT_MS 1000
#define UNDO_LOCK_MS (10 * 1000)
#define IDENTIFY_MS (10 * 1000)
#endif
#define POLL_MS 50

/* Return values of core/control.h, and what this file adds to them. */
enum {
    OK = 0,
    FAILED = 1,
    REFUSED = HAMN_CONTROL_ADMISSION_REFUSED,
    CANCELLED = 130,
};

/* Why a service is opened. */
enum purpose {
    TO_START,   /* vm start: it has to answer */
    TO_REPLACE, /* the same, unless the user wants it to be stopped */
    TO_CONNECT, /* it is a target: it is only registered, and waited for when it
                 * never sleeps */
    TO_RESTORE, /* only registered, unless the user wants it to be stopped */
};

/* What was opened, as it was under the lifecycle lock. */
struct opened_version {
    char version[SERVICE_VERSION_CAP]; /* of config.yaml */
    /* The process of a replacement that was not finished then; pid 0: none. */
    struct service_process replaces;
};

/* One service on its way up. */
struct wake {
    struct service_definition definition;
    struct profile handle;
    struct service_job job;
    uint64_t deadline_ms; /* CLOCK_UPTIME_RAW */
    struct opened_version opened;
    int registered_here;  /* by this call, which has to undo it */
    /* The property list that this call wrote; st_ino 0: none. */
    struct stat plist;
    struct service_wishes since; /* as they were when the lock was held */
    /* The request of this call, "" before it was written, and its file. */
    char token[SERVICE_START_TOKEN_CAP];
    struct stat request;
    struct service_process process; /* what launchctl named; pid 0: none */
    int answered; /* it has written its result, and gives the lock back */
};

enum opened {
    OPEN_FAILED,    /* logerr said why */
    OPEN_UNCHANGED, /* it runs, or as a target it is registered */
    OPEN_ASLEEP,    /* it is registered, and nothing waits for its answer */
    OPEN_LAUNCHED,  /* its process is to wake it now */
};

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

static int left_ms(uint64_t deadline_ms)
{
    uint64_t now = awake_ms();
    return now >= deadline_ms ? 0 : (int)(deadline_ms - now);
}

void service_start_report_release(struct service_start_report *report)
{
    hamn_control_free(report->refusal);
    cJSON_Delete(report->targets);
    cJSON_Delete(report->warnings);
    service_outcome_free(&report->outcome);
    memset(report, 0, sizeof(*report));
}

/* Without memory the line on the terminal has to do. */
__attribute__((format(printf, 2, 3)))
static void warn(struct service_start_report *report, const char *format, ...)
{
    char text[1024];
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(text, sizeof(text), format, arguments);
    va_end(arguments);
    logmsg("warning: %s", text);
    if (!report->warnings)
        report->warnings = cJSON_CreateArray();
    cJSON *item = cJSON_CreateString(text);
    if (!report->warnings || !item ||
        !cJSON_AddItemToArray(report->warnings, item))
        cJSON_Delete(item);
}

/* ---- What is checked before a service is opened ---- */

/* The stored definition of a service that is not deleted, and its version. */
static int definition_read(const char *name,
                           struct service_definition *definition,
                           char version[SERVICE_VERSION_CAP])
{
    char reason[SERVICE_REASON_CAP], marker[PROFILE_PATH_CAP + 16];
    struct stat status;
    if (service_definition_read(name, definition, version, reason) != 0) {
        logerr(PROFILE_UNREADABLE_FORMAT, name, reason);
        return -1;
    }
    snprintf(marker, sizeof(marker), "%s/deleted", definition->dir);
    if (lstat(marker, &status) == 0) {
        logerr("service %s is deleted; vm apply with its definition brings it "
               "back, with its data disk", name);
        return -1;
    }
    if (errno != ENOENT) {
        logerr("cannot inspect profile %s: %s", name, strerror(errno));
        return -1;
    }
    return 0;
}

static int socket_address(const struct service_address *address, uint16_t port,
                          struct sockaddr_storage *result, socklen_t *length)
{
    memset(result, 0, sizeof(*result));
    if (address->family == AF_INET6) {
        struct sockaddr_in6 *in6 = (struct sockaddr_in6 *)result;
        in6->sin6_len = *length = sizeof(*in6);
        in6->sin6_family = AF_INET6;
        in6->sin6_port = htons(port);
        return inet_pton(AF_INET6, address->host, &in6->sin6_addr) == 1 ? 0 : -1;
    }
    struct sockaddr_in *in = (struct sockaddr_in *)result;
    in->sin_len = *length = sizeof(*in);
    in->sin_family = AF_INET;
    in->sin_port = htons(port);
    return inet_pton(AF_INET, address->host, &in->sin_addr) == 1 ? 0 : -1;
}

/* 0 when a connection to address is refused, so that nothing uses it. A bind
 * to its port would fail for some 30 s after a service had connections
 * (service/launchd.h); a bind to any port tells whether the Mac has the host.
 * What happens until launchd opens it is for the process to find out. */
static int address_free(const struct service_address *address, const char *text)
{
    struct sockaddr_storage target, any;
    socklen_t length, any_length;
    int own = socket(address->family, SOCK_STREAM, 0);
    int fd = socket(address->family, SOCK_STREAM, 0);
    int error = 0;
    if (own < 0 || fd < 0 ||
        socket_address(address, address->port, &target, &length) != 0 ||
        socket_address(address, 0, &any, &any_length) != 0 ||
        bind(own, (struct sockaddr *)&any, any_length) != 0 ||
        fcntl(fd, F_SETFL, O_NONBLOCK) != 0) {
        error = errno;
        logerr("this Mac cannot listen on %s: %s", text, strerror(error));
        goto out;
    }
    error = connect(fd, (struct sockaddr *)&target, length) == 0 ? 0 : errno;
    if (error == EINPROGRESS) {
        struct pollfd waiting = { .fd = fd, .events = POLLOUT };
        socklen_t size = sizeof(error);
        /* A program that is too busy to answer uses the address all the same. */
        if (poll(&waiting, 1, CONNECT_MS) != 1 ||
            getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size) != 0)
            error = 0;
    }
    if (error == 0)
        logerr("another program uses %s; stop it, or change spec.listen",
               text);
    else if (error != ECONNREFUSED)
        logerr("cannot tell whether %s is free: %s", text, strerror(error));
out:
    if (own >= 0)
        close(own);
    if (fd >= 0)
        close(fd);
    return error == ECONNREFUSED ? 0 : -1;
}

/* What a wake needs and cannot get by itself. */
static int wake_possible(const struct service_definition *definition)
{
    struct admission_limits limits;
    struct service_image image;
    struct service_bootkit kit;
    char error[1024];
    if (admission_limits_read(&limits) != 0)
        return -1;
    enum service_image_status found = service_image_load(
        definition->image_id, definition->root_gib, &image, error,
        sizeof(error));
    service_image_free(&image);
    if (found != SERVICE_IMAGE_OK) {
        logerr("service %s has no usable converted image: %s; run vm apply "
               "with its definition again", definition->name, error);
        return -1;
    }
    if (service_bootkit_prepare(&kit, error, sizeof(error)) !=
        SERVICE_BOOTKIT_READY) {
        logerr("service %s cannot start: %s", definition->name, error);
        return -1;
    }
    return 0;
}

/* ---- Launching, under the lifecycle lock ---- */

/* Waits while a process of the service has a VM that is about to go. 1 when it
 * runs instead, registered as it should be; 0 without a VM; -1 (logerr). */
static int running_or_gone(const struct wake *wake, int registered)
{
    uint64_t deadline_ms = awake_ms() + STOPPING_MS;
    for (;;) {
        char state[32];
        enum vm_process_state process = vm_process_probe(&wake->handle, NULL);
        if (process == VM_PROCESS_STALE)
            return 0;
        /* Falling asleep is taken back when a connection comes. */
        if (registered && process == VM_PROCESS_VERIFIED &&
            strcmp(vm_live_state(&wake->handle, state, sizeof(state)),
                   "running") == 0)
            return 1;
        if (proc_cancelled()) {
            logerr("cancelled while the VM of service %s was stopping",
                   wake->handle.name);
            return -1;
        }
        if (awake_ms() >= deadline_ms) {
            logerr("service %s has a VM process that neither runs nor stops; "
                   "nothing was changed", wake->handle.name);
            return -1;
        }
        usleep(POLL_MS * 1000);
    }
}

/* Leaves the request that tells the process to wake the service. */
static int ask(struct wake *wake)
{
    char path[PROFILE_PATH_CAP + 32];
    snprintf(path, sizeof(path), "%s/service-start.json", wake->handle.dir);
    if (service_start_request_write(wake->handle.dir, wake->token) == 0 &&
        lstat(path, &wake->request) == 0)
        return 0;
    logerr("cannot ask for the start of service %s: %s", wake->handle.name,
           strerror(errno));
    return -1;
}

static int register_job(struct wake *wake)
{
    const struct service_definition *definition = &wake->definition;
    struct service_address listen;
    char program[PATH_MAX], reason[SERVICE_REASON_CAP];
    enum installation_program kind = installation_program(program);
    if (kind == INSTALLATION_NONE) {
        logerr("cannot find the path of this hamn");
        return -1;
    }
    if (definition->listen &&
        (service_address_parse(definition->listen, &listen) != 0 ||
         address_free(&listen, definition->listen) != 0))
        return -1;
    if (kind == INSTALLATION_FILE)
        logmsg("warning: service %s is registered with %s, which an upgrade "
               "does not replace", definition->name, program);
    if (service_registered_add(definition->name, reason) != 0) {
        logerr(SERVICE_LIST_FORMAT, reason);
        return -1;
    }
    wake->registered_here = 1;
    if (service_job_register(&wake->job, &(struct service_job_settings){
            .program = program,
            .listen = definition->listen ? &listen : NULL,
            .always_on = definition->idle_seconds == 0,
            .at_login = definition->at_login }) != 0)
        return -1;
    if (lstat(definition->at_login ? wake->job.login_plist : wake->job.plist,
              &wake->plist) != 0)
        memset(&wake->plist, 0, sizeof(wake->plist));
    return 0;
}

static int is_file(const struct stat *status, const struct stat *file)
{
    return file->st_ino && status->st_dev == file->st_dev &&
        status->st_ino == file->st_ino;
}

/* What became of the registration that this call made, or found. Every
 * registration writes a new property list, and whoever ends one removes it
 * first, while launchd can know the job for a while after its process. */
enum registration {
    REGISTRATION_ENDED, /* no property list is left */
    REGISTRATION_STAYS,
    REGISTRATION_OTHER, /* ended, and another vm start has made a new one */
};

static enum registration registration(const struct wake *wake)
{
    struct stat status;
    if (lstat(wake->job.plist, &status) != 0 &&
        lstat(wake->job.login_plist, &status) != 0)
        return REGISTRATION_ENDED;
    return wake->registered_here && !is_file(&status, &wake->plist) ?
        REGISTRATION_OTHER : REGISTRATION_STAYS;
}

/* Whether the user has stopped the service since this call had the lifecycle
 * lock, or is about to. The registration does not tell: the undoing of another
 * vm start ends it too. wishes, unless NULL, learns of a stop. */
static int ended_by_stop(const struct wake *wake, struct service_wishes *wishes)
{
    struct service_wishes now = wake->since;
    service_wishes_read(&wake->handle, &now);
    if (now.last != SERVICE_WISH_STOPPED)
        return 0;
    if (wishes)
        *wishes = now;
    return 1;
}

/* For the reason of a failure: also when the service was registered anew. */
static int is_stopped(const struct wake *wake)
{
    return ended_by_stop(wake, NULL) ||
        registration(wake) == REGISTRATION_OTHER;
}

/* When the process that launchctl named began. For some milliseconds it still
 * belongs to root, who does not tell; taken for one that has ended, it would
 * lose the service that it is about to wake. */
static int identify(struct service_process *process)
{
    uint64_t deadline_ms = awake_ms() + IDENTIFY_MS;
    for (;;) {
        errno = 0;
        if (proc_start_identity(process->pid, &process->start_sec,
                                &process->start_usec) == 0)
            return 0;
        if (errno != EPERM) {
            /* It has ended already, which its result explains. */
            process->start_sec = process->start_usec = 0;
            return 0;
        }
        if (awake_ms() >= deadline_ms)
            return -1;
        usleep(1000);
    }
}

/* Lets launchd start the process, or the next one instead of one that waits
 * after a refusal or a failure. */
static int kick(struct wake *wake)
{
    if (service_job_start(&wake->job, !wake->registered_here,
                          &wake->process.pid) != 0) {
        wake->process.pid = 0;
        /* vm stop does not wait for the lock that this call holds. */
        if (is_stopped(wake))
            logerr("service %s was stopped while it started", wake->job.name);
        return -1;
    }
    if (identify(&wake->process) == 0)
        return 0;
    logerr("cannot tell whether process %d of service %s runs: %s",
           (int)wake->process.pid, wake->job.name, strerror(errno));
    return -1;
}

/* The version that is opened, and whether it replaces another one. */
static void note_version(struct wake *wake,
                         const char version[SERVICE_VERSION_CAP])
{
    char reason[SERVICE_REASON_CAP];
    struct service_replacement record;
    memcpy(wake->opened.version, version, SERVICE_VERSION_CAP);
    if (service_replacement_read(wake->job.name, &record, reason) == 1)
        wake->opened.replaces = record.process;
    service_replacement_free(&record);
}

/* Everything that happens under the lifecycle lock. */
static enum opened open_locked(struct wake *wake, enum purpose purpose)
{
    char reason[SERVICE_REASON_CAP], version[SERVICE_VERSION_CAP];
    /* Read again: it can have changed before the lock was held. */
    service_definition_free(&wake->definition);
    if (definition_read(wake->job.name, &wake->definition, version) != 0)
        return OPEN_FAILED;
    note_version(wake, version);
    service_definition_profile(&wake->definition, &wake->handle);
    int registered = service_job_registered(&wake->job);
    if (registered < 0)
        return OPEN_FAILED;
    if (registered && (purpose == TO_CONNECT || purpose == TO_RESTORE))
        return OPEN_UNCHANGED;
    int running = running_or_gone(wake, registered);
    if (running)
        return running > 0 ? OPEN_UNCHANGED : OPEN_FAILED;
    if (wake_possible(&wake->definition) != 0)
        return OPEN_FAILED;
    /* A target with an idle time sleeps until something connects to it. */
    int wakes = purpose != TO_RESTORE &&
        (purpose != TO_CONNECT || wake->definition.idle_seconds == 0);
    if (service_admission_store(wake->handle.dir, reason) != 0) {
        logerr("%s", reason);
        return OPEN_FAILED;
    }
    if (service_outcome_reset(wake->handle.dir) != 0 ||
        service_start_request_clear(wake->handle.dir) != 0) {
        logerr("cannot remove what the last start of service %s left: %s",
               wake->handle.name, strerror(errno));
        return OPEN_FAILED;
    }
    if (operation_phase("launching") != 0) {
        logerr("cannot record the start of service %s", wake->handle.name);
        return OPEN_FAILED;
    }
    /* The request comes first: launchd starts a process at the registration,
     * and that must not find that there is nothing to do. */
    if ((wakes && ask(wake) != 0) || (!registered && register_job(wake) != 0) ||
        (wakes && kick(wake) != 0))
        return OPEN_FAILED;
    return wakes ? OPEN_LAUNCHED : OPEN_ASLEEP;
}

static int lock_failed(const struct wake *wake)
{
    int cancelled = proc_cancelled();
    if (cancelled)
        logerr("cancelled while waiting for service %s", wake->job.name);
    else
        logerr("cannot lock the %s profile lifecycle: %s", wake->job.name,
               strerror(errno));
    return cancelled ? CANCELLED : FAILED;
}

/* Under the lifecycle lock, for a sure answer: whether a later vm start has
 * taken the service over. It has registered it anew, its request waits, or its
 * result is there; for a service that it opened to sleep there is only the
 * first. */
static int taken_over(const struct wake *wake)
{
    char path[PROFILE_PATH_CAP + 32], reason[SERVICE_REASON_CAP];
    struct stat status;
    struct service_outcome outcome;
    if (registration(wake) == REGISTRATION_OTHER)
        return 1;
    snprintf(path, sizeof(path), "%s/service-start.json", wake->handle.dir);
    if (lstat(path, &status) == 0 && !is_file(&status, &wake->request))
        return 1;
    int other = service_outcome_read(wake->handle.dir, &outcome, reason) == 1 &&
        outcome.request[0] && strcmp(outcome.request, wake->token) != 0;
    service_outcome_free(&outcome);
    return other;
}

/* The part of undo under the lifecycle lock. */
static void undo_locked(struct wake *wake)
{
    char reason[SERVICE_REASON_CAP];
    if (taken_over(wake))
        return;
    if (wake->token[0])
        (void)service_start_request_clear(wake->handle.dir);
    if (!wake->registered_here)
        return;
    if (service_job_unregister(&wake->job) != 0)
        logmsg("service %s may still be registered; use vm stop --profile %s",
               wake->job.name, wake->job.name);
    else if (service_registered_remove(wake->job.name, reason) != 0)
        logmsg("%s", reason);
}

/* After a failure: takes the request back, and ends the registration if this
 * call made it, but not what another vm start made since. Runs also after a
 * cancellation, and keeps the reason of the failure. held: this call still has
 * the lifecycle lock, for which a process that launchd has started may wait. */
static void undo(struct wake *wake, int held)
{
    char failure[2048];
    snprintf(failure, sizeof(failure), "%s", log_last_error());
    proc_cleanup_begin();
    if (held) {
        undo_locked(wake);
        goto out;
    }
    /* That process may hold the lifecycle lock, so this comes before the lock.
     * While it lives, launchd registers the service for nobody else; but once
     * it has answered, another vm start may have the lock and be about to
     * restart it. */
    if (wake->registered_here && !wake->answered &&
        registration(wake) == REGISTRATION_STAYS &&
        service_process_alive(&wake->process) && !taken_over(wake))
        (void)service_job_unregister(&wake->job);
    struct vm_lifecycle_lock lock;
    if (vm_lifecycle_lock_acquire_within(wake->job.name, &lock,
            &(struct vm_wait){ .timeout_ms = wake->registered_here ?
                                   UNDO_LOCK_MS : 0 }) == 0) {
        undo_locked(wake);
        vm_lifecycle_lock_release(&lock);
    } else if (wake->registered_here) {
        /* Another command works on the service, or a connection wakes it. */
        logmsg("service %s is in use by another command and stays as it is",
               wake->job.name);
    }
out:
    proc_cleanup_end();
    log_set_error("%s", failure);
}

/* ---- Waiting for the answer ---- */

static void describe_failure(const struct wake *wake,
                             const struct service_outcome *outcome)
{
    static const char *const reasons[] = {
        [SERVICE_REASON_NONE] = "it did not start",
        [SERVICE_REASON_LOCK] = "another command held it for too long",
        [SERVICE_REASON_PREPARE] = "its files could not be prepared",
        [SERVICE_REASON_ADMISSION] = "the Mac has no room for it",
        [SERVICE_REASON_BACKOFF] = "it waits after earlier failures",
        [SERVICE_REASON_VM] = "its VM did not start or went off",
        [SERVICE_REASON_GUEST] = "the start inside the VM failed",
        [SERVICE_REASON_PANIC] = "the kernel of its VM panicked",
        [SERVICE_REASON_NOT_READY] = "its port did not open in time",
        [SERVICE_REASON_EXITED] = "it ended by itself",
    };
    char more[SERVICE_DETAIL_CAP + 512];
    int used = 0;
    more[0] = '\0';
    if (outcome->exited)
        used = snprintf(more, sizeof(more),
                        outcome->oom ? " (out of memory)" :
                        outcome->exit_signal ? " (signal %d)" : " (exit %d)",
                        outcome->exit_signal ? outcome->exit_signal :
                        outcome->exit_code);
    used += snprintf(more + used, sizeof(more) - (size_t)used, "%s%s",
                     outcome->detail[0] ? ": " : "", outcome->detail);
    for (size_t i = 0; i < outcome->listening_count; i++)
        used += snprintf(more + used, sizeof(more) - (size_t)used, "%s%u",
                         i ? ", " : "; open in the VM: ",
                         outcome->listening[i]);
    logerr("service %s did not answer: %s%s", wake->job.name,
           reasons[outcome->reason], more);
}

/* The return value for a result that counts; after a failure *failed, which
 * was empty, owns the result. */
static int judge(const struct wake *wake, struct service_outcome *outcome,
                 struct service_outcome *failed)
{
    if (outcome->result == SERVICE_RESULT_READY)
        return OK;
    describe_failure(wake, outcome);
    *failed = *outcome;
    memset(outcome, 0, sizeof(*outcome));
    return failed->result == SERVICE_RESULT_REFUSED && failed->refusal ?
        REFUSED : FAILED;
}

/* Whether config.yaml of service name is that version. */
static int is_stored(const char *name, const char *version)
{
    char reason[SERVICE_REASON_CAP], present[SERVICE_VERSION_CAP];
    struct service_definition definition;
    int same = service_definition_read(name, &definition, present, reason) ==
            0 && strcmp(version, present) == 0;
    service_definition_free(&definition);
    return same;
}

/* The process has ended and left no result with the token of this call. */
static int without_result(struct wake *wake, struct service_outcome *failed)
{
    char reason[SERVICE_REASON_CAP];
    struct stat status;
    struct vm_lifecycle_lock lock;
    char path[PROFILE_PATH_CAP + 32], program[PATH_MAX];
    snprintf(path, sizeof(path), "%s/service-start.json", wake->handle.dir);
    for (;;) {
        /* Whoever wakes the service now holds the lock until it has a result. */
        if (vm_lifecycle_lock_acquire_within(wake->job.name, &lock,
                &(struct vm_wait){ .timeout_ms = left_ms(wake->deadline_ms) }) !=
            0)
            return lock_failed(wake);
        struct service_outcome outcome;
        int found = service_outcome_read(wake->handle.dir, &outcome, reason);
        /* Its own can have come at the last moment. The result of a vm start
         * that restarted the service is as good as an own one, unless the
         * service was stopped and changed in between. */
        if (found == 1 && outcome.request[0]) {
            int own = strcmp(outcome.request, wake->token) == 0, rc = FAILED;
            if (!own)
                wake->registered_here = 0;
            if (own || is_stored(wake->job.name, wake->opened.version))
                rc = judge(wake, &outcome, failed);
            else
                logerr("service %s was stopped while it started",
                       wake->job.name);
            service_outcome_free(&outcome);
            vm_lifecycle_lock_release(&lock);
            return rc;
        }
        int pending = lstat(path, &status) == 0 &&
            !is_file(&status, &wake->request);
        int same = found == 1 && outcome.process.pid == wake->process.pid &&
            outcome.process.start_sec == wake->process.start_sec &&
            outcome.process.start_usec == wake->process.start_usec;
        if (!pending) {
            if (same && outcome.result != SERVICE_RESULT_READY)
                (void)judge(wake, &outcome, failed);
            else if (is_stopped(wake))
                logerr("service %s was stopped while it started",
                       wake->job.name);
            else if (service_job_program_gone(&wake->job, program))
                logerr("service %s is registered with %s, which is not there; "
                       "put it back, or use vm stop and vm start to register "
                       "the service with this hamn", wake->job.name, program);
            else
                logerr("the process of service %s ended without a result; see "
                       "%s", wake->job.name, wake->job.log);
        }
        service_outcome_free(&outcome);
        vm_lifecycle_lock_release(&lock);
        if (!pending)
            return FAILED;
        if (left_ms(wake->deadline_ms) == 0 || proc_cancelled())
            return lock_failed(wake);
        usleep(POLL_MS * 1000);
    }
}

/* Until the process that was launched has the answer of the service. */
static int wait_for_result(struct wake *wake, struct service_outcome *failed)
{
    for (;;) {
        /* Asked first, so that a result written right before the end counts. */
        int alive = service_process_alive(&wake->process) == 1;
        struct service_outcome outcome;
        char reason[SERVICE_REASON_CAP];
        int found = service_outcome_read(wake->handle.dir, &outcome, reason);
        int own = found == 1 && strcmp(outcome.request, wake->token) == 0;
        int rc = own ? judge(wake, &outcome, failed) : FAILED;
        service_outcome_free(&outcome);
        if (own) {
            wake->answered = 1;
            return rc;
        }
        if (!alive)
            return without_result(wake, failed);
        if (proc_cancelled()) {
            logerr("cancelled while service %s was starting", wake->job.name);
            return CANCELLED;
        }
        if (left_ms(wake->deadline_ms) == 0) {
            logerr("service %s has neither answered nor failed in time",
                   wake->job.name);
            return FAILED;
        }
        usleep(POLL_MS * 1000);
    }
}

/* ---- One service ---- */

static void wake_release(struct wake *wake)
{
    service_definition_free(&wake->definition);
}

/* The last phase of the operation that opened a service. */
static const char *phase_of(enum opened how, enum purpose purpose)
{
    return how == OPEN_LAUNCHED ? "launched" :
        how == OPEN_UNCHANGED && (purpose == TO_START || purpose == TO_REPLACE) ?
        "running" : SERVICE_PHASE_REGISTERED;
}

static int same_names(const struct service_list *a,
                      const struct service_list *b)
{
    if (a->count != b->count)
        return 0;
    for (size_t i = 0; i < a->count; i++)
        if (strcmp(a->items[i], b->items[i]) != 0)
            return 0;
    return 1;
}

/* Opens service name, and with *how OPEN_LAUNCHED waits for its answer, for
 * which as many services may have to wake. connects, unless NULL: what the
 * service connected to when vm start opened its targets, without which it must
 * not start. wishes: see start.h. *failed and *stopped, both empty, are those of
 * the report. opened, unless NULL, says after 0 which version it was. */
static int open_service(const char *name, enum purpose purpose,
                        unsigned services, const struct service_list *connects,
                        struct service_wishes *wishes,
                        enum opened *how, struct service_outcome *failed,
                        int *stopped, struct opened_version *opened)
{
    struct wake wake = { .deadline_ms = awake_ms() + START_MARGIN_MS +
                             (uint64_t)services * START_SERVICE_MS };
    struct vm_lifecycle_lock lock;
    *how = OPEN_FAILED;
    *stopped = 0;
    if (service_job_init(&wake.job, name) != 0)
        return FAILED;
    /* Without the lock, which a wake can hold for a minute. */
    if (purpose == TO_CONNECT && service_job_registered(&wake.job) == 1) {
        *how = OPEN_UNCHANGED;
        return OK;
    }
    if (vm_lifecycle_lock_acquire_within(name, &lock, &(struct vm_wait){
            .timeout_ms = left_ms(wake.deadline_ms) }) != 0)
        return lock_failed(&wake);
    int rc = FAILED, mutation = -1;
    if (definition_read(name, &wake.definition, NULL) != 0)
        goto unlock;
    if (connects && !same_names(connects, &wake.definition.connects)) {
        logerr("the services that %s connects to were changed while it "
               "started; run vm start again", name);
        goto unlock;
    }
    service_definition_profile(&wake.definition, &wake.handle);
    if (wishes) {
        service_wishes_read(&wake.handle, wishes);
        wake.since = *wishes;
    } else {
        service_wishes_begin(&wake.handle, &wake.since);
    }
    if (wishes && wishes->last == SERVICE_WISH_STOPPED) {
        logerr("service %s was stopped while it was being replaced", name);
        *stopped = 1;
        goto unlock;
    }
    mutation = profile_mutation_lock(&wake.handle);
    if (mutation < 0) {
        logerr("another %s profile mutation is running", name);
        goto unlock;
    }
    /* The record ends before the lock is released: what follows is written by
     * the process, and vm stop need not wait for it. */
    if (operation_begin(&wake.handle, wishes ? "vm apply" : "vm start") != 0)
        goto unlock;
    *how = open_locked(&wake, purpose);
    if (*how != OPEN_FAILED) {
        rc = OK;
        operation_reached(phase_of(*how, purpose));
    } else if (proc_cancelled()) {
        rc = CANCELLED;
    }
    if (operation_finish(rc, 1) < 0 && rc == OK)
        logmsg("warning: the operation record of service %s was not written",
               name);
    /* launchd has started a process already, which this call cannot name when
     * kick has failed, and which would have the lock next. */
    if (rc != OK && wake.token[0] && purpose != TO_CONNECT) {
        undo(&wake, 1);
        wake.token[0] = '\0';
    }
unlock:
    if (mutation >= 0)
        profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lock);
    if (rc == OK && *how == OPEN_LAUNCHED)
        rc = wait_for_result(&wake, failed);
    /* Without a definition nothing was opened. */
    if (rc != OK && wake.handle.dir[0] && ended_by_stop(&wake, wishes))
        *stopped = 1;
    /* Nothing waits for one that sleeps, so its end would go unnoticed. */
    if (rc == OK && purpose == TO_RESTORE && ended_by_stop(&wake, wishes)) {
        logerr("service %s was stopped while it was being registered", name);
        *stopped = 1;
        rc = FAILED;
    }
    /* A target keeps its registration: launchd starts one that never sleeps
     * again, and for another it is what lets a connection wake it. */
    if (purpose == TO_CONNECT)
        wake.registered_here = 0;
    if (rc != OK && wake.token[0])
        undo(&wake, 0);
    if (opened)
        *opened = wake.opened;
    wake_release(&wake);
    return rc;
}

/* ---- The services it connects to ---- */

static void report_target(struct service_start_report *report,
                          const char *name, const char *result, int failed)
{
    if (!report->targets)
        report->targets = cJSON_CreateArray();
    cJSON *entry = cJSON_CreateObject();
    if (!entry || !cJSON_AddStringToObject(entry, "name", name) ||
        !cJSON_AddStringToObject(entry, "result", result) ||
        !(failed ? cJSON_AddStringToObject(entry, "message", log_last_error()) :
          cJSON_AddNullToObject(entry, "message")) ||
        !report->targets || !cJSON_AddItemToArray(report->targets, entry))
        cJSON_Delete(entry);
    logmsg("service %s: %s", name, result);
}

/* Refusals and failures of a target are reported and go no further. One whose
 * connects are not those of set any more would be opened without its own
 * targets. */
static int open_target(const struct service_set *set, const char *name,
                       unsigned services, struct service_start_report *report)
{
    static const char *const results[] = {
        [OPEN_UNCHANGED] = "unchanged",
        [OPEN_ASLEEP] = "registered",
        [OPEN_LAUNCHED] = "ready",
    };
    enum opened how;
    struct service_outcome failed = { 0 };
    int stopped;
    const struct service_list *connects = NULL;
    for (size_t i = 0; i < set->count; i++)
        if (strcmp(set->entries[i].name, name) == 0)
            connects = &set->entries[i].definition.connects;
    int rc = open_service(name, TO_CONNECT, services, connects, NULL, &how,
                          &failed, &stopped, NULL);
    service_outcome_free(&failed);
    if (rc == CANCELLED)
        return CANCELLED;
    if (rc == OK)
        report_target(report, name, results[how], 0);
    else
        report_target(report, name, rc == REFUSED ? "refused" : "failed", 1);
    return OK;
}

static void warn_of_memory(const struct service_set *set,
                           const struct service_definition *definition,
                           const struct service_list *targets,
                           struct service_start_report *report)
{
    uint64_t bytes = 0, sum = definition->mem_mib;
    size_t size = sizeof(bytes);
    for (size_t i = 0; i < targets->count; i++)
        for (size_t at = 0; at < set->count; at++)
            if (strcmp(set->entries[at].name, targets->items[i]) == 0)
                sum += set->entries[at].definition.mem_mib;
    if (targets->count > 0 &&
        sysctlbyname("hw.memsize", &bytes, &size, NULL, 0) == 0 &&
        sum > bytes / (1024 * 1024))
        warn(report, "service %s and the services it connects to have %llu MiB "
             "of memory together, more than the %llu MiB of this Mac: they "
             "cannot all be awake at once", definition->name,
             (unsigned long long)sum,
             (unsigned long long)(bytes / (1024 * 1024)));
}

/* A version that was put in place by an interrupted vm apply --start has
 * answered now, so nothing goes back to the one before it. The lock can take
 * minutes, and whoever had it may have replaced the service as well: a record
 * or a config.yaml that this start did not see is not its business. */
static void finish_replacement(const char *name,
                               const struct opened_version *opened)
{
    char reason[SERVICE_REASON_CAP];
    struct service_replacement record;
    struct service_registration_lock lock;
    const struct service_process *replaces = &opened->replaces;
    if (replaces->pid == 0 || service_process_alive(replaces) ||
        service_registration_lock_acquire(&lock) != 0)
        return;
    int same = is_stored(name, opened->version);
    int left = service_replacement_read(name, &record, reason) == 1 && same &&
        record.process.pid == replaces->pid &&
        record.process.start_sec == replaces->start_sec &&
        record.process.start_usec == replaces->start_usec;
    if (left && service_replacement_finish(record.previous.dir) != 0)
        logmsg("cannot remove the replacement record of service %s: %s", name,
               strerror(errno));
    else if (left)
        service_sweep_unused();
    service_replacement_free(&record);
    service_registration_lock_release(&lock);
}

int service_control_start(const char *name, struct service_wishes *wishes,
                          struct service_start_report *report)
{
    struct service_definition definition;
    struct service_set set = { 0 };
    struct service_list targets = { 0 };
    char reason[SERVICE_REASON_CAP];
    int rc = FAILED;
    /* The start resets the last result. */
    service_settle(name, 0);
    /* Before anything else is opened for it. */
    if (definition_read(name, &definition, NULL) != 0)
        goto out;
    if (definition.connects.count > 0) {
        if (service_set_read(&set, reason) != 0 ||
            service_set_targets(&set, name, &targets, reason) != 0)
            warn(report, "the services that %s connects to were not opened: %s",
                 name, reason);
        warn_of_memory(&set, &definition, &targets, report);
    }
    rc = OK;
    for (size_t i = 0; rc == OK && i < targets.count; i++)
        rc = open_target(&set, targets.items[i], (unsigned)i + 1, report);
    if (rc == OK) {
        enum opened how;
        struct opened_version opened;
        rc = open_service(name, wishes ? TO_REPLACE : TO_START,
                          1 + (unsigned)targets.count,
                          wishes ? NULL : &definition.connects, wishes, &how,
                          &report->outcome, &report->stopped, &opened);
        if (rc == REFUSED) {
            report->refusal = report->outcome.refusal;
            report->outcome.refusal = NULL;
        }
        report->launched = rc == OK && how == OPEN_LAUNCHED;
        if (rc == OK) {
            logmsg("service %s %s", name, how == OPEN_UNCHANGED ?
                   "runs already" : "answered");
            finish_replacement(name, &opened);
        }
    }
    service_list_free(&targets);
    service_set_free(&set);
out:
    service_definition_free(&definition);
    return rc;
}

int service_control_open(const char *name, struct service_wishes *wishes,
                         int *stopped)
{
    enum opened how;
    struct service_outcome failed = { 0 };
    int rc = open_service(name, TO_RESTORE, 1, NULL, wishes, &how, &failed,
                          stopped, NULL);
    service_outcome_free(&failed);
    if (rc == OK)
        logmsg("service %s is registered again", name);
    return rc;
}
