#include "service/control.h"

#include <dirent.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>

#include "core/control.h"
#include "core/log.h"
#include "core/mutation_lock.h"
#include "core/operation.h"
#include "core/purge.h"
#include "service/bootkit.h"
#include "service/definition.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/prepare.h"
#include "service/record.h"
#include "service/run_steps.h"
#include "util/fs.h"
#include "util/proc.h"

/* A test that includes this file chooses shorter ones. */
#ifndef LOCK_LOOK_MS
/* How long to wait for the lifecycle lock before the registration is ended
 * once more: a vm start that came between lets a wake take the lock. */
#define LOCK_LOOK_MS 1000
#define END_MS (3 * 60 * 1000)
#define VM_END_MS (10 * 1000)
#endif
#define ROOT_DISK_SEC 600

/* The return values of core/control.h. */
enum {
    OK = 0,
    FAILED = 1,
    CONFLICT = 4,
    UNCERTAIN = HAMN_CONTROL_STOP_UNCERTAIN,
    CANCELLED = 130,
};

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

/* The return value of a step that failed with logerr. */
static int failed(void)
{
    return proc_cancelled() ? CANCELLED : FAILED;
}

/* What the locks and the probe need of a service, also of one whose
 * definition cannot be read. -1 (logerr) without a directory for the name. */
static int service_locate(const char *name, struct profile *handle)
{
    memset(handle, 0, sizeof(*handle));
    handle->kind = PROFILE_KIND_SERVICE;
    snprintf(handle->name, sizeof(handle->name), "%s", name);
    if (profile_locate(handle) == 0)
        return 0;
    logerr("cannot locate profile %s: %s", name, strerror(errno));
    return -1;
}

/* For a name that the user gave: refused also when it is that of another
 * service in another case, whose users would not be found by it. */
static int service_handle(const char *name, struct profile *handle)
{
    char reason[SERVICE_REASON_CAP];
    if (service_locate(name, handle) != 0)
        return -1;
    if (service_name_spelled(name, handle->dir, reason) == 0)
        return 0;
    logerr("%s", reason);
    return -1;
}

static int is_directory(const char *path)
{
    struct stat status;
    return lstat(path, &status) == 0 && S_ISDIR(status.st_mode);
}

static int list_has(const struct service_list *names, const char *name)
{
    for (size_t i = 0; i < names->count; i++)
        if (strcmp(names->items[i], name) == 0)
            return 1;
    return 0;
}

static int list_add(struct service_list *names, const char *name)
{
    if (list_has(names, name))
        return 0;
    char **items = realloc(names->items, (names->count + 1) * sizeof(*items));
    if (items)
        names->items = items;
    if (!items || !(items[names->count] = strdup(name))) {
        logerr("%s", strerror(ENOMEM));
        return -1;
    }
    names->count++;
    return 0;
}

int service_control_applies(const char *name)
{
    enum profile_kind kind;
    char reason[SERVICE_REASON_CAP];
    struct service_list names;
    struct profile handle = { 0 };
    int has_kind = profile_kind_read(name, &kind, reason) == 0;
    if ((has_kind && kind == PROFILE_KIND_SERVICE) ||
        service_kind_lost(name, reason))
        return 1;
    if (has_kind)
        return 0;
    snprintf(handle.name, sizeof(handle.name), "%s", name);
    if (profile_locate(&handle) != 0 || !is_directory(handle.dir))
        return 0;
    int known = service_registered_read(&names, reason) == 1 &&
        list_has(&names, name);
    service_list_free(&names);
    return known;
}

/* ---- The end of a registration and its VM ---- */

/* Whoever copies or replaces a disk after a stop must not meet the process of
 * macOS that still writes to it. The disks of a definition that cannot be read
 * are only ever deleted. */
static int disks_free(const struct profile *handle,
                      char reason[SERVICE_REASON_CAP])
{
    struct service_definition definition;
    int rc = 0;
    if (service_definition_read(handle->name, &definition, NULL, reason) == 0) {
        const char *disks[] = { definition.root_disk, SERVICE_DATA_DISK };
        for (size_t i = 0; rc == 0 && i < 2; i++) {
            char path[PROFILE_PATH_CAP + 256];
            if (!disks[i])
                continue;
            snprintf(path, sizeof(path), "%s/%s", handle->dir, disks[i]);
            rc = service_disk_wait_free(path, VM_END_MS, reason);
            if (rc != 0 && errno == ENOENT)
                rc = 0;
        }
    }
    service_definition_free(&definition);
    return rc;
}

