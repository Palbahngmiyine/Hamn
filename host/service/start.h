#ifndef HAMN_SERVICE_START_H
#define HAMN_SERVICE_START_H

#include "cjson/cJSON.h"
#include "service/control.h"
#include "service/record.h"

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
    /* How the wake of this call ended when it did not answer; result is NONE
     * when there is no such result. Its refusal is the one above. */
    struct service_outcome outcome;
    /* After 0: this call woke it, rather than finding it awake. */
    int launched;
    /* After a failure: another command, vm stop, ended the start, or with
     * wishes had stopped the service before it. */
    int stopped;
};
void service_start_report_release(struct service_start_report *report);

/*
 * Returns 0 when the service runs and has answered; nothing was changed when
 * it ran before. Otherwise log_last_error() says why, and the value is
 *   HAMN_CONTROL_ADMISSION_REFUSED  the Mac has no room for it now;
 *   130  cancelled;
 *   1    any other failure, among them a deleted service, a missing converted
 *        image, an address that another program uses, a service that did not
 *        answer, and one that was changed meanwhile: stopped and changed, or,
 *        for vm start, made to connect to other services than it opened.
 * After a failure a service that this call registered is not registered any
 * more, unless another vm start took it over meanwhile: one that restarted it,
 * whose result then is this call's too if it is of the same version, or, after
 * a vm stop, one that has registered it anew, also only as a service that it
 * connects to. One that was registered before stays asleep. Services it
 * connects to stay as they are either way, and their failures do not stop this
 * start.
 *
 * A replacement of the service that was interrupted ends when the version that
 * it put in place, and that this call opened, has answered.
 *
 * wishes is NULL for vm start. Otherwise this process replaces the service
 * (service/replace.h), and the operation has the name vm apply. The wishes are
 * read once more, and when the last one is that the service is to be stopped,
 * nothing is started: 1 with report->stopped. A vm stop that ends this start is
 * the last one in wishes when the call returns, also before that command has
 * its record.
 *
 * name is a valid profile name of a service. Call in a fresh, single-threaded
 * worker without any lock. The wait has no short deadline of its own, since the
 * process stops its clock while a target wakes; the whole call ends after two
 * minutes for each service it may have to wake and one more, in time that the
 * Mac is awake.
 */
int service_control_start(const char *name, struct service_wishes *wishes,
                          struct service_start_report *report);

/* For a service that this process replaces: registers it, so that a connection
 * wakes it, or launchd one that never sleeps, and does not wait for an answer.
 * What it connects to is not opened. The return values are those above;
 * *stopped is report->stopped with wishes. The caller may hold the
 * registration lock, as for service_control_start when this process has begun
 * a replacement of the service or none is recorded. */
int service_control_open(const char *name, struct service_wishes *wishes,
                         int *stopped);

#endif
