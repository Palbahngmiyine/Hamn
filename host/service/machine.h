#ifndef HAMN_SERVICE_MACHINE_H
#define HAMN_SERVICE_MACHINE_H

#include <stddef.h>
#include <stdint.h>

/*
 * The life of one service-run process: waking its VM step by step, deciding
 * when an unused VM goes to sleep, refusing, waiting after failures, and
 * stopping.
 *
 * service_machine_step is a pure function of the machine, one event and the
 * time: it calls no OS function, reads no clock, allocates nothing and keeps
 * nothing outside the struct. The caller (the owner below) carries out what
 * the output says and reports what happens as events. Nothing in an output
 * names another service, so no wake can ask for a change to another VM.
 *
 * Owner's duties:
 *   - Call service_machine_step for one event at a time, from one queue, and
 *     carry out an output before the next event: first `listen`, then
 *     `actions` in their order; but WATCH only after them, since it would
 *     report the connections that FAIL_WAITING is about to answer. Replace the one timer with `deadline_ms`.
 *   - Report the time on both clocks of struct service_time. An unused
 *     service counts the Mac's sleep as idle time, and so does the wait after
 *     a failure. A guest stands still meanwhile, so every deadline for
 *     something to be done (lock, ready, stop, force stop, hold) counts only
 *     the time during which the Mac was awake: otherwise a Mac that sleeps
 *     while a service stops would wake to force it off, disks and all.
 *   - A forwarded connection may end later than its VM, even while the next
 *     one starts. Report its end all the same. EXIT waits for those ends.
 *   - Status queries are not events: they never change the idle time.
 * An event that means nothing in the current state changes nothing, apart
 * from the two counters (open connections, target waits), which are kept in
 * every state.
 */

/* Two clocks in milliseconds, neither of which goes back within the process.
 * They need not have the same start. */
struct service_time {
    uint64_t elapsed_ms; /* also counts the Mac's sleep: CLOCK_MONOTONIC */
    uint64_t awake_ms;   /* stands still during it: CLOCK_UPTIME_RAW */
};

enum service_clock {
    SERVICE_CLOCK_ELAPSED,
    SERVICE_CLOCK_AWAKE,
};

enum service_state {
    SERVICE_NEW,        /* before SERVICE_EVENT_START */
    SERVICE_LOCKING,    /* waits for the lifecycle lock */
    SERVICE_PREPARING,  /* reads the definition, removes leftovers */
    SERVICE_ADMITTING,  /* admission_admit runs */
    SERVICE_BOOTING,    /* the VM may exist; its init has not connected */
    SERVICE_CONFIGURED, /* init has its configuration; not ready yet */
    SERVICE_RUNNING,    /* ready; connections are forwarded */
    SERVICE_CHECKING,   /* idle time is over; asks whether one more waits */
    SERVICE_STOPPING,   /* the VM is being stopped and is not known to be off */
    SERVICE_HOLDING,    /* no VM, no lock: refused or failed, stays a while */
    SERVICE_DONE,       /* the process ends; every later event is ignored */
};

