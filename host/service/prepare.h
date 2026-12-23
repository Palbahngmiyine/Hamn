#ifndef HAMN_SERVICE_PREPARE_H
#define HAMN_SERVICE_PREPARE_H

#include "core/apply.h"

/*
 * vm apply of a service with real images: what core/apply.h leaves to its
 * caller. Finds the image in the Docker VM, converts it, makes the disks, and
 * removes those that nothing uses any more.
 */

/*
 * service_apply with the functions above; request, the return values and
 * *result are its own, but for:
 *   - request->image_id NULL: the image that image.reference means now in the
 *     Docker VM image.profile, which must run. A definition with image.build
 *     is refused with 2 then. The caller that built one passes its ID, and
 *     the definition_version and expected_version of the dry run it built
 *     from; the image must still be in that Docker VM.
 *   - A dry run adds "image" and "rootDisk" (core/control.h) and asks the
 *     Docker VM for them if that runs.
 *   - While a replacement is not finished, a root disk is also kept when image
 *     and rootGiB are those of the version to go back to. The record itself
 *     stays: the new definition has not answered either.
 *   - *result has "warnings", an array of sentences, when there are any: a
 *     VOLUME of the image that is outside of data.mountPoint, so that what
 *     the service writes there is lost with the root disk.
 *   - An unchanged service whose converted image is missing gets it again, so
 *     that vm start and vm reset work: 1 when that fails.
 */
int service_register(const struct service_apply_request *request,
                     char **result);

/* Removes converted images and root disks that neither a definition nor a
 * replacement record names; nothing when one of those cannot be read. The
 * caller holds the registration lock. Ends within a minute, also after a
 * cancellation; reports with logmsg and changes no recorded error. */
void service_sweep_unused(void);

/* service_replacement_settle (service/record.h), and then the sweep, since only
 * the record named the version before. */
void service_settle(const char *name, int registration_held);

#endif
