#ifndef HAMN_CONTROL_H
#define HAMN_CONTROL_H

/* Call only in a fresh, single-threaded worker process. The caller owns the
 * returned UTF-8 JSON and must release it with hamn_control_free().
 *
 * A call that needs the stored configuration of its profile and cannot read
 * it changes nothing in the profile and says why through log_last_error():
 * "profile <name> does not exist" when there is no config.yaml, and otherwise
 * "cannot read the configuration of profile <name>: <reason>" with the rule
 * the file breaks (core/profile.h). */

/* The status of profile, or the list of all profiles when profile is NULL.
 * Returns 0 with *result owning the JSON, or -1 with *result NULL. The call
 * first forgets the reason an earlier call recorded. After -1,
 * log_last_error() holds the sentence above for a profile that cannot be
 * read and the complaint about a state file that cannot be read; for any
 * other failure it is empty and errno holds the error. The sentence is
 * recorded without being printed.
 *
 * The list has one object per directory under ~/.hamn that holds a
 * config.yaml and no marker of a deleted profile. A profile whose
 * config.yaml cannot be read does not fail the list: its object holds only
 * "name", "state" (of its VM, which can run), "directory" and
 * "configurationError", the reason, and that of a service "kind" besides,
 * with the state of service/observe.h. The list still fails as a whole when
 * ~/.hamn or a profile directory is not this user's alone, when a profile
 * directory cannot be entered, when a state file or a deletion marker is
 * not what it should be, and when memory or descriptors run out.
 *
 * The object of a service (kind: Service) is that of service_row in the list,
 * and of service_status with "hostFreeMiB" and "lastOperation" besides as the
 * status (both in service/observe.h). It has "kind"; the object of a Docker
 * profile has not. Neither call wakes a service or puts off its sleep. A
 * service without a process costs one run of launchctl, which no Docker
 * profile does.
 *
 * The status of one profile runs neither sweep below. The list is not a
 * pure read:
 * before it lists, the call permanently deletes, with its disk and Docker
 * data, each profile that vm up made (one with a workspace record) whose
 * recorded workspace path no longer exists and whose VM is known to be
 * stopped (workspace_sweep in core/workspace.h); then it removes what
 * interrupted purges left (purge_sweep in core/purge.h). It changes no other
 * profile, and neither step ever fails the list. Callers still treat the
 * list as a query that needs no confirmation. */
/* "lastOperation" is null, or the last command that changed the profile
 * (core/operation.h): "operation" is its name, "status" one of running,
 * completed, failed, cancelled, outcomeUnknown and restartRequired, "phase" how
 * far it came, "error" and "exitCode" how it ended. "startedVm" of a Docker
 * profile says that the command launched the VM; a service has no such member,
 * since launchd starts its process, and that starts the VM.
 * The phase of a completed command on a service is what was reached:
 *   vm start  "launched" (its process is to wake it; lastResult says how that
 *             ended, and a failure takes the registration back), "running" (it
 *             ran already) or "registered" (as a service that another one
 *             connects to: it sleeps until a connection comes);
 *   vm stop   "stopped";
 *   vm reset  "root-disk-replaced";
 *   vm apply  the steps of --start: "stopped", then "launched", and on the way
 *             back "previous-version-restored" before the start of that one.
 *             Without a version to go back to it has the one step vm start.
 * After failed or cancelled it is the step that did not succeed: "preparing",
 * or "launching" for the call to launchd. */
int hamn_control_query(const char *profile, char **result);
/* Read-only vm access. Borrow at most one selector: a profile name or an
 * absolute directory owned by this user. With neither, list all non-deleted
 * profiles. Match directories against verified workspace roots (including
 * descendants), or configured host shares for profiles without a record.
 * Return 0 with an owned JSON array, empty for no matches, 2 for invalid
 * input or -1 on failure (*result NULL). Rows have the verified workspace
 * path (null otherwise), verification status, VM state and configured resources, or
 * configurationError when unreadable. The caller queries Docker separately.
 * A service VM has no Docker: services are left out, and the profile of one is
 * refused with 2 and the reason in log_last_error().
 * No sweep, profile writes or identity recovery. No lifecycle lock: the
 * worker deadline bounds the snapshot and a concurrent change can date it. */
int hamn_control_access(const char *profile, const char *path, char **result);
/* 1 when the config.yaml of profile says that it is a service, or lost its kind
 * and the folder has files of one (service_kind_lost); 0 when not, or when that
 * cannot be told. Only reads and keeps no state, so unlike the other calls it
 * may run in any thread of the frontend. */
