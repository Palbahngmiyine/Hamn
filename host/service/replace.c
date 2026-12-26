#include "service/replace.h"

#include <errno.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

#include "core/admission.h"
#include "core/control.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/mutation_lock.h"
#include "core/operation.h"
#include "service/control.h"
#include "service/launchd.h"
#include "service/prepare.h"
#include "service/record.h"
#include "service/start.h"
#include "util/fs.h"
#include "util/proc.h"

/* A stop, until launchd has killed the process, and a start, until the ready
 * deadline (service/machine.h), with some time to launch and to copy a disk.
 * A test chooses shorter ones. */
#ifndef REPLACE_STOP_SEC
#define REPLACE_STOP_SEC (SERVICE_JOB_EXIT_SEC + 5)
#define REPLACE_START_SEC 75
#endif

/* The return values of core/control.h. */
enum {
    OK = 0,
    FAILED = 1,
    CONFLICT = 4,
    UNCONFIRMED = 5,
    REFUSED = HAMN_CONTROL_ADMISSION_REFUSED,
    CANCELLED = 130,
};

/* What goes back to where. */
enum before { STOPPED, ASLEEP, AWAKE };

struct replacing {
    const char *name;
    uint64_t deadline_ms; /* CLOCK_UPTIME_RAW */
    int begun;            /* the record is that of this process */
    struct service_wishes wishes; /* of the user, who has the last word */
    /* With begun: the version to go back to, and the state it is to have:
     * the one it had, or what the user asked for since. */
    struct service_replacement previous;
    enum before before;
    char *refusal;        /* owned; of the admission before the stop */
};

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

static int failed(void)
{
    return proc_cancelled() ? CANCELLED : FAILED;
}

static int is_there(const char *dir, const char *file)
{
    char path[PROFILE_PATH_CAP + 32];
    struct stat status;
    snprintf(path, sizeof(path), "%s/%s", dir, file);
    return lstat(path, &status) == 0;
}

/* ---- Until the old version is stopped ---- */

/* Anything but a VM that serves counts as asleep: registered again, it wakes
 * as it would have. -1 (logerr) when launchd does not tell. */
static int state_before(const struct profile *handle, enum before *before)
{
    struct service_job job;
    char state[32];
    int registered = service_job_init(&job, handle->name) == 0 ?
        service_job_registered(&job) : -1;
    if (registered < 0)
        return -1;
    *before = !registered ? STOPPED :
        vm_process_probe(handle, NULL) == VM_PROCESS_VERIFIED &&
        strcmp(vm_live_state(handle, state, sizeof(state)), "running") == 0 ?
        AWAKE : ASLEEP;
    return 0;
}

/* Whether the version that an interrupted replacement recorded still obeys the
 * rules between services. Until now only config.yaml counted for them, and
 * from here on the registration lock keeps the other services as they are. */
static int can_come_back(const char *name,
                         const struct service_definition *recorded)
{
    struct service_set set;
    char reason[SERVICE_REASON_CAP];
    if (service_set_read(&set, reason) != 0) {
        logerr("%s", reason);
        return FAILED;
    }
    int fits = service_set_check(&set, recorded, reason) == 0;
    int error = errno;
    service_set_free(&set);
    if (fits)
        return OK;
    logerr("an earlier vm apply --start of service %s is not finished, and the "
           "version to go back to does not fit the other services any more: "
           "%s; nothing was stopped or changed; change them, or use vm stop, "
           "vm apply without --start and vm start, which ends the earlier "
           "replacement when the service answers", name, reason);
    return error == ENOMEM ? FAILED : CONFLICT;
}

/* Whether there is time for what may have to follow; before is NULL for a
 * service without a version to go back to. */