/* Until launchd does not know the service and no process has a VM of it. On 0
 * lock is held; otherwise the return value of the command, with logerr. */
static int end(const struct profile *handle, struct vm_lifecycle_lock *lock)
{
    struct service_job job;
    char reason[SERVICE_REASON_CAP];
    uint64_t deadline_ms = awake_ms() + END_MS;
    lock->fd = -1;
    if (service_job_init(&job, handle->name) != 0)
        return failed();
    for (;;) {
        if (service_job_unregister(&job) != 0)
            return failed();
        if (vm_lifecycle_lock_acquire_within(handle->name, lock,
                &(struct vm_wait){ .timeout_ms = LOCK_LOOK_MS }) == 0)
            break;
        if (errno == ETIMEDOUT && awake_ms() < deadline_ms)
            continue;
        logerr("cannot lock the %s profile lifecycle: %s", handle->name,
               strerror(errno));
        return failed();
    }
    if (service_job_unregister(&job) != 0)
        goto fail;
    if (!is_directory(handle->dir)) {
        logerr("profile %s does not exist", handle->name);
        goto fail;
    }
    if (service_start_request_clear(handle->dir) != 0) {
        logerr("cannot remove the start request of service %s: %s",
               handle->name, strerror(errno));
        goto fail;
    }
    if (vm_process_wait_gone(handle,
            &(struct vm_wait){ .timeout_ms = VM_END_MS }) != 0) {
        logerr("service %s is not registered any more, but its VM process is "
               "not known to have ended: %s", handle->name, strerror(errno));
        goto fail;
    }
    if (disks_free(handle, reason) != 0) {
        logerr("service %s is not registered any more, but its VM is not known "
               "to have ended: %s", handle->name, reason);
        goto fail;
    }
    if (vm_cleanup_stale_service(handle) != 0)
        goto fail;
    if (service_registered_remove(handle->name, reason) != 0)
        logmsg(SERVICE_LIST_FORMAT, reason);
    return OK;
fail:
    vm_lifecycle_lock_release(lock);
    lock->fd = -1;
    return failed();
}

/* After end: the mutation lock too, or none of both. */
static int lock_mutation(const struct profile *handle,
                         struct vm_lifecycle_lock *lifecycle, int *mutation)
{
    *mutation = profile_mutation_lock(handle);
    if (*mutation >= 0)
        return OK;
    logerr("another %s profile mutation is running", handle->name);
    vm_lifecycle_lock_release(lifecycle);
    return FAILED;
}

static int end_and_lock(const struct profile *handle,
                        struct vm_lifecycle_lock *lifecycle, int *mutation)
{
    int rc = end(handle, lifecycle);
    return rc == OK ? lock_mutation(handle, lifecycle, mutation) : rc;
}

int service_control_end(const char *name, struct vm_lifecycle_lock *lifecycle,
                        int *mutation)
{
    struct profile handle;
    return service_handle(name, &handle) != 0 ? FAILED :
        end_and_lock(&handle, lifecycle, mutation);
}

static int register_lock(struct service_registration_lock *lock)
{
    if (service_registration_lock_acquire(lock) == 0)
        return OK;
    int cancelled = errno == ECANCELED;
    logerr("cannot lock the registration of services: %s", strerror(errno));
    return cancelled ? CANCELLED : FAILED;
}

/* The names of the services that connect to name, joined, in text; 0 for
 * none, or -1 with the reason in text. */
static int users_text(const char *name, char *text, size_t cap)
{
    struct service_set set;
    struct service_list users = { 0 };
    char reason[SERVICE_REASON_CAP];
    int rc = service_set_read(&set, reason);
    if (rc == 0)
        rc = service_set_users(&set, name, &users, reason);
    int used = snprintf(text, cap, "%s", rc == 0 ? "" : reason);
    for (size_t i = 0; rc == 0 && i < users.count && (size_t)used < cap; i++)
        used += snprintf(text + used, cap - (size_t)used, "%s%s", i ? ", " : "",
                         users.items[i]);
    int count = rc == 0 ? (int)users.count : -1;
    service_list_free(&users);
    service_set_free(&set);
    return count;
}

