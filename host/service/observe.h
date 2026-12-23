#ifndef HAMN_SERVICE_OBSERVE_H
#define HAMN_SERVICE_OBSERVE_H

#include "cjson/cJSON.h"
#include "core/admission.h"
#include "core/profile.h"
#include "service/definition.h"

/*
 * What vm list and vm status tell about a service, read without
 * changing it: nothing here writes a file of a service, takes a lock, starts
 * a process of it, or connects to its address or its mesh.sock, which would
 * wake it or put off its sleep. The control socket of a running one is asked,
 * and launchctl about one without a process.
 *
 * Text that a guest had a hand in is taken only where a contract makes it
 * printable (service/record.h), as one of a few words, or as a valid name.
 * No value of env, args, command, a build argument or a secret is in any
 * result.
 *
 * Threads: no global state besides log_last_error(). Times are milliseconds
 * since 1970. An answer can be out of date when it is returned.
 */

/* The word for the state of a service, a constant:
 *   "stopped"   launchd does not know it; connections are refused
 *   "asleep"    registered, and no process of it has a VM; one connection
 *               wakes it. Also while a process refuses or fails wakes.
 *   "starting", "running", "stopping"   its process has a VM and says so
 *   "unknown"   none of these is certain
 * profile needs only name and dir. Takes up to 1 s when a process does not
 * answer, and one run of launchctl for a service without a process. */
const char *service_state_word(const struct profile *profile);

/* The host for the question whether a wake would be admitted, measured at
 * most once however many services ask. Zero-initialize it, and release it. */
struct service_host {
    int measured;
    struct admission_snapshot snapshot;
};
void service_host_release(struct service_host *host);

/*
 * The row of service name in vm list, which the caller deletes. NULL with
 * errno and reason when its definition cannot be read (service_definition_read)
 * or memory runs out (ENOMEM). Its members:
 *   "kind"        "Service"; the rows of Docker profiles have no "kind"
 *   "name", "state" (above), "directory"
 *   "address"     "127.0.0.1:8080", or null when only services may connect
 *   "protocol"    "http", "tcp" or null
 *   "port"        in the VM
 *   "image"       {"profile", "reference" or "build": {"context",
 *                 "dockerfile"}, "id"}
 *   "cpus", "memoryMiB", "rootGiB"
 *   "idleSeconds" null when it never sleeps
 *   "atLogin"
 *   "data"        {"mountPoint", "sizeGiB", "path"} of the data disk, or null
 *   "connects"    the names of its targets
 *   "openConnections", "lastActivityMs", "readySinceMs"
 *                 why it is awake, or null when its process did not tell
 *   "wake"        whether a wake would be admitted now with the limits of the
 *                 last vm start: {"admitted", "reasons", "runningMemoryMiB",
 *                 "totalMemoryMiB"} with the codes of admission_admit, or
 *                 programMissing when the hamn that launchd would start is not
 *                 there (service_job_program_gone), and null for what cannot
 *                 be measured; {"error"} when the limits cannot be read;
 *                 null for a service that has a VM or may have one
 *   "lastResult"  how the last wake ended, or null: {"result", "reason",
 *                 "timeMs", "message", "exitCode", "signal", "outOfMemory",
 *                 "listeningPorts", "failures", "lastFailureMs"}. result and
 *                 reason are the words of service/record.h, message is a
 *                 sentence. {"error"} for a record that cannot be read.
 */
cJSON *service_row(const char *name, struct service_host *host,
                   char reason[SERVICE_REASON_CAP]);

/*
 * The same for vm status, with these members besides:
 *   "definitionVersion"  of the config.yaml that was read
 *   "definition"  service_definition_json, but "image.build.args" is an array
 *                 of names
 *   "limits"      the admission limits in effect, as in the refusal of
 *                 admission_admit, or null when they cannot be read
 *   "targets"     one for each of connects: {"name", "state", "address",
 *                 "openConnections", "totalConnections", "failedConnections",
 *                 "lastActivityMs", "lastFailure"}. state is also "missing"
 *                 for a name that is no service any more. The counts are of
 *                 this run and null without one.
 *   "from"        the services with an open connection to this one:
 *                 {"name", "openConnections"}; null when not told
 *   "usedBy"      the services that connect to this one, or null when a
 *                 profile that cannot be read might be one
 *   "replacement" null, or a vm apply --start that is not finished: {"error"},
 *                 or {"active": its process still runs, "wasStopped",
 *                 "previousImageId"}
 * and lastResult has "detail" and "refusal", an object or null.
 */
cJSON *service_status(const char *name, char reason[SERVICE_REASON_CAP]);

#endif
