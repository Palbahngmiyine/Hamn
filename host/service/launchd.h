#ifndef HAMN_SERVICE_LAUNCHD_H
#define HAMN_SERVICE_LAUNCHD_H

/*
 * launchd holds the addresses of a service open while no process of it runs,
 * starts one `hamn service-run` when a connection comes, and stops it when the
 * registration ends. This is the only file that knows how: the property list,
 * the calls of launchctl, and the sockets that a started process takes over.
 *
 * What launchd does and does not say (observed on macOS 27.2.1, not all of it
 * documented): it registers a job although its port is taken or a file is in
 * the way of its Unix socket; the Unix socket appears only some time after
 * `bootstrap` has returned; `bootout` returns while the process still runs,
 * and until that has ended the same job cannot be registered again. And it
 * starts the process of every service once at registration, sleeping or not, to
 * make the Unix socket: a process may find that no connection waits.
 * So every step below is checked by what it should have done.
 *
 * Functions that change launchd or files are called by one process at a time
 * for one service: the caller holds its lifecycle lock, except for the first
 * service_job_unregister of a stop, which comes before the lock because a
 * wake holds that. Failures return -1 with errno and the reason in
 * log_last_error(). Waits end with ETIMEDOUT, and with ECANCELED on
 * proc_cancelled(). launchctl's own output is never shown or relied on, except
 * for the PID that kickstart prints.
 */

#include <limits.h>
#include <sys/types.h>

#include "core/profile.h"
#include "service/definition.h"

/* 8 lower-case hex digits and the NUL. */
#define SERVICE_HOME_HASH_CAP 9

/* The start of SHA-256 of HOME with its symbolic links followed. It keeps the
 * services of two HOMEs apart in launchd, which knows one list per user, and
 * a service-run whose argument differs from its own HOME's must do nothing. */
int service_home_hash(char hash[SERVICE_HOME_HASH_CAP]);

/* Which job of launchd a service is, and where its files are. */
struct service_job {
    char name[PROFILE_NAME_CAP];
    char hash[SERVICE_HOME_HASH_CAP];
    char label[128];                 /* dev.hamn.service.<hash>.<name> */
    char home[PROFILE_PATH_CAP];     /* HOME as it is set now */
    char plist[PROFILE_PATH_CAP];       /* ~/.hamn/<name>/service.plist */
    char login_plist[PROFILE_PATH_CAP]; /* ~/Library/LaunchAgents/<label>.plist */
    char logs[PROFILE_PATH_CAP];     /* ~/.hamn/<name>/logs */
    char log[PROFILE_PATH_CAP];      /* logs/service-run.log */
    char mesh[PROFILE_PATH_CAP];     /* ~/.hamn/<name>/mesh.sock */

    /* "launchctl", found through PATH, and "gui/<uid>". A test sets its own
     * before it calls anything else. */
    const char *launchctl;
    char domain[32];
};

/* Fills *job for service name of the current HOME; touches nothing. A name of
 * a profile that is gone is fine, so that its registration can be ended. Fails
 * with ENAMETOOLONG when a path of it does not fit, and with hamn_home's errno
 * when ~/.hamn cannot be used. */
int service_job_init(struct service_job *job, const char *name);

/* The names in the property lists in ~/Library/LaunchAgents that belong to this
 * HOME, by the hash in their file names; those of another HOME are not among
 * them. Reads the folder only. Release names with service_list_free, also
 * after a failure, which is not logged and leaves those that were found; no
 * folder is an empty list. */
int service_job_login_names(struct service_list *names);

struct service_job_settings {
    /* BINDIR/hamn: absolute, and the link that an upgrade changes. */
    const char *program;
    /* NULL when only other services may connect. */
    const struct service_address *listen;
    /* The service never sleeps: launchd starts it again whenever it ends. */
    int always_on;
    /* launchd registers it at every login too. */
    int at_login;
};

/* The property list, an XML text that the caller frees. It holds no setting of
 * the service but its address, and of the environment only HOME. NULL with
 * EINVAL for a path that is not absolute UTF-8 without control characters. */
char *service_job_plist(const struct service_job *job,
                        const struct service_job_settings *settings);

/* 1 registered, 0 not, -1 when launchctl cannot tell. Without a graphical login
 * session of the user nothing is registered. Says nothing about a process: a
 * service that sleeps is registered. */
int service_job_registered(const struct service_job *job);

/* 1 with the path when the program that the property list of a registered
 * service names is not there: launchd keeps the socket then, but can start no
 * process for it. 0 when it is there, or when no list can be read. */
int service_job_program_gone(const struct service_job *job,
                             char program[PATH_MAX]);

/* How long launchd lets the process run on after SIGTERM before it kills it. A
 * process stops its guest within that time (service/machine.h). */
#define SERVICE_JOB_EXIT_SEC 30

/*
 * Writes the property list (0600, replaced atomically) to login_plist when
 * at_login is set and otherwise to plist, removes the other one, makes the
 * log's directory, and registers the service, which must not be registered
 * (EEXIST). The profile's directory must exist, and nothing but a socket may
 * be at mesh (EEXIST); a socket is one that nobody serves any more and is
 * replaced. Returns 0 once the new mesh.sock is there. After a failure the
 * service is not registered and no property list is left; the reason says so
 * when even that could not be reached. errno is EIDRM when a stop, which does
 * not wait for the lifecycle lock, ended the registration meanwhile.
 * Does not tell whether the listen port was free: check before, and see
 * service_sockets_take. A bind(2) is no such check for some 30 s after a
 * service had connections: it fails, also with SO_REUSEADDR, while launchd can
 * open the port again at once.
 */
int service_job_register(const struct service_job *job,
                         const struct service_job_settings *settings);

/*
 * Ends the registration, if there is one, removes both property lists, and
 * returns 0 once launchd does not know the service any more, which is after
 * its process has ended: SERVICE_JOB_EXIT_SEC and a little more at most. The
 * lists go first, so that nothing opens the service again at a later login.
 * The process gets SIGTERM; what it leaves is the caller's to check
 * (vm_process_wait_gone). mesh.sock goes with the registration, or stays as a
 * socket that nobody serves.
 */
int service_job_unregister(const struct service_job *job);

/*
 * Starts the process of a registered service, or finds the running one, and
 * stores its PID. With restart a running process is stopped first, as by
 * unregister; connections that it had not accepted wait for the new one. Takes
 * about 1 s when the last process started less than that ago. A process that
 * ends at once is no failure here. Soon after service_job_register the running
 * one can be the one that launchd started then, which may be about to end.
 */
int service_job_start(const struct service_job *job, int restart, pid_t *pid);

/* The listening sockets of a service, close-on-exec and non-blocking; -1 for
 * the one a service without an address does not have. */
struct service_sockets {
    int listen;
    int mesh;
    struct service_address listen_address; /* family 0 without one */
};

/*
 * In the process that launchd started, once: takes over both sockets. A
 * listen socket that is not bound to a port is an error, EADDRINUSE: launchd
 * hands that out when another program had the port at registration, and it
 * never gets a connection, not even when the port becomes free. Then nothing
 * is left open. Whether listen_address is what the definition says is for the
 * caller to check once it has read that. After a failure the process ends, and
 * launchd starts it again every second for as long as a connection waits.
 */
int service_sockets_take(struct service_sockets *sockets);

#endif
