#include "core/apply.h"
#include "core/control.h"
#include "core/control_locked.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/mutation_lock.h"
#include "core/profile.h"
#include "service/definition.h"
#include "service/launchd.h"
#include "service/prepare.h"
#include "service/replace.h"
#include "util/proc.h"

/* Declarative profile configuration: `vm apply` makes config.yaml equal to a
 * profile definition file. The definition is the whole desired configuration;
 * this module decides what that takes (create, configure or nothing) and
 * writes it under the same locks as every other profile mutation. It never
 * starts, stops or signals a VM. */

/* The return values of hamn_control_apply; core/control.h states the
 * contract of each. */
enum {
    APPLY_OK = 0,
    APPLY_FAILED = 1,
    APPLY_INVALID = 2,
    APPLY_CONFLICT = 4,
    APPLY_UNCONFIRMED = 5,
    APPLY_CANCELLED = 130,
};

enum apply_action {
    ACTION_NONE,
    ACTION_CREATE,
    ACTION_CONFIGURE,
};

struct apply_plan {
    enum apply_action action;
    unsigned changes; /* profile_diff() of stored and desired; 0 unless configure */
};

/* Reads the regular file at path into text, which holds capacity bytes, and
 * NUL-terminates it. A file of capacity bytes or more is refused. Returns 0,
 * or -1 after logging why. */
static int definition_read(const char *path, char *text, size_t capacity,
                           size_t *length)
{
    /* O_NONBLOCK: opening a FIFO must not wait for a writer. */
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0) {
        logerr("cannot read the profile definition %s: %s", path,
               strerror(errno));
        return -1;
    }
    struct stat status;
    if (fstat(fd, &status) != 0 || !S_ISREG(status.st_mode)) {
        logerr("the profile definition %s is not a regular file", path);
        close(fd);
        return -1;
    }
    size_t used = 0;
    while (used < capacity) {
        ssize_t count = read(fd, text + used, capacity - used);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0) {
            logerr("cannot read the profile definition %s: %s", path,
                   strerror(errno));
            close(fd);
            return -1;
        }
        if (count == 0)
            break;
        used += (size_t)count;
    }
    close(fd);
    if (used == capacity) {
        logerr("the profile definition %s is larger than %d bytes", path,
               PROFILE_DEFINITION_CAP);
        return -1;
    }
    text[used] = '\0';
    *length = used;
    return 0;
}

#define CONFIG_FILE "config.yaml"
#define CONFIG_TEMPORARY_PREFIX CONFIG_FILE ".tmp."

static int has_prefix(const char *name, const char *prefix)
{
    return strncmp(name, prefix, strlen(prefix)) == 0;
}

/* What Hamn itself can leave in a profile directory before the profile has
 * a config.yaml. A configuration write that was interrupted leaves its
 * temporary file. A first `vm start` writes its operation record, and then
 * the state file and the port forwarding locks of its stale-state cleanup,
 * before it saves the configuration, and can be refused or interrupted at
 * any point of that. None of these is a disk, an archive, or the pid,
 * identity, spawn guard or control socket of a VM. */
static int precedes_configuration(const char *name)
{
    return has_prefix(name, CONFIG_TEMPORARY_PREFIX) ||
           strcmp(name, "operation.json") == 0 ||
           has_prefix(name, "operation.json.tmp.") ||
           strcmp(name, "state.json") == 0 ||
           has_prefix(name, "state.json.tmp.") ||
           strcmp(name, "port-forward-operations.lock") == 0 ||
           strcmp(name, "port-forwards.lock") == 0;
}

/* What an interrupted first apply of a service leaves on top of that: what
 * its prepare function made (core/apply.h), and records. The data disk in it
 * holds nothing yet, or what a service of this name had. */
static int precedes_service(const char *name)
{
    return service_file_name(name) || strcmp(name, "logs") == 0;
}

/* What a profile directory holds, for one in which config.yaml could not be
 * opened a moment ago. */
enum directory_content {
    DIRECTORY_UNREADABLE = -1,
    DIRECTORY_FOREIGN,     /* an entry that precedes no configuration */
    DIRECTORY_AWAITS,      /* nothing but what precedes a configuration */
    DIRECTORY_CONFIGURED,  /* config.yaml: it was written meanwhile */
};

/* With remove_temporaries, which requires the lifecycle lock that every
 * configuration write holds, the temporary files met are unlinked: nothing
 * else would ever remove them. errno is set for DIRECTORY_UNREADABLE. */
static enum directory_content directory_scan(const char *path,
                                             enum profile_kind kind,
                                             int remove_temporaries)
{
    DIR *directory = opendir(path);
    if (!directory)
        return DIRECTORY_UNREADABLE;
    enum directory_content content = DIRECTORY_AWAITS;
    for (;;) {
        errno = 0;
        struct dirent *entry = readdir(directory);
        if (!entry) {
            if (errno)
                content = DIRECTORY_UNREADABLE;
            break;
        }
        if (strcmp(entry->d_name, ".") == 0 ||
            strcmp(entry->d_name, "..") == 0)
            continue;
        if (strcmp(entry->d_name, CONFIG_FILE) == 0) {
            content = DIRECTORY_CONFIGURED;
            break;
        }
        if (!precedes_configuration(entry->d_name) &&
            !(kind == PROFILE_KIND_SERVICE &&
              precedes_service(entry->d_name))) {
            content = DIRECTORY_FOREIGN;
            break;
        }
        if (remove_temporaries &&
            has_prefix(entry->d_name, CONFIG_TEMPORARY_PREFIX) &&
            unlinkat(dirfd(directory), entry->d_name, 0) != 0 &&
            errno != ENOENT) {
            content = DIRECTORY_UNREADABLE;
            break;
        }
    }
    int saved = errno;
    closedir(directory);
    errno = saved;
    return content;
}

/* "cpus, mounts" for the settings of a profile_diff() result. */
static const char *changes_text(unsigned changes, char *text, size_t capacity)
{
    size_t used = 0;
    text[0] = '\0';
    for (int setting = 0; setting < PROFILE_SETTING_COUNT; setting++) {
        if (!(changes & 1u << setting))
            continue;
        int written = snprintf(text + used, capacity - used, "%s%s",
                               used ? ", " : "", profile_setting_key(setting));
        if (written < 0 || (size_t)written >= capacity - used)
            break;
        used += (size_t)written;
    }
    return text;
}

/* A directory that holds something other than what precedes a
 * configuration: a leftover disk, the archives of `vm diagnostics`. */
static int refuse_foreign_directory(const char *dir, const char *name)
{
    logerr("%s holds files but no config.yaml; it is not adopted as "
           "profile %s", dir, name);
    return APPLY_CONFLICT;
}

