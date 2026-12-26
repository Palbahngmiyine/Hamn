#ifndef HAMN_SERVICE_REPLACE_H
#define HAMN_SERVICE_REPLACE_H

#include "core/apply.h"

/*
 * vm apply --start (design 5.7): stores a definition, starts the service with
 * it, and goes back to the version before when the new one does not answer.
 *
 * What takes long happens while the old version still answers: finding and
 * converting the image. Then the room for the new version and the time that is
 * left are checked, the version to go back to is recorded
 * (service/record.h), the old one is stopped, the root disk is made, config.yaml
 * is written and the service is started. From the record on every failure, and
 * a cancellation, leads back: the recorded bytes return to config.yaml, whose
 * root disk was never touched, and the service gets the state it had: awake,
 * registered without a VM, or stopped; or the one that the user has asked for
 * since with vm start or vm stop, of which the last counts; a vm start that
 * failed and left the service stopped does not. That part cannot be cancelled
 * and has no part in remaining_seconds. The data disk is never brought back.
 *
 * The record outlives a killed process, and names the last version that
 * answered until another one has. What the commands do with one that is left:
 *   vm apply --start  goes back to the recorded version when its own fails,
 *                     also when config.yaml has its definition already. The
 *                     state is the recorded one, unless vm stop, vm reset or
 *                     vm start came since: what vm stop or vm reset ended is
 *                     not started again. Refused with 4 while the recorded
 *                     process lives, and before anything is stopped when the
 *                     recorded version does not fit the other services any
 *                     more (service_set_check), which look only at config.yaml
 *                     and may have changed since;
 *   vm start          starts what config.yaml has. When that answers, the
 *                     record is done; otherwise it stays;
 *   vm stop           stops the service and leaves the record;
 *   vm apply          changes config.yaml and leaves the record: the new
 *                     definition has not answered either;
 *   vm reset          makes a new disk for config.yaml and leaves the record;
 *   vm delete, purge  remove the record, with everything that it names.
 * A version that answers in another way, after a connection or as a service
 * that another one connects to, is the last one that answered all the same; the
 * record goes with the next vm start, apply or reset of the service.
 * vm apply, reset, delete and purge wait for a living vm apply --start, which
 * holds the registration lock to its end, as a rollback stores a definition
 * again that must still fit the others. The lock is that of all services of the
 * HOME, so that they wait for the --start of any service, for minutes when it
 * does not answer. vm stop and vm start do not wait:
 *   while the image is built or converted they act on the old version, and set
 *     the state that it would get back; the new one is started all the same;
 *   from the record until the new version has answered, vm stop ends the
 *     replacement, whatever step that is at: the service then has the previous
 *     definition and stays stopped. It is obeyed while it waits for the
 *     lifecycle lock (service_stop_under_way), not only from its record on; a
 *     version that answers first is ended before vm stop returns. Only the last
 *     command has a record: when a vm start follows the vm stop before the
 *     replacement has looked, and fails, the stop is not known any more, and
 *     the old version is started again;
 *   a vm start that finds the old version still in config.yaml opens that
 *     again. The replacement goes on when it has not stopped the old one yet,
 *     and otherwise ends with 4 and the old version awake.
 *
 * A new or a deleted service has nothing to go back to: when it does not
 * answer it stays defined and stopped.
 *
 * request is that of service_apply without stop, stage, registration and
 * dry_run. The return values and *result are those of hamn_control_apply with
 * start (core/control.h). A definition that is refused without a look at the
 * Docker VM creates nothing. Call in a fresh, single-threaded worker without
 * any lock. Takes the registration lock for the whole call, and under it by
 * turns the lifecycle lock, then the mutation lock, or the admission lock; none
 * of these three while a process of the service is to start. SIGINT, SIGTERM
 * and SIGHUP are blocked while it goes back.
 */
int service_replace(const struct service_apply_request *request,
                    unsigned remaining_seconds, char **result);

#endif