enum service_event_type {
    /* The sockets are taken and the stop signal is watched. */
    SERVICE_EVENT_START,
    /* The lifecycle lock is held. Carries the failure history the result
     * file holds; only the first one of a process is used, since after that
     * the machine knows better. */
    SERVICE_EVENT_LOCKED,
    /* The definition is read and no leftover of an earlier run remains.
     * Carries idle_ms. */
    SERVICE_EVENT_PREPARED,
    /* The admission lock is held and the VM fits. */
    SERVICE_EVENT_ADMITTED,
    SERVICE_EVENT_REFUSED,
    /* ACQUIRE_LOCK, PREPARE or ADMIT could not be carried out. */
    SERVICE_EVENT_STEP_FAILED,
    /* init opened the control connection and said hello. */
    SERVICE_EVENT_GUEST_CONNECTED,
    SERVICE_EVENT_GUEST_READY,
    /* init reported a failure, broke the protocol, or its control connection
     * ended. The guest can still stop by itself. */
    SERVICE_EVENT_GUEST_FAILED,
    /* The guest's kernel panicked: it can no longer do anything. */
    SERVICE_EVENT_GUEST_PANIC,
    /* The service process ended by itself; init is powering off. */
    SERVICE_EVENT_GUEST_EXITED,
    /* No VM of this process exists: creating or starting it failed, or it
     * stopped, for whatever reason. Reported once for each START_VM. */
    SERVICE_EVENT_VM_OFF,
    /* At least one connection waits in a backlog. Reported as the answer to
     * CHECK_BACKLOG, and while `listen` is WATCH; the owner looks (poll)
     * right before it reports, and accepts nothing. */
    SERVICE_EVENT_CONNECTION_WAITING,
    /* The other answer to CHECK_BACKLOG. */
    SERVICE_EVENT_BACKLOG_EMPTY,
    /* One incoming connection was accepted to be forwarded, from the listen
     * address or from another service; and that one is closed. Outgoing
     * connections and failure answers are not reported. */
    SERVICE_EVENT_CONNECTION_OPENED,
    SERVICE_EVENT_CONNECTION_CLOSED,
    /* One outgoing connection waits for its target to wake; and that one no
     * longer waits, whatever the target answered. */
    SERVICE_EVENT_TARGET_WAIT_BEGIN,
    SERVICE_EVENT_TARGET_WAIT_END,
    /* SIGTERM: vm stop, launchd, or a vm start that replaces this process. */
    SERVICE_EVENT_STOP,
    /* The timer fired. Too early or late, it does no harm. */
    SERVICE_EVENT_TIMER,
};
#define SERVICE_EVENT_TYPES (SERVICE_EVENT_TIMER + 1)

struct service_event {
    enum service_event_type type;
    /* PREPARED: idleSeconds in ms, or 0 when the definition has none and the
     * service never sleeps. */
    uint64_t idle_ms;
    /* LOCKED: failures in a row, 0 for none or no history, and the time
     * since the last one by the wall clock. A negative age (the clock was set
     * back) counts as 0, so a wait never exceeds SERVICE_BACKOFF_MAX_MS. */
    unsigned failures;
    int64_t failure_age_ms;
};

enum service_action {
    /* Take the lifecycle lock without blocking the queue; answer LOCKED or
     * STEP_FAILED. */
    SERVICE_ACTION_ACQUIRE_LOCK,
    /* Release the lifecycle lock, or give up waiting for it: an answer to
     * the ACQUIRE_LOCK before it must not arrive any more. */
    SERVICE_ACTION_RELEASE_LOCK,
    /* vm_cleanup_stale and reading the definition; answer PREPARED or
     * STEP_FAILED. */
    SERVICE_ACTION_PREPARE,
    /* admission_admit; answer ADMITTED, REFUSED or STEP_FAILED. */
    SERVICE_ACTION_ADMIT,
    /* Write the identity files, create the VM, open the control socket,
     * release the admission lock (also when one of these fails), and start
     * the VM without blocking the main queue. */
    SERVICE_ACTION_START_VM,
    /* Send init the configuration. */
    SERVICE_ACTION_CONFIGURE_GUEST,
    /* Tell init to stop, or close the control connection, which means the
     * same to it. The answer is VM_OFF. */
    SERVICE_ACTION_STOP_GUEST,
    /* First cancel what is forwarded (service_relay_cancel_all) and close
     * every other connection of the VM: while bytes of the guest lie unread in
     * one, the VM may not end. Then turn it off without the guest, even while
     * it is still starting. Also
     * give up every wait of an outgoing connection for its target, report
     * TARGET_WAIT_END for each, and open no connection for this VM any more:
     * one that the relay gets later would not be cancelled. */
    SERVICE_ACTION_FORCE_STOP,
    /* The VM is off: let what is still forwarded finish
     * (service_relay_finish_all), since a client may still have to read an
     * answer that the service completed, and do not wait for it. Give up the
     * waits for targets as for FORCE_STOP; one left over would stop the ready
     * deadline of the next VM. Then remove the control socket and the identity
     * files. */
    SERVICE_ACTION_RELEASE_VM,
    /* Write `result`, `reason` and the failure history to the result file.
     * Comes before RELEASE_VM and RELEASE_LOCK, after which a vm start may
     * reset that history. */
    SERVICE_ACTION_RECORD,
    /* With nothing accepted any more, look at the backlogs of both sockets
     * once; answer CONNECTION_WAITING or BACKLOG_EMPTY. */
    SERVICE_ACTION_CHECK_BACKLOG,
    /* Accept every connection that waits now and answer it with the failure
     * response for `result` and `retry_after_ms`. */
    SERVICE_ACTION_FAIL_WAITING,
    /* End the process, once the relay has reported the end of every
     * connection, about twice its drain_ms after RELEASE_VM at the latest.
     * What still waits in a backlog is left to launchd. */
    SERVICE_ACTION_EXIT,
};

