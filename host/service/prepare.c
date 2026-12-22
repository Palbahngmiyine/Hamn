#include "service/prepare.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include "cjson/cJSON.h"
#include "core/log.h"
#include "service/definition.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/record.h"
#include "util/proc.h"

#define RESOLVE_SEC 60
/* The caller's own deadline cancels a conversion long before. */
#define CONVERT_SEC 3600
#define SWEEP_SEC 60

/* The return values of core/apply.h. */
enum { OK = 0, FAILED = 1, INVALID = 2, CANCELLED = 130 };

struct preparation {
    struct service_image image; /* id "" until it is known */
    cJSON *warnings;            /* NULL for none */
};

static int image_failed(enum service_image_status status, const char *error)
{
    logerr("%s", error);
    return status == SERVICE_IMAGE_CANCELLED ? CANCELLED : FAILED;
}

/* ---- The functions of service_apply ---- */

static int is_registered(void *context, const char *name)
{
    (void)context;
    struct service_job job;
    return service_job_init(&job, name) == 0 ? service_job_registered(&job) : -1;
}

static int resolve(void *context, const struct service_definition *desired,
                   char image_id[SERVICE_IMAGE_ID_CAP])
{
    struct preparation *preparation = context;
    char error[1024];
    if (!desired->image_reference) {
        logerr("image.build: this version of Hamn cannot build an image yet; "
               "build it in the Docker VM %s, for linux/arm64, and give its "
               "name in image.reference", desired->image_profile);
        return INVALID;
    }
    enum service_image_status status = service_image_resolve(
        desired->image_profile, desired->image_reference, &desired->command,
        &desired->args, service_image_deadline(RESOLVE_SEC),
        &preparation->image, error, sizeof(error));
    if (status != SERVICE_IMAGE_OK)
        return image_failed(status, error);
    snprintf(image_id, SERVICE_IMAGE_ID_CAP, "%s", preparation->image.id);
    return OK;
}

/* preparation->image for an ID that the caller gave. A converted one needs no
 * Docker VM. */
static enum service_image_status image_known(
    struct preparation *preparation, const struct service_definition *desired,
    char *error, size_t cap)
{
    if (strcmp(preparation->image.id, desired->image_id) == 0)
        return SERVICE_IMAGE_OK;
    service_image_free(&preparation->image);
    struct service_list argv = { 0 };
    enum service_image_status status = service_image_load(
        desired->image_id, desired->root_gib, &preparation->image, error, cap);
    if (status == SERVICE_IMAGE_OK)
        status = service_image_argv(&preparation->image, &desired->command,
                                    &desired->args, &argv, error, cap);
    service_list_free(&argv);
    if (status == SERVICE_IMAGE_OK || status == SERVICE_IMAGE_NO_COMMAND)
        return status;
    service_image_free(&preparation->image);
    return service_image_resolve(desired->image_profile, desired->image_id,
                                 &desired->command, &desired->args,
                                 service_image_deadline(RESOLVE_SEC),
                                 &preparation->image, error, cap);
}

/* Whether the root disk of current is there to be copied. A deleted service
 * begins with a new one even when its old disk was not removed yet. */
static int root_disk_kept(const struct service_definition *desired,
                          const struct service_definition *current)
{
    char path[PROFILE_PATH_CAP + 256];
    struct stat status;
    if (!current || !current->root_disk || !current->image_id ||
        strcmp(current->image_id, desired->image_id) != 0 ||
        current->root_gib != desired->root_gib)
        return 0;
    snprintf(path, sizeof(path), "%s/deleted", desired->dir);
    if (lstat(path, &status) == 0)
        return 0;
    snprintf(path, sizeof(path), "%s/%s", desired->dir, current->root_disk);
    return lstat(path, &status) == 0;
}

