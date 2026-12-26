/*
 * hamn service-run <name> <hash of HOME> — the process of one service, which
 * launchd starts when a connection to it waits (service/launchd.h).
 *
 * This file has what comes before the first wake: whether this process has
 * anything to do at all, the sockets, and what the process needs of the system.
 * launchd also starts one at every registration and login only to make
 * mesh.sock, so a process that finds neither a connection nor a start request
 * ends at once, unless its service never sleeps. launchd starts that one again
 * about a second after each end, so what keeps it from running must hold the
 * process a while, a definition that cannot be read included. The rest is
 * service/run.h.
 *
 * Ends with 0 except for wrong arguments: launchd starts it again when that is
 * needed, whatever the exit status.
 */

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include "cli.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "service/launchd.h"
#include "service/record.h"
#include "service/run.h"
#include "service/run_forward.h"
#include "service/run_steps.h"
#include "util/proc.h"

/* service-run.log begins anew at a start that finds more. */
#define LOG_CAP (1024 * 1024)
/* Two descriptors for each of 200 connections, as many for those that are
 * answered with a failure, and the rest of the process. */
#define DESCRIPTORS 1024
/* How long a process that cannot even wake stays: launchd would start the next
 * one after about a second, for as long as a connection waits or the service is
 * one that never sleeps. */
#ifndef SERVICE_RUN_LINGER_MS
#define SERVICE_RUN_LINGER_MS 10000
#endif
#define LOCK_WAIT_MS 5000

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

/* Something else has the name of the log, and launchd opened that: a link, or a
 * file with another name, perhaps a disk. It loses the name and nothing else. */
static void replace_log(const char *path)
{
    int fd = unlink(path) != 0 ? -1 :
        open(path, O_WRONLY | O_CREAT | O_EXCL | O_APPEND | O_CLOEXEC, 0600);
    if (fd < 0)
        fd = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return;
    dup2(fd, STDOUT_FILENO);
    dup2(fd, STDERR_FILENO);
    close(fd);
}

/* launchd opened the log for this process alone, but the user can run it by
 * hand, and then the output is something else. */
static void cut_log(const struct service_job *job)
{
    struct stat log, output, named;
    if (stat(job->log, &log) != 0 || fstat(STDOUT_FILENO, &output) != 0 ||
        log.st_dev != output.st_dev || log.st_ino != output.st_ino ||
        !S_ISREG(log.st_mode))
        return;
    if (lstat(job->log, &named) != 0 || !S_ISREG(named.st_mode) ||
        log.st_nlink != 1 || log.st_uid != geteuid()) {
        replace_log(job->log);
        return;
    }
    /* Without O_APPEND the next line would leave a hole before it. */
    for (int fd = STDOUT_FILENO; fd <= STDERR_FILENO; fd++)
        fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_APPEND);
    if (log.st_size > LOG_CAP && ftruncate(STDOUT_FILENO, 0) != 0)
        logmsg("service-run: cannot cut this log: %s", strerror(errno));
}

static void raise_descriptor_limit(void)
{
    struct rlimit limit;
    if (getrlimit(RLIMIT_NOFILE, &limit) != 0 ||
        limit.rlim_cur >= DESCRIPTORS)
        return;
    limit.rlim_cur = limit.rlim_max < DESCRIPTORS ? limit.rlim_max
                                                  : DESCRIPTORS;
    if (setrlimit(RLIMIT_NOFILE, &limit) != 0)
        logmsg("service-run: cannot raise the limit of open files: %s",
               strerror(errno));
}

/* No profile of this name exists; one that cannot be read may. */
static int is_unknown(const char *name)
{
    enum profile_kind kind;
    char reason[PROFILE_REASON_CAP];
    return profile_kind_read(name, &kind, reason) != 0 && errno == ENOENT;
}

static int is_docker_profile(const char *name)
{
    enum profile_kind kind;
    char reason[PROFILE_REASON_CAP];
    return profile_kind_read(name, &kind, reason) == 0 &&
           kind != PROFILE_KIND_SERVICE;
}

/* To open the log, launchd made the folders again, readable by others, and a
 * vm apply of the same name would refuse them. What else is in them stays. */
static void remove_log(const struct service_job *job)
{
    char dir[PROFILE_PATH_CAP];
    snprintf(dir, sizeof(dir), "%s", job->logs);
    unlink(job->log);
    if (rmdir(dir) == 0) {
        *strrchr(dir, '/') = '\0';
        rmdir(dir);
    }
}

/* launchd knows a service that this HOME does not have. The lock keeps out a
 * vm start that brings one of this name back meanwhile. */
static void end_registration(const struct service_job *job)
{
    struct vm_lifecycle_lock lock;
    struct vm_wait wait = { .timeout_ms = LOCK_WAIT_MS };
    char reason[SERVICE_REASON_CAP];
    if (vm_lifecycle_lock_acquire_within(job->name, &lock, &wait) != 0)
        return;
    if (is_unknown(job->name)) {
        logmsg("service-run: there is no service %s; its registration ends",
               job->name);
        /* This waits for the end of the very process that it runs in, until
         * the SIGTERM that comes of it. */
        if (service_job_unregister(job) == 0 || proc_cancelled()) {
            if (service_registered_remove(job->name, reason) != 0)
                logmsg("service-run: cannot take %s off the list of services: "
                       "%s", job->name, reason);
            remove_log(job);
        }
    }
    vm_lifecycle_lock_release(&lock);
}