static int time_suffices(const struct replacing *replacing,
                         const enum before *before)
{
    unsigned needed = REPLACE_START_SEC;
    if (before)
        needed += REPLACE_STOP_SEC + (*before == STOPPED ? 0 :
                                      REPLACE_STOP_SEC + REPLACE_START_SEC);
    uint64_t now = awake_ms();
    uint64_t left = now < replacing->deadline_ms ?
        (replacing->deadline_ms - now) / 1000 : 0;
    if (left >= needed)
        return 1;
    logerr("%llu s of the time limit are left, and starting service %s%s can "
           "take %u s; nothing was stopped or changed; use a longer --timeout",
           (unsigned long long)left, replacing->name,
           before ? ", and going back if it does not answer," : "", needed);
    return 0;
}

/* Whether the Mac has room for the version that is to start, without what the
 * service has now. A look, no reservation: its process asks again. */
static int admitted(struct replacing *replacing,
                    const struct service_definition *next)
{
    struct admission_limits limits;
    struct admission_lock lock = { .fd = -1 };
    if (admission_limits_read(&limits) != 0)
        return FAILED;
    int rc = admission_admit(replacing->name, &(struct admission_request){
                                 .cpus = next->cpus,
                                 .memory_mib = next->mem_mib },
                             &limits, &lock, &replacing->refusal);
    if (rc == 0)
        admission_lock_release(&lock);
    return rc == 0 ? OK : rc == ADMISSION_REFUSED ? REFUSED : failed();
}

/* The state that a version is to get back which an interrupted replacement
 * recorded, while the service has the state now. */
static enum before state_recorded(const struct service_replacement *earlier,
                                  const struct profile *handle,
                                  enum before now)
{
    enum service_wish wish = service_control_wish(handle);
    if (now == STOPPED && wish == SERVICE_WISH_STOPPED)
        return STOPPED;
    if (!earlier->was_stopped)
        /* Its process may have stopped the service. */
        return AWAKE;
    /* Opened by the replacement, or by the user after it. */
    return now == STOPPED || wish == SERVICE_WISH_NONE ? STOPPED :
        wish == SERVICE_WISH_OPEN ? ASLEEP : AWAKE;
}

/* Whether the last start of the service, which was stopped a moment ago, has
 * failed and left nothing. A result alone says less: a service that is
 * registered keeps that of an earlier wake. */
static int start_failed(const struct profile *handle, enum before now)
{
    struct service_outcome outcome;
    char reason[SERVICE_REASON_CAP];
    int failed_it = now == STOPPED &&
        service_outcome_read(handle->dir, &outcome, reason) == 1 &&
        (outcome.result == SERVICE_RESULT_FAILED ||
         outcome.result == SERVICE_RESULT_REFUSED);
    if (now == STOPPED)
        service_outcome_free(&outcome);
    return failed_it;
}

/* Under the lifecycle lock, with the service ended, which had the state now
 * before that lock was awaited: a vm start or vm stop since the state was read
 * first changes the one to go back to, in the record as well. */
static void obey(struct replacing *replacing, const struct profile *handle,
                 enum before now)
{
    char reason[SERVICE_REASON_CAP];
    enum service_wish earlier = replacing->wishes.last;
    service_wishes_read(handle, &replacing->wishes);
    /* It does not count, and takes nothing back that was asked for before. */
    int failed_start = replacing->wishes.last == SERVICE_WISH_AWAKE &&
        start_failed(handle, now);
    if (failed_start)
        replacing->wishes.last = earlier;
    if (replacing->wishes.last == SERVICE_WISH_STOPPED)
        replacing->before = STOPPED;
    else if (replacing->wishes.last == SERVICE_WISH_OPEN &&
             replacing->before == STOPPED)
        replacing->before = ASLEEP;
    else if (replacing->wishes.last == SERVICE_WISH_AWAKE && !failed_start)
        replacing->before = AWAKE;
    if (service_replacement_update(replacing->name,
                                   replacing->before == STOPPED, NULL,
                                   reason) != 0)
        logmsg("the replacement record of service %s does not say that the "
               "service was %s: %s", replacing->name,
               replacing->before == STOPPED ? "stopped" : "started", reason);
}

/* An operation of this command, which is over. Once begun it is finished
 * whatever fails, or the next one of this process could not begin. */