/* ---- vm stop ---- */

int service_control_stop(const char *name)
{
    struct profile handle;
    struct vm_lifecycle_lock lifecycle;
    int mutation;
    char users[1024];
    if (service_handle(name, &handle) != 0)
        return FAILED;
    /* The stop goes on without it: only a replacement at the same time can
     * then start the version before once more, until this ends that too. */
    int stop = is_directory(handle.dir) ? service_stop_begin(handle.dir) : -1;
    if (stop < 0 && is_directory(handle.dir))
        logmsg("warning: cannot note that service %s is being stopped: %s",
               name, strerror(errno));
    int rc = end_and_lock(&handle, &lifecycle, &mutation);
    if (rc != OK) {
        service_stop_end(stop);
        return rc;
    }
    /* The record settles an earlier start that was cut off. */
    rc = operation_begin(&handle, "vm stop") == 0 ? OK : FAILED;
    operation_reached("stopped");
    rc = operation_finish(rc, 1);
    if (rc != OK)
        logerr("service %s is stopped, but its operation record was not "
               "written", name);
    service_stop_end(stop);
    profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    if (rc != OK)
        return FAILED;
    logmsg("service %s is stopped; connections to it are refused until the "
           "next vm start", name);
    if (users_text(name, users, sizeof(users)) > 0)
        logmsg("these services connect to it: %s", users);
    return OK;
}

/* An operation of this process is no wish of the user. */
static int is_own(const cJSON *operation)
{
    static const char *const members[] = { "pid", "startSec", "startUsec" };
    struct service_process self;
    if (service_process_self(&self) != 0)
        return 0;
    const double values[] = { (double)self.pid, (double)self.start_sec,
                              (double)self.start_usec };
    for (size_t i = 0; i < 3; i++) {
        const cJSON *member =
            cJSON_GetObjectItemCaseSensitive(operation, members[i]);
        if (!cJSON_IsNumber(member) || member->valuedouble != values[i])
            return 0;
    }
    return 1;
}

/* The wish, and the operationId, "" without a record that can be read.
 * *starting: a vm start of the user is under way, which is no wish yet. */
static enum service_wish wish_of(const struct profile *handle, char id[33],
                                 int *starting)
{
    cJSON *operation = operation_snapshot(handle);
    const char *members[4] = { "operationId", "operation", "status", "phase" };
    const char *texts[4];
    for (size_t i = 0; i < 4; i++) {
        texts[i] = cJSON_GetStringValue(
            cJSON_GetObjectItemCaseSensitive(operation, members[i]));
        if (!texts[i])
            texts[i] = "";
    }
    int own = is_own(operation);
    enum service_wish wish = SERVICE_WISH_NONE;
    *starting = !own && strcmp(texts[1], "vm start") == 0 &&
        strcmp(texts[2], "running") == 0;
    if (!own && (strcmp(texts[1], "vm stop") == 0 ||
                 strcmp(texts[1], "vm reset") == 0))
        wish = SERVICE_WISH_STOPPED;
    else if (!own && strcmp(texts[1], "vm start") == 0 &&
             strcmp(texts[2], "completed") == 0)
        wish = strcmp(texts[3], SERVICE_PHASE_REGISTERED) == 0 ?
            SERVICE_WISH_OPEN : SERVICE_WISH_AWAKE;
    snprintf(id, 33, "%s", texts[0]);
    cJSON_Delete(operation);
    return wish;
}

enum service_wish service_control_wish(const struct profile *handle)
{
    char id[33];
    int starting;
    return wish_of(handle, id, &starting);
}

void service_wishes_begin(const struct profile *handle,
                          struct service_wishes *wishes)
{
    int starting;
    (void)wish_of(handle, wishes->seen, &starting);
    /* Its end comes with the same operationId, and the state that is read next
     * need not show it. A stop or a reset is recorded once the service is
     * down, which that state shows. */
    if (starting)
        wishes->seen[0] = '\0';
    wishes->last = SERVICE_WISH_NONE;
}