/* What to do with new connections. LEAVE keeps them in the backlogs. */
enum service_listen {
    SERVICE_LISTEN_LEAVE,
    SERVICE_LISTEN_WATCH,  /* accept nothing, report CONNECTION_WAITING */
    SERVICE_LISTEN_ACCEPT, /* accept and forward */
};

enum service_result {
    SERVICE_RESULT_NONE,
    SERVICE_RESULT_READY,
    SERVICE_RESULT_REFUSED,
    SERVICE_RESULT_FAILED,
};

enum service_reason {
    SERVICE_REASON_NONE,
    SERVICE_REASON_LOCK,      /* the lifecycle lock was not free in time */
    SERVICE_REASON_PREPARE,
    SERVICE_REASON_ADMISSION, /* refused, or not decidable */
    SERVICE_REASON_BACKOFF,   /* waits after earlier failures; no attempt */
    SERVICE_REASON_VM,        /* did not start, or went off by itself */
    SERVICE_REASON_GUEST,
    SERVICE_REASON_PANIC,
    SERVICE_REASON_NOT_READY, /* the ready deadline passed */
    SERVICE_REASON_EXITED,    /* the service ended by itself */
};

#define SERVICE_ACTIONS_MAX 4
#define SERVICE_NO_DEADLINE UINT64_MAX

struct service_output {
    enum service_action actions[SERVICE_ACTIONS_MAX];
    size_t action_count;
    enum service_listen listen;
    /* When to report SERVICE_EVENT_TIMER, on deadline_clock;
     * SERVICE_NO_DEADLINE for never. It may have passed already; then report
     * it at once. */
    uint64_t deadline_ms;
    enum service_clock deadline_clock;
    /* For RECORD and FAIL_WAITING, otherwise NONE. */
    enum service_result result;
    enum service_reason reason;
    /* For RECORD: when set, store `failures` failures in a row, the last one
     * now (0 clears the history). When clear, the history in the file stays:
     * the outcome is no failure of the service, or it is not known. */
    int failures_changed;
    unsigned failures;
    /* For FAIL_WAITING: how long a new attempt is certain to be answered the
     * same way; 0 when the next connection is judged again. */
    uint64_t retry_after_ms;
};

struct service_limits {
    uint64_t lock_wait_ms;
    /* From START_VM to GUEST_READY, not counting the time during which an
     * outgoing connection waits for its target. */
    uint64_t ready_ms;
    /* From STOP_GUEST to FORCE_STOP: init's grace for the service and the
     * time to unmount the disks. */
    uint64_t stop_ms;
    /* From FORCE_STOP until the process ends although no VM_OFF came. */
    uint64_t force_stop_ms;
    /* How long a process stays after its last refusal or failure answer. */
    uint64_t hold_ms;
};

