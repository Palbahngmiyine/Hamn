#ifndef HAMN_SERVICE_CONTROL_H
#define HAMN_SERVICE_CONTROL_H

#include "core/lifecycle.h"
#include "core/profile.h"
#include "service/definition.h"

/*
 * vm stop, delete and reset of a service, and the end of registrations that
 * nothing needs any more. vm start is in service/start.h, vm apply in
 * service/prepare.h.
 *
 * Order (design 6.5): whoever wakes the service holds its lifecycle lock, so
 * its registration ends first, which cancels the wake; then the lock is taken,
 * and the registration ends again, since a vm start can have come between.
 * Only when launchd has no job and no process has a VM is anything removed.
 * Locks: registration (delete, purge, reset), lifecycle, mutation.
 *
 * All commands return 0; 130 when cancelled; 4 when another service connects
 * to one that is to be deleted; or 1; always with the reason in
 * log_last_error(). They work without a login session of the user. Every wait
 * can be cancelled and ends in time. Call in a fresh, single-threaded worker,
 * with a valid profile name and without any lock.
 */

/* The sentence for ~/.hamn/.services.json (service/record.h) when it cannot be
 * used, with the reason. Nothing repairs it unasked: it may be all that names a
 * job whose folder is gone. */
#define SERVICE_LIST_FORMAT \
    "cannot use the list of registered services: %s; if this stays so, remove " \
    "~/.hamn/.services.json and try again: services that have a folder are " \
    "found without it"

/* Whether a command for profile name is one for a service: its config.yaml
 * says so, or was damaged and the folder has files of a service
 * (service_kind_lost), or cannot be read and the name was registered with
 * launchd (service/record.h). Every other profile keeps to the path of Docker
 * VMs, which never asks launchd. Takes no lock and creates nothing; the
 * commands below look again once they hold the lock. */
int service_control_applies(const char *name);

/* Ends the registration and the VM. Fine for a service that is stopped. */
int service_control_stop(const char *name);

/* What the last command on a service, by its operation record, was for the
 * user: */
enum service_wish {
    SERVICE_WISH_NONE = 0, /* no command, another one, or one that failed */
    SERVICE_WISH_STOPPED,  /* vm stop or vm reset: the service is to be stopped */
    SERVICE_WISH_OPEN,     /* vm start of a service that connects to it, which
                            * let it sleep until a connection comes */
    SERVICE_WISH_AWAKE,    /* vm start: it is to run */
};
enum service_wish service_control_wish(const struct profile *handle);
/* The last phase of the operation of a start that only let it sleep. */
#define SERVICE_PHASE_REGISTERED "registered"

/* What the user has asked for since a process that replaces the service began
 * to look at it (service/replace.h). */
struct service_wishes {
    char seen[33]; /* operationId of the last operation that was looked at, ""
                    * for a vm start that had not ended at the beginning */
    enum service_wish last; /* the last one since the beginning */
};
/* What was asked for until now does not count, but a vm start that is under way
 * does once it succeeds. Before the state of the service is read, so that
 * nothing falls in between. */
void service_wishes_begin(const struct profile *handle,
                          struct service_wishes *wishes);
/* Looks again: before each operation_begin of this process, whose record hides
 * the one before, and then under the lifecycle lock. A vm stop that is under way
 * is the last wish, although it has no record yet. */
void service_wishes_read(const struct profile *handle,
                         struct service_wishes *wishes);

/* The first part of vm stop, for a caller that changes the service next: on 0
 * launchd does not know it, no process has a VM of it or its disks open, and
 * the caller holds the lifecycle lock and *mutation, which it releases with
 * profile_mutation_unlock and vm_lifecycle_lock_release, in that order. After
 * another value it holds none, and the service may be half way down. May be
 * called with the registration lock. */
int service_control_end(const char *name, struct vm_lifecycle_lock *lifecycle,
                        int *mutation);

/* Marks the service deleted, removes its root disk, which vm apply can make
 * again, and keeps config.yaml, logs and the data disk, whose path it says.
 * Also removes the converted image when nothing else uses it. */
int service_control_delete(const char *name);

/* Removes the whole directory, data disk included (core/purge.h). *absent is
 * set, with 0, when another purge has done that meanwhile. Works for a service
 * whose definition cannot be read, also while that of another cannot, which
 * refuses every other deletion: nobody can tell then whether it connects to
 * this one.
 * HAMN_CONTROL_STOP_UNCERTAIN: it is not known to be stopped, and nothing was
 * removed. */
int service_control_purge(const char *name, int *absent);

/* Puts a new root disk from the converted image in place of the present one;
 * the data disk stays. Refuses before it stops anything when that image is
 * gone or the service is deleted. Leaves the service stopped. */
int service_control_reset(const char *name);

/* For system uninstall. How many services this HOME has, those included that
 * only a registration is left of; or -1, also when that cannot be told. */
int service_control_count(void);

/* For system uninstall, before ~/.hamn is removed: ends every registration of
 * this HOME and its VM, and removes the files in ~/Library/LaunchAgents, not
 * those of another HOME. Without any service launchctl is not called. Returns
 * 0, 130 or 1.
 * So that nothing opens a service again before its files are gone, this process
 * keeps the registration lock and the lifecycle locks of the services in ended
 * until it exits, whatever the result: it must not ask for one of them again,
 * and has to remove the folders of these services before ~/.hamn/.locks.
 * Release the names with service_list_free. */
int service_control_end_all(struct service_list *ended);

/* Ends registrations whose service is gone: a name that launchd may know,
 * from ~/.hamn/.services.json or a file of this HOME in
 * ~/Library/LaunchAgents, without a config.yaml that says it is a service, or
 * with one that is deleted. Leaves one alone that another command works on or
 * whose config.yaml cannot be read or was damaged as above. Then removes the
 * boot kits that no version in use needs (service/bootkit.h). Called with
 * purge_sweep; reports with logmsg, changes no recorded error, and does nothing
 * for a user without services. */
void service_control_sweep(void);

#endif