int hamn_control_is_service(const char *profile);
/* vm logs: the last `lines` (1 to 10000) lines that a service printed, also
 * when it is stopped or asleep. 0 with *result owning {"profile", "lines",
 * "truncated"} (service/log_tail.h, which says what a line can hold), without
 * the values of secretEnv. They are in the definition, so nothing is shown when
 * that cannot be read, and the reason names the folder of the log;
 * otherwise *result is NULL, log_last_error() says why, and the value is 2 for
 * invalid arguments and for a Docker profile, and 1 for any other failure.
 * Changes nothing, takes no lock and does not wake the service. */
int hamn_control_logs(const char *profile, unsigned lines, char **result);
/* vm schema: 0 with *result owning the JSON of service/schema.h, or 1 without
 * memory. Needs neither HOME nor a profile, and changes nothing. */
int hamn_control_schema(char **result);
void hamn_control_free(char *result);
/* Start the VM of profile, or bring a running one back to ready. A zero
 * resource keeps the profile's value. Returns 0; 2 for invalid arguments;
 * HAMN_CONTROL_GUEST_FILESYSTEM_DAMAGED when the guest root filesystem is
 * damaged (core/guest_filesystem.h): the start wrote nothing in the guest,
 * stopped again a VM it booted and left a VM that was running as it was,
 * and the status reports the damage as guestFilesystem; 130 when cancelled
 * with the VM restored; and 1 or -1 for any other failure, after which the
 * operation record says whether the outcome is known. A damage found while
 * the VM this start booted could not be stopped is such a failure. An
 * earlier operation whose outcome is unknown stays unknown in the record
 * after any failure. A profile that sets rosetta: true (core/profile.h) is
 * refused with 1 before anything changes.
 *
 * A start that would launch a VM first asks admission (core/admission.h)
 * whether the host can take it, before it changes the VM, its configuration
 * or its disk. HAMN_CONTROL_ADMISSION_REFUSED: the host could not, nothing
 * was started, *refusal owns the refusal JSON that admission_admit
 * describes (release it with hamn_control_free), and log_last_error() says
 * the same in a sentence. refusal must not be NULL; *refusal is NULL after
 * every other return for a Docker VM.
 *
 * A service takes no resources here: any other than 0 is refused with 1. Its
 * returns are those of service_control_start (service/start.h). *refusal can
 * then own JSON after every return: after 0 the vm status of the service,
 * after HAMN_CONTROL_ADMISSION_REFUSED the refusal, after another failure an
 * object of its own, each with "startedTargets", what became of each service
 * that was opened first, and "warnings", as in struct service_start_report.
 * Without either it is NULL, or the bare refusal. */
#define HAMN_CONTROL_GUEST_FILESYSTEM_DAMAGED 6
#define HAMN_CONTROL_ADMISSION_REFUSED 7
int hamn_control_start(const char *profile, unsigned cpus,
                       unsigned memory_gib, unsigned disk_gib,
                       char **refusal);
/* For Docker profiles only: a service is refused with 1, and vm apply changes
 * it. A zero resource keeps the profile's value. rosetta is -1 to keep the
 * setting or 0 to clear the rosetta: true that an earlier Hamn stored
 * (core/profile.h). Returns 0; 2 for invalid arguments, rosetta 1 included,
 * since Rosetta support was removed; 4 when create finds that the profile
 * exists; and 1 for any other failure, a stored rosetta: true that the call
 * would keep included. */
int hamn_control_configure(const char *profile, unsigned cpus,
                           unsigned memory_gib, unsigned disk_gib, int create,
                           int rosetta);