/* A profile never changes its kind: its disks mean something else then. */
static int refuse_service(const char *name)
{
    logerr("profile %s is a service, also when it was deleted; use another "
           "name for a Docker VM, or remove it with its data by "
           "vm delete --profile %s --purge", name, name);
    return APPLY_CONFLICT;
}

/* How often an evaluation starts over because the profile was created or
 * removed while it looked. */
#define EVALUATE_ATTEMPTS 3

/* What it takes to give the stored profile the settings of desired. Reads
 * only, and takes no lock itself. Returns APPLY_OK with *plan filled, and
 * *current filled unless the plan is to create; otherwise the return value
 * of the apply, after logging why.
 *
 * settled says that the answer is the caller's last word: it holds the
 * lifecycle lock, under which no other call creates or removes the profile,
 * or it is a dry run, which takes no lock at all. Without it, a directory
 * that is no profile is not refused but planned as a creation, and the
 * caller decides again under the lock: at this moment another call can be
 * in the middle of creating the profile there. */
static int apply_evaluate(const struct profile *desired,
                          struct profile *current, struct apply_plan *plan,
                          int settled)
{
    for (int attempt = 1;; attempt++) {
        plan->action = ACTION_NONE;
        plan->changes = 0;
        struct stat status;
        if (lstat(desired->dir, &status) != 0) {
            if (errno != ENOENT) {
                logerr("cannot inspect profile %s: %s", desired->name,
                       strerror(errno));
                return APPLY_FAILED;
            }
            plan->action = ACTION_CREATE;
            return APPLY_OK;
        }
        /* Only `vm start` brings a deleted profile back: its disk and
         * Docker data come back with it, and a configuration write must
         * not do that. */
        char marker[PROFILE_PATH_CAP];
        if (!profile_path(desired, "deleted", marker, sizeof(marker))) {
            logerr("the path of profile %s is too long", desired->name);
            return APPLY_FAILED;
        }
        if (lstat(marker, &status) == 0) {
            enum profile_kind kind;
            char ignored[PROFILE_REASON_CAP];
            if (profile_kind_read(desired->name, &kind, ignored) == 0 &&
                kind == PROFILE_KIND_SERVICE)
                return refuse_service(desired->name);
            logerr("profile %s is deleted; vm start --profile %s restores "
                   "it with its disk, or use another name", desired->name,
                   desired->name);
            return APPLY_CONFLICT;
        }
        if (errno != ENOENT) {
            logerr("cannot inspect profile %s: %s", desired->name,
                   strerror(errno));
            return APPLY_FAILED;
        }
        char reason[PROFILE_REASON_CAP];
        if (profile_read_existing_reason(current, desired->name,
                                         reason) == 0) {
            if (current->kind == PROFILE_KIND_SERVICE)
                return refuse_service(desired->name);
            if (desired->disk_gib < current->disk_gib) {
                logerr("disk size cannot shrink (current: %u GiB); set "
                       "spec.diskGiB to %u or more", current->disk_gib,
                       current->disk_gib);
                return APPLY_CONFLICT;
            }
            plan->changes = profile_diff(current, desired);
            plan->action = plan->changes ? ACTION_CONFIGURE : ACTION_NONE;
            return APPLY_OK;
        }
        if (errno != ENOENT) {
            logerr(PROFILE_UNREADABLE_FORMAT, desired->name, reason);
            return APPLY_FAILED;
        }
        /* A directory without config.yaml. One that holds nothing, or only
         * what an interrupted or refused creation leaves, has nothing to
         * adopt and becomes the profile. */
        switch (directory_scan(desired->dir, PROFILE_KIND_DOCKER, 0)) {
        case DIRECTORY_AWAITS:
            plan->action = ACTION_CREATE;
            return APPLY_OK;
        case DIRECTORY_CONFIGURED:
            /* Written between the read and the scan: read it. */
            if (attempt < EVALUATE_ATTEMPTS)
                continue;
            logerr("profile %s is being changed; nothing was written",
                   desired->name);
            return APPLY_FAILED;
        case DIRECTORY_UNREADABLE:
            /* Gone between the two: a creation that failed removed it. */
            if (errno == ENOENT && attempt < EVALUATE_ATTEMPTS)
                continue;
            logerr("cannot inspect profile %s: %s", desired->name,
                   strerror(errno));
            return APPLY_FAILED;
        case DIRECTORY_FOREIGN:
            break;
        }
        if (settled)
            return refuse_foreign_directory(desired->dir, desired->name);
        plan->action = ACTION_CREATE;
        return APPLY_OK;
    }
}

/* The value of a number or boolean setting. Other settings report only their
 * key: a hook command or the Docker daemon settings can hold a credential. */
static cJSON *setting_value(const struct profile *profile,
                            enum profile_setting setting)
{
    switch (setting) {
    case PROFILE_SETTING_CPUS:
        return cJSON_CreateNumber(profile->cpus);
    case PROFILE_SETTING_MEMORY_MIB:
        return cJSON_CreateNumber(profile->mem_mib);
    case PROFILE_SETTING_DISK_GIB:
        return cJSON_CreateNumber(profile->disk_gib);
    case PROFILE_SETTING_MOUNT_HOME:
        return cJSON_CreateBool(profile->mount_home);
    case PROFILE_SETTING_HOME_READ_ONLY:
        return cJSON_CreateBool(profile->home_read_only);
    case PROFILE_SETTING_MOUNT_INOTIFY:
        return cJSON_CreateBool(profile->mount_inotify);
    case PROFILE_SETTING_ROSETTA:
        return cJSON_CreateBool(profile->rosetta);
    case PROFILE_SETTING_NESTED_VIRTUALIZATION:
        return cJSON_CreateBool(profile->nested_virtualization);
    case PROFILE_SETTING_SSH_AGENT:
        return cJSON_CreateBool(profile->ssh_agent);
    default:
        return NULL;
    }
}

static int setting_has_value(enum profile_setting setting)
{
    return setting != PROFILE_SETTING_DOCKER_DAEMON_JSON &&
           setting != PROFILE_SETTING_MOUNTS &&
           setting != PROFILE_SETTING_PROVISION;
}