void service_wishes_read(const struct profile *handle,
                         struct service_wishes *wishes)
{
    char id[33];
    int starting;
    /* First: when it has just ended, its record is there. */
    int stopping = service_stop_under_way(handle->dir);
    enum service_wish wish = wish_of(handle, id, &starting);
    if (wish != SERVICE_WISH_NONE && strcmp(id, wishes->seen) != 0)
        wishes->last = wish;
    /* It ends whatever a vm start has recorded until now. */
    if (stopping)
        wishes->last = SERVICE_WISH_STOPPED;
    memcpy(wishes->seen, id, sizeof(id));
    if (starting)
        wishes->seen[0] = '\0';
}

/* ---- vm delete ---- */

/* Refuses while another service connects to name. damaged: its definition
 * cannot be read, so that it serves nobody. Two of them must not keep each
 * other from being purged. */
static int deletable(const char *name, int damaged)
{
    char users[SERVICE_REASON_CAP];
    int count = users_text(name, users, sizeof(users));
    if (count == 0)
        return OK;
    if (count < 0 && damaged) {
        logmsg("warning: cannot tell whether another service connects to %s: "
               "%s", name, users);
        return OK;
    }
    if (count < 0)
        logerr("cannot tell whether another service connects to %s: %s", name,
               users);
    else
        logerr("service %s cannot be deleted: these services connect to it: "
               "%s; delete them, or take it out of their connects, first",
               name, users);
    return count < 0 ? FAILED : CONFLICT;
}

/* Under all locks, with the service stopped. The mark comes first: from then
 * on nothing starts a service whose disk is about to go. */
static int mark_deleted(const struct profile *handle,
                        const struct service_definition *definition)
{
    char path[PROFILE_PATH_CAP + 256];
    snprintf(path, sizeof(path), "%s/deleted", handle->dir);
    if (fs_write_file_atomic(path, "soft-deleted\n", 13, 0600) != 0) {
        logerr("cannot mark service %s as deleted: %s", handle->name,
               strerror(errno));
        return FAILED;
    }
    if (service_replacement_finish(handle->dir) != 0) {
        logerr("cannot remove the replacement record of service %s: %s; run vm "
               "delete again", handle->name, strerror(errno));
        return FAILED;
    }
    /* Not left to the sweep, which does nothing while a profile cannot be
     * read. */
    snprintf(path, sizeof(path), "%s/%s", handle->dir, definition->root_disk);
    if (fs_unlink_if_exists(path) != 0) {
        logerr("cannot remove the root disk %s: %s; run vm delete again", path,
               strerror(errno));
        return FAILED;
    }
    return OK;
}

int service_control_delete(const char *name)
{
    struct profile handle;
    struct service_definition definition;
    struct service_registration_lock registration;
    struct vm_lifecycle_lock lifecycle;
    struct stat status;
    int mutation;
    char reason[SERVICE_REASON_CAP], data[PROFILE_PATH_CAP + 32];
    if (service_handle(name, &handle) != 0)
        return FAILED;
    int rc = register_lock(&registration);
    if (rc != OK)
        return rc;
    /* Before the service is stopped. */
    if (service_definition_read(name, &definition, NULL, reason) != 0) {
        logerr(PROFILE_UNREADABLE_FORMAT "; vm delete --purge removes it with "
               "everything it has", name, reason);
        rc = FAILED;
    } else {
        rc = deletable(name, 0);
    }
    if (rc == OK)
        rc = end_and_lock(&handle, &lifecycle, &mutation);
    if (rc == OK) {
        rc = mark_deleted(&handle, &definition);
        profile_mutation_unlock(mutation);
        vm_lifecycle_lock_release(&lifecycle);
    }
    if (rc == OK)
        service_sweep_unused();
    service_registration_lock_release(&registration);
    service_definition_free(&definition);
    if (rc != OK)
        return rc;
    snprintf(data, sizeof(data), "%s/" SERVICE_DATA_DISK, handle.dir);
    if (lstat(data, &status) == 0)
        logmsg("deleted service %s; its data disk is kept in %s, for a vm "
               "apply of the same name; vm delete --purge removes it", name,
               data);
    else
        logmsg("deleted service %s", name);
    return OK;
}