static int note_step(const struct profile *handle, const char *phase)
{
    if (operation_begin(handle, "vm apply") != 0)
        return -1;
    operation_reached(phase);
    return operation_finish(OK, 1) == OK ? 0 : -1;
}

/* Sets replacing->previous from the record. */
static int previous_read(struct replacing *replacing)
{
    char reason[SERVICE_REASON_CAP];
    service_replacement_free(&replacing->previous);
    if (service_replacement_read(replacing->name, &replacing->previous,
                                 reason) == 1)
        return 0;
    logerr("cannot read the replacement record of service %s: %s",
           replacing->name, reason);
    return -1;
}

/* An interrupted version can answer until its registration has ended, and is
 * the one to go back to then, in the state it had. */
static int look_for_answer(struct replacing *replacing, enum before now)
{
    char reason[SERVICE_REASON_CAP];
    int advanced;
    if (service_replacement_update(replacing->name, now == STOPPED, &advanced,
                                   reason) != 0) {
        logerr("cannot update the replacement record of service %s: %s",
               replacing->name, reason);
        return -1;
    }
    if (!advanced)
        return 0;
    logmsg("service %s: the version of an interrupted vm apply --start has "
           "answered", replacing->name);
    replacing->before = now;
    return previous_read(replacing);
}

/* Checks what must hold before anything is stopped, records the version to go
 * back to, and stops the service. next is what is to start. After begun was set
 * a failure has to go back. */
static int take_over(struct replacing *replacing,
                     const struct service_definition *next)
{
    struct profile handle;
    struct service_replacement earlier;
    struct vm_lifecycle_lock lifecycle;
    int mutation;
    enum before now;
    char reason[SERVICE_REASON_CAP];
    service_definition_profile(next, &handle);
    service_wishes_begin(&handle, &replacing->wishes);
    if (state_before(&handle, &now) != 0)
        return failed();
    int rc = OK;
    replacing->before = now;
    int left = service_replacement_read(replacing->name, &earlier, reason);
    if (left == 1) {
        replacing->before = state_recorded(&earlier, &handle, now);
        rc = can_come_back(replacing->name, &earlier.previous);
    }
    service_replacement_free(&earlier);
    if (rc != OK)
        return rc;
    if (!time_suffices(replacing, &replacing->before))
        return FAILED;
    rc = admitted(replacing, next);
    if (rc != OK)
        return rc;
    if (proc_cancelled()) {
        logerr("cancelled before changing service %s", replacing->name);
        return CANCELLED;
    }
    if (service_replacement_begin(replacing->name,
                                  replacing->before == STOPPED, reason) != 0) {
        int busy = errno == EBUSY;
        logerr("cannot record the version of service %s to go back to: %s",
               replacing->name, reason);
        return busy ? CONFLICT : FAILED;
    }
    if (previous_read(replacing) != 0)
        return FAILED;
    replacing->begun = 1;
    logmsg("service %s: replacing the version that answered last",
           replacing->name);
    /* It can have changed while the Mac was busy with another admission. */
    if (state_before(&handle, &now) != 0)
        return failed();
    rc = service_control_end(replacing->name, &lifecycle, &mutation);
    if (rc != OK)
        return rc;
    if (left == 1 && look_for_answer(replacing, now) != 0)
        rc = FAILED;
    obey(replacing, &handle, now);
    if (rc != OK) {
        /* logerr said why. */
    } else if (replacing->wishes.last == SERVICE_WISH_STOPPED) {
        logerr("service %s was stopped while it was being replaced",
               replacing->name);
        rc = FAILED;
    /* Tells a later command that not vm stop stopped it. */
    } else if (note_step(&handle, "stopped") != 0) {
        logerr("cannot record the replacement of service %s",
               replacing->name);
        rc = FAILED;
    }
    profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    return rc;
}