static cJSON *changes_json(const struct profile *desired,
                           const struct profile *current, unsigned changes)
{
    cJSON *list = cJSON_CreateArray();
    if (!list)
        return NULL;
    for (int setting = 0; setting < PROFILE_SETTING_COUNT; setting++) {
        if (!(changes & 1u << setting))
            continue;
        cJSON *change = cJSON_CreateObject();
        if (!change || !cJSON_AddItemToArray(list, change)) {
            cJSON_Delete(change);
            goto fail;
        }
        if (!cJSON_AddStringToObject(change, "key",
                                     profile_setting_key(setting)))
            goto fail;
        if (!setting_has_value(setting))
            continue;
        cJSON *from = setting_value(current, setting);
        if (!from || !cJSON_AddItemToObject(change, "from", from)) {
            cJSON_Delete(from);
            goto fail;
        }
        cJSON *to = setting_value(desired, setting);
        if (!to || !cJSON_AddItemToObject(change, "to", to)) {
            cJSON_Delete(to);
            goto fail;
        }
    }
    return list;
fail:
    cJSON_Delete(list);
    return NULL;
}

/* Stores the result of an apply in *result and logs one line for the
 * operation log. Returns APPLY_OK, or APPLY_FAILED without a result. */
static int apply_report(const struct profile *desired,
                        const struct profile *current,
                        const struct apply_plan *plan, int dry_run,
                        char **result)
{
    static const char *const actions[] = {
        [ACTION_NONE] = "none",
        [ACTION_CREATE] = "create",
        [ACTION_CONFIGURE] = "configure",
    };
    cJSON *value = cJSON_CreateObject();
    if (!value ||
        !cJSON_AddStringToObject(value, "profile", desired->name) ||
        !cJSON_AddStringToObject(value, "action", actions[plan->action]))
        goto fail;
    cJSON *changes = changes_json(desired, current, plan->changes);
    if (!changes || !cJSON_AddItemToObject(value, "changes", changes)) {
        cJSON_Delete(changes);
        goto fail;
    }
    if (!cJSON_AddBoolToObject(value, "dryRun", dry_run))
        goto fail;
    *result = cJSON_PrintUnformatted(value);
    if (!*result)
        goto fail;
    cJSON_Delete(value);
    char keys[256];
    switch (plan->action) {
    case ACTION_CREATE:
        logmsg("profile %s: %s", desired->name,
               dry_run ? "would be created" : "created");
        break;
    case ACTION_CONFIGURE:
        logmsg("profile %s: %s (%s)", desired->name,
               dry_run ? "would be configured" : "configured",
               changes_text(plan->changes, keys, sizeof(keys)));
        break;
    default:
        logmsg("profile %s: unchanged", desired->name);
    }
    return APPLY_OK;
fail:
    cJSON_Delete(value);
    logerr("cannot build the result of vm apply");
    return APPLY_FAILED;
}

/* Writes config.yaml. made_directory says that this call created the profile
 * directory. A failed write can have replaced the file already
 * (fs_write_file_atomic fails after its rename when the directory cannot be
 * synchronized), so the file is read back before the failure is classified. */
static int apply_save(const struct profile *desired, int made_directory)
{
    if (profile_save(desired) == 0)
        return APPLY_OK;
    int saved = errno;
    struct profile stored;
    char reason[PROFILE_REASON_CAP];
    if (profile_read_existing_reason(&stored, desired->name, reason) == 0) {
        if (profile_diff(&stored, desired) == 0) {
            logerr("the settings of profile %s were written but not "
                   "confirmed durable: %s; run vm apply again",
                   desired->name, strerror(saved));
            return APPLY_UNCONFIRMED;
        }
    } else if (errno != ENOENT) {
        logerr("cannot save settings: %s; the configuration of profile %s "
               "cannot be read back: %s", strerror(saved), desired->name,
               reason);
        return APPLY_UNCONFIRMED;
    }
    if (made_directory)
        (void)rmdir(desired->dir);
    logerr("cannot save settings: %s", strerror(saved));
    return APPLY_FAILED;
}

/* Creates the profile. The caller holds both locks and has found, under
 * them, no directory or one that awaits its configuration. No VM can belong
 * to such a profile: its pid, identity, spawn guard and control socket are
 * entries that the scan refuses. */