int service_control_purge(const char *name, int *absent)
{
    struct stat status;
    struct profile handle;
    struct service_definition definition;
    char reason[SERVICE_REASON_CAP];
    struct service_registration_lock registration;
    struct vm_lifecycle_lock lifecycle;
    int mutation;
    *absent = 0;
    if (service_handle(name, &handle) != 0)
        return FAILED;
    int rc = register_lock(&registration);
    if (rc != OK)
        return rc;
    if (lstat(handle.dir, &status) != 0 && errno == ENOENT) {
        *absent = 1;
        service_registration_lock_release(&registration);
        return OK;
    }
    if (!service_control_applies(name)) {
        logerr("profile %s is not a service any more; nothing was deleted",
               name);
        service_registration_lock_release(&registration);
        return FAILED;
    }
    rc = deletable(name, service_definition_read(name, &definition, NULL,
                                                 reason) != 0);
    service_definition_free(&definition);
    if (rc == OK) {
        rc = end(&handle, &lifecycle);
        /* Nothing was removed, but the service may be half way down. */
        if (rc == FAILED)
            rc = UNCERTAIN;
        else if (rc == OK)
            rc = lock_mutation(&handle, &lifecycle, &mutation);
    }
    if (rc == OK) {
        rc = purge_retire(&handle) == PURGE_REMOVED ? OK : FAILED;
        profile_mutation_unlock(mutation);
        vm_lifecycle_lock_release(&lifecycle);
        service_sweep_unused();
    }
    service_registration_lock_release(&registration);
    if (rc == OK)
        logmsg("deleted service %s with its disks and its definition", name);
    return rc;
}

/* ---- vm reset ---- */

/* Whether the stored definition names disk, or that cannot be told. */
static int disk_is_stored(const char *name, const char *disk)
{
    struct service_definition stored;
    char reason[SERVICE_REASON_CAP];
    int named = service_definition_read(name, &stored, NULL, reason) != 0 ||
        strcmp(stored.root_disk, disk) == 0;
    service_definition_free(&stored);
    return named;
}

/* Puts the new root disk in the definition, once the service is stopped. */
static int replace_root_disk(const struct profile *handle,
                             struct service_definition *definition,
                             const char *disk)
{
    struct vm_lifecycle_lock lifecycle;
    int mutation;
    char reason[SERVICE_REASON_CAP], version[SERVICE_VERSION_CAP];
    int rc = end_and_lock(handle, &lifecycle, &mutation);
    if (rc != OK)
        return rc;
    /* A version can have answered while the disk was made, and that is noted
     * for the config.yaml that is about to be replaced. */
    (void)service_replacement_settle(handle->name, 1);
    char *name = strdup(disk);
    if (!name) {
        logerr("%s", strerror(ENOMEM));
        rc = FAILED;
    } else {
        free(definition->root_disk);
        definition->root_disk = name;
        rc = operation_begin(handle, "vm reset") == 0 ? OK : FAILED;
        if (rc != OK)
            logerr("cannot record the reset of service %s", handle->name);
    }
    if (rc == OK) {
        if (service_definition_save(definition, version, reason) != 0) {
            logerr("cannot save the definition of service %s: %s", handle->name,
                   reason);
            rc = FAILED;
        } else {
            operation_reached("root-disk-replaced");
        }
        if (operation_finish(rc, 1) != OK)
            rc = rc == OK ? FAILED : rc;
    }
    profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    return rc;
}

