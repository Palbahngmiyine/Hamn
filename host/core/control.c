#include "core/control.h"

#include <dirent.h>
#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/guest_filesystem.h"
#include "core/guest_panic.h"
#include "core/guest_status.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/operation.h"
#include "core/guest_deployment.h"
#include "core/mutation_lock.h"
#include "core/profile.h"
#include "core/purge.h"
#include "core/state.h"
#include "core/workspace.h"
#include "fwd/ports.h"
#include "service/definition.h"
#include "service/log_tail.h"
#include "service/observe.h"
#include "service/schema.h"
#include "util/proc.h"
#include "util/fs.h"

static int append_shared_directory(cJSON *shares, const char *host_path,
                                   const char *guest_path, int writable)
{
    cJSON *share = cJSON_CreateObject();
    if (!share || !cJSON_AddStringToObject(share, "hostPath", host_path) ||
        !cJSON_AddStringToObject(share, "guestPath", guest_path) ||
        !cJSON_AddBoolToObject(share, "writable", writable) ||
        !cJSON_AddItemToArray(shares, share)) {
        cJSON_Delete(share);
        return -1;
    }
    return 0;
}

/* The host directories a container can bind-mount, as the profile and the
 * caller's HOME configure them: the home share, which the guest mounts at
 * HOME as given, then each `mounts` entry. A bind source outside them exists
 * only in the guest. A running VM keeps the shares it was started with. */
static cJSON *shared_directories(const struct profile *profile)
{
    cJSON *shares = cJSON_CreateArray();
    if (!shares)
        return NULL;
    const char *home = getenv("HOME");
    if (profile->mount_home && home && home[0]) {
        char canonical[PATH_MAX];
        if (append_shared_directory(shares,
                                    realpath(home, canonical) ? canonical : home,
                                    home, !profile->home_read_only) != 0)
            goto fail;
    }
    for (size_t index = 0; index < profile->mount_count; index++) {
        const struct profile_mount *mount = &profile->mounts[index];
        if (append_shared_directory(shares, mount->location,
                                    mount->mount_point, mount->writable) != 0)
            goto fail;
    }
    return shares;
fail:
    cJSON_Delete(shares);
    return NULL;
}

static int add_vm_resources(cJSON *value, const struct profile *profile)
{
    char socket[PROFILE_PATH_CAP];
    if (!profile_path(profile, "docker.sock", socket, sizeof(socket)) ||
        !cJSON_AddStringToObject(value, "dockerSocket", socket) ||
        !cJSON_AddNumberToObject(value, "cpus", profile->cpus) ||
        !cJSON_AddNumberToObject(value, "memoryMiB", profile->mem_mib) ||
        !cJSON_AddNumberToObject(value, "diskGiB", profile->disk_gib))
        return -1;
    cJSON *shares = shared_directories(profile);
    if (!shares || !cJSON_AddItemToObject(value, "sharedDirectories", shares)) {
        cJSON_Delete(shares);
        return -1;
    }
    return 0;
}

static int recovery_required(const cJSON *operation)
{
    const cJSON *status = cJSON_GetObjectItem(operation, "status");
    return !operation ||
           (cJSON_IsString(status) && !strcmp(status->valuestring, "outcomeUnknown")) ||
           cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(operation, "recoveryRequired"));
}

/* The VM disk is a sparse file on this volume; null when unmeasurable. */
static int add_host_free(cJSON *value, const struct profile *profile)
{
    unsigned long long host_free_mib = 0;
    return (fs_free_mib(profile->dir, &host_free_mib) == 0 ?
            cJSON_AddNumberToObject(value, "hostFreeMiB",
                                    (double)host_free_mib) :
            cJSON_AddNullToObject(value, "hostFreeMiB")) ? 0 : -1;
}

/* The operation record, or one that says that it cannot be validated. */
static cJSON *last_operation(const struct profile *profile)
{
    cJSON *operation = operation_snapshot(profile);
    if (!operation) {
        operation = cJSON_CreateObject();
        cJSON_AddStringToObject(operation, "status", "outcomeUnknown");
        cJSON_AddStringToObject(operation, "error", "cannot validate operation record");
    }
    return operation;
}

