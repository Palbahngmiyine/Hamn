#ifndef HAMN_SERVICE_START_H
#define HAMN_SERVICE_START_H

#include "cjson/cJSON.h"

/*
 * vm start of a service (design 6.1): opens the services it connects to, then
 * registers it with launchd or restarts its process, and waits until the
 * process says that the service answered.
 *
 * The process, not this call, starts the VM. It waits for the lifecycle lock,
 * which this call holds until the process is launched, so the two cannot meet
 * half way; and the result it writes carries the token of this call's request
 * (service/record.h), so an earlier or later wake is not taken for this one.
 */

/* What a start has to say beside its return value. Zero-initialize it and
 * release it, both also after a failure. */
struct service_start_report {
    /* After HAMN_CONTROL_ADMISSION_REFUSED the JSON of admission_admit. */
    char *refusal;
    /* One object for each service that was opened first, in that order:
     * {"name", "result", "message"}. result is "unchanged" (it was registered
     * already), "registered" (it sleeps until a connection comes), "ready",
     * "refused" or "failed"; message says why for the last two and is null
     * otherwise. NULL when the service connects to none. */
    cJSON *targets;
    /* Sentences, or NULL for none. */
    cJSON *warnings;
};
void service_start_report_release(struct service_start_report *report);

/*
 * Returns 0 when the service runs and has answered; nothing was changed when
 * it ran before. Otherwise log_last_error() says why, and the value is
 *   HAMN_CONTROL_ADMISSION_REFUSED  the Mac has no room for it now;
 *   130  cancelled;
 *   1    any other failure, among them a deleted service, a missing converted
 *        image, an address that another program uses, and a service that did
 *        not answer.
 * After a failure a service that this call registered is not registered any
 * more, unless another vm start took it over meanwhile: one that restarted it,
 * whose result then is this call's too, or, after a vm stop, one that has
 * registered it anew, also only as a service that it connects to. One that was registered before stays asleep. Services it
 * connects to stay as they are either way, and their failures do not stop this
 * start.
 *
 * name is a valid profile name of a service. Call in a fresh, single-threaded
 * worker without any lock. The wait has no short deadline of its own, since the
 * process stops its clock while a target wakes; the whole call ends after two
 * minutes for each service it may have to wake and one more, in time that the
 * Mac is awake.
 */
int service_control_start(const char *name, struct service_start_report *report);

#endif