static int prepare(void *context, const struct service_definition *desired,
                   const struct service_definition *current,
                   char root_disk[128])
{
    struct preparation *preparation = context;
    char error[1024], name[SERVICE_IMAGE_ROOT_NAME_CAP];
    uint64_t deadline = service_image_deadline(CONVERT_SEC);
    enum service_image_status status =
        image_known(preparation, desired, error, sizeof(error));
    if (status == SERVICE_IMAGE_OK) {
        logmsg("service %s: preparing the image", desired->name);
        status = service_image_convert(desired->image_profile,
                                       &preparation->image, desired->root_gib,
                                       deadline, error, sizeof(error));
    }
    if (status == SERVICE_IMAGE_OK)
        status = root_disk_kept(desired, current) ?
            service_image_root_copy(desired->dir, current->root_disk, deadline,
                                    name, error, sizeof(error)) :
            service_image_root_disk(desired->image_id, desired->root_gib,
                                    desired->dir, deadline, name, error,
                                    sizeof(error));
    if (status == SERVICE_IMAGE_OK && desired->data_mount_point)
        status = service_image_data_disk(desired->image_profile, desired->dir,
                                         desired->data_gib, deadline, error,
                                         sizeof(error));
    if (status != SERVICE_IMAGE_OK) {
        (void)image_failed(status, error);
        return -1;
    }
    snprintf(root_disk, 128, "%s", name);
    return 0;
}

static void sweep(void *context)
{
    (void)context;
    service_sweep_unused();
}

/* ---- Warnings ---- */

/* Whether path is folder or inside of it. Both are absolute. */
static int is_within(const char *folder, const char *path)
{
    size_t length = strlen(folder);
    while (length > 1 && folder[length - 1] == '/')
        length--;
    if (length == 1)
        return 1;
    return strncmp(folder, path, length) == 0 &&
        (path[length] == '\0' || path[length] == '/');
}

static void warn_of_volumes(struct preparation *preparation,
                            const struct service_definition *definition)
{
    for (size_t i = 0; i < preparation->image.volumes.count; i++) {
        const char *volume = preparation->image.volumes.items[i];
        char text[1024];
        int shown = 1;
        /* The path comes from the image and goes to a terminal. */
        for (const unsigned char *c = (const unsigned char *)volume; *c; c++)
            shown &= *c >= 0x20 && *c < 0x7f;
        if (definition->data_mount_point &&
            is_within(definition->data_mount_point, volume))
            continue;
        snprintf(text, sizeof(text), "the image keeps data in %.512s (VOLUME), "
                 "which is on the root disk and is lost with it when the image "
                 "changes, and at vm reset and vm delete; set data.mountPoint "
                 "to keep it", shown ? volume : "a folder");
        logmsg("warning: service %s: %s", definition->name, text);
        cJSON *item = cJSON_CreateString(text);
        if (!preparation->warnings)
            preparation->warnings = cJSON_CreateArray();
        if (!item || !preparation->warnings ||
            !cJSON_AddItemToArray(preparation->warnings, item))
            cJSON_Delete(item);
    }
}

/* Leaves *result as it is without memory. */
static void add_warnings(struct preparation *preparation, char **result)
{
    cJSON *value = preparation->warnings ? cJSON_Parse(*result) : NULL;
    if (!value)
        return;
    if (cJSON_AddItemToObject(value, "warnings", preparation->warnings)) {
        preparation->warnings = NULL;
        char *text = cJSON_PrintUnformatted(value);
        if (text) {
            cJSON_free(*result);
            *result = text;
        }
    }
    cJSON_Delete(value);
}

/* ---- vm apply ---- */

/* Makes sure that what a wake and vm reset need is there, although nothing had
 * to change. preparation->image is that of stored then. */
static int converted_image_restored(const struct service_apply_request *request,
                                    struct preparation *preparation,
                                    const struct service_definition *stored)
{
    struct service_registration_lock lock = { .fd = -1 };
    struct service_image image;
    char error[1024];
    enum service_image_status status = service_image_load(
        stored->image_id, stored->root_gib, &image, error, sizeof(error));
    if (status == SERVICE_IMAGE_OK) {
        service_image_free(&preparation->image);
        preparation->image = image;
        return OK;
    }
    service_image_free(&image);
    logmsg("service %s: converting its image again: %s", stored->name, error);
    /* Keeps the sweep of another command from the unfinished image. */
    if (!request->registration &&
        service_registration_lock_acquire(&lock) != 0) {
        int cancelled = errno == ECANCELED;
        logerr("cannot lock the registration of services: %s", strerror(errno));
        return cancelled ? CANCELLED : FAILED;
    }
    status = image_known(preparation, stored, error, sizeof(error));
    if (status == SERVICE_IMAGE_OK)
        status = service_image_convert(stored->image_profile,
                                       &preparation->image, stored->root_gib,
                                       service_image_deadline(CONVERT_SEC),
                                       error, sizeof(error));
    service_registration_lock_release(&lock);
    return status == SERVICE_IMAGE_OK ? OK : image_failed(status, error);
}