/* service_apply_request.stop. */
static int stop(void *context, const struct service_definition *desired,
                const struct service_definition *current)
{
    struct replacing *replacing = context;
    if (current && !is_there(desired->dir, "deleted")) {
        /* The conversion took its time, and an interrupted version can have
         * answered meanwhile. */
        (void)service_replacement_settle(replacing->name, 1);
        return take_over(replacing, desired);
    }
    return time_suffices(replacing, NULL) ? admitted(replacing, desired) :
        FAILED;
}

/* A definition that is stored already, while the record names another one: it
 * never answered, so that this call is a replacement all the same. */
static int resume(struct replacing *replacing,
                  const struct service_definition *stored)
{
    struct service_replacement record;
    struct profile handle;
    char reason[SERVICE_REASON_CAP], *config = NULL;
    size_t length;
    int rc = OK;
    /* It can have answered while the image was resolved or converted again.
     * With the sweep, since a call that only starts it makes none. */
    service_settle(replacing->name, 1);
    int left = service_replacement_read(replacing->name, &record, reason);
    if (left < 0) {
        logerr("cannot read the replacement record of service %s: %s",
               replacing->name, reason);
        return FAILED;
    }
    service_definition_profile(stored, &handle);
    if (left && profile_config_read(&handle, &config, &length, reason) != 0) {
        logerr("cannot read config.yaml of service %s", replacing->name);
        rc = FAILED;
    } else if (left && strcmp(config, record.config) != 0) {
        rc = take_over(replacing, stored);
    } else if (left && service_replacement_finish(stored->dir) != 0) {
        /* There is nothing else to go back to. */
        logerr("cannot remove the replacement record of service %s: %s",
               replacing->name, strerror(errno));
        rc = FAILED;
    }
    free(config);
    service_replacement_free(&record);
    return rc;
}

/* ---- Back to the version before ---- */

/* Stops what runs now and puts the recorded bytes in place. */
static int bring_back(struct replacing *replacing)
{
    struct profile handle;
    struct vm_lifecycle_lock lifecycle;
    int mutation;
    char path[PROFILE_PATH_CAP + 16];
    enum before now;
    service_definition_profile(&replacing->previous.previous, &handle);
    /* Unknown, it counts as one that a vm start has left. */
    if (state_before(&handle, &now) != 0)
        now = ASLEEP;
    if (service_control_end(replacing->name, &lifecycle, &mutation) != OK)
        return -1;
    obey(replacing, &handle, now);
    snprintf(path, sizeof(path), "%s/config.yaml", handle.dir);
    int rc = fs_write_file_atomic(path, replacing->previous.config,
                                  replacing->previous.config_length, 0600);
    if (rc != 0)
        logerr("cannot write config.yaml of service %s: %s", replacing->name,
               strerror(errno));
    /* Settles the start that failed. */
    else if (note_step(&handle, "previous-version-restored") != 0)
        logmsg("the operation record of service %s was not written",
               replacing->name);
    profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    return rc;
}

/* Gives the version that is in place again the state it had, and returns how it
 * is now, for a sentence; NULL with logerr when it could not be started.
 * *running is for the details. */
static const char *start_again(struct replacing *replacing,
                               enum service_told *running)
{
    static const char as_asked[] = "is back and stopped, as vm stop asked";
    struct service_start_report report = { 0 };
    int stopped = 0;
    *running = SERVICE_NO;
    if (replacing->wishes.last == SERVICE_WISH_STOPPED)
        return as_asked;
    if (replacing->before == STOPPED)
        return "is back and stopped, as it was";
    if (replacing->before == ASLEEP) {
        if (service_control_open(replacing->name, &replacing->wishes,
                                 &stopped) != OK)
            return stopped ? as_asked : NULL;
        /* One that never sleeps was failing, refused or on its way up. */
        int sleeps = replacing->previous.previous.idle_seconds != 0;
        *running = sleeps ? SERVICE_YES : SERVICE_UNTOLD;
        return sleeps ? "is back and waits for connections" :
            "is back and is being started; it did not answer before either";
    }
    int rc = service_control_start(replacing->name, &replacing->wishes,
                                   &report);
    if (rc == OK)
        *running = SERVICE_YES;
    const char *how = rc == OK ? "is back and answers" :
        rc == REFUSED ? "is back but stopped, as the Mac has no room for it "
            "now; use vm start" :
        report.stopped ? as_asked : NULL;
    service_start_report_release(&report);
    return how;
}

