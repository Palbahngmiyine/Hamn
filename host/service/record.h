#ifndef HAMN_SERVICE_RECORD_H
#define HAMN_SERVICE_RECORD_H

#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

#include "core/admission.h"
#include "core/profile.h"
#include "service/definition.h"
#include "service/machine.h"

/*
 * What Hamn remembers about services beside their definition:
 *
 *   <dir>/service-result.json       how the last wake ended
 *   <dir>/service-admission.json    the admission limits of the last vm start
 *   <dir>/service-start.json        a vm start asks for a wake
 *   <dir>/service-replacement.json  the version that a vm apply --start may
 *                                   have to go back to
 *   <dir>/service-answered.json     while that is there: the last config.yaml
 *                                   that answered
 *   ~/.hamn/.services.json          the names that launchd may know
 *
 * and, empty, <dir>/service-stop.lock, which every vm stop locks.
 *
 * dir is a service's directory and exists. Each file is one JSON object with
 * "schemaVersion": 1, 0600, replaced atomically.
 *
 * Every reader returns 1 with the contents, 0 when there is no file, and -1
 * with errno and a reason in printable ASCII for one that cannot be read or is
 * not what a writer here makes: another owner, mode, size or version, an
 * unknown, missing or repeated member, a value out of range. The output is then
 * empty, never half filled. A wake goes on without such a file; what else to
 * do about it is said at each one.
 *
 * Writers return 0, or -1 with errno. Threads: no global state. Files of a
 * service have one writer at a time, which its lifecycle lock (or for the
 * replacement the registration lock) sees to.
 */

/* Whether a string of text, which is JSON, has an escaped NUL, where cJSON would
 * cut it without a word. */
int service_json_holds_nul(const char *text);

/* A process, so that a reused PID is not taken for it. */
struct service_process {
    pid_t pid;
    uint64_t start_sec, start_usec; /* of proc_start_identity */
};
int service_process_self(struct service_process *process);
/* 1 while that very process exists. */
int service_process_alive(const struct service_process *process);

/* ---- The result of a wake ---- */

#define SERVICE_DETAIL_CAP 512
/* 32 lower-case hex digits and the NUL. */
#define SERVICE_START_TOKEN_CAP 33
#define SERVICE_LISTENING_MAX 32

struct service_outcome {
    enum service_result result; /* not NONE */
    enum service_reason reason;
    int64_t time_ms;            /* when, since 1970 */
    struct service_process process; /* the service-run process */
    /* The token of the vm start that asked for this wake, or "" for a wake
     * that a connection, a login or an earlier failure brought about. */
    char request[SERVICE_START_TOKEN_CAP];
    /* What went wrong, for a person; "" for nothing to add. Text from a guest
     * is untrusted: the writer replaces what is not printable ASCII and cuts
     * the end. It must not hold a secret. */
    char detail[SERVICE_DETAIL_CAP];
    /* The service ended: its exit code (0 to 255), or the signal that ended
     * it (else 0), and whether the guest ran out of memory. */
    int exited;
    int exit_code, exit_signal, oom;
    /* For REFUSED the JSON object of admission_admit, or NULL. Owned after a
     * read, borrowed by the writer. */
    char *refusal;
    /* TCP ports that were open in the guest when it was not ready in time. */
    uint16_t listening[SERVICE_LISTENING_MAX];
    size_t listening_count;
    /* Failures in a row and the time of the last one, 0 and 0 for none. */
    unsigned failures;
    int64_t last_failure_ms;
};
void service_outcome_free(struct service_outcome *outcome);

/* Writes outcome. As in struct service_output, failures_changed says whether
 * outcome->failures is new (last_failure_ms becomes time_ms); when clear, the
 * two values come from the file, and from a damaged one they are lost. A
 * refusal that is too large or no JSON object is left out rather than losing
 * the result.
 * READY says that the config.yaml of dir has answered: the caller holds the
 * lifecycle lock since before it read that file. While a replacement is not
 * finished this is noted for service_replacement_settle, where no later result
 * and no service_outcome_reset takes it back; a note that cannot be written,
 * also not after the result, is only logged. */
int service_outcome_write(const char *dir,
                          const struct service_outcome *outcome,
                          int failures_changed);
int service_outcome_read(const char *dir, struct service_outcome *outcome,
                         char reason[SERVICE_REASON_CAP]);
/* What vm start does before a new attempt: no wait after failures any more,
 * and no old result that could be taken for the new one. */
int service_outcome_reset(const char *dir);

/* ---- The request of a start ---- */

/* launchd starts the process of a service also when nothing asked for its VM,
 * so vm start leaves a request before it registers or restarts the service,
 * and service-run takes it once it holds the lifecycle lock. The result that
 * carries its token is the answer; any other result is of another wake. */

/* Writes a request with a new random token, in place of an earlier one. The
 * caller holds the lifecycle lock. After -1 token is "", and a request may be
 * there. */
int service_start_request_write(const char *dir,
                                char token[SERVICE_START_TOKEN_CAP]);
/* 1 when a request is there, whatever it holds, 0 when none is, -1 with errno
 * when that cannot be told. Changes nothing and needs no lock. */
int service_start_request_present(const char *dir);
/* Removes the request: 1 with its token, 0 when none was there. -1 with errno
 * and "" for a damaged one, which is removed too, or when it could not be
 * removed; the wake goes on, but no vm start can recognize its result. The
 * caller holds the lifecycle lock. */