/* vm apply. Every string is borrowed and NUL-terminated for the call. */
struct hamn_control_apply_request {
    const char *profile; /* must be the name in the definition */
    /* The definition file: a regular file of at most 65536 bytes, resolved
     * against the working directory. */
    const char *path;
    int dry_run;         /* boolean */
    /* Boolean, for kind: Service: replace the running version by this one,
     * start it, and go back to the old one when it does not answer. A dry run
     * says the same with and without it. */
    int start;
    /* "sha256:<64 hex digits>" of the image that was built for the definition
     * and is still in the Docker VM image.profile. NULL: find the image that
     * image.reference names; a definition with image.build is refused with 2
     * then, except in a dry run. */
    const char *image_id;
    /* "version" of the dry run that the caller worked from, "" when it was
     * null: refused with 4 when another command changed the service since.
     * NULL: do not compare. */
    const char *expected_version;
    /* "definitionVersion" of that dry run: refused with 4 when the file holds
     * other bytes now. NULL: do not compare. */
    const char *definition_version;
    /* What is left of the command's time limit at the call, in seconds. Only
     * read with start. The caller sends SIGTERM when it is over and then waits
     * for this call without a limit. */
    unsigned remaining_seconds;
};
/* Make the stored configuration of a profile equal to the profile definition
 * file at path: create the profile when it does not exist, replace
 * config.yaml when its settings differ, and do nothing when they are equal.
 * The definition is the whole configuration (core/profile.h describes it)
 * and must name profile. Without start, never starts, stops or signals a VM.
 * With dry_run the call reports what it would do and creates, writes and
 * locks nothing, and does not look at the VM.
 *
 * Returns 0 with *result owning the UTF-8 JSON object {"profile", "action",
 * "changes", "dryRun"}; release it with hamn_control_free. action is
 * "create", "configure" or "none". changes lists the settings that a
 * "configure" replaces: {"key", "from", "to"} for a number or a boolean and
 * {"key"} alone for docker.daemonJson, mounts and provision. Otherwise
 * log_last_error() says why, *result is NULL for a kind: Profile (for a
 * service see below), and the value is:
 *   2    the arguments, the file or the definition are refused, start for a
 *        kind: Profile included; nothing
 *        under ~/.hamn was created or changed, not even a lock file;
 *   4    the state of the profile forbids the change: its VM is running, it
 *        is deleted, its directory holds other files but no config.yaml, or
 *        the disk would shrink;
 *   130  the call was cancelled while it waited for the profile's lifecycle
 *        lock, and gave up before any write once it held the lock;
 *   1    any other failure;
 *   5    the call cannot say what config.yaml holds: the write was not
 *        confirmed durable, the file could not be read back after a failed
 *        write, or the result could not be built after the write. The file
 *        can hold the new settings.
 * After 1, 2, 4 and 130 config.yaml holds what it held before. A directory
 * without config.yaml that holds nothing but what an interrupted or refused
 * creation leaves (the temporary file of a configuration write; the
 * operation record, state file and port forwarding locks of a first start)
 * counts as no profile, and the profile is created in it.
 *
 * Equal settings need no lock: such a call succeeds while the VM runs or
 * another operation holds the profile. A change takes the lifecycle lock,
 * then the mutation lock, and requires a VM that is known to be stopped.
 *
 * ---- A definition of kind Service ----
 *
 * makes a service: service_apply in core/apply.h has the members that its
 * result has besides, and what the return values mean without start.
 * With start, service/replace.h says what is replaced when, and
 *   0    the service runs with this definition and has answered. The result
 *        has "started": false when it ran so before and nothing was done;
 *        "address", spec.listen as vm status has it ("127.0.0.1:8080"), or null
 *        when only services that connect to it reach it; and "startedTargets"
 *        as vm start has (service/start.h);
 *   HAMN_CONTROL_ADMISSION_REFUSED  the Mac has no room for it. The details
 *        have the members of the refusal (admission_admit) besides;
 *   4    also when another vm apply --start of this service is at work;
 *   130  cancelled or out of time: the service is as it was, or was brought
 *        back;
 *   1    any other failure: likewise;
 *   5    the previous version could not be brought back, or that cannot be
 *        confirmed. vm status shows the unfinished replacement.
 * A result, and the details of a failure, can have "warnings", an array of
 * sentences.
 *
 * The result of a dry run also has
 *   "image": {"id": "sha256:..." or null, "checked": bool, "reason": string or
 *        null}. checked: the Docker VM was asked, and id is what
 *        image.reference means now. Otherwise reason says why it is not known:
 *        the Docker VM is off, or the image would have to be built first. An
 *        image_id in the request is taken as it is, unchecked. An image that
 *        was asked for and is refused (not there, another platform, no command)
 *        has checked true, id null and the reason: the call still returns 0;
 *   "rootDisk": "created" for a new or deleted service; else "kept" or
 *        "replaced", with every file on it, or "unknown" when image.id decides
 *        and is null;
 *   "definition", which holds the values of image.build.args: do not print
 *        those;
 *   "definitionVersion", the SHA-256 of the definition file as it is, for
 *        definition_version of the call that follows, also for image.build. It
 *        is no version of the stored definition: that is "version" here,
 *        and "definitionVersion" in vm status. As expected_version it equals
 *        none, so that a call which mixes them up is refused with 4.
 * It asks a Docker VM that runs, for at most a minute, and never starts one.
 *
 * After a failure for a service *result owns the details, at most 64 KiB, or
 * is NULL without memory:
 *   "stage"    "definition" (the file, its rules, the state of this Mac),
 *              "convert" (finding the image and making the disks), "stop"
 *              (up to the end of the old version: room, time, the stop itself)
 *              or "start";
 *   "rolledBack"  null: the service was not stopped and is as it was, or it is
 *              a new one, or a start of what was stored already, without a
 *              version to go back to. true: the previous version is back.
 *              false: that failed or is not certain, see 5;
 *   "previousRunning"  with rolledBack true: true when the previous version
 *              answers again or sleeps as before, false when it is stopped: as
 *              it was, because of a vm stop meanwhile, or because the Mac has
 *              no room for it now, which log_last_error() says. null when it
 *              never sleeps and did not answer before either: launchd starts
 *              it again and again, as it did. Otherwise null;
 *   "output"   the last lines that the failed version printed, at most 50 and
 *              16 KiB, printable, with the values of secretEnv, both the
 *              stored and the new ones, and those that the environment has of
 *              image.build.secrets, replaced by "[redacted]"; [] for none;
 *   "waitedForPort", "listening"  when it was not ready in time: the port, and
 *              those that were open in the VM; otherwise null and [];
 *   "exitCode", "exitSignal", "oom"  when it ended by itself: one of the first
 *              two is null; otherwise null, null and false;
 *   "dataDiskNotRolledBack"  true when a version was replaced or started that
 *              has a data disk: what it wrote there stays. */
