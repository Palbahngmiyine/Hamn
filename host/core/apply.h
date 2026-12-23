#ifndef HAMN_APPLY_H
#define HAMN_APPLY_H

/*
 * vm apply of a `kind: Service` definition: makes config.yaml of a service
 * equal to a definition file and to the image that was made for it. For
 * `kind: Profile`, see hamn_control_apply in core/control.h, which shares the
 * return values.
 *
 * The caller passes what this module cannot know as functions; the real ones
 * are in service/prepare.h. An image that takes minutes to build is built
 * first, and its ID given. Nothing here
 * starts, stops or signals a VM, talks to launchd or reads an image.
 */

#include "service/failure.h"
#include "service/image.h"

/* All functions run on the calling thread, one at a time. */
struct service_apply_ops {
    void *context; /* passed to each function */

    /* For a request without image_id: finds the image that desired names, and
     * stores its "sha256:<64 hex digits>" in image_id. Changes nothing, and is
     * called once, without a lock, after desired was accepted in every other
     * respect. Returns 0, or with logerr what service_apply is to return: 1,
     * 2 or 130. For a dry run only when describe is there, and then "" with 0
     * says that the image cannot be told. */
    int (*resolve)(void *context, const struct service_definition *desired,
                   char image_id[SERVICE_IMAGE_ID_CAP]);

    /* Whether launchd has the service: 1 or 0, or -1 when that cannot be told
     * (with logerr). A registered service is not stopped even when no VM
     * runs, since any connection wakes it. */
    int (*registered)(void *context, const char *name);

    /* For a request with stop, right before that is called: makes the converted
     * image and the data disk, so that prepare finds them, while the service
     * still runs. The arguments are those of prepare. Returns 0, or with logerr
     * what service_apply is to return. NULL without such requests. */
    int (*convert)(void *context, const struct service_definition *desired,
                   const struct service_definition *current);

    /* Makes everything that config.yaml will point to: the converted image
     * desired->image_id, a root disk in the directory desired->dir, which
     * exists, and the data disk (SERVICE_DATA_DISK) if desired has one and
     * the directory does not. current is the stored definition, or NULL for a
     * new service; that of a deleted one is given, but its root disk is gone.
     * The root disk always gets a name of its own, which goes to root_disk:
     * when image and rootGiB are unchanged it is a copy of the present one,
     * which must stay as it is, since the change can still fail or be taken
     * back. Returns 0, or -1 with logerr. Holds up nothing but other
     * registrations: only the registration lock is held. */
    int (*prepare)(void *context, const struct service_definition *desired,
                   const struct service_definition *current,
                   char root_disk[128]);

    /* Removes the root disks and converted images that nothing names: neither
     * a definition nor a replacement record (service/record.h). When one of
     * those cannot be read it must remove nothing. Called last, with the
     * registration lock still held, whenever prepare was called, also after a
     * failure, or a cancellation (which proc_cancelled does not report then,
     * so give the work a deadline); but not after 5, since a power failure could
     * then bring back the old definition, which needs its disk. */
    void (*sweep)(void *context);

    /* For a dry run: adds to result what would become of the image and the
     * root disk. desired->image_id is NULL when the image is not known, and
     * current as for prepare. Returns 0, or -1 without memory. NULL: result
     * says nothing about them. */
    int (*describe)(void *context, const struct service_definition *desired,
                    const struct service_definition *current, cJSON *result);
};

struct service_apply_request {
    const char *profile;   /* must be the name in the definition */
    const char *path;      /* of the definition file */
    int dry_run;
    /* "sha256:<64 hex digits>" of an image that the caller has made or found.
     * NULL: a dry run says nothing about the image then, and any other call
     * asks ops->resolve. */
    const char *image_id;
    /* The version that an earlier dry run reported, "" when it reported none.
     * When the stored one differs, another command changed the service in the
     * meantime and this call refuses. NULL: do not compare. */
    const char *expected_version;
    /* The definitionVersion that an earlier dry run reported. When the file
     * holds other bytes now, this call refuses: the image was made from what
     * the dry run read. NULL: do not compare. */
    const char *definition_version;
    /* The registration lock when the caller holds it already, and keeps it: a
     * replacement (vm apply --start) converts the image before it stops the
     * service, and the lock covers both. NULL: taken here. */
    const struct service_registration_lock *registration;
    /* For a replacement: NULL refuses a service that is not stopped. Otherwise
     * called once, for a change only, under the registration lock, when nothing
     * is left but the root disk and the write: it stops the service. current
     * as for prepare. Returns 0, or with logerr what service_apply is to
     * return; nothing was changed then. Should something open the service again
     * before the write, the call ends with 4. */
    int (*stop)(void *context, const struct service_definition *desired,
                const struct service_definition *current);
    void *stop_context;
    /* Unless NULL, holds after a failure where it was. */
    enum service_stage *stage;
};

/*
 * ops may be NULL for a dry run, which then is a look for this process only: it
 * does not ask for the image, and logs nothing but the reason of a refusal.
 *
 * Returns 0 with *result owning a UTF-8 JSON object (release it with
 * hamn_control_free):
 *   {"profile", "kind": "Service", "action", "changes", "dryRun", "version"}
 * action is "create" (also for a deleted service, whose data disk is used
 * again), "configure" or "none"; changes is that of
 * service_definition_changes, [] for a new service; version is that of the
 * stored definition after the call, null when there is none. A dry run adds
 * "definition", service_definition_json: it is how the Rust side reads a
 * definition file; "definitionVersion", the hex SHA-256 of that file; and what
 * describe adds.
 *
 * Otherwise *result is NULL, log_last_error() says why, and no secret or env
 * value is in it:
 *   2    the arguments, the file or the definition are refused, or a name of
 *        secretEnv has a value neither in the environment nor stored;
 *   4    the state of this Mac forbids it: a Docker profile has the name, the
 *        service is not stopped or ran while its root disk was copied, the
 *        data disk has another size, the rules
 *        between services (service_set_check), or another version of the
 *        stored definition or of the file;
 *   130  cancelled while waiting for a lock;
 *   1    any other failure;
 *   5    the new definition may be stored, see core/control.h.
 * After 1, 2, 4 and 130 config.yaml holds what it held before, byte for byte,
 * and a data disk that prepare made is gone again, since an existing one fixes
 * sizeGiB for the next call. It stays when the stored definition has a data
 * disk too, whose file was lost: the service may have started on the new one.
 * A process that is killed leaves what it made.
 * A dry run, and every refusal that needs no lock, creates nothing.
 *
 * The value of a name in secretEnv is taken from the environment, where an
 * empty one counts as a value, and otherwise stays as stored.
 *
 * Locks: registration for the whole change, prepare included, then lifecycle
 * and mutation for the write. The first two are polled and can be cancelled
 * (proc_cancelled), but have no deadline.
 */
int service_apply(const struct service_apply_request *request,
                  const struct service_apply_ops *ops, char **result);

#endif