/* go_back, where a signal would do harm. */
static int go_back_masked(struct replacing *replacing, int rc,
                          struct service_failure *failure)
{
    char first[2048], second[2048];
    snprintf(first, sizeof(first), "%s", log_last_error());
    logmsg("service %s: going back to the version before", replacing->name);
    int back = bring_back(replacing) == 0;
    const char *how = back ?
        start_again(replacing, &failure->previous_running) : NULL;
    if (!how) {
        failure->rolled_back = SERVICE_NO;
        failure->previous_running = SERVICE_UNTOLD;
        snprintf(second, sizeof(second), "%s", log_last_error());
        logerr("%.1000s; and the version of service %s before %s: %.800s; vm "
               "status shows the unfinished replacement", first,
               replacing->name, back ? "is in place again but did not start" :
               "could not be put in place again", second);
        return UNCONFIRMED;
    }
    failure->rolled_back = SERVICE_YES;
    if (service_replacement_finish(replacing->previous.previous.dir) != 0)
        logmsg("cannot remove the replacement record of service %s: %s",
               replacing->name, strerror(errno));
    service_sweep_unused();
    logerr("%s; the previous version of service %s %s", first, replacing->name,
           how);
    return rc == UNCONFIRMED ? FAILED : rc;
}

/* After begun: puts the version before in place and gives it the state it had.
 * Returns what the command is to return for a failure rc, with logerr. The
 * signals are blocked as well as ignored, since one that arrives while
 * launchctl runs is passed on to it, whatever is being cleaned up. */
static int go_back(struct replacing *replacing, int rc,
                   struct service_failure *failure)
{
    sigset_t cancelling, before;
    sigemptyset(&cancelling);
    sigaddset(&cancelling, SIGINT);
    sigaddset(&cancelling, SIGTERM);
    sigaddset(&cancelling, SIGHUP);
    sigprocmask(SIG_BLOCK, &cancelling, &before);
    proc_cleanup_begin();
    rc = go_back_masked(replacing, rc, failure);
    proc_cleanup_end();
    sigprocmask(SIG_SETMASK, &before, NULL);
    return rc;
}

/* ---- The result ---- */

/* Without memory the line on the terminal has to do. */
__attribute__((format(printf, 2, 3)))
static void warn(cJSON **warnings, const char *format, ...)
{
    char text[PROFILE_PATH_CAP + 512];
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(text, sizeof(text), format, arguments);
    va_end(arguments);
    logmsg("warning: %s", text);
    if (!*warnings)
        *warnings = cJSON_CreateArray();
    cJSON *item = cJSON_CreateString(text);
    if (!item || !*warnings || !cJSON_AddItemToArray(*warnings, item))
        cJSON_Delete(item);
}

/* Moves the items of *more to the end of *warnings. */
static void add_warnings(cJSON **warnings, cJSON **more)
{
    if (!*warnings) {
        *warnings = *more;
        *more = NULL;
    }
    while (*more && (*more)->child)
        (void)cJSON_AddItemToArray(
            *warnings, cJSON_DetachItemViaPointer(*more, (*more)->child));
    cJSON_Delete(*more);
    *more = NULL;
}

static void warn_of_data(cJSON **warnings, const char *dir, int is_new,
                         int answered)
{
    if (is_new && !answered)
        warn(warnings, "the data disk %s/" SERVICE_DATA_DISK " was made for "
             "the version that failed and stays, with what that wrote; its "
             "size is fixed until vm delete --purge", dir);
    else if (is_new)
        warn(warnings, "the data disk %s/" SERVICE_DATA_DISK " is new; its "
             "size is fixed until vm delete --purge", dir);
    else
        warn(warnings, "the data disk is not part of a replacement: what the "
             "new version wrote to %s/" SERVICE_DATA_DISK " stays there%s",
             dir, answered ? ", also when an earlier version is applied again" :
             "");
}