/* The status of a Docker profile whose configuration was read. */
static cJSON *profile_status(const struct profile *profile)
{
    struct vm_state state;
    if (state_load(profile, &state) != 0)
        return NULL;
    char live[32];
    vm_live_state(profile, live, sizeof(live));
    cJSON *value = cJSON_CreateObject();
    if (!value || !cJSON_AddStringToObject(value, "name", profile->name) ||
        !cJSON_AddStringToObject(value, "state", live) ||
        !cJSON_AddStringToObject(value, "directory", profile->dir) ||
        add_vm_resources(value, profile) != 0 ||
        !cJSON_AddBoolToObject(value, "mountHome", profile->mount_home) ||
        !cJSON_AddBoolToObject(value, "homeReadOnly", profile->home_read_only) ||
        !cJSON_AddBoolToObject(value, "mountInotify", profile->mount_inotify) ||
        !cJSON_AddBoolToObject(value, "rosetta", profile->rosetta) ||
        !cJSON_AddStringToObject(value, "fileEvents", profile->mount_inotify ?
            "best-effort-existing-files" : "disabled") ||
        !cJSON_AddStringToObject(value, "ip", state.ip)) {
        cJSON_Delete(value);
        return NULL;
    }
    if (add_host_free(value, profile) != 0) {
        cJSON_Delete(value);
        return NULL;
    }
    cJSON *operation = last_operation(profile);
    const cJSON *status = cJSON_GetObjectItem(operation, "status");
    const char *docker_status = "unavailable";
    if (recovery_required(operation))
        docker_status = "recoveryRequired";
    else if (!strcmp(live, "running"))
        docker_status = guest_deployment_docker_ready(profile) ? "ready" :
            cJSON_IsString(status) && !strcmp(status->valuestring, "running") ?
            "preparing" : "unavailable";
    cJSON_AddStringToObject(value, "dockerStatus", docker_status);
    cJSON_AddItemToObject(value, "lastOperation", operation);
    /* The record is the running VM's port observer's; a file left by a VM
     * that is not running says nothing about the present. */
    cJSON *failures = strcmp(live, "running") == 0 ?
        port_forward_failures(profile) : cJSON_CreateArray();
    if (!failures ||
        !cJSON_AddItemToObject(value, "portForwardFailures", failures)) {
        cJSON_Delete(failures);
        cJSON_Delete(value);
        return NULL;
    }
    /* What the latest start found on this disk; whether or not the VM runs,
     * a damaged disk stays damaged until it is repaired or replaced. */
    cJSON *filesystem = guest_filesystem_snapshot(profile);
    if (!filesystem ||
        !cJSON_AddItemToObject(value, "guestFilesystem", filesystem)) {
        cJSON_Delete(filesystem);
        cJSON_Delete(value);
        return NULL;
    }
    /* Why the last run ended, when its guest kernel panicked; the next start
     * removes the record. */
    cJSON *panic = guest_panic_snapshot(profile);
    if (!panic || !cJSON_AddItemToObject(value, "guestKernelPanic", panic)) {
        cJSON_Delete(panic);
        cJSON_Delete(value);
        return NULL;
    }
    return value;
}

/* The members that both kinds have, after those of service/observe.h.
 * startedVm is left out: a command only asks launchd, and the process of the
 * service, which starts the VM later, has no part in the record. */
static cJSON *service_snapshot(const char *name)
{
    struct profile profile;
    char reason[SERVICE_REASON_CAP];
    memset(&profile, 0, sizeof(profile));
    snprintf(profile.name, sizeof(profile.name), "%s", name);
    if (profile_locate(&profile) != 0)
        return NULL;
    cJSON *value = service_status(name, reason);
    if (!value) {
        int saved = errno;
        log_set_error(PROFILE_UNREADABLE_FORMAT, name, reason);
        errno = saved;
        return NULL;
    }
    cJSON *operation = last_operation(&profile);
    cJSON_DeleteItemFromObjectCaseSensitive(operation, "startedVm");
    if (add_host_free(value, &profile) != 0 ||
        !cJSON_AddItemToObject(value, "lastOperation", operation)) {
        cJSON_Delete(operation);
        cJSON_Delete(value);
        return NULL;
    }
    return value;
}