static int apply_create(const struct profile *desired)
{
    int made_directory = mkdir(desired->dir, 0700) == 0;
    if (made_directory)
        return apply_save(desired, 1);
    if (errno != EEXIST) {
        logerr("cannot create profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    /* The directory was there. This scan removes the temporary file of an
     * earlier, interrupted write. It also refuses what a writer that takes
     * no lock put there since the evaluation, such as `vm diagnostics`. */
    switch (directory_scan(desired->dir, PROFILE_KIND_DOCKER, 1)) {
    case DIRECTORY_AWAITS:
        return apply_save(desired, 0);
    case DIRECTORY_FOREIGN:
        return refuse_foreign_directory(desired->dir, desired->name);
    case DIRECTORY_CONFIGURED:
        logerr("profile %s is being changed; nothing was written",
               desired->name);
        return APPLY_FAILED;
    default:
        logerr("cannot inspect profile %s: %s", desired->name,
               strerror(errno));
        return APPLY_FAILED;
    }
}

static int apply_configure(const struct profile *desired,
                           const struct profile *current,
                           const struct apply_plan *plan)
{
    char keys[256];
    switch (vm_process_probe(current, NULL)) {
    case VM_PROCESS_STALE:
        return apply_save(desired, 0);
    case VM_PROCESS_VERIFIED:
        logerr("VM must be stopped before changing settings: %s",
               changes_text(plan->changes, keys, sizeof(keys)));
        return APPLY_CONFLICT;
    default:
        /* Not a state that stopping resolves: never report it as one. */
        logerr("cannot verify the VM process of profile %s; settings were "
               "not changed", desired->name);
        return APPLY_FAILED;
    }
}

int control_create_locked(const struct profile *desired)
{
    struct profile current;
    struct apply_plan plan;
    int rc = apply_evaluate(desired, &current, &plan, 1);
    if (rc != APPLY_OK)
        return rc;
    if (plan.action != ACTION_CREATE) {
        logerr("profile %s already exists", desired->name);
        return APPLY_CONFLICT;
    }
    int mutation = profile_mutation_lock(desired);
    if (mutation < 0) {
        logerr("another %s profile mutation is running", desired->name);
        return APPLY_FAILED;
    }
    rc = apply_create(desired);
    profile_mutation_unlock(mutation);
    if (rc == APPLY_OK)
        logmsg("profile %s: created", desired->name);
    return rc;
}

/* ---- Services ---- */

struct service_plan {
    enum apply_action action;
    int deleted;  /* the directory has the mark of a deleted profile */
    int stored;   /* current and version are set */
    struct service_definition current;
    char version[SERVICE_VERSION_CAP]; /* "" when nothing is stored */
    cJSON *changes;
};

static void service_plan_clear(struct service_plan *plan)
{
    service_definition_free(&plan->current);
    cJSON_Delete(plan->changes);
    memset(plan, 0, sizeof(*plan));
}

/* Gives each name of secretEnv its value: that of the environment, or else the
 * stored one. */
static int service_secrets(struct service_definition *desired,
                           const struct service_definition *current)
{
    struct service_definition earlier = { .secrets = desired->secrets };
    memset(&desired->secrets, 0, sizeof(desired->secrets));
    service_definition_free(&earlier);
    for (size_t index = 0; index < desired->secret_env.count; index++) {
        const char *name = desired->secret_env.items[index];
        const char *value = getenv(name);
        if (!value)
            value = service_map_get(&current->secrets, name);
        if (!value) {
            logerr("secretEnv: %s has no stored value; set it in the "
                   "environment of vm apply", name);
            return APPLY_INVALID;
        }
        if (service_map_set(&desired->secrets, name, value) != 0) {
            logerr("%s", strerror(ENOMEM));
            return APPLY_FAILED;
        }
    }
    return APPLY_OK;
}

/* Whether config.yaml can hold desired. What only a real apply knows gets a
 * stand-in, so that a dry run judges the same way. */
static int service_storable(const struct service_definition *desired)
{
    static char image[] = "sha256:"
        "0000000000000000000000000000000000000000000000000000000000000000";
    static char disk[] = SERVICE_ROOT_DISK_PREFIX
        "0000000000000000000000000000000000000000000000000000000000000000.img";
    struct service_definition whole = *desired; /* borrows every string */
    if (!whole.image_id)
        whole.image_id = image;
    whole.root_disk = disk;
    char *text, reason[SERVICE_REASON_CAP];
    size_t length;
    if (service_definition_text(&whole, &text, &length, reason) != 0) {
        int failed = errno == ENOMEM;
        logerr("%s%s", failed ? "" : "invalid service definition: ", reason);
        return failed ? APPLY_FAILED : APPLY_INVALID;
    }
    free(text);
    return APPLY_OK;
}

/* On a volume that ignores case, `Web` finds the directory of `web`. The two
 * would be one VM with two names. */
static int service_directory_spelling(const struct service_definition *desired)
{
    char path[PATH_MAX];
    int fd = open(desired->dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    int found = fd >= 0 && fcntl(fd, F_GETPATH, path) == 0;
    int error = errno;
    if (fd >= 0)
        close(fd);
    if (!found) {
        logerr("cannot inspect profile %s: %s", desired->name, strerror(error));
        return APPLY_FAILED;
    }
    const char *slash = strrchr(path, '/');
    if (slash && strcmp(slash + 1, desired->name) == 0)
        return APPLY_OK;
    logerr("profile %s has the directory of profile %s, whose name differs only "
           "in case", desired->name, slash ? slash + 1 : path);
    return APPLY_CONFLICT;
}

/* An existing data disk is never resized, even if the service did not use it
 * for a while; so the file itself is what counts. */
static int service_data_disk(const struct service_definition *desired)
{
    char path[PROFILE_PATH_CAP + sizeof("/" SERVICE_DATA_DISK)];
    struct stat status;
    if (!desired->data_mount_point)
        return APPLY_OK;
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, desired->dir);
    if (lstat(path, &status) != 0) {
        if (errno == ENOENT)
            return APPLY_OK;
        logerr("cannot inspect the data disk %s: %s", path, strerror(errno));
        return APPLY_FAILED;
    }
    if (!S_ISREG(status.st_mode)) {
        logerr("the data disk %s is not a regular file", path);
        return APPLY_FAILED;
    }
    if (status.st_size == (off_t)desired->data_gib * 1024 * 1024 * 1024)
        return APPLY_OK;
    logerr("the size of a data disk cannot change: %s has %lld bytes, and "
           "spec.data.sizeGiB is %u", path, (long long)status.st_size,
           desired->data_gib);
    return APPLY_CONFLICT;
}

/* Whether a data disk that prepare makes for desired is of no use to anything
 * when the change fails: there is none yet, and no service that can start
 * names it. Asked before prepare. */
static int service_data_disk_is_new(const struct service_definition *desired,
                                    const struct service_plan *plan)
{
    char path[PROFILE_PATH_CAP + sizeof("/" SERVICE_DATA_DISK)];
    struct stat status;
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, desired->dir);
    return desired->data_mount_point &&
           (!plan->stored || plan->deleted || !plan->current.data_mount_point) &&
           lstat(path, &status) != 0 && errno == ENOENT;
}

static void service_data_disk_remove(const struct service_definition *desired)
{
    char path[PROFILE_PATH_CAP + sizeof("/" SERVICE_DATA_DISK)];
    snprintf(path, sizeof(path), "%s/" SERVICE_DATA_DISK, desired->dir);
    /* Not logerr, which would replace the reason of the failure. */
    if (unlink(path) != 0 && errno != ENOENT)
        logmsg("cannot remove the unused data disk %s: %s", path,
               strerror(errno));
}

/* Reads what is stored for desired into plan. */
static int service_stored(const struct service_definition *desired,
                          struct service_plan *plan)
{
    struct stat status;
    if (lstat(desired->dir, &status) != 0) {
        if (errno == ENOENT)
            return APPLY_OK;
        logerr("cannot inspect profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    int rc = service_directory_spelling(desired);
    if (rc != APPLY_OK)
        return rc;
    char marker[PROFILE_PATH_CAP + sizeof("/deleted")];
    snprintf(marker, sizeof(marker), "%s/deleted", desired->dir);
    plan->deleted = lstat(marker, &status) == 0;
    if (!plan->deleted && errno != ENOENT) {
        logerr("cannot inspect profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    enum profile_kind kind;
    char reason[SERVICE_REASON_CAP] = "";
    if (profile_kind_read(desired->name, &kind, reason) == 0) {
        if (service_kind_lost(desired->name, reason)) {
            logerr(PROFILE_UNREADABLE_FORMAT, desired->name, reason);
            return APPLY_FAILED;
        }
        if (kind == PROFILE_KIND_DOCKER) {
            logerr("profile %s is a Docker VM, also when it was deleted; use "
                   "another name for the service", desired->name);
            return APPLY_CONFLICT;
        }
        if (service_definition_read(desired->name, &plan->current,
                                    plan->version, reason) == 0) {
            plan->stored = 1;
            return APPLY_OK;
        }
    }
    if (errno != ENOENT) {
        logerr(PROFILE_UNREADABLE_FORMAT, desired->name, reason);
        return APPLY_FAILED;
    }
    if (plan->deleted) {
        logerr("profile %s is deleted; use another name", desired->name);
        return APPLY_CONFLICT;
    }
    switch (directory_scan(desired->dir, PROFILE_KIND_SERVICE, 0)) {
    case DIRECTORY_AWAITS:
        return APPLY_OK;
    case DIRECTORY_FOREIGN:
        return refuse_foreign_directory(desired->dir, desired->name);
    case DIRECTORY_CONFIGURED:
        break;
    case DIRECTORY_UNREADABLE:
        logerr("cannot inspect profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    logerr("profile %s is being changed; nothing was written", desired->name);
    return APPLY_FAILED;
}

/* Decides what it takes to make the stored service equal to desired, whose
 * secrets it fills in. Reads only, and takes no lock. *plan is replaced. */
static int service_evaluate(const struct service_apply_request *request,
                            struct service_definition *desired,
                            struct service_plan *plan)
{
    service_plan_clear(plan);
    int rc = service_stored(desired, plan);
    if (rc != APPLY_OK)
        return rc;
    if (request->expected_version &&
        strcmp(request->expected_version, plan->version) != 0) {
        logerr("service %s was changed by another command in the meantime; "
               "nothing was written", desired->name);
        return APPLY_CONFLICT;
    }
    rc = service_secrets(desired, &plan->current);
    if (rc == APPLY_OK)
        rc = service_storable(desired);
    if (rc == APPLY_OK)
        rc = service_data_disk(desired);
    if (rc != APPLY_OK)
        return rc;
    struct service_set set;
    char reason[SERVICE_REASON_CAP];
    if (service_set_read(&set, reason) != 0) {
        logerr("%s", reason);
        return APPLY_FAILED;
    }
    int allowed = service_set_check(&set, desired, reason) == 0;
    int error = errno;
    service_set_free(&set);
    if (!allowed) {
        logerr("%s", reason);
        return error == ENOMEM ? APPLY_FAILED : APPLY_CONFLICT;
    }
    int create = !plan->stored || plan->deleted;
    plan->changes = create ? cJSON_CreateArray() :
        service_definition_changes(&plan->current, desired);
    if (!plan->changes) {
        logerr("%s", strerror(ENOMEM));
        return APPLY_FAILED;
    }
    plan->action = create ? ACTION_CREATE :
        cJSON_GetArraySize(plan->changes) ? ACTION_CONFIGURE : ACTION_NONE;
    return APPLY_OK;
}

/* What core/apply.h calls current. */
static const struct service_definition *service_current(
    const struct service_plan *plan)
{
    return plan->stored ? &plan->current : NULL;
}

static void service_at(const struct service_apply_request *request,
                       enum service_stage stage)
{
    if (request->stage)
        *request->stage = stage;
}

/* Stores the result and logs one line. Takes plan->changes. file_version, that
 * of the definition file, is only for a dry run. */
static int service_report(const struct service_apply_request *request,
                          const struct service_apply_ops *ops,
                          const struct service_definition *desired,
                          const char *file_version,
                          struct service_plan *plan, char **result)
{
    static const char *const actions[] = {
        [ACTION_NONE] = "none",
        [ACTION_CREATE] = "create",
        [ACTION_CONFIGURE] = "configure",
    };
    static const char *const done[] = {
        [ACTION_NONE] = "unchanged",
        [ACTION_CREATE] = "created",
        [ACTION_CONFIGURE] = "configured",
    };
    cJSON *changes = plan->changes;
    plan->changes = NULL;
    cJSON *value = cJSON_CreateObject();
    int built = value &&
        cJSON_AddStringToObject(value, "profile", desired->name) &&
        cJSON_AddStringToObject(value, "kind", "Service") &&
        cJSON_AddStringToObject(value, "action", actions[plan->action]);
    if (!built || !changes || !cJSON_AddItemToObject(value, "changes", changes))
        cJSON_Delete(changes), built = 0;
    built = built && cJSON_AddBoolToObject(value, "dryRun", request->dry_run) &&
        (plan->version[0] ?
         cJSON_AddStringToObject(value, "version", plan->version) :
         cJSON_AddNullToObject(value, "version"));
    if (built && request->dry_run) {
        cJSON *definition = service_definition_json(desired);
        if (!cJSON_AddStringToObject(value, "definitionVersion",
                                     file_version) || !definition ||
            !cJSON_AddItemToObject(value, "definition", definition)) {
            cJSON_Delete(definition);
            built = 0;
        }
        if (built && ops && ops->describe)
            built = ops->describe(ops->context, desired, service_current(plan),
                                  value) == 0;
    }
    *result = built ? cJSON_PrintUnformatted(value) : NULL;
    cJSON_Delete(value);
    if (!*result) {
        logerr("cannot build the result of vm apply");
        return APPLY_FAILED;
    }
    /* Without functions it is the look of vm apply --start at the definition
     * (service/replace.c), and the change that follows says the same. */
    if (!ops)
        return APPLY_OK;
    logmsg("service %s: %s%s", desired->name,
           request->dry_run && plan->action != ACTION_NONE ? "would be " : "",
           done[plan->action]);
    return APPLY_OK;
}

/* What tells whether a service ran while prepare copied its root disk, which
 * no lock prevents: the file of its last result, which every wake replaces,
 * and the disk itself, for a wake that was cut off before its result. */
struct service_run_traces {
    struct stat disk, result; /* st_ino 0: no such file */
};

static void service_run_traces(const struct service_plan *plan,
                               struct service_run_traces *traces)
{
    char path[PROFILE_PATH_CAP + 256];
    memset(traces, 0, sizeof(*traces));
    if (!plan->stored || !plan->current.root_disk)
        return;
    snprintf(path, sizeof(path), "%s/%s", plan->current.dir,
             plan->current.root_disk);
    if (lstat(path, &traces->disk) != 0)
        memset(&traces->disk, 0, sizeof(traces->disk));
    snprintf(path, sizeof(path), "%s/service-result.json", plan->current.dir);
    if (lstat(path, &traces->result) != 0)
        memset(&traces->result, 0, sizeof(traces->result));
}

static int file_unchanged(const struct stat *a, const struct stat *b)
{
    return a->st_ino == b->st_ino && a->st_size == b->st_size &&
        a->st_mtimespec.tv_sec == b->st_mtimespec.tv_sec &&
        a->st_mtimespec.tv_nsec == b->st_mtimespec.tv_nsec;
}

/* Whether launchd registers the stored service at the next login, although it
 * need not know it now: nobody is logged in, or a vm start was killed after it
 * had written the property list. */
static int service_opens_at_login(const struct service_plan *plan)
{
    struct service_job job;
    struct stat status;
    return plan->stored && !plan->deleted &&
        service_job_init(&job, plan->current.name) == 0 &&
        lstat(job.login_plist, &status) == 0;
}

static int service_stopped(const struct service_apply_ops *ops,
                           const struct service_definition *desired,
                           const struct service_plan *plan)
{
    struct profile handle;
    service_definition_profile(desired, &handle);
    int registered = ops->registered(ops->context, desired->name);
    enum vm_process_state state = registered == 0 ?
        vm_process_probe(&handle, NULL) : VM_PROCESS_STALE;
    if (registered > 0 || state == VM_PROCESS_VERIFIED) {
        logerr("service %s is not stopped: a connection wakes it, or it runs; "
               "use vm stop --profile %s first, or vm apply --start",
               desired->name, desired->name);
        return APPLY_CONFLICT;
    }
    if (registered < 0 || state == VM_PROCESS_UNVERIFIED) {
        /* Not a state that stopping resolves: never report it as one. */
        logerr("cannot tell whether service %s is stopped; nothing was "
               "changed", desired->name);
        return registered < 0 && proc_cancelled() ? APPLY_CANCELLED :
            APPLY_FAILED;
    }
    if (service_opens_at_login(plan)) {
        logerr("service %s is not stopped: the next login opens it; use vm "
               "stop --profile %s first, or vm apply --start", desired->name,
               desired->name);
        return APPLY_CONFLICT;
    }
    return APPLY_OK;
}

/* As vm_lifecycle_lock_acquire, but a cancellation ends the wait: a service
 * that wakes holds this lock until it is ready. */
static int service_lifecycle_lock(const char *name,
                                  struct vm_lifecycle_lock *lock)
{
    while (vm_lifecycle_lock_try(name, lock) != 0) {
        if (errno != EWOULDBLOCK) {
            logerr("cannot lock the %s profile lifecycle: %s", name,
                   strerror(errno));
            return APPLY_FAILED;
        }
        if (proc_cancelled())
            return APPLY_CANCELLED;
        usleep(100 * 1000);
    }
    return proc_cancelled() ? APPLY_CANCELLED : APPLY_OK;
}

/* Writes config.yaml and removes the mark of a deleted service, in this order:
 * the other one would bring a deleted service back with settings whose root
 * disk is gone, if this process ended in between. */
static int service_write(const struct service_definition *desired,
                         struct service_plan *plan)
{
    char reason[SERVICE_REASON_CAP], version[SERVICE_VERSION_CAP];
    if (service_definition_save(desired, version, reason) != 0) {
        struct service_definition stored;
        char why[SERVICE_REASON_CAP];
        int readable = service_definition_read(desired->name, &stored, NULL,
                                               why) == 0;
        int absent = !readable && errno == ENOENT;
        int written = readable && service_definition_diff(&stored, desired) == 0;
        service_definition_free(&stored);
        if (written) {
            logerr("the definition of service %s was written but not confirmed "
                   "durable: %s; run vm apply again", desired->name, reason);
            return APPLY_UNCONFIRMED;
        }
        if (!readable && !absent) {
            logerr("cannot save the definition: %s; the configuration of "
                   "service %s cannot be read back: %s", reason, desired->name,
                   why);
            return APPLY_UNCONFIRMED;
        }
        logerr("cannot save the definition: %s", reason);
        return APPLY_FAILED;
    }
    memcpy(plan->version, version, sizeof(version));
    if (plan->deleted) {
        char marker[PROFILE_PATH_CAP + sizeof("/deleted")];
        snprintf(marker, sizeof(marker), "%s/deleted", desired->dir);
        if (unlink(marker) != 0 && errno != ENOENT) {
            logerr("the definition of service %s was written, but it still "
                   "counts as deleted: %s; run vm apply again", desired->name,
                   strerror(errno));
            return APPLY_UNCONFIRMED;
        }
    }
    return APPLY_OK;
}

/* Definitions change only under the registration lock, but what was made is
 * for the one read before: writing over another would lose it. */
static int service_same(const struct service_apply_request *request,
                        struct service_definition *desired,
                        struct service_plan *plan)
{
    char prepared[SERVICE_VERSION_CAP];
    memcpy(prepared, plan->version, sizeof(prepared));
    int rc = service_evaluate(request, desired, plan);
    if (rc == APPLY_OK && strcmp(prepared, plan->version) != 0) {
        logerr("service %s is being changed; nothing was written",
               desired->name);
        rc = APPLY_FAILED;
    }
    return rc;
}

/* Refuses a definition file that holds other bytes than expected, the version
 * that the caller saw; NULL: it did not look. */
static int service_file_same(const char *expected, const char *version)
{
    if (!expected || strcmp(expected, version) == 0)
        return APPLY_OK;
    logerr("the definition file was changed in the meantime, and the image "
           "was made from the earlier one; run vm apply again");
    return APPLY_CONFLICT;
}

/* The part of a replacement before the service is stopped. The conversion can
 * have taken minutes, so what it was made from is compared once more. */
static int service_make_way(const struct service_apply_request *request,
                            const struct service_apply_ops *ops,
                            struct service_definition *desired,
                            struct service_plan *plan)
{
    char text[PROFILE_DEFINITION_CAP + 1], version[SERVICE_VERSION_CAP];
    size_t length = 0;
    service_at(request, SERVICE_STAGE_CONVERT);
    int rc = ops->convert(ops->context, desired, service_current(plan));
    if (rc != APPLY_OK)
        return rc;
    service_at(request, SERVICE_STAGE_DEFINITION);
    if (definition_read(request->path, text, sizeof(text), &length) != 0)
        return APPLY_FAILED;
    service_text_version(text, length, version);
    rc = service_file_same(request->definition_version, version);
    if (rc == APPLY_OK)
        rc = service_same(request, desired, plan);
    if (rc != APPLY_OK)
        return rc;
    service_at(request, SERVICE_STAGE_STOP);
    return request->stop(request->stop_context, desired, service_current(plan));
}

/* The part of a change under the lifecycle lock. desired is complete. */
static int service_store(const struct service_apply_request *request,
                         const struct service_apply_ops *ops,
                         const struct service_run_traces *before,
                         struct service_definition *desired,
                         struct service_plan *plan)
{
    int rc = service_same(request, desired, plan);
    if (rc == APPLY_OK)
        rc = service_stopped(ops, desired, plan);
    struct service_run_traces after;
    service_run_traces(plan, &after);
    if (rc == APPLY_OK && !(file_unchanged(&before->disk, &after.disk) &&
                            file_unchanged(&before->result, &after.result))) {
        logerr("service %s ran while its root disk was copied; nothing was "
               "changed; run vm apply again", desired->name);
        rc = APPLY_CONFLICT;
    }
    if (rc != APPLY_OK)
        return rc;
    struct profile handle;
    service_definition_profile(desired, &handle);
    int mutation = profile_mutation_lock(&handle);
    if (mutation < 0) {
        logerr("another %s profile mutation is running", desired->name);
        return APPLY_FAILED;
    }
    /* Removes the temporary file of an earlier, interrupted write. */
    if (!plan->stored && directory_scan(desired->dir, PROFILE_KIND_SERVICE,
                                        1) != DIRECTORY_AWAITS) {
        logerr("profile %s is being changed; nothing was written",
               desired->name);
        rc = APPLY_FAILED;
    } else {
        rc = service_write(desired, plan);
    }
    profile_mutation_unlock(mutation);
    return rc;
}

/* A change under the registration lock. */
static int service_change(const struct service_apply_request *request,
                          const struct service_apply_ops *ops,
                          struct service_definition *desired,
                          struct service_plan *plan, char **result)
{
    int rc = service_evaluate(request, desired, plan);
    if (rc != APPLY_OK)
        return rc;
    if (plan->action == ACTION_NONE)
        return service_report(request, ops, desired, NULL, plan, result);
    int made_directory = mkdir(desired->dir, 0700) == 0;
    if (!made_directory && errno != EEXIST) {
        logerr("cannot create profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    int new_data_disk = service_data_disk_is_new(desired, plan);
    if (request->stop)
        rc = service_make_way(request, ops, desired, plan);
    struct service_run_traces before;
    service_run_traces(plan, &before);
    char disk[128] = "";
    if (rc == APPLY_OK) {
        service_at(request, SERVICE_STAGE_CONVERT);
        rc = ops->prepare(ops->context, desired, service_current(plan),
                          disk) == 0 ?
            APPLY_OK : proc_cancelled() ? APPLY_CANCELLED : APPLY_FAILED;
    }
    if (rc == APPLY_OK)
        service_at(request, SERVICE_STAGE_DEFINITION);
    if (rc == APPLY_OK && !(desired->root_disk = strdup(disk))) {
        logerr("%s", strerror(ENOMEM));
        rc = APPLY_FAILED;
    }
    struct vm_lifecycle_lock lifecycle = { .fd = -1 };
    if (rc == APPLY_OK)
        rc = service_lifecycle_lock(desired->name, &lifecycle);
    if (rc == APPLY_OK)
        rc = service_store(request, ops, &before, desired, plan);
    vm_lifecycle_lock_release(&lifecycle);
    /* After an unconfirmed write a power failure can bring the old definition
     * back, which needs its disk. The next sweep decides. */
    if (rc != APPLY_UNCONFIRMED) {
        proc_cleanup_begin();
        ops->sweep(ops->context);
        proc_cleanup_end();
    }
    if (rc != APPLY_OK) {
        if (rc == APPLY_CANCELLED)
            logerr("cancelled before changing service %s", desired->name);
        /* It would fix spec.data.sizeGiB for a service that never had it. */
        if (new_data_disk && rc != APPLY_UNCONFIRMED)
            service_data_disk_remove(desired);
        /* Fails, and leaves it, when anything is in it. */
        if (made_directory)
            (void)rmdir(desired->dir);
        return rc;
    }
    /* Past the write, a missing result must not read as "unchanged". */
    return service_report(request, ops, desired, NULL, plan, result) ==
        APPLY_OK ? APPLY_OK : APPLY_UNCONFIRMED;
}

/* desired from the text of the definition file, with everything that needs no
 * look at ~/.hamn. */
static int service_desired(const struct service_apply_request *request,
                           const char *text, size_t length,
                           struct service_definition *desired)
{
    char reason[SERVICE_REASON_CAP];
    if (service_definition_parse(text, length, desired, reason) != 0 ||
        service_definition_resolve(desired, request->path, reason) != 0) {
        int failed = errno == ENOMEM;
        logerr("%s%s", failed ? "" : "invalid service definition: ", reason);
        return failed ? APPLY_FAILED : APPLY_INVALID;
    }
    if (strcmp(desired->name, request->profile) != 0) {
        logerr("the definition names profile %s but --profile is %s",
               desired->name, request->profile);
        return APPLY_INVALID;
    }
    if (request->image_id &&
        !(desired->image_id = strdup(request->image_id))) {
        logerr("%s", strerror(ENOMEM));
        return APPLY_FAILED;
    }
    struct profile located;
    service_definition_profile(desired, &located);
    if (profile_locate(&located) != 0) {
        logerr("cannot locate profile %s: %s", desired->name, strerror(errno));
        return APPLY_FAILED;
    }
    memcpy(desired->dir, located.dir, sizeof(desired->dir));
    if (!service_socket_paths_fit(desired->dir)) {
        logerr("invalid service definition: %s is too long for the Unix "
               "sockets of a service; use a shorter name", desired->dir);
        return APPLY_INVALID;
    }
    return APPLY_OK;
}

static int service_apply_text(const struct service_apply_request *request,
                              const struct service_apply_ops *ops,
                              const char *text, size_t length, char **result)
{
    char file_version[SERVICE_VERSION_CAP];
    service_at(request, SERVICE_STAGE_DEFINITION);
    service_text_version(text, length, file_version);
    /* First, as a file that is being edited may not even be valid. */
    int rc = service_file_same(request->definition_version, file_version);
    if (rc != APPLY_OK)
        return rc;
    struct service_definition desired;
    struct service_plan plan;
    memset(&plan, 0, sizeof(plan));
    rc = service_desired(request, text, length, &desired);
    if (rc == APPLY_OK)
        rc = service_evaluate(request, &desired, &plan);
    if (rc == APPLY_OK && !desired.image_id &&
        (!request->dry_run || (ops && ops->describe))) {
        char image_id[SERVICE_IMAGE_ID_CAP] = "";
        service_at(request, SERVICE_STAGE_CONVERT);
        rc = ops->resolve(ops->context, &desired, image_id);
        if (rc == APPLY_OK && image_id[0] &&
            !(desired.image_id = strdup(image_id))) {
            logerr("%s", strerror(ENOMEM));
            rc = APPLY_FAILED;
        }
        /* Whether the image is another one shows only now. */
        if (rc == APPLY_OK) {
            service_at(request, SERVICE_STAGE_DEFINITION);
            rc = service_evaluate(request, &desired, &plan);
        }
    }
    if (rc != APPLY_OK)
        goto out;
    /* As for a Docker VM, equal settings need no lock and no stop. */
    if (request->dry_run || plan.action == ACTION_NONE) {
        rc = service_report(request, ops, &desired, file_version, &plan,
                            result);
        goto out;
    }
    /* Before a conversion that may take minutes; again before the write. */
    rc = request->stop ? APPLY_OK : service_stopped(ops, &desired, &plan);
    if (rc != APPLY_OK)
        goto out;
    struct service_registration_lock registration = { .fd = -1 };
    if (!request->registration &&
        service_registration_lock_acquire(&registration) != 0) {
        rc = errno == ECANCELED ? APPLY_CANCELLED : APPLY_FAILED;
        logerr("cannot lock the registration of services: %s", strerror(errno));
        goto out;
    }
    if (proc_cancelled()) {
        logerr("cancelled before changing service %s", desired.name);
        rc = APPLY_CANCELLED;
    } else {
        rc = service_change(request, ops, &desired, &plan, result);
    }
    service_registration_lock_release(&registration);
out:
    service_plan_clear(&plan);
    service_definition_free(&desired);
    return rc;
}

int service_apply(const struct service_apply_request *request,
                  const struct service_apply_ops *ops, char **result)
{
    if (result)
        *result = NULL;
    service_at(request, SERVICE_STAGE_DEFINITION);
    if (!result || !request->path || !request->path[0] ||
        !profile_name_valid(request->profile)) {
        logerr("vm apply requires a valid profile name and a definition file");
        return APPLY_INVALID;
    }
    char text[PROFILE_DEFINITION_CAP + 1];
    size_t length = 0;
    if (definition_read(request->path, text, sizeof(text), &length) != 0)
        return APPLY_INVALID;
    return service_apply_text(request, ops, text, length, result);
}

int hamn_control_apply(const struct hamn_control_apply_request *request,
                       char **result)
{
    if (result)
        *result = NULL;
    if (!request)
        return APPLY_INVALID;
    const char *profile_name = request->profile, *path = request->path;
    int dry_run = request->dry_run;
    if (!result || !path || !path[0] || !profile_name_valid(profile_name)) {
        logerr("vm apply requires a valid profile name and a definition file");
        return APPLY_INVALID;
    }
    char text[PROFILE_DEFINITION_CAP + 1];
    size_t length = 0;
    if (definition_read(path, text, sizeof(text), &length) != 0)
        return APPLY_INVALID;
    struct profile desired, current;
    char reason[PROFILE_REASON_CAP];
    /* A text that is not YAML has no kind here: the reader below refuses it. */
    struct profile_yaml_root root;
    if (profile_yaml_scan(text, length, &root, reason) != 0 &&
        errno == ENOMEM) {
        logerr("%s", reason);
        return APPLY_FAILED;
    }
    char version[SERVICE_VERSION_CAP];
    service_text_version(text, length, version);
    if (root.kind == PROFILE_KIND_SERVICE) {
        struct service_failure failure = { 0 };
        const struct service_apply_request service = {
            .profile = profile_name, .path = path, .dry_run = dry_run,
            .image_id = request->image_id,
            .expected_version = request->expected_version,
            /* The file is read again. */
            .definition_version = request->definition_version ?
                request->definition_version : version,
            .stage = &failure.stage };
        if (request->start && !dry_run)
            return service_replace(&service, request->remaining_seconds,
                                   result);
        int rc = service_register(&service, result);
        if (rc != APPLY_OK)
            *result = service_failure_text(&failure);
        return rc;
    }
    /* It was a service when the caller read it. */
    if (service_file_same(request->definition_version, version) != APPLY_OK)
        return APPLY_CONFLICT;
    if (request->start) {
        logerr("--start is for a definition of kind Service; use vm start "
               "after vm apply");
        return APPLY_INVALID;
    }
    if (profile_definition_parse(text, length, &desired, reason) != 0) {
        logerr("invalid profile definition: %s", reason);
        return APPLY_INVALID;
    }
    if (strcmp(desired.name, profile_name) != 0) {
        logerr("the definition names profile %s but --profile is %s",
               desired.name, profile_name);
        return APPLY_INVALID;
    }
    if (desired.rosetta) {
        logerr("invalid profile definition: Rosetta support was removed; "
               "set rosetta: false");
        return APPLY_INVALID;
    }
    if (!profile_storable(&desired)) {
        logerr("invalid profile definition: %s", errno == EOVERFLOW ?
               "its settings do not fit in config.yaml, which holds 65536 "
               "bytes" :
               "a setting holds a character that config.yaml cannot store");
        return APPLY_INVALID;
    }
    if (profile_locate(&desired) != 0) {
        logerr("cannot locate profile %s: %s", desired.name, strerror(errno));
        return APPLY_FAILED;
    }

    struct apply_plan plan;
    int rc = apply_evaluate(&desired, &current, &plan, dry_run);
    if (rc != APPLY_OK)
        return rc;
    /* Equal settings need no lock: a repeated apply succeeds while the VM
     * runs and does not queue behind another operation on the profile. */
    if (dry_run || plan.action == ACTION_NONE)
        return apply_report(&desired, &current, &plan, dry_run, result);

    struct vm_lifecycle_lock lifecycle;
    if (vm_lifecycle_lock_acquire(desired.name, &lifecycle) != 0) {
        logerr("cannot lock the %s profile lifecycle", desired.name);
        return APPLY_FAILED;
    }
    int mutation = -1;
    /* The wait for the lifecycle lock is not interruptible. A call whose
     * deadline passed meanwhile must not write. */
    if (proc_cancelled()) {
        logerr("cancelled before changing settings");
        rc = APPLY_CANCELLED;
        goto out;
    }
    /* The profile can have changed during that wait, and what the first
     * look left open is decided now. */
    rc = apply_evaluate(&desired, &current, &plan, 1);
    if (rc != APPLY_OK)
        goto out;
    if (plan.action == ACTION_NONE) {
        rc = apply_report(&desired, &current, &plan, 0, result);
        goto out;
    }
    mutation = profile_mutation_lock(&desired);
    if (mutation < 0) {
        logerr("another %s profile mutation is running", desired.name);
        rc = APPLY_FAILED;
        goto out;
    }
    rc = plan.action == ACTION_CREATE ? apply_create(&desired) :
        apply_configure(&desired, &current, &plan);
    /* Past the write, a missing result must not read as "unchanged". */
    if (rc == APPLY_OK &&
        apply_report(&desired, &current, &plan, 0, result) != APPLY_OK)
        rc = APPLY_UNCONFIRMED;
out:
    if (mutation >= 0)
        profile_mutation_unlock(mutation);
    vm_lifecycle_lock_release(&lifecycle);
    return rc;
}