/* For a person; address in the result says it without words. */
static void say_where(const struct service_definition *now)
{
    if (!now->listen)
        logmsg("service %s answers; only services that connect to it reach it",
               now->name);
    else
        logmsg("service %s answers on %s%s", now->name,
               now->protocol == SERVICE_PROTOCOL_HTTP ? "http://" : "",
               now->listen);
}

/* The result of service_register with what the start of now adds; takes
 * warnings and the targets. NULL without memory. */
static char *success_text(cJSON *value, const struct service_definition *now,
                          int started, cJSON **targets, cJSON **warnings)
{
    int built = value && cJSON_AddBoolToObject(value, "started", started) &&
        (now->listen ? cJSON_AddStringToObject(value, "address", now->listen) :
         cJSON_AddNullToObject(value, "address"));
    if (built && *targets &&
        cJSON_AddItemToObject(value, "startedTargets", *targets))
        *targets = NULL;
    if (built && *warnings &&
        cJSON_AddItemToObject(value, "warnings", *warnings))
        *warnings = NULL;
    return built ? cJSON_PrintUnformatted(value) : NULL;
}

/* ---- The command ---- */

/* What the version of now, which was tried, printed. The image can hold a secret
 * of the build, which only the environment of this command has. NULL when that
 * cannot be hidden. */
static cJSON *output_of(const struct service_definition *earlier,
                        const struct service_definition *now,
                        const struct replacing *replacing,
                        const struct service_log_mark *mark)
{
    struct service_definition build = { 0 };
    const struct service_map *const secrets[] = {
        &earlier->secrets, &now->secrets,
        &replacing->previous.previous.secrets, &build.secrets };
    int known = 1;
    for (size_t i = 0; known && i < now->build_secrets.count; i++) {
        const char *name = now->build_secrets.items[i];
        const char *value = getenv(name);
        known = !value || service_map_set(&build.secrets, name, value) == 0;
    }
    cJSON *output = known ?
        service_output_since(now->dir, mark, secrets,
                             sizeof(secrets) / sizeof(secrets[0])) : NULL;
    service_definition_free(&build);
    return output;
}