/* Not a link to one: that leads to the files of something else. */
static int is_folder(const char *dir)
{
    struct stat status;
    return lstat(dir, &status) == 0 && S_ISDIR(status.st_mode) &&
           status.st_uid == geteuid();
}

static int is_deleted(const char *dir)
{
    char path[PROFILE_PATH_CAP + sizeof("/deleted")];
    struct stat status;
    snprintf(path, sizeof(path), "%s/deleted", dir);
    return lstat(path, &status) == 0;
}

static void linger_until(uint64_t end)
{
    while (awake_ms() < end && !proc_cancelled())
        usleep(100000);
}

/* No socket: nobody can be answered, but a vm start is told why. */
static void report_no_sockets(const struct profile *profile)
{
    char detail[SERVICE_DETAIL_CAP], reason[SERVICE_REASON_CAP];
    snprintf(detail, sizeof(detail), "%s", log_last_error());
    logmsg("service-run: cannot take over the sockets: %s", detail);
    uint64_t end = awake_ms() + SERVICE_RUN_LINGER_MS;
    struct service_steps steps = { .profile = *profile, .admission.fd = -1 };
    struct service_outcome outcome = { .result = SERVICE_RESULT_FAILED,
                                       .reason = SERVICE_REASON_PREPARE };
    snprintf(outcome.detail, sizeof(outcome.detail), "%s", detail);
    unsigned failures;
    int64_t age_ms;
    if (service_steps_lock(&steps, LOCK_WAIT_MS, NULL, NULL, &failures,
                           &age_ms, reason) == 0) {
        service_steps_record(&steps, &outcome, 0);
        service_steps_unlock(&steps);
    }
    linger_until(end);
}

/* What the process knows of its service before it holds the lock. Returns
 * whether there is anything to run. */
static int read_service(const char *name, struct service_definition *definition,
                        char version[SERVICE_VERSION_CAP],
                        const struct service_job *job)
{
    char reason[SERVICE_REASON_CAP], root[PROFILE_PATH_CAP];
    if (is_unknown(name)) {
        end_registration(job);
        return 0;
    }
    if (is_docker_profile(name)) {
        /* Also what is left of a definition that lost its first lines. The
         * files of a Docker profile are not this process's to write. */
        logmsg("service-run: the config.yaml of %s is not one of a service",
               name);
        linger_until(awake_ms() + SERVICE_RUN_LINGER_MS);
        return 0;
    }
    if (!hamn_home(root, sizeof(root)))
        return 0;
    if (service_definition_read(name, definition, version, reason) != 0) {
        /* The wake fails for the same reason, and says so. */
        service_definition_free(definition);
        version[0] = '\0';
        snprintf(definition->name, sizeof(definition->name), "%s", name);
        snprintf(definition->dir, sizeof(definition->dir), "%.*s/%s",
                 (int)(sizeof(definition->dir) - PROFILE_NAME_CAP - 2), root,
                 name);
        if (!is_folder(definition->dir)) {
            logmsg("service-run: cannot run %s: %s", name, reason);
            linger_until(awake_ms() + SERVICE_RUN_LINGER_MS);
            return 0;
        }
    }
    return !is_deleted(definition->dir);
}

int cmd_service_run(int argc, char **argv)
{
    char hash[SERVICE_HOME_HASH_CAP], version[SERVICE_VERSION_CAP];
    struct service_job job;
    struct service_definition definition = { 0 };
    struct service_sockets sockets;
    if (argc != 3 || !profile_name_valid(argv[1])) {
        logerr("usage: hamn service-run <name> <home hash>");
        return 2;
    }
    const char *name = argv[1];
    if (service_home_hash(hash) != 0 || strcmp(hash, argv[2]) != 0) {
        logmsg("service-run: %s belongs to another HOME", name);
        return 0;
    }
    if (proc_cancel_install() != 0 || signal(SIGPIPE, SIG_IGN) == SIG_ERR ||
        service_job_init(&job, name) != 0) {
        logmsg("service-run: cannot begin: %s", strerror(errno));
        return 0;
    }
    cut_log(&job);
    if (!read_service(name, &definition, version, &job)) {
        service_definition_free(&definition);
        return 0;
    }
    if (service_sockets_take(&sockets) != 0) {
        struct profile profile;
        service_definition_profile(&definition, &profile);
        report_no_sockets(&profile);
        service_definition_free(&definition);
        return 0;
    }
    /* Nobody knows whether one whose definition cannot be read ever sleeps. */
    int never_sleeps = !version[0] || definition.idle_seconds == 0;
    if (!never_sleeps && !service_forward_waiting(&sockets) &&
        service_start_request_present(definition.dir) == 0)
        return 0;
    raise_descriptor_limit();
    service_run(&definition, version, &sockets);
}