/* Whether name is a profile that says it is a service. A profile that cannot
 * be read is left to the reader of Docker profiles, which says why. */
static int says_service(const char *name)
{
    enum profile_kind kind;
    char reason[PROFILE_REASON_CAP];
    return profile_kind_read(name, &kind, reason) == 0 &&
           kind == PROFILE_KIND_SERVICE;
}

/* Whether the file that the reader of Docker profiles just refused, with
 * errno, is that of a service whose kind was lost. Keeps errno. A reader that
 * ran out of memory learned nothing about the file. */
static int lost_kind(const char *name)
{
    int error = errno;
    char reason[SERVICE_REASON_CAP];
    int lost = error != ENOMEM && service_kind_lost(name, reason);
    errno = error;
    return lost;
}

static int is_service(const char *name)
{
    char reason[SERVICE_REASON_CAP];
    return says_service(name) || service_kind_lost(name, reason);
}

static cJSON *profile_snapshot(const char *name)
{
    struct profile profile;
    if (says_service(name))
        return service_snapshot(name);
    char failure[PROFILE_FAILURE_CAP];
    if (profile_read_existing_explained(&profile, name, failure) != 0) {
        if (lost_kind(name))
            return service_snapshot(name);
        /* Recorded, not printed: this query also follows a failed operation
         * that has already printed the same sentence. */
        int saved = errno;
        log_set_error("%s", failure);
        errno = saved;
        return NULL;
    }
    return profile_status(&profile);
}

/* The list row of a profile whose configuration cannot be read: what does
 * not depend on the configuration. Its VM can run all the same, started
 * before the file was changed, and launchd can still wake such a service. The
 * list is where that shows, because the status of such a profile fails.
 * located holds the name and the directory. */
static cJSON *unreadable_profile_row(const struct profile *located,
                                     int service, const char *reason)
{
    char live[32];
    const char *state = service ? service_state_word(located) :
                                  vm_live_state(located, live, sizeof(live));
    cJSON *value = cJSON_CreateObject();
    if (!value ||
        (service && !cJSON_AddStringToObject(value, "kind", "Service")) ||
        !cJSON_AddStringToObject(value, "name", located->name) ||
        !cJSON_AddStringToObject(value, "state", state) ||
        !cJSON_AddStringToObject(value, "directory", located->dir) ||
        !cJSON_AddStringToObject(value, "configurationError", reason)) {
        cJSON_Delete(value);
        return NULL;
    }
    return value;
}

/* A non-NULL filter selects the read-only inventory, even with neither
 * selector set. Directory comparisons use resolved paths and whole names. */
struct access_filter {
    const char *profile;
    const char *directory;
};

static int shares_directory(const struct profile *profile, const char *path)
{
    char home_real[PATH_MAX], source[PATH_MAX];
    const char *home = getenv("HOME");
    if (!home || (profile->mount_home ? profile_home_source(home, home_real) != 0
                                    : !realpath(home, home_real)))
        return 0;
    int matched = profile->mount_home && profile_path_within(home_real, path);
    for (size_t i = 0; i < profile->mount_count; i++) {
        if (profile_mount_source(&profile->mounts[i], home_real, source) != 0)
            return 0;
        if (profile_path_within(source, path))
            matched = 1;
    }
    return matched;
}

/* A workspace record outranks a share. A replaced directory or a copied
 * record must never match through the old mount at the same path. Build
 * only the public fields, without state files, logs or parser diagnostics. */