int hamn_control_apply(const struct hamn_control_apply_request *request,
                       char **result);
int hamn_control_stop(const char *profile);
int hamn_control_delete(const char *profile);
/* Delete profile permanently: stop its VM, then remove ~/.hamn/<profile>
 * with its disk, configuration, keys, logs and Docker data, as
 * core/purge.h describes. Shared host directories are not touched. A
 * soft-deleted profile is purged all the same, and a directory without
 * config.yaml is purged as a profile with the default settings. A service is
 * purged with its launchd registration, its converted image if no other uses
 * it, and all of the above. Every call
 * first removes what interrupted purges left (purge_sweep). profile is a
 * borrowed NUL-terminated string; absent is written on every return.
 *
 * Returns 0 once the directory is gone, with *absent 1 when there was no
 * ~/.hamn/<profile> to begin with: such a call creates, locks and changes
 * nothing, so a repeated purge has no effect. Otherwise *absent is 0,
 * log_last_error() says why, and the value is:
 *   2  profile is not a profile name, or absent is NULL;
 *   HAMN_CONTROL_STOP_UNCERTAIN  the VM or its host port forwards are not
 *      known to be stopped: nothing was deleted and the state of the VM is
 *      unknown, as when vm delete refuses for the same reason;
 *   4  other services connect to this one, and nothing was changed;
 *   130  cancelled before anything was deleted; a service may be stopped;
 *   1  any other failure. The configuration cannot be read (the sentences
 *      of the note above), another mutation holds the profile, or its
 *      directory could not be moved aside: nothing was deleted. Or the
 *      directory was moved aside and not entirely removed: the profile no
 *      longer exists, and the next vm list or purge removes what is left.
 *
 * Takes the lifecycle lock, waiting for it, then the mutation lock, which
 * it does not wait for. Both lock files stay, empty and reused by a later
 * profile of the same name: ~/.hamn/.locks/<profile>.lock and
 * ~/.hamn/.<profile>-mutation.lock. A process locks the file it opened, and
 * neither lock checks afterwards that the path still names that file. If a
 * purge removed a lock file while another process waited on it, that
 * process would get the removed file while a third created and locked a
 * new one at the same path, and both would own the profile. Released Hamn
 * binaries, which an open TUI can keep running after an upgrade, lock this
 * way, so no order of removal is safe. */
