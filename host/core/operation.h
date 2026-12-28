#ifndef HAMN_OPERATION_H
#define HAMN_OPERATION_H
#include "core/profile.h"
#include "cjson/cJSON.h"

/*
 * operation.json of a profile: what the last command that changed it was, how
 * far it came and how it ended (lastOperation in core/control.h). A process
 * has at most one operation at a time, between a begin that returned 0 and the
 * finish, and holds the mutation lock of the profile meanwhile.
 *
 * After a begin that returned 0 the operation is finished in any case, also
 * when a phase could not be written: only then can this process begin the next
 * one, on this or another profile. The reason of a failed begin is in
 * log_last_error(), and there is nothing to finish then.
 */

/* -1 with errno: EBUSY while another process, or this one, is at an operation.
 * One that this process has finished without being able to write that is no
 * hindrance; its outcome counts as unknown, like that of a process that was
 * killed. */
int operation_begin(const struct profile *profile, const char *name);
/* Logs and writes how far it came. -1 when it was not written: the caller goes
 * back or gives up, and finishes. These three and the finishes do nothing
 * without an operation. */
int operation_phase(const char *phase);
/* Likewise without a line and a write of its own: for the last phase of an
 * operation, which operation_finish writes. */
void operation_reached(const char *phase);
void operation_started_vm(void);
/* Ends the operation, whatever is returned: result, 130 when it was cancelled
 * and the profile restored, or -1 when a write of it failed. restored: the
 * profile is as before, or as wanted after 0. */
int operation_finish(int result, int restored);
int operation_finish_unchanged(int result);
#define OPERATION_RESTART_REQUIRED 3
int operation_restart_required(void);
/* The record as an object, null when there is none, or NULL with errno for one
 * that cannot be read or is damaged. "running" of a process that has ended is
 * shown as "outcomeUnknown" with "recoveryRequired". */
cJSON *operation_snapshot(const struct profile *profile);
#endif