static int access_row(const struct profile *profile, int configured,
                      const char *directory, cJSON **row)
{
    struct workspace recorded, current;
    int found = workspace_record_read(profile, &recorded);
    int verified = found == 1 && !strcmp(profile->name, recorded.profile) &&
                   workspace_presence(recorded.path) == WORKSPACE_PRESENT &&
                   workspace_identify(recorded.path, &current) == 0 &&
                   workspace_same(&recorded, &current);
    if (directory && !(verified && profile_path_within(recorded.path, directory)) &&
        !(found == 0 && configured && shares_directory(profile, directory)))
        return 0;

    char live[32];
    vm_live_state_readonly(profile, live, sizeof(live));
    cJSON *value = cJSON_CreateObject();
    if (!value || !cJSON_AddStringToObject(value, "name", profile->name) ||
        !cJSON_AddStringToObject(value, "state", live) ||
        !(verified ? cJSON_AddStringToObject(value, "workspace", recorded.path)
                   : cJSON_AddNullToObject(value, "workspace")) ||
        !cJSON_AddStringToObject(value, "workspaceStatus",
            verified ? "verified" : found == 0 ? "none" : "unverified") ||
        (directory && !cJSON_AddStringToObject(value, "match",
            verified ? "workspace" : "sharedDirectory")))
        goto fail;
    if (configured) {
        /* The caller checks the actual Docker API after this snapshot. */
        cJSON *operation = operation_snapshot(profile);
        const cJSON *status = cJSON_GetObjectItem(operation, "status");
        const char *docker = recovery_required(operation) ? "recoveryRequired" :
            !strcmp(live, "running") && cJSON_IsString(status) &&
            !strcmp(status->valuestring, "running") ? "preparing" : "unavailable";
        cJSON_Delete(operation);
        if (add_vm_resources(value, profile) != 0 ||
            !cJSON_AddStringToObject(value, "dockerStatus", docker))
            goto fail;
    } else if (!cJSON_AddBoolToObject(value, "configurationError", 1)) {
        goto fail;
    }
    *row = value;
    return 1;
fail:
    cJSON_Delete(value);
    return -1;
}

/* One row of the list, for a directory that held a config.yaml a moment
 * ago. Returns 1 with *row, 0 when the directory holds no profile after all,
 * and -1 when the list fails.
 *
 * One profile whose configuration cannot be read must not hide the others,
 * so it gets the short row above. Two failures of the read still fail the
 * list, with the profile named in the recorded reason: a read that ran out
 * of memory or descriptors learned nothing about the file, and the next
 * profile would fare the same; and a profile directory that is not this
 * user's alone is not looked into, not even for the state of a VM. */
static int profile_list_row(const char *name, const struct access_filter *filter,
                            struct service_host *host, cJSON **row)
{
    struct profile profile;
    char reason[SERVICE_REASON_CAP];
    *row = NULL;
    /* Asked first: the reader of Docker profiles has other reasons why the
     * configuration of a service cannot be read. */
    int service = says_service(name);
    if (!service) {
        if (profile_read_existing_reason(&profile, name, reason) == 0) {
            if (filter)
                return access_row(&profile, 1, filter->directory, row);
            *row = profile_status(&profile);
            return *row ? 1 : -1;
        }
        service = lost_kind(name);
    }
    if (service) {
        /* vm access is about Docker, which a service does not have. */
        if (filter)
            return 0;
        *row = service_row(name, host, reason);
        if (*row)
            return 1;
    }
    int error = errno;
    if (error == ENOENT)
        return 0;
    struct profile located;
    memset(&located, 0, sizeof(located));
    snprintf(located.name, sizeof(located.name), "%s", name);
    if (error == ENOMEM || error == EMFILE || error == ENFILE ||
        profile_locate(&located) != 0 ||
        profile_directory_private(&located) != 1) {
        log_set_error(PROFILE_UNREADABLE_FORMAT, name, reason);
        errno = error;
        return -1;
    }
    if (filter)
        return access_row(&located, 0, filter->directory, row);
    *row = unreadable_profile_row(&located, service, reason);
    return *row ? 1 : -1;
}

