#ifndef HAMN_SERVICE_RUN_STEPS_H
#define HAMN_SERVICE_RUN_STEPS_H

#include <dispatch/dispatch.h>
#include <limits.h>
#include <stdint.h>

#include "core/admission.h"
#include "core/lifecycle.h"
#include "service/bootkit.h"
#include "service/definition.h"
#include "service/record.h"
#include "vmrun/owner.h"

/*
 * The steps of a wake that wait for locks, disks or other processes, which the
 * main queue of service-run must not. They run on one serial queue, called the
 * worker here, and only there; each returns 0, or -1 with a reason in printable
 * ASCII that holds no secret. The locks they take stay in struct
 * service_steps, so a step whose answer nobody wants any more leaves nothing
 * behind that service_steps_unlock, called after it, does not find.
 *
 * Whatever is waited for ends soon after proc_cancelled(), except for the boot
 * kit's lock (service/bootkit.h). A process may end in the middle of any step:
 * what the steps write is replaced atomically, and the kernel drops the locks.
 */

/* How long PREPARE waits for what an earlier VM of the service leaves behind,
 * each time in time awake. macOS keeps the disks of a process that was killed
 * open for some 0.3 s. */
#ifndef SERVICE_LEFTOVER_MS
#define SERVICE_LEFTOVER_MS 10000
#endif

struct service_steps {
    /* Set by the owner before the first step; name and dir only. */
    struct profile profile;
    struct service_address listen_address; /* what launchd handed over */
    char version[SERVICE_VERSION_CAP]; /* of the definition in use, or "" */

    int locked;
    struct vm_lifecycle_lock lock;
    struct admission_lock admission; /* fd -1: not held */
    char request[SERVICE_START_TOKEN_CAP];
};

/* What a VM is made of. */
struct service_boot {
    struct service_bootkit kit;
    char root_disk[PATH_MAX];
    char data_disk[PATH_MAX]; /* "" for none */
    char mac[18];
    unsigned cpus, mem_mib;
    unsigned port;
    unsigned idle_seconds;
    char *config; /* of service_guest_config */
    /* Of the same definition: for what the service prints, for what comes on
     * the kernel's console, and for what the guest says and a result keeps. */
    struct service_redactor *redactor, *console_redactor, *text_redactor;
};
/* NULL is allowed. */
void service_boot_free(struct service_boot *boot);

/* Takes the lifecycle lock within timeout_ms, awake, or until cancelled says
 * so, then the request of a vm start. *failures and *age_ms are the failure
 * history of the result file, 0 and 0 when it cannot be read. */
int service_steps_lock(struct service_steps *steps, int timeout_ms,
                       int (*cancelled)(void *context), void *context,
                       unsigned *failures, int64_t *age_ms,
                       char reason[SERVICE_REASON_CAP]);

/*
 * Waits, in time awake, until no process has the disk at path open for a VM.
 * macOS runs a VM in a process of its own, which holds an exclusive flock on
 * the disks and outlives an owner that was killed. Runs in any thread, and
 * ends early after proc_cancelled(). -1 with errno and a reason: ENOENT when
 * there is no such file, EWOULDBLOCK when it is still in use.
 */
int service_disk_wait_free(const char *path, int timeout_ms,
                           char reason[SERVICE_REASON_CAP]);

/*
 * Waits until logs, the consoles of this process's last VM, are closed, no
 * process owns a VM of the service and no one has its disks open; removes what
 * a killed owner left; and reads all that the VM needs. A definition other
 * than steps->version sets *replaced: this process has the wrong targets and
 * perhaps the wrong address, and must end.
 */
int service_steps_prepare(struct service_steps *steps, dispatch_group_t logs,
                          struct service_boot **boot, int *replaced,
                          char reason[SERVICE_REASON_CAP]);

/* admission_admit with the limits that vm start stored: 0, ADMISSION_REFUSED
 * with *refusal for the caller to free with cJSON_free, or -1. */
int service_steps_admit(struct service_steps *steps, unsigned cpus,
                        unsigned mem_mib, char **refusal,
                        char reason[SERVICE_REASON_CAP]);
void service_steps_admitted(struct service_steps *steps);

/* The identity files; owner is not used by another thread meanwhile. */
int service_steps_identify(struct vm_owner *owner, const char *pidfile,
                           const char *identity_file,
                           char reason[SERVICE_REASON_CAP]);

/* Completes outcome with the request, the time and this process, and writes
 * it. A failure is logged: the wake goes on. */
void service_steps_record(struct service_steps *steps,
                          struct service_outcome *outcome,
                          int failures_changed);

/* Releases both locks, those that are held. */
void service_steps_unlock(struct service_steps *steps);

#endif