#define HAMN_CONTROL_STOP_UNCERTAIN 5
int hamn_control_purge(const char *profile, int *absent);
/* vm up: start the VM of the workspace directory at path, creating its
 * ephemeral profile first when it has none (core/workspace.h names the
 * profile and describes its record). path is a borrowed NUL-terminated
 * absolute path; a zero resource keeps the profile's value, as for
 * hamn_control_start; git_mount is 1 to share the workspace's common git
 * directory and 0 not to.
 *
 * A new profile has the default settings and the requested resources,
 * except that the home directory is not shared: the workspace is shared
 * writable at its own path, then its common git directory, when git_mount
 * is set and it can be found, read-only at its own path. One that cannot
 * be found is a warning, not a failure. A profile that has the record of
 * this workspace is started as hamn_control_start starts it, with the
 * mounts it was created with.
 *
 * Returns the values of hamn_control_start, and
 *   2  path is not an absolute path to a directory of this user, or a
 *      profile cannot store its path: nothing under ~/.hamn was created;
 *   4  the profile exists without the record of this workspace, it has the
 *      record of another directory (also one that was at the same path
 *      before), or git_mount is 0 and it shares a git directory: nothing
 *      was changed;
 *   130  also when the call was cancelled while it waited for the lifecycle
 *      lock: it gave up before any change once it held the lock.
 * On HAMN_CONTROL_ADMISSION_REFUSED *result owns the refusal, as for
 * hamn_control_start. After every other return that found the workspace
 * *result owns {"profile","workspace"}: the profile's name and the
 * workspace's path. Release it with hamn_control_free; it is NULL
 * otherwise. When this call created the profile and its start does not
 * return 0, or its configuration write was not confirmed (1), the call
 * deletes the profile again (hamn_control_purge) and log_last_error() says
 * so after the reason: a refused or failed vm up leaves no profile
 * directory it made. Only its lock files stay, as after a purge.
 *
 * Holds the profile's lifecycle lock, waiting for it, from before it reads
 * the profile until its start, and that deletion, end. Before it waits for
 * that lock, and once the arguments are accepted, it purges the ephemeral
 * profiles of other workspaces that are gone (workspace_sweep in
 * core/workspace.h), whatever it then returns; "nothing was changed" above
 * speaks of this workspace's profile. */
int hamn_control_up(const char *path, unsigned cpus, unsigned memory_gib,
                    unsigned disk_gib, int git_mount, char **result);
/* vm down: stop the VM of the workspace directory at path when purge is 0,
 * as hamn_control_stop; purge it when purge is 1, as hamn_control_purge,
 * including the removal of what interrupted purges left. Only a profile with
 * the record of this workspace is stopped or purged. path is as for
 * hamn_control_up; absent and result are written on every return.
 *
 * Returns the values of hamn_control_stop or hamn_control_purge, and 2 and
 * 4 as hamn_control_up, after which nothing was changed. When the
 * workspace has no profile, a purge returns 0 with *absent 1 and creates,
 * locks and changes nothing, and a stop returns 1. *result owns
 * {"profile","workspace"} as for hamn_control_up once the workspace was
 * found, and is NULL otherwise. */
int hamn_control_down(const char *path, int purge, int *absent,
                      char **result);
/* Replace the VM disk of an existing profile: stop its VM, then delete
 * disk.img and what belongs to that disk (its EFI variables, the marker of
 * the guest deployment it received and the record of its damage). The next
 * start creates a new disk from the signed guest image. Everything inside
 * the VM is lost; config.yaml, the SSH key, the MAC address, the seed and
 * the logs stay. A profile without a disk is reset all the same.
 *
 * Returns 0, 2 for an invalid name, and 1 for any other failure, with the
 * reason in log_last_error(). The disk is deleted only after the VM is
 * known to be stopped: when vm stop fails the operation record says
 * outcomeUnknown and nothing is deleted. A removal that fails leaves the
 * files after it, and a retry continues. A completed reset also settles an
 * earlier operation whose outcome was unknown: no guest state of it is left.
 * Takes the lifecycle lock, then the mutation lock. */
int hamn_control_reset(const char *profile);
/* Write a new archive for a bug report to path, or below ~/.hamn/diagnostics
 * when path is NULL: allowlisted metadata, and the redacted last 128 KiB of
 * each log. Never replaces a file. Of a service it holds status.json (its vm
 * status, with the last result), operation.json, logs/serial.log and
 * logs/service-run.log, and nothing that can hold a value of its env, its
 * secrets or what it printed: not logs/service.log, config.yaml or the
 * replacement record. When the definition of a service cannot be read, its
 * status holds only "kind", "name", "state" and "configurationError", the
 * sentence with which vm status fails, and operation.json is null. Returns 0 with *result owning the JSON that names the archive, or 1
 * with the reason in log_last_error(). */
int hamn_control_diagnostics(const char *profile, const char *path, char **result);
/* manifest is optional borrowed NUL-terminated UTF-8. check_only and force are
 * booleans and cannot both be true. Result owns at most 16 KiB of UTF-8 JSON;
 * release with hamn_control_free. Call in the fresh core worker only. Checks do
 * not acquire payloads or repair journals. Mutations require a managed symlink. */
int hamn_control_upgrade(const char *manifest, int check_only, int force,
                         char **result);
int hamn_control_uninstall(int confirmed);
/* The build's release version: a static NUL-terminated ASCII string, valid for
 * the whole process. Unlike the calls above, safe from any process or thread. */
const char *hamn_version(void);

#endif