int service_control_reset(const char *name)
{
    struct profile handle;
    struct service_definition definition;
    struct service_registration_lock registration;
    char reason[SERVICE_REASON_CAP], path[PROFILE_PATH_CAP + 64],
        disk[SERVICE_IMAGE_ROOT_NAME_CAP] = "";
    if (service_handle(name, &handle) != 0)
        return FAILED;
    int rc = register_lock(&registration);
    if (rc != OK)
        return rc;
    service_settle(name, 1);
    snprintf(path, sizeof(path), "%s/deleted", handle.dir);
    struct stat status;
    if (service_definition_read(name, &definition, NULL, reason) != 0) {
        logerr(PROFILE_UNREADABLE_FORMAT, name, reason);
        rc = FAILED;
    } else if (lstat(path, &status) == 0) {
        logerr("service %s is deleted; vm apply with its definition brings it "
               "back with a new root disk", name);
        rc = FAILED;
    } else {
        /* Made while the service still runs, so that a missing or damaged
         * image is found before anything changes. */
        enum service_image_status made = service_image_root_disk(
            definition.image_id, definition.root_gib, handle.dir,
            service_image_deadline(ROOT_DISK_SEC), disk, reason,
            sizeof(reason));
        if (made != SERVICE_IMAGE_OK) {
            logerr("service %s was not changed: %s%s", name, reason,
                   made == SERVICE_IMAGE_MISSING ?
                   "; vm apply with its definition converts the image again" :
                   "");
            rc = made == SERVICE_IMAGE_CANCELLED ? CANCELLED : FAILED;
        }
    }
    if (rc == OK) {
        rc = replace_root_disk(&handle, &definition, disk);
        if (rc == OK) {
            service_sweep_unused();
        } else if (!disk_is_stored(name, disk)) {
            snprintf(path, sizeof(path), "%s/%s", handle.dir, disk);
            if (fs_unlink_if_exists(path) != 0)
                logmsg("cannot remove the unused root disk %s: %s", path,
                       strerror(errno));
        }
    }
    service_registration_lock_release(&registration);
    service_definition_free(&definition);
    if (rc == OK)
        logmsg("service %s has a new root disk from its image and is stopped; "
               "its data disk was not touched", name);
    return rc;
}

/* ---- Registrations of services that are gone ---- */

/* Every name that launchd may know, by what Hamn remembers. 0, or -1 with a
 * sentence in reason when not all of it could be read; names has the rest
 * then. */
static int known_names(struct service_list *names,
                       char reason[SERVICE_REASON_CAP])
{
    struct service_list login;
    char why[SERVICE_REASON_CAP];
    int rc = service_registered_read(names, why) < 0 ? -1 : 0;
    if (rc != 0)
        snprintf(reason, SERVICE_REASON_CAP, SERVICE_LIST_FORMAT, why);
    if (service_job_login_names(&login) != 0) {
        snprintf(reason, SERVICE_REASON_CAP,
                 "cannot look for services in ~/Library/LaunchAgents: %s",
                 strerror(errno));
        rc = -1;
    }
    for (size_t i = 0; i < login.count; i++)
        if (list_add(names, login.items[i]) != 0)
            rc = -1;
    service_list_free(&login);
    return rc;
}

/* Ends the registration of a name without a directory. */
static int unregister_name(const char *name)
{
    struct service_job job;
    char reason[SERVICE_REASON_CAP];
    if (service_job_init(&job, name) != 0)
        return -1;
    if (service_job_unregister(&job) != 0) {
        int saved = errno;
        /* Its file, which may have been all that named it, is gone by now. */
        proc_cleanup_begin();
        if (service_registered_add(name, reason) != 0)
            logmsg("service %s may still be registered with launchd as %s: %s",
                   name, job.label, reason);
        proc_cleanup_end();
        errno = saved;
        return -1;
    }
    if (service_registered_remove(name, reason) != 0)
        logmsg(SERVICE_LIST_FORMAT, reason);
    return 0;
}

/* Adds the services among the folders of ~/.hamn, by the rule that the commands
 * use, so that none is taken for a Docker VM by one and missed by the other. */
static int add_folders(struct service_list *names)
{
    char root[PROFILE_PATH_CAP];
    DIR *directory = hamn_home(root, sizeof(root)) ? opendir(root) : NULL;
    if (!directory && errno == ENOENT)
        return 0;
    int rc = 0;
    while (directory && rc == 0) {
        errno = 0;
        struct dirent *entry = readdir(directory);
        if (!entry)
            break;
        if (profile_name_valid(entry->d_name) &&
            service_control_applies(entry->d_name))
            rc = list_add(names, entry->d_name);
    }
    if (rc == 0 && errno) {
        logerr("cannot look for services in ~/.hamn: %s", strerror(errno));
        rc = -1;
    }
    if (directory)
        closedir(directory);
    return rc;
}