static cJSON *profiles_snapshot(const struct access_filter *filter)
{
    char root[PROFILE_PATH_CAP];
    if (!hamn_home(root, sizeof(root)))
        return NULL;
    cJSON *values = cJSON_CreateArray();
    if (!values)
        return NULL;
    struct service_host host = { 0 };
    DIR *directory = opendir(root);
    if (!directory) {
        if (errno == ENOENT)
            return values;
        cJSON_Delete(values);
        return NULL;
    }
    struct dirent *entry;
    for (;;) {
        errno = 0;
        entry = readdir(directory);
        if (!entry) {
            if (errno) goto fail;
            break;
        }
        if (!profile_name_valid(entry->d_name) ||
            (filter && filter->profile && strcmp(entry->d_name, filter->profile)))
            continue;
        char path[PROFILE_PATH_CAP];
        int length = snprintf(path, sizeof(path), "%s/%s/config.yaml",
                              root, entry->d_name);
        if (length < 0 || length >= (int)sizeof(path)) {
            errno = ENAMETOOLONG;
            goto fail;
        }
        if (access(path, F_OK) != 0) {
            if (errno == ENOENT)
                continue;
            goto fail;
        }
        length = snprintf(path, sizeof(path), "%s/%s/deleted", root, entry->d_name);
        if (length < 0 || length >= (int)sizeof(path)) { errno = ENAMETOOLONG; goto fail; }
        struct stat deleted;
        if (lstat(path, &deleted) == 0) {
            if (!S_ISREG(deleted.st_mode) || deleted.st_uid != geteuid()) { errno = EINVAL; goto fail; }
            continue;
        }
        if (errno != ENOENT) goto fail;
        cJSON *value = NULL;
        int listed = profile_list_row(entry->d_name, filter, &host, &value);
        if (listed < 0)
            goto fail;
        if (listed > 0 && !cJSON_AddItemToArray(values, value)) {
            cJSON_Delete(value);
            goto fail;
        }
        /* What looking at a listed profile recorded, such as a complaint of
         * its VM probe, is not the reason of a later failure of the list. */
        log_clear_error();
    }
    service_host_release(&host);
    if (closedir(directory) != 0) {
        cJSON_Delete(values);
        return NULL;
    }
    return values;
fail:;
    int error = errno;
    service_host_release(&host);
    closedir(directory);
    errno = error;
    cJSON_Delete(values);
    return NULL;
}

int hamn_control_query(const char *profile, char **result)
{
    if (!result) {
        errno = EINVAL;
        return -1;
    }
    *result = NULL;
    if (!profile) {
        workspace_sweep();
        purge_sweep();
    }
    log_clear_error();
    /* A cancelled command still tells its status: what it was cancelled for is
     * over, and no program of this query would run. */
    int cancelled = proc_cancelled();
    if (cancelled)
        proc_cleanup_begin();
    cJSON *value = profile ? profile_snapshot(profile) : profiles_snapshot(NULL);
    if (cancelled)
        proc_cleanup_end();
    if (!value)
        return -1;
    *result = cJSON_PrintUnformatted(value);
    cJSON_Delete(value);
    return *result ? 0 : -1;
}

int hamn_control_access(const char *profile, const char *path, char **result)
{
    log_clear_error();
    if (!result)
        return 2;
    *result = NULL;
    struct workspace directory;
    if ((profile && (path || !profile_name_valid(profile))) ||
        (path && workspace_identify(path, &directory) != 0))
        return 2;
    if (profile && is_service(profile)) {
        log_set_error("profile %s is a service, and a service VM has no Docker",
                      profile);
        return 2;
    }
    struct access_filter filter = { profile, path ? directory.path : NULL };
    cJSON *rows = profiles_snapshot(&filter);
    if (!rows)
        return -1;
    *result = cJSON_PrintUnformatted(rows);
    cJSON_Delete(rows);
    return *result ? 0 : -1;
}

int hamn_control_is_service(const char *profile)
{
    return profile && is_service(profile);
}