int service_start_request_take(const char *dir,
                               char token[SERVICE_START_TOKEN_CAP]);
/* What a vm start that gives up and vm stop do. 0 also without a request. */
int service_start_request_clear(const char *dir);

/* ---- A stop that is under way ---- */

/* vm stop ends a service before it can have the lifecycle lock, under which it
 * writes its operation record. Until then a lock of its own tells a replacement
 * (service/replace.h) that the user, and nothing else, has ended the service.
 * Any number of stops can hold it, and it goes with the process of a killed one.
 * It is a lock of fcntl, so that looking at it does not take it. */

/* Before anything is ended. Returns a descriptor for service_stop_end, or -1
 * with errno. The process holds it once at most and does not ask meanwhile
 * whether a stop is under way, which would end its hold. */
int service_stop_begin(const char *dir);
/* After the operation record was written, or when the stop has failed. Does
 * nothing for -1. */
void service_stop_end(int stop);
/* 1 while another process stops this service, otherwise 0, also when that
 * cannot be told. */
int service_stop_under_way(const char *dir);

/* ---- The admission limits of a start ---- */

/* A service-run process has the environment of launchd, not that of the shell
 * that ran vm start, so vm start stores its HAMN_ADMISSION_* variables. They
 * are kept as the text they had: core/admission.h reads and judges it. Stores
 * nothing, and removes an earlier file, when none is set. EINVAL with a reason
 * for a value that is longer than any valid one. */
#define SERVICE_ADMISSION_TEXT_MAX 128
int service_admission_store(const char *dir, char reason[SERVICE_REASON_CAP]);
/* 1 with the texts, or 0 when nothing is stored, and then every one is NULL:
 * both are for admission_limits_parse. After -1 the wake must fail rather than
 * run with limits that the user did not choose. */
struct service_admission {
    struct admission_settings settings; /* points into texts: do not copy */
    char texts[4][SERVICE_ADMISSION_TEXT_MAX + 1];
};
int service_admission_load(const char *dir, struct service_admission *stored,
                           char reason[SERVICE_REASON_CAP]);

/* ---- The names that launchd may know ---- */

/* Written before a registration and cleared after its end, so that uninstall
 * finds what is left even when a profile directory is gone. A name in it is a
 * hint, not proof. Adding a name creates the file and its lock; without
 * services there is neither, and removing the last name removes the file. The
 * lock (~/.hamn/.locks/.service-list.lock) is held only for the change and
 * inside of any other lock. Neither function changes a damaged file: -1 with
 * EINVAL and a reason. Both remove what a process that was killed while it
 * wrote the file has left beside it. */
int service_registered_add(const char *name, char reason[SERVICE_REASON_CAP]);
int service_registered_remove(const char *name,
                              char reason[SERVICE_REASON_CAP]);
/* names is sorted; release it with service_list_free. */
int service_registered_read(struct service_list *names,
                            char reason[SERVICE_REASON_CAP]);

/* ---- A replacement that is not finished ---- */

struct service_replacement {
    /* The version that answered last: the bytes of its config.yaml, secrets
     * included, and what they say. To go back, write the bytes to config.yaml
     * (fs_write_file_atomic, 0600). While the record exists, its root disk
     * and converted image are in use and must not be removed. */
    char *config; /* owned, with a terminating NUL */
    size_t config_length;
    struct service_definition previous; /* dir is set */
    int was_stopped; /* before the replacement: do not start it again */
    struct service_process process; /* the vm apply that replaces it */
};
void service_replacement_free(struct service_replacement *replacement);

/* Records the present config.yaml of service name as the version to go back to
 * and this process as the one that replaces it, before anything is stopped.
 * When a record is left from a process that ended, its version stays, since
 * the present one never answered; only the process changes, and was_stopped
 * when it is set now. EBUSY when that process is still there; EINVAL when the
 * record is damaged, which must not be overwritten because it may be the only
 * copy. The caller holds the registration lock. */
int service_replacement_begin(const char *name, int was_stopped,
                              char reason[SERVICE_REASON_CAP]);
/* For the process that began it: was_stopped becomes what is given, also 0.
 * Unless advanced is NULL, and when the present config.yaml has answered since
 * the version was recorded, that becomes the recorded one, and *advanced is 1,
 * else 0: so that no answer is missed, with the lifecycle lock held and the
 * service stopped. After -1 the record is as it was; EPERM when it is not that
 * of this process. */
int service_replacement_update(const char *name, int was_stopped, int *advanced,
                               char reason[SERVICE_REASON_CAP]);
int service_replacement_read(const char *name,
                             struct service_replacement *replacement,
                             char reason[SERVICE_REASON_CAP]);
/* The new version answered, or the previous one is back. Also removes what
 * service_outcome_write noted. */
int service_replacement_finish(const char *dir);
/* Finishes a replacement whose process has ended when the present config.yaml
 * has answered since, in whatever way it was woken and whatever became of it
 * later: that one is the last that answered now. Does nothing otherwise. To be
 * called before config.yaml is replaced; registration_held says whether the
 * caller holds the registration lock, which is taken here if there is something
 * to finish. 1 when the record was removed, else 0: service_settle
 * (service/prepare.h) then removes what it named. */
int service_replacement_settle(const char *name, int registration_held);

#endif