int service_register(const struct service_apply_request *request, char **result)
{
    struct preparation preparation = { 0 };
    const struct service_apply_ops ops = {
        .context = &preparation,
        .registered = is_registered,
        .resolve = resolve,
        .prepare = prepare,
        .sweep = sweep,
    };
    struct service_definition stored;
    char reason[SERVICE_REASON_CAP];
    int rc = service_apply(request, &ops, result);
    if (rc != OK)
        goto out;
    cJSON *value = cJSON_Parse(*result);
    const char *action = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(value, "action"));
    /* A change has just made the image, and must not end as a failure now that
     * it is stored. */
    int unchanged = action && strcmp(action, "none") == 0;
    cJSON_Delete(value);
    if (service_definition_read(request->profile, &stored, NULL, reason) == 0) {
        if (unchanged)
            rc = converted_image_restored(request, &preparation, &stored);
        if (rc == OK)
            warn_of_volumes(&preparation, &stored);
    }
    service_definition_free(&stored);
    if (rc == OK) {
        add_warnings(&preparation, result);
    } else {
        cJSON_free(*result);
        *result = NULL;
    }
out:
    service_image_free(&preparation.image);
    cJSON_Delete(preparation.warnings);
    return rc;
}

/* ---- What nothing uses any more ---- */

void service_sweep_unused(void)
{
    struct service_set set;
    char reason[SERVICE_REASON_CAP];
    if (service_set_read(&set, reason) != 0) {
        logmsg("unused disks of services stay for now: %s", reason);
        return;
    }
    struct service_replacement *records = calloc(set.count + 1,
                                                 sizeof(*records));
    struct service_image_use *uses = calloc(2 * set.count + 1, sizeof(*uses));
    size_t count = 0;
    int known = records && uses;
    if (!known)
        snprintf(reason, sizeof(reason), "%s", strerror(ENOMEM));
    for (size_t i = 0; known && i < set.count; i++) {
        const struct service_entry *entry = &set.entries[i];
        if (entry->state == SERVICE_ENTRY_DOCKER)
            continue;
        if (entry->state == SERVICE_ENTRY_UNREADABLE) {
            snprintf(reason, sizeof(reason), PROFILE_UNREADABLE_FORMAT,
                     entry->name, entry->reason ? entry->reason : "");
            known = 0;
            break;
        }
        if (entry->state == SERVICE_ENTRY_SERVICE)
            uses[count++] = (struct service_image_use){
                .service = entry->name,
                .image_id = entry->definition.image_id,
                .root_gib = entry->definition.root_gib,
                .root_disk = entry->definition.root_disk };
        int found = service_replacement_read(entry->name, &records[i], reason);
        known = found >= 0;
        if (found == 1)
            uses[count++] = (struct service_image_use){
                .service = entry->name,
                .image_id = records[i].previous.image_id,
                .root_gib = records[i].previous.root_gib,
                .root_disk = records[i].previous.root_disk };
    }
    if (known) {
        proc_cleanup_begin();
        known = service_image_sweep(uses, count,
                                    service_image_deadline(SWEEP_SEC), reason,
                                    sizeof(reason)) == SERVICE_IMAGE_OK;
        proc_cleanup_end();
    }
    if (!known)
        logmsg("unused disks of services stay for now: %s", reason);
    for (size_t i = 0; records && i < set.count; i++)
        service_replacement_free(&records[i]);
    free(records);
    free(uses);
    service_set_free(&set);
}