/* Every service of this HOME. 0, or -1 (logerr) when one may be missing. */
static int all_names(struct service_list *names)
{
    char reason[SERVICE_REASON_CAP];
    if (known_names(names, reason) == 0)
        return add_folders(names);
    logerr("%s", reason);
    return -1;
}

int service_control_count(void)
{
    struct service_list names;
    int count = all_names(&names) == 0 ? (int)names.count : -1;
    service_list_free(&names);
    return count;
}

/* Whether the folder that name leads to is that of a service in another case,
 * which has the same lock and comes under its own name. */
static int is_other_spelling(const char *name)
{
    struct profile handle;
    char reason[SERVICE_REASON_CAP];
    return service_locate(name, &handle) == 0 &&
        service_name_spelled(name, handle.dir, reason) != 0 && errno == EEXIST;
}

int service_control_end_all(struct service_list *ended)
{
    struct service_registration_lock registration;
    struct service_list names = { 0 };
    char root[PROFILE_PATH_CAP];
    memset(ended, 0, sizeof(*ended));
    /* The first lock of ~/.hamn would create it. */
    int rc = hamn_home(root, sizeof(root)) && is_directory(root) ?
        register_lock(&registration) : OK;
    if (rc == OK && all_names(&names) != 0)
        rc = FAILED;
    for (size_t i = 0; rc == OK && i < names.count; i++) {
        const char *name = names.items[i];
        struct profile handle;
        struct vm_lifecycle_lock lock;
        if (!service_control_applies(name) || is_other_spelling(name)) {
            if (unregister_name(name) != 0)
                rc = failed();
            continue;
        }
        rc = service_locate(name, &handle) == 0 ? end(&handle, &lock) : FAILED;
        if (rc == OK && list_add(ended, name) != 0)
            rc = FAILED;
    }
    service_list_free(&names);
    return rc;
}

/* Whether a registration of name serves nothing: 1 or 0, 0 also when that
 * cannot be told. */
static int is_orphan(const char *name)
{
    struct profile handle = { 0 };
    enum profile_kind kind;
    char reason[SERVICE_REASON_CAP], marker[PROFILE_PATH_CAP + 16];
    struct stat status;
    if (profile_kind_read(name, &kind, reason) != 0)
        return errno == ENOENT;
    if (kind != PROFILE_KIND_SERVICE)
        return !service_control_applies(name);
    snprintf(handle.name, sizeof(handle.name), "%s", name);
    if (profile_locate(&handle) != 0)
        return 0;
    snprintf(marker, sizeof(marker), "%s/deleted", handle.dir);
    return lstat(marker, &status) == 0;
}

/* Whether a wake may be in progress: any lifecycle lock of a service held. */
static int a_service_wakes(void *context)
{
    (void)context;
    struct service_set set;
    char reason[SERVICE_REASON_CAP];
    int wakes = service_set_read(&set, reason) != 0;
    for (size_t i = 0; !wakes && i < set.count; i++) {
        struct vm_lifecycle_lock lock;
        if (set.entries[i].state == SERVICE_ENTRY_DOCKER)
            continue;
        wakes = vm_lifecycle_lock_try(set.entries[i].name, &lock) != 0;
        if (!wakes)
            vm_lifecycle_lock_release(&lock);
    }
    service_set_free(&set);
    return wakes;
}

void service_control_sweep(void)
{
    char recorded[2048], reason[SERVICE_REASON_CAP];
    struct service_list names;
    snprintf(recorded, sizeof(recorded), "%s", log_last_error());
    /* What cannot be read is for vm start and system uninstall to report. */
    (void)known_names(&names, reason);
    for (size_t i = 0; i < names.count; i++) {
        struct vm_lifecycle_lock lock;
        const char *name = names.items[i];
        if (!is_orphan(name) || vm_lifecycle_lock_try(name, &lock) != 0)
            continue;
        if (is_orphan(name)) {
            if (unregister_name(name) == 0)
                logmsg("ended the registration of service %s, which does not "
                       "exist any more", name);
            else
                logmsg("cannot end the registration of service %s, which does "
                       "not exist any more", name);
        }
        vm_lifecycle_lock_release(&lock);
    }
    service_list_free(&names);
    service_bootkit_sweep(a_service_wakes, NULL);
    if (recorded[0])
        log_set_error("%s", recorded);
    else
        log_clear_error();
}