/* stop_ms + force_stop_ms stays below launchd's ExitTimeOut of 30 s. */
#define SERVICE_LIMITS_DEFAULT                                              \
    { .lock_wait_ms = 30000, .ready_ms = 60000, .stop_ms = 15000,           \
      .force_stop_ms = 5000, .hold_ms = 10000 }

/* The wait after n failures in a row: 1 s, 2 s, 4 s and so on up to 60 s. */
#define SERVICE_BACKOFF_FIRST_MS 1000
#define SERVICE_BACKOFF_MAX_MS 60000
/* A service that was ready for so long, with the Mac awake, does not belong
 * to a row of failures any more. Not less than the longest wait: a service
 * that dies again and again right after it was ready must not keep the Mac
 * busy with boots. */
#define SERVICE_SETTLED_MS SERVICE_BACKOFF_MAX_MS

/* Read `state` and `open_connections`; the rest is private. A plain value:
 * a copy is an independent machine. */
struct service_machine {
    enum service_state state;
    unsigned open_connections;

    struct service_limits limits;
    uint64_t deadline;
    enum service_clock deadline_clock;
    uint64_t idle_ms;
    int idle_known;
    unsigned target_waits;
    uint64_t ready_left;       /* while target_waits stops the deadline */
    int lock_held;
    int history_known;
    unsigned failures;
    int forgotten;             /* the file still holds what is forgotten */
    uint64_t not_before;       /* no attempt earlier than this; elapsed */
    uint64_t ready_since;      /* RUNNING, CHECKING; awake */
    enum service_reason failure; /* STOPPING: why, NONE for sleep and stop */
    int exit_after_stop;
    int forced;
};

/*
 * Behaviour that the types above do not show:
 *   - A refusal releases the lifecycle lock and holds. Every connection that
 *     comes then is judged again from the lock on; the wake continues with
 *     that connection still in its backlog.
 *   - A failure of the definition, the admission check, the boot or the
 *     service adds one to the failures in a row and starts the wait; a
 *     refusal and a lock that was not free do neither. While the wait lasts,
 *     connections are failed without a VM.
 *   - Being ready does not clear the failures yet: only a service that stays
 *     ready for SERVICE_SETTLED_MS, or goes to sleep because it is unused, is
 *     past them. So one that ends right after it was ready, again and again,
 *     waits longer each time. The file learns of it when the VM is gone. After
 *     a kill in between it keeps the old count, and then the next failure
 *     waits longer than it had to, at most SERVICE_BACKOFF_MAX_MS.
 *   - A service that sleeps ends its process when a hold ends. One that never
 *     sleeps tries again: after a failure when the wait ends, otherwise when
 *     the hold ends. Before the first PREPARED it is not known which one it
 *     is, and the process ends; launchd starts it again if it must run.
 *   - Only `idle_ms` without an open connection leads to sleep, however
 *     quiet the open ones are. A connection in a backlog cancels it as long as
 *     the guest was not told to stop, and the idle time starts again.
 *   - STOP before START_VM ends the process at once. Later it stops the VM
 *     first; a stop that is already under way keeps its deadlines.
 *   - Before GUEST_CONNECTED no service runs in the guest and nothing can be
 *     sent to it, so the VM is forced off; afterwards init stops it, except
 *     after a kernel panic.
 *   - When even FORCE_STOP brings no VM_OFF, the process ends without
 *     RELEASE_VM: the next start finds and removes what it leaves.
 */
void service_machine_init(struct service_machine *machine,
                          const struct service_limits *limits);

/* Applies event at now and fills *output completely. */
void service_machine_step(struct service_machine *machine,
                          const struct service_event *event,
                          struct service_time now,
                          struct service_output *output);

/* The state for the control socket: "starting", "running" or "stopping", or
 * NULL when no VM is held and the control socket must not exist. */
const char *service_machine_control_state(const struct service_machine *machine);

#endif