/* Everything under the registration lock. */
static int replace_locked(struct replacing *replacing,
                          const struct service_apply_request *request,
                          struct service_failure *failure, char **result)
{
    struct service_definition earlier, now;
    struct service_start_report report = { 0 };
    struct service_log_mark mark;
    char reason[SERVICE_REASON_CAP];
    cJSON *value = NULL, *warnings = NULL, *output = NULL;
    (void)service_definition_read(replacing->name, &earlier, NULL, reason);
    int had_data = earlier.dir[0] && is_there(earlier.dir, SERVICE_DATA_DISK);
    memset(&now, 0, sizeof(now));
    int tried = 0, changed = 0;
    int rc = service_register(request, result);
    if (rc == OK) {
        value = cJSON_Parse(*result);
        const char *action = cJSON_GetStringValue(
            cJSON_GetObjectItemCaseSensitive(value, "action"));
        changed = action && strcmp(action, "none") != 0;
        warnings = cJSON_DetachItemFromObjectCaseSensitive(value, "warnings");
        cJSON_free(*result);
        *result = NULL;
        *request->stage = SERVICE_STAGE_STOP;
        if (!action ||
            service_definition_read(replacing->name, &now, NULL, reason) != 0) {
            logerr("cannot read the definition of service %s that was stored",
                   replacing->name);
            rc = FAILED;
        } else if (!changed) {
            rc = resume(replacing, &now);
        }
    }
    if (rc == OK) {
        *request->stage = SERVICE_STAGE_START;
        service_log_mark(now.dir, &mark);
        tried = 1;
        /* Without a record a vm stop since is no reason not to start it. */
        rc = service_control_start(replacing->name, replacing->begun ?
                                   &replacing->wishes : NULL, &report);
    }
    int data = tried && now.data_mount_point &&
        (rc != OK || report.launched);
    if (report.warnings)
        add_warnings(&warnings, &report.warnings);
    if (data && (!had_data || changed || replacing->begun))
        warn_of_data(&warnings, now.dir, !had_data, rc == OK);
    if (rc == OK) {
        if (replacing->begun) {
            /* It answered, so nothing goes back any more. */
            if (service_replacement_finish(now.dir) != 0)
                logmsg("cannot remove the replacement record of service %s: %s",
                       replacing->name, strerror(errno));
            service_sweep_unused();
        }
        say_where(&now);
        *result = success_text(value, &now, changed || report.launched,
                               &report.targets, &warnings);
        if (!*result) {
            logerr("service %s was started, but its result cannot be told",
                   replacing->name);
            rc = UNCONFIRMED;
        }
        goto out;
    }
    /* Before the version that goes back writes to the same log. */
    if (tried)
        output = output_of(&earlier, &now, replacing, &mark);
    failure->output = output;
    failure->port = now.port;
    failure->outcome = &report.outcome;
    failure->data_disk = data;
    failure->targets = report.targets;
    failure->warnings = warnings;
    failure->refusal = report.refusal ? report.refusal : replacing->refusal;
    if (replacing->begun) {
        rc = go_back(replacing, rc, failure);
    } else if (tried && changed) {
        char first[2048];
        snprintf(first, sizeof(first), "%s", log_last_error());
        logerr("%s; service %s stays defined and stopped", first,
               replacing->name);
    }
    *result = service_failure_text(failure);
    /* They end here, and without memory the caller tries once more. */
    failure->output = failure->targets = failure->warnings = NULL;
    failure->outcome = NULL;
    failure->refusal = NULL;
out:
    cJSON_Delete(value);
    cJSON_Delete(warnings);
    cJSON_Delete(output);
    service_start_report_release(&report);
    service_definition_free(&earlier);
    service_definition_free(&now);
    return rc;
}

/* What can be refused without a lock, so that it creates none. */
static int refused_early(const struct service_apply_request *request)
{
    struct service_apply_request look = *request;
    struct service_replacement record;
    char reason[SERVICE_REASON_CAP], *plan = NULL;
    look.dry_run = 1;
    int rc = service_apply(&look, NULL, &plan);
    cJSON_free(plan);
    if (rc != OK)
        return rc;
    /* Not to wait for the lock that the other one holds to its end. */
    if (service_replacement_read(request->profile, &record, reason) == 1 &&
        service_process_alive(&record.process)) {
        logerr("another vm apply --start (PID %d) is replacing service %s",
               (int)record.process.pid, request->profile);
        rc = CONFLICT;
    }
    service_replacement_free(&record);
    return rc;
}

int service_replace(const struct service_apply_request *request,
                    unsigned remaining_seconds, char **result)
{
    struct replacing replacing = {
        .name = request->profile,
        .deadline_ms = awake_ms() + remaining_seconds * 1000ull };
    struct service_failure failure = { 0 };
    struct service_registration_lock lock;
    struct service_apply_request change = *request;
    *result = NULL;
    change.stage = &failure.stage;
    int rc = refused_early(&change);
    if (rc == OK && service_registration_lock_acquire(&lock) != 0) {
        rc = errno == ECANCELED ? CANCELLED : FAILED;
        logerr("cannot lock the registration of services: %s", strerror(errno));
    } else if (rc == OK) {
        change.registration = &lock;
        change.stop = stop;
        change.stop_context = &replacing;
        rc = replace_locked(&replacing, &change, &failure, result);
        service_registration_lock_release(&lock);
    }
    if (rc != OK && !*result)
        *result = service_failure_text(&failure);
    cJSON_free(replacing.refusal);
    service_replacement_free(&replacing.previous);
    return rc;
}