int hamn_control_logs(const char *profile, unsigned lines, char **result)
{
    if (!result)
        return 2;
    *result = NULL;
    if (!profile_name_valid(profile) || lines < 1 ||
        lines > SERVICE_LOG_LINES_MAX) {
        log_set_error("vm logs needs a profile and 1 to %d lines",
                      SERVICE_LOG_LINES_MAX);
        return 2;
    }
    struct profile located;
    enum profile_kind kind;
    char reason[PROFILE_REASON_CAP];
    int service = is_service(profile);
    if (!service && profile_kind_read(profile, &kind, reason) != 0) {
        /* The sentence that every other command has for it. */
        char failure[PROFILE_FAILURE_CAP];
        if (profile_read_existing_explained(&located, profile, failure) == 0)
            snprintf(failure, sizeof(failure), PROFILE_UNREADABLE_FORMAT,
                     profile, reason);
        log_set_error("%s", failure);
        return 1;
    }
    if (!service) {
        log_set_error("profile %s is a Docker VM; vm logs shows what a service "
                      "printed, and vm diagnostics collects the logs of a "
                      "Docker VM", profile);
        return 2;
    }
    memset(&located, 0, sizeof(located));
    snprintf(located.name, sizeof(located.name), "%s", profile);
    cJSON *value = NULL;
    if (profile_locate(&located) == 0) {
        struct service_definition definition;
        char why[SERVICE_REASON_CAP];
        int readable =
            service_definition_read(profile, &definition, NULL, why) == 0;
        if (readable)
            value = service_log_tail(located.dir, lines, &definition.secrets);
        int error = errno;
        service_definition_free(&definition);
        if (!readable) {
            log_set_error("cannot tell what is a secret in %s/"
                          SERVICE_LOG_DIRECTORY ", which is therefore not "
                          "shown: %s", located.dir, why);
            return 1;
        }
        errno = error;
    }
    if (value && cJSON_AddStringToObject(value, "profile", profile))
        *result = cJSON_PrintUnformatted(value);
    int error = value && !*result ? ENOMEM : errno;
    cJSON_Delete(value);
    if (*result)
        return 0;
    log_set_error("cannot read the log of service %s: %s", profile,
                  strerror(error));
    return 1;
}

int hamn_control_schema(char **result)
{
    if (!result)
        return 2;
    cJSON *value = service_schema();
    *result = value ? cJSON_PrintUnformatted(value) : NULL;
    cJSON_Delete(value);
    if (*result)
        return 0;
    log_set_error("%s", strerror(ENOMEM));
    return 1;
}

void hamn_control_free(char *result)
{
    cJSON_free(result);
}

#ifndef HAMN_VERSION
#error "the build must define HAMN_VERSION"
#endif

const char *hamn_version(void)
{
    return HAMN_VERSION;
}

int hamn_control_configure(const char *name, unsigned cpus,
                           unsigned memory_gib, unsigned disk_gib, int create,
                           int rosetta)
{
    if (!profile_name_valid(name) || memory_gib > UINT_MAX / 1024U ||
        rosetta < -1 || rosetta > 1)
        return 2;
    if (rosetta == 1) {
        logerr("Rosetta support was removed; --rosetta accepts only false");
        return 2;
    }
    struct vm_lifecycle_lock lifecycle;
    if (vm_lifecycle_lock_acquire(name, &lifecycle) != 0)
        return 1;
    struct profile profile;
    int rc = 1, mutation = -1;
    if (create) {
        char root[PROFILE_PATH_CAP], path[PROFILE_PATH_CAP];
        struct stat existing;
        if (!hamn_home(root, sizeof(root))) goto out;
        int length = snprintf(path, sizeof(path), "%s/%s", root, name);
        if (length < 0 || length >= (int)sizeof(path)) goto out;
        if (lstat(path, &existing) == 0) {
            logerr("profile already exists: %s", name);
            rc = 4;
            goto out;
        }
        if (errno != ENOENT) goto out;
    }
    char failure[PROFILE_FAILURE_CAP];
    if ((create ? profile_load_explained(&profile, name, failure) :
         profile_read_existing_explained(&profile, name, failure)) != 0) {
        logerr("%s", failure);
        goto out;
    }
    if (profile.rosetta && rosetta != 0) {
        logerr(PROFILE_ROSETTA_REMOVED_FORMAT, name, name);
        goto out;
    }
    mutation = profile_mutation_lock(&profile);
    if (mutation < 0)
        goto out;
    if (vm_process_probe(&profile, NULL) != VM_PROCESS_STALE) {
        logerr("VM must be stopped before changing settings");
        goto out;
    }
    if (!create && disk_gib && disk_gib < profile.disk_gib) {
        logerr("disk size cannot shrink (current: %u GiB)", profile.disk_gib);
        goto out;
    }
    if (cpus) profile.cpus = cpus;
    if (memory_gib) profile.mem_mib = memory_gib * 1024U;
    if (disk_gib) profile.disk_gib = disk_gib;
    if (rosetta >= 0) profile.rosetta = rosetta;
    if (profile_save(&profile) != 0) {
        logerr("cannot save settings: %s", strerror(errno));
        goto out;
    }
    rc = 0;
out:
    if (mutation >= 0)
        profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    return rc;
}
