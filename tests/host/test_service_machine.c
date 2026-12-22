/* The state machine of service-run (host/service/machine.h).
 *
 * The table below states, for every state and every event, what the contract
 * and design.md sections 6 to 6.4 ask for; a pair that is not in the table
 * must change nothing. The random runs drive several machines against a model
 * of one Mac (memory, lifecycle locks, identity files, backlogs, VMs) that
 * keeps its own account and does not look at the machine's fields.
 *
 * Every check returns a verdict instead of ending the test, so that the same
 * checks can be shown to reject a wrong table and wrong machines: those are
 * wrappers in this file, the product is never changed.
 *
 * Usage: test_service_machine [seed]. The seed is printed. */
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "service/machine.h"

typedef void (*step_fn)(struct service_machine *, const struct service_event *,
                        struct service_time, struct service_output *);

static const struct service_limits LIMITS = {
    .lock_wait_ms = 3000,
    .ready_ms = 7000,
    .stop_ms = 400,
    .force_stop_ms = 50,
    .hold_ms = 10000,
};
#define IDLE_MS 9000
/* The time at which every setup is ready, on each clock. */
#define T0 UINT64_C(1000000)
#define AWAKE0 UINT64_C(300000)
#define NEVER UINT64_MAX

/* A time on both clocks, given by the elapsed one; the Mac did not sleep
 * since T0. */
static struct service_time at_time(uint64_t elapsed_ms)
{
    return (struct service_time){elapsed_ms, elapsed_ms - T0 + AWAKE0};
}

/* One letter for each action, in the order of the enum. */
static const char ACTION_LETTERS[] = "LlPAVCsFvRbfX";

static void actions_text(const struct service_output *out, char *text)
{
    size_t n = out->action_count <= SERVICE_ACTIONS_MAX ? out->action_count : 0;
    for (size_t i = 0; i < n; i++)
        text[i] = ACTION_LETTERS[out->actions[i]];
    text[n] = '\0';
}

/* ---- Transition table ---- */

enum setup {
    NEW,
    LOCKING,
    PREPARING,
    PREPARING_BACKOFF, /* the file held 3 failures, the last 500 ms ago */
    ADMITTING,
    BOOTING,
    CONFIGURED,
    CONFIGURED_WAIT,   /* an outgoing connection has waited since T0 */
    RUNNING,           /* no connection */
    RUNNING_OPEN,      /* one connection */
    RUNNING_ALWAYS,    /* never sleeps, no connection */
    RUNNING_AGAIN,     /* the same after 3 failures in a row */
    CHECKING,
    SLEEPING,          /* the guest was told to stop because it was idle */
    SLEEPING_AGAIN,    /* the same after 3 failures before it was ready */
    FAILING,           /* the same after the guest failed during the wake */
    SLEEPING_FORCED,
    FAILING_FORCED,
    HOLD_REFUSED,
    HOLD_FAILED,       /* first failure: waits 1 s */
    HOLD_ALWAYS_REFUSED,
    HOLD_ALWAYS_FAILED,
    HOLD_LOCK,         /* the lock was not free; idleSeconds unknown */
    DONE,
    SETUPS,
};

static struct service_event event_of(enum service_event_type type)
{
    struct service_event event = {.type = type};
    if (type == SERVICE_EVENT_PREPARED)
        event.idle_ms = IDLE_MS;
    return event;
}

static struct service_output feed(struct service_machine *m,
                                  enum service_event_type type, uint64_t now)
{
    struct service_event event = event_of(type);
    struct service_output out;
    service_machine_step(m, &event, at_time(now), &out);
    return out;
}

static void feed_prepared(struct service_machine *m, uint64_t idle_ms)
{
    struct service_event event = {.type = SERVICE_EVENT_PREPARED,
                                  .idle_ms = idle_ms};
    struct service_output out;
    service_machine_step(m, &event, at_time(T0), &out);
}

static void feed_all(struct service_machine *m,
                     const enum service_event_type *types, size_t count)
{
    for (size_t i = 0; i < count; i++)
        feed(m, types[i], T0);
}
#define FEED(m, ...)                                                        \
    feed_all(m, (const enum service_event_type[]){__VA_ARGS__},             \
             sizeof((const enum service_event_type[]){__VA_ARGS__}) /       \
                 sizeof(enum service_event_type))

static struct service_machine set_up(enum setup setup)
{
    struct service_machine m;
    service_machine_init(&m, &LIMITS);
    if (setup == NEW)
        return m;
    if (setup == DONE) {
        FEED(&m, SERVICE_EVENT_STOP);
        return m;
    }
    FEED(&m, SERVICE_EVENT_START);
    if (setup == LOCKING)
        return m;
    if (setup == HOLD_LOCK) {
        FEED(&m, SERVICE_EVENT_STEP_FAILED);
        return m;
    }
    struct service_event locked = {.type = SERVICE_EVENT_LOCKED};
    if (setup == PREPARING_BACKOFF) {
        locked.failures = 3;
        locked.failure_age_ms = 500;
    } else if (setup == RUNNING_AGAIN || setup == SLEEPING_AGAIN) {
        locked.failures = 3;
        locked.failure_age_ms = 4000;
    }
    struct service_output out;
    service_machine_step(&m, &locked, at_time(T0), &out);
    if (setup == PREPARING || setup == PREPARING_BACKOFF)
        return m;
    int always = setup == RUNNING_ALWAYS || setup == RUNNING_AGAIN ||
                 setup == HOLD_ALWAYS_REFUSED || setup == HOLD_ALWAYS_FAILED;
    feed_prepared(&m, always ? 0 : IDLE_MS);
    if (setup == ADMITTING)
        return m;
    if (setup == HOLD_REFUSED || setup == HOLD_ALWAYS_REFUSED) {
        FEED(&m, SERVICE_EVENT_REFUSED);
        return m;
    }
    if (setup == HOLD_FAILED || setup == HOLD_ALWAYS_FAILED) {
        FEED(&m, SERVICE_EVENT_STEP_FAILED);
        return m;
    }
    FEED(&m, SERVICE_EVENT_ADMITTED);
    if (setup == BOOTING)
        return m;
    FEED(&m, SERVICE_EVENT_GUEST_CONNECTED);
    if (setup == CONFIGURED)
        return m;
    if (setup == CONFIGURED_WAIT) {
        FEED(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN);
        return m;
    }
    if (setup == FAILING || setup == FAILING_FORCED) {
        FEED(&m, SERVICE_EVENT_GUEST_FAILED);
        if (setup == FAILING_FORCED)
            FEED(&m, SERVICE_EVENT_GUEST_PANIC);
        return m;
    }
    FEED(&m, SERVICE_EVENT_GUEST_READY);
    if (setup == RUNNING_OPEN)
        FEED(&m, SERVICE_EVENT_CONNECTION_OPENED);
    if (setup == RUNNING || setup == RUNNING_OPEN || setup == RUNNING_ALWAYS ||
        setup == RUNNING_AGAIN)
        return m;
    feed(&m, SERVICE_EVENT_TIMER, T0 + IDLE_MS);
    if (setup == CHECKING)
        return m;
    FEED(&m, SERVICE_EVENT_BACKLOG_EMPTY);
    if (setup == SLEEPING_FORCED)
        FEED(&m, SERVICE_EVENT_GUEST_PANIC);
    return m;
}

struct expectation {
    enum service_state state;
    enum service_listen listen;
    uint64_t deadline; /* after T0, or NEVER; ELAPSED or on the awake clock */
};

/* Marks a deadline that runs on while the Mac sleeps. */
#define ELAPSED(ms) ((ms) | UINT64_C(1) << 62)

/* What each setup is, before the event of a row. */
static const struct expectation SETUP[SETUPS] = {
    [NEW] = {SERVICE_NEW, SERVICE_LISTEN_LEAVE, NEVER},
    [LOCKING] = {SERVICE_LOCKING, SERVICE_LISTEN_LEAVE, 3000},
    [PREPARING] = {SERVICE_PREPARING, SERVICE_LISTEN_LEAVE, NEVER},
    [PREPARING_BACKOFF] = {SERVICE_PREPARING, SERVICE_LISTEN_LEAVE, NEVER},
    [ADMITTING] = {SERVICE_ADMITTING, SERVICE_LISTEN_LEAVE, NEVER},
    [BOOTING] = {SERVICE_BOOTING, SERVICE_LISTEN_LEAVE, 7000},
    [CONFIGURED] = {SERVICE_CONFIGURED, SERVICE_LISTEN_LEAVE, 7000},
    [CONFIGURED_WAIT] = {SERVICE_CONFIGURED, SERVICE_LISTEN_LEAVE, NEVER},
    [RUNNING] = {SERVICE_RUNNING, SERVICE_LISTEN_ACCEPT, ELAPSED(9000)},
    [RUNNING_OPEN] = {SERVICE_RUNNING, SERVICE_LISTEN_ACCEPT, NEVER},
    [RUNNING_ALWAYS] = {SERVICE_RUNNING, SERVICE_LISTEN_ACCEPT, NEVER},
    [RUNNING_AGAIN] = {SERVICE_RUNNING, SERVICE_LISTEN_ACCEPT, NEVER},
    [CHECKING] = {SERVICE_CHECKING, SERVICE_LISTEN_LEAVE, NEVER},
    [SLEEPING] = {SERVICE_STOPPING, SERVICE_LISTEN_LEAVE, 400},
    [SLEEPING_AGAIN] = {SERVICE_STOPPING, SERVICE_LISTEN_LEAVE, 400},
    [FAILING] = {SERVICE_STOPPING, SERVICE_LISTEN_LEAVE, 400},
    [SLEEPING_FORCED] = {SERVICE_STOPPING, SERVICE_LISTEN_LEAVE, 50},
    [FAILING_FORCED] = {SERVICE_STOPPING, SERVICE_LISTEN_LEAVE, 50},
    [HOLD_REFUSED] = {SERVICE_HOLDING, SERVICE_LISTEN_WATCH, 10000},
    [HOLD_FAILED] = {SERVICE_HOLDING, SERVICE_LISTEN_WATCH, 10000},
    [HOLD_ALWAYS_REFUSED] = {SERVICE_HOLDING, SERVICE_LISTEN_WATCH, 10000},
    [HOLD_ALWAYS_FAILED] = {SERVICE_HOLDING, SERVICE_LISTEN_WATCH,
                            ELAPSED(1000)},
    [HOLD_LOCK] = {SERVICE_HOLDING, SERVICE_LISTEN_WATCH, 10000},
    [DONE] = {SERVICE_DONE, SERVICE_LISTEN_LEAVE, NEVER},
};

struct row {
    enum setup setup;
    enum service_event_type event;
    uint64_t at; /* after T0. TIMER rows: the setup's deadline or later */
    const char *actions;
    enum service_state state;
    enum service_listen listen;
    uint64_t deadline; /* as in struct expectation */
    enum service_result result;
    enum service_reason reason;
    int failures;      /* recorded; -1: the file's history stays */
    uint64_t retry_after;
};

/* Shorthands for the columns that repeat. */
#define LEAVE SERVICE_LISTEN_LEAVE
#define WATCH SERVICE_LISTEN_WATCH
#define ACCEPT SERVICE_LISTEN_ACCEPT
#define EV(name) SERVICE_EVENT_##name
#define FAILED(why) SERVICE_RESULT_FAILED, SERVICE_REASON_##why
#define SILENT SERVICE_RESULT_NONE, SERVICE_REASON_NONE, -1, 0
#define EXITS SERVICE_DONE, LEAVE, NEVER
#define HOLDS(until) SERVICE_HOLDING, WATCH, until
#define STOPS(until) SERVICE_STOPPING, LEAVE, until

static const struct row TABLE[] = {
    {NEW, EV(START), 1, "L", SERVICE_LOCKING, LEAVE, 3001, SILENT},
    {NEW, EV(STOP), 1, "X", EXITS, SILENT},

    /* Step 2: the lock, its deadline, and a stop while waiting for it. */
    {LOCKING, EV(LOCKED), 1, "P", SERVICE_PREPARING, LEAVE, NEVER, SILENT},
    {LOCKING, EV(TIMER), 3000, "Rlf", HOLDS(13000), FAILED(LOCK), -1, 0},
    {LOCKING, EV(STEP_FAILED), 1, "Rlf", HOLDS(10001), FAILED(LOCK), -1, 0},
    {LOCKING, EV(STOP), 1, "lX", EXITS, SILENT},

    /* Steps 3 and 4: 3 failures wait 4000 ms, of which 500 were over. */
    {PREPARING, EV(PREPARED), 1, "A", SERVICE_ADMITTING, LEAVE, NEVER, SILENT},
    {PREPARING, EV(STEP_FAILED), 1, "Rlf", HOLDS(10001), FAILED(PREPARE), 1,
     1000},
    {PREPARING, EV(STOP), 1, "lX", EXITS, SILENT},
    {PREPARING_BACKOFF, EV(PREPARED), 1, "lf", HOLDS(10001), FAILED(BACKOFF),
     -1, 3499},
    {PREPARING_BACKOFF, EV(PREPARED), 3500, "A", SERVICE_ADMITTING, LEAVE,
     NEVER, SILENT},
    {PREPARING_BACKOFF, EV(STEP_FAILED), 1, "Rlf", HOLDS(10001),
     FAILED(PREPARE), 4, 8000},
    {PREPARING_BACKOFF, EV(STOP), 1, "lX", EXITS, SILENT},

    /* Step 5. */
    {ADMITTING, EV(ADMITTED), 1, "V", SERVICE_BOOTING, LEAVE, 7001, SILENT},
    {ADMITTING, EV(REFUSED), 1, "Rlf", HOLDS(10001), SERVICE_RESULT_REFUSED,
     SERVICE_REASON_ADMISSION, -1, 0},
    {ADMITTING, EV(STEP_FAILED), 1, "Rlf", HOLDS(10001), FAILED(ADMISSION), 1,
     1000},
    {ADMITTING, EV(STOP), 1, "lX", EXITS, SILENT},

    /* Step 6 and the first half of 7: nobody in the guest can listen yet. */
    {BOOTING, EV(GUEST_CONNECTED), 1, "C", SERVICE_CONFIGURED, LEAVE, 7000,
     SILENT},
    {BOOTING, EV(GUEST_FAILED), 1, "F", STOPS(51), SILENT},
    {BOOTING, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {BOOTING, EV(GUEST_EXITED), 1, "F", STOPS(51), SILENT},
    {BOOTING, EV(VM_OFF), 1, "Rvlf", HOLDS(10001), FAILED(VM), 1, 1000},
    {BOOTING, EV(STOP), 1, "F", STOPS(51), SILENT},
    {BOOTING, EV(TIMER), 7000, "F", STOPS(7050), SILENT},
    {BOOTING, EV(TARGET_WAIT_BEGIN), 1, "", SERVICE_BOOTING, LEAVE, NEVER,
     SILENT},

    /* Step 7. */
    {CONFIGURED, EV(GUEST_READY), 1, "Rl", SERVICE_RUNNING, ACCEPT,
     ELAPSED(9001), SERVICE_RESULT_READY, SERVICE_REASON_NONE, -1, 0},
    {CONFIGURED, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {CONFIGURED, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {CONFIGURED, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {CONFIGURED, EV(VM_OFF), 1, "Rvlf", HOLDS(10001), FAILED(VM), 1, 1000},
    {CONFIGURED, EV(STOP), 1, "s", STOPS(401), SILENT},
    {CONFIGURED, EV(TIMER), 7000, "s", STOPS(7400), SILENT},
    {CONFIGURED, EV(TARGET_WAIT_BEGIN), 1, "", SERVICE_CONFIGURED, LEAVE,
     NEVER, SILENT},
    /* The deadline stood still from T0 to T0 + 90000. */
    {CONFIGURED_WAIT, EV(TARGET_WAIT_END), 90000, "", SERVICE_CONFIGURED,
     LEAVE, 97000, SILENT},
    {CONFIGURED_WAIT, EV(GUEST_READY), 90000, "Rl", SERVICE_RUNNING, ACCEPT,
     ELAPSED(99000), SERVICE_RESULT_READY, SERVICE_REASON_NONE, -1, 0},
    {CONFIGURED_WAIT, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {CONFIGURED_WAIT, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {CONFIGURED_WAIT, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {CONFIGURED_WAIT, EV(VM_OFF), 1, "Rvlf", HOLDS(10001), FAILED(VM), 1,
     1000},
    {CONFIGURED_WAIT, EV(STOP), 1, "s", STOPS(401), SILENT},

    /* Running: only connections and the idle deadline matter. */
    {RUNNING, EV(CONNECTION_OPENED), 1, "", SERVICE_RUNNING, ACCEPT, NEVER,
     SILENT},
    /* Later than the deadline, but before the timer was reported. */
    {RUNNING, EV(CONNECTION_OPENED), 9500, "", SERVICE_RUNNING, ACCEPT, NEVER,
     SILENT},
    {RUNNING, EV(TIMER), 9000, "b", SERVICE_CHECKING, LEAVE, NEVER, SILENT},
    {RUNNING, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {RUNNING, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {RUNNING, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {RUNNING, EV(VM_OFF), 1, "Rvf", HOLDS(10001), FAILED(VM), 1, 1000},
    {RUNNING, EV(STOP), 1, "s", STOPS(401), SILENT},
    {RUNNING_OPEN, EV(CONNECTION_CLOSED), 500000, "", SERVICE_RUNNING, ACCEPT,
     ELAPSED(509000), SILENT},
    {RUNNING_OPEN, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {RUNNING_OPEN, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {RUNNING_OPEN, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {RUNNING_OPEN, EV(VM_OFF), 1, "Rvf", HOLDS(10001), FAILED(VM), 1, 1000},
    {RUNNING_OPEN, EV(STOP), 1, "s", STOPS(401), SILENT},
    {RUNNING_ALWAYS, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {RUNNING_ALWAYS, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {RUNNING_ALWAYS, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {RUNNING_ALWAYS, EV(VM_OFF), 1, "Rvf", HOLDS(ELAPSED(1001)), FAILED(VM), 1,
     1000},
    {RUNNING_ALWAYS, EV(STOP), 1, "s", STOPS(401), SILENT},
    /* Being ready for a moment does not end a row of failures; staying ready
     * for a minute does. */
    {RUNNING_AGAIN, EV(GUEST_FAILED), 1, "s", STOPS(401), SILENT},
    {RUNNING_AGAIN, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {RUNNING_AGAIN, EV(GUEST_EXITED), 1, "", STOPS(401), SILENT},
    {RUNNING_AGAIN, EV(VM_OFF), 1, "Rvf", HOLDS(ELAPSED(8001)), FAILED(VM), 4,
     8000},
    {RUNNING_AGAIN, EV(VM_OFF), 59999, "Rvf", HOLDS(ELAPSED(67999)),
     FAILED(VM), 4, 8000},
    {RUNNING_AGAIN, EV(VM_OFF), 60000, "Rvf", HOLDS(ELAPSED(61000)),
     FAILED(VM), 1, 1000},
    {RUNNING_AGAIN, EV(STOP), 1, "s", STOPS(401), SILENT},

    /* Going to sleep, and calling it off before the guest knows. */
    {CHECKING, EV(BACKLOG_EMPTY), 9000, "s", STOPS(9400), SILENT},
    {CHECKING, EV(CONNECTION_WAITING), 9000, "", SERVICE_RUNNING, ACCEPT,
     ELAPSED(18000), SILENT},
    {CHECKING, EV(CONNECTION_OPENED), 9000, "", SERVICE_RUNNING, ACCEPT, NEVER,
     SILENT},
    {CHECKING, EV(GUEST_FAILED), 9000, "s", STOPS(9400), SILENT},
    {CHECKING, EV(GUEST_PANIC), 9000, "F", STOPS(9050), SILENT},
    {CHECKING, EV(GUEST_EXITED), 9000, "", STOPS(9400), SILENT},
    {CHECKING, EV(VM_OFF), 9000, "Rvf", HOLDS(19000), FAILED(VM), 1, 1000},
    {CHECKING, EV(STOP), 9000, "s", STOPS(9400), SILENT},

    /* Stopping: what waits in a backlog meanwhile is left to launchd. */
    {SLEEPING, EV(VM_OFF), 1, "vX", EXITS, SILENT},
    {SLEEPING, EV(TIMER), 400, "F", STOPS(450), SILENT},
    {SLEEPING, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    /* Before the VM is released, like every record of the history. */
    {SLEEPING_AGAIN, EV(VM_OFF), 1, "RvX", EXITS, SERVICE_RESULT_READY,
     SERVICE_REASON_NONE, 0, 0},
    {SLEEPING_AGAIN, EV(TIMER), 400, "F", STOPS(450), SILENT},
    {SLEEPING_AGAIN, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {FAILING, EV(VM_OFF), 1, "Rvlf", HOLDS(10001), FAILED(GUEST), 1, 1000},
    {FAILING, EV(TIMER), 400, "F", STOPS(450), SILENT},
    {FAILING, EV(GUEST_PANIC), 1, "F", STOPS(51), SILENT},
    {SLEEPING_FORCED, EV(VM_OFF), 1, "vX", EXITS, SILENT},
    {SLEEPING_FORCED, EV(TIMER), 50, "X", EXITS, SILENT},
    {FAILING_FORCED, EV(VM_OFF), 1, "Rvlf", HOLDS(10001), FAILED(GUEST), 1,
     1000},
    {FAILING_FORCED, EV(TIMER), 50, "RlX", EXITS, FAILED(GUEST), 1, 0},

    /* Refused: each new connection is judged again. */
    {HOLD_REFUSED, EV(CONNECTION_WAITING), 1, "L", SERVICE_LOCKING, LEAVE,
     3001, SILENT},
    {HOLD_REFUSED, EV(TIMER), 10000, "X", EXITS, SILENT},
    {HOLD_REFUSED, EV(STOP), 1, "X", EXITS, SILENT},
    {HOLD_ALWAYS_REFUSED, EV(CONNECTION_WAITING), 1, "L", SERVICE_LOCKING,
     LEAVE, 3001, SILENT},
    {HOLD_ALWAYS_REFUSED, EV(TIMER), 10000, "L", SERVICE_LOCKING, LEAVE,
     13000, SILENT},
    {HOLD_ALWAYS_REFUSED, EV(STOP), 1, "X", EXITS, SILENT},
    {HOLD_LOCK, EV(CONNECTION_WAITING), 1, "L", SERVICE_LOCKING, LEAVE, 3001,
     SILENT},
    {HOLD_LOCK, EV(TIMER), 10000, "X", EXITS, SILENT},
    {HOLD_LOCK, EV(STOP), 1, "X", EXITS, SILENT},
    /* Failed: answered without an attempt until the wait is over. */
    {HOLD_FAILED, EV(CONNECTION_WAITING), 1, "f", HOLDS(10001),
     FAILED(BACKOFF), -1, 999},
    {HOLD_FAILED, EV(CONNECTION_WAITING), 1000, "L", SERVICE_LOCKING, LEAVE,
     4000, SILENT},
    {HOLD_FAILED, EV(TIMER), 10000, "X", EXITS, SILENT},
    {HOLD_FAILED, EV(STOP), 1, "X", EXITS, SILENT},
    {HOLD_ALWAYS_FAILED, EV(CONNECTION_WAITING), 1, "f", HOLDS(ELAPSED(1000)),
     FAILED(BACKOFF), -1, 999},
    {HOLD_ALWAYS_FAILED, EV(TIMER), 1000, "L", SERVICE_LOCKING, LEAVE, 4000,
     SILENT},
    {HOLD_ALWAYS_FAILED, EV(STOP), 1, "X", EXITS, SILENT},
};
#define ROWS (sizeof(TABLE) / sizeof(TABLE[0]))

static int is_elapsed(uint64_t offset)
{
    return offset != NEVER && (offset & ELAPSED(0)) != 0;
}

/* Whether a deadline and its clock are what a table says. Without a deadline
 * the clock means nothing. */
static int deadline_is(uint64_t deadline, enum service_clock clock,
                       uint64_t offset)
{
    if (offset == NEVER)
        return deadline == SERVICE_NO_DEADLINE;
    return is_elapsed(offset)
               ? clock == SERVICE_CLOCK_ELAPSED &&
                     deadline == T0 + (offset & ~ELAPSED(0))
               : clock == SERVICE_CLOCK_AWAKE && deadline == AWAKE0 + offset;
}

static int row_holds(const struct row *row, step_fn step)
{
    struct service_machine m = set_up(row->setup);
    struct service_event event = event_of(row->event);
    struct service_output out;
    char actions[SERVICE_ACTIONS_MAX + 1];

    step(&m, &event, at_time(T0 + row->at), &out);
    actions_text(&out, actions);
    int recorded = strchr(row->actions, 'R') != NULL && row->failures >= 0;
    return strcmp(actions, row->actions) == 0 && m.state == row->state &&
           out.listen == row->listen &&
           deadline_is(out.deadline_ms, out.deadline_clock, row->deadline) &&
           out.result == row->result && out.reason == row->reason &&
           out.failures_changed == recorded &&
           (!recorded || out.failures == (unsigned)row->failures) &&
           out.retry_after_ms == row->retry_after;
}

/* An event without a row changes nothing but the two counters. */
static int pair_is_ignored(enum setup setup, enum service_event_type type,
                           uint64_t now, step_fn step)
{
    struct service_machine before = set_up(setup), m = before;
    struct service_event event = event_of(type);
    struct service_output out;

    step(&m, &event, at_time(now), &out);
    int same = out.action_count == 0 && out.listen == SETUP[setup].listen &&
               deadline_is(out.deadline_ms, out.deadline_clock,
                           SETUP[setup].deadline) &&
               out.result == SERVICE_RESULT_NONE && !out.failures_changed &&
               m.state == SETUP[setup].state;
    unsigned opened = type == SERVICE_EVENT_CONNECTION_OPENED;
    unsigned closed = type == SERVICE_EVENT_CONNECTION_CLOSED &&
                      before.open_connections > 0;
    same = same && m.open_connections ==
                       before.open_connections + opened - closed;
    m.open_connections = before.open_connections;
    if (type == SERVICE_EVENT_TARGET_WAIT_BEGIN ||
        type == SERVICE_EVENT_TARGET_WAIT_END)
        m.target_waits = before.target_waits;
    if (type == SERVICE_EVENT_STOP) /* a stop while stopping is remembered */
        m.exit_after_stop = before.exit_after_stop;
    return same && memcmp(&m, &before, sizeof(m)) == 0;
}

/* Number of rows and pairs that do not hold. */
static unsigned table_mismatches(const struct row *table, step_fn step,
                                 int verbose)
{
    unsigned wrong = 0;
    for (size_t i = 0; i < ROWS; i++) {
        if (row_holds(&table[i], step))
            continue;
        wrong++;
        if (verbose)
            fprintf(stderr, "row %zu (setup %d, event %d) does not hold\n", i,
                    (int)table[i].setup, (int)table[i].event);
    }
    for (int s = 0; s < SETUPS; s++) {
        struct service_machine m = set_up((enum setup)s);
        if (m.state != SETUP[s].state ||
            !deadline_is(m.deadline, m.deadline_clock, SETUP[s].deadline)) {
            wrong++;
            if (verbose)
                fprintf(stderr, "setup %d is not what it should be\n", s);
        }
        for (int e = 0; e < SERVICE_EVENT_TYPES; e++) {
            int listed = 0;
            for (size_t i = 0; i < ROWS; i++)
                listed |= (int)table[i].setup == s && (int)table[i].event == e;
            uint64_t now = T0 + 1;
            if (e == SERVICE_EVENT_TIMER && listed) {
                /* a timer that is early */
                now = T0 + (SETUP[s].deadline & ~ELAPSED(0)) - 1;
                listed = 0;
            }
            if (listed || pair_is_ignored((enum setup)s,
                                          (enum service_event_type)e, now,
                                          step))
                continue;
            wrong++;
            if (verbose)
                fprintf(stderr, "setup %d does not ignore event %d\n", s, e);
        }
    }
    return wrong;
}

/* ---- Sequences the table cannot show ---- */

#define EXPECT(condition)                                                   \
    do {                                                                    \
        if (!(condition)) {                                                 \
            fprintf(stderr, "%s:%d: %s\n", __FILE__, __LINE__, #condition); \
            return 0;                                                       \
        }                                                                   \
    } while (0)

static int failures_double_the_wait_up_to_a_minute(void)
{
    static const uint64_t WAITS[] = {1000,  2000,  4000,  8000, 16000,
                                     32000, 60000, 60000, 60000};
    struct service_machine m = set_up(HOLD_FAILED);
    uint64_t now = T0;
    for (unsigned i = 1; i < sizeof(WAITS) / sizeof(WAITS[0]); i++) {
        now += WAITS[i - 1];
        struct service_output out =
            feed(&m, SERVICE_EVENT_CONNECTION_WAITING, now - 1);
        EXPECT(m.state == SERVICE_HOLDING && out.retry_after_ms == 1);
        out = feed(&m, SERVICE_EVENT_CONNECTION_WAITING, now);
        EXPECT(m.state == SERVICE_LOCKING);
        feed(&m, SERVICE_EVENT_LOCKED, now);
        feed(&m, SERVICE_EVENT_PREPARED, now);
        feed(&m, SERVICE_EVENT_ADMITTED, now);
        out = feed(&m, SERVICE_EVENT_VM_OFF, now);
        EXPECT(out.failures == i + 1 && out.retry_after_ms == WAITS[i]);
    }
    return 1;
}

/* From a hold to ready, with nothing going wrong. */
static struct service_output wake_until_ready(struct service_machine *m,
                                              uint64_t now)
{
    feed(m, SERVICE_EVENT_CONNECTION_WAITING, now);
    feed(m, SERVICE_EVENT_LOCKED, now);
    feed(m, SERVICE_EVENT_PREPARED, now);
    feed(m, SERVICE_EVENT_ADMITTED, now);
    feed(m, SERVICE_EVENT_GUEST_CONNECTED, now);
    return feed(m, SERVICE_EVENT_GUEST_READY, now);
}

/* design.md 14.1: a service that dies as soon as it was ready, over and over,
 * waits longer each time instead of booting without a pause. */
static int ready_and_dead_over_and_over_waits_longer(void)
{
    static const uint64_t WAITS[] = {1000,  2000,  4000,  8000, 16000,
                                     32000, 60000, 60000, 60000};
    struct service_machine m = set_up(RUNNING);
    struct service_output out;
    uint64_t now = T0;
    for (unsigned i = 0; i < sizeof(WAITS) / sizeof(WAITS[0]); i++) {
        feed(&m, SERVICE_EVENT_GUEST_EXITED, now += 200);
        out = feed(&m, SERVICE_EVENT_VM_OFF, now += 100);
        EXPECT(out.reason == SERVICE_REASON_EXITED);
        EXPECT(out.failures_changed && out.failures == i + 1);
        EXPECT(out.retry_after_ms == WAITS[i]);
        out = wake_until_ready(&m, now += WAITS[i]);
        EXPECT(m.state == SERVICE_RUNNING && !out.failures_changed);
    }
    /* Connections and a sleep that is called off do not start the time that
     * it has to stay ready again, and how long the VM takes to go off does
     * not count. */
    uint64_t ready = now;
    feed(&m, SERVICE_EVENT_CONNECTION_OPENED, ready + 100);
    feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, ready + 50000 - IDLE_MS);
    feed(&m, SERVICE_EVENT_TIMER, ready + 50000);
    EXPECT(m.state == SERVICE_CHECKING);
    feed(&m, SERVICE_EVENT_CONNECTION_WAITING, ready + 50000);
    struct service_machine sooner = m;
    feed(&sooner, SERVICE_EVENT_GUEST_FAILED, ready + 59999);
    out = feed(&sooner, SERVICE_EVENT_VM_OFF, ready + 60300);
    EXPECT(out.failures == 10 && out.retry_after_ms == 60000);
    feed(&m, SERVICE_EVENT_GUEST_FAILED, ready + 60000);
    out = feed(&m, SERVICE_EVENT_VM_OFF, ready + 60300);
    EXPECT(out.failures == 1 && out.retry_after_ms == 1000);
    return 1;
}

/* A stop after a long good run clears the file too, before the VM is
 * released; one after a short run leaves it alone. */
static int a_stop_records_that_the_failures_are_over(void)
{
    for (int settled = 0; settled < 2; settled++) {
        struct service_machine m = set_up(RUNNING_AGAIN);
        char actions[SERVICE_ACTIONS_MAX + 1];
        uint64_t now = T0 + SERVICE_SETTLED_MS - !settled;
        feed(&m, SERVICE_EVENT_STOP, now);
        struct service_output out = feed(&m, SERVICE_EVENT_VM_OFF, now + 1);
        actions_text(&out, actions);
        EXPECT(strcmp(actions, settled ? "RvX" : "vX") == 0);
        EXPECT(out.failures_changed == settled && out.failures == 0);
    }
    return 1;
}

/* A slow client may take the rest of an answer after its VM is gone. Until
 * its connection ends it counts, also for the next VM; then the idle time
 * starts as usual. */
static int a_connection_may_outlive_its_vm(void)
{
    struct service_machine m = set_up(RUNNING_OPEN);
    struct service_output out = feed(&m, SERVICE_EVENT_VM_OFF, T0 + 100);
    EXPECT(m.state == SERVICE_HOLDING && m.open_connections == 1);
    out = wake_until_ready(&m, T0 + 1100);
    EXPECT(m.state == SERVICE_RUNNING &&
           out.deadline_ms == SERVICE_NO_DEADLINE);
    out = feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, T0 + 5000);
    EXPECT(m.open_connections == 0 &&
           out.deadline_clock == SERVICE_CLOCK_ELAPSED &&
           out.deadline_ms == T0 + 5000 + IDLE_MS);
    /* The same when it ends during the hold or the boot. */
    m = set_up(RUNNING_OPEN);
    feed(&m, SERVICE_EVENT_VM_OFF, T0 + 100);
    out = feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, T0 + 200);
    EXPECT(m.state == SERVICE_HOLDING && out.action_count == 0);
    out = wake_until_ready(&m, T0 + 1100);
    EXPECT(out.deadline_ms == T0 + 1100 + IDLE_MS);
    return 1;
}

static struct service_output feed_at(struct service_machine *m,
                                     enum service_event_type type,
                                     uint64_t elapsed, uint64_t awake)
{
    struct service_event event = event_of(type);
    struct service_output out;
    service_machine_step(m, &event,
                         (struct service_time){T0 + elapsed, AWAKE0 + awake},
                         &out);
    return out;
}

/* The Mac sleeps an hour in the middle of each. What a guest or the owner has
 * to do gets its whole time afterwards; idle time and the wait after a
 * failure go on meanwhile, and being ready does not. */
static int a_sleeping_mac_stops_only_the_deadlines_for_work(void)
{
    enum { HOUR = 3600 * 1000 };
    static const struct {
        enum setup setup;
        uint64_t limit;
        enum service_state after;
    } WORK[] = {
        {LOCKING, 3000, SERVICE_HOLDING},
        {BOOTING, 7000, SERVICE_STOPPING},
        {CONFIGURED, 7000, SERVICE_STOPPING},
        {SLEEPING_FORCED, 50, SERVICE_DONE},
        {HOLD_REFUSED, 10000, SERVICE_DONE},
    };
    struct service_output out;
    for (size_t i = 0; i < sizeof(WORK) / sizeof(WORK[0]); i++) {
        struct service_machine m = set_up(WORK[i].setup);
        uint64_t limit = WORK[i].limit;
        enum service_state before = m.state;
        out = feed_at(&m, SERVICE_EVENT_TIMER, HOUR, limit - 1);
        EXPECT(m.state == before && out.action_count == 0);
        feed_at(&m, SERVICE_EVENT_TIMER, HOUR + 1, limit);
        EXPECT(m.state == WORK[i].after);
    }
    /* The guest unmounts its disks; it is not forced off for the Mac's nap. */
    struct service_machine m = set_up(SLEEPING);
    out = feed_at(&m, SERVICE_EVENT_TIMER, HOUR, 399);
    EXPECT(out.action_count == 0);
    out = feed_at(&m, SERVICE_EVENT_TIMER, HOUR + 1, 400);
    EXPECT(out.action_count == 1 &&
           out.actions[0] == SERVICE_ACTION_FORCE_STOP);
    /* A target that wakes stops the ready deadline; both naps count. */
    m = set_up(CONFIGURED);
    feed_at(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN, HOUR, 5000);
    out = feed_at(&m, SERVICE_EVENT_TARGET_WAIT_END, 2 * HOUR, 6000);
    EXPECT(out.deadline_clock == SERVICE_CLOCK_AWAKE &&
           out.deadline_ms == AWAKE0 + 8000);

    m = set_up(RUNNING);
    out = feed_at(&m, SERVICE_EVENT_TIMER, HOUR, 1);
    EXPECT(m.state == SERVICE_CHECKING);
    m = set_up(HOLD_ALWAYS_FAILED);
    feed_at(&m, SERVICE_EVENT_TIMER, HOUR, 1);
    EXPECT(m.state == SERVICE_LOCKING);
    m = set_up(HOLD_FAILED);
    feed_at(&m, SERVICE_EVENT_CONNECTION_WAITING, HOUR, 1);
    EXPECT(m.state == SERVICE_LOCKING);
    m = set_up(RUNNING_AGAIN);
    out = feed_at(&m, SERVICE_EVENT_VM_OFF, HOUR, 59999);
    EXPECT(out.failures == 4);
    return 1;
}

static int stored_history_is_bounded(void)
{
    static const struct {
        unsigned failures;
        int64_t age;
        uint64_t left;
    } CASES[] = {
        {0, 0, 0},          {1, 0, 1000},         {1, 999, 1},
        {1, 1000, 0},       {2, 1000, 1000},      {7, 0, 60000},
        {7, INT64_MAX, 0},  {7, INT64_MIN, 60000}, {7, -1, 60000},
        {UINT32_MAX, 59999, 1}, {UINT32_MAX, 60000, 0},
    };
    for (size_t i = 0; i < sizeof(CASES) / sizeof(CASES[0]); i++) {
        struct service_machine m = set_up(LOCKING);
        struct service_event locked = {.type = SERVICE_EVENT_LOCKED,
                                       .failures = CASES[i].failures,
                                       .failure_age_ms = CASES[i].age};
        struct service_output out;
        service_machine_step(&m, &locked, at_time(T0), &out);
        out = feed(&m, SERVICE_EVENT_PREPARED, T0);
        EXPECT(out.retry_after_ms == CASES[i].left);
        EXPECT(m.state == (CASES[i].left ? SERVICE_HOLDING
                                         : SERVICE_ADMITTING));
    }
    /* The counter saturates instead of wrapping to "no failure". */
    struct service_machine m = set_up(LOCKING);
    struct service_event locked = {.type = SERVICE_EVENT_LOCKED,
                                   .failures = UINT32_MAX,
                                   .failure_age_ms = INT64_MAX};
    struct service_output out;
    service_machine_step(&m, &locked, at_time(T0), &out);
    out = feed(&m, SERVICE_EVENT_STEP_FAILED, T0);
    EXPECT(out.failures == UINT32_MAX && out.retry_after_ms == 60000);
    return 1;
}

/* Only the first LOCKED of a process brings the file's history. */
static int own_history_beats_the_file(void)
{
    struct service_machine m = set_up(HOLD_FAILED);
    struct service_event locked = {.type = SERVICE_EVENT_LOCKED,
                                   .failures = 7, .failure_age_ms = 0};
    struct service_output out;
    feed(&m, SERVICE_EVENT_CONNECTION_WAITING, T0 + 1000);
    service_machine_step(&m, &locked, at_time(T0 + 1000), &out);
    feed(&m, SERVICE_EVENT_PREPARED, T0 + 1000);
    EXPECT(m.state == SERVICE_ADMITTING);
    out = feed(&m, SERVICE_EVENT_STEP_FAILED, T0 + 1000);
    EXPECT(out.failures == 2);
    return 1;
}

/* Two overlapping target waits stop the ready deadline once. */
static int overlapping_target_waits_stop_the_deadline(void)
{
    struct service_machine m = set_up(CONFIGURED);
    struct service_output out;
    feed(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN, T0 + 5000);
    feed(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN, T0 + 6000);
    out = feed(&m, SERVICE_EVENT_TARGET_WAIT_END, T0 + 50000);
    EXPECT(out.deadline_ms == SERVICE_NO_DEADLINE);
    out = feed(&m, SERVICE_EVENT_TIMER, T0 + 60000);
    EXPECT(m.state == SERVICE_CONFIGURED);
    out = feed(&m, SERVICE_EVENT_TARGET_WAIT_END, T0 + 70000);
    EXPECT(out.deadline_ms == AWAKE0 + 72000);
    /* A wait that begins after the deadline passed gains no time. */
    feed(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN, T0 + 73000);
    out = feed(&m, SERVICE_EVENT_TARGET_WAIT_END, T0 + 80000);
    EXPECT(out.deadline_ms == AWAKE0 + 80000);
    feed(&m, SERVICE_EVENT_TIMER, T0 + 80000);
    EXPECT(m.state == SERVICE_STOPPING);
    return 1;
}

/* Requirement 4.3: neither a silent nor a one-way connection is reported as
 * anything but open, so only its close starts the idle time; outgoing
 * connections have no event that keeps the VM awake. */
static int only_open_connections_keep_it_awake(void)
{
    struct service_machine m = set_up(RUNNING_OPEN);
    struct service_output out;
    for (int day = 1; day <= 3; day++) {
        out = feed(&m, SERVICE_EVENT_TIMER,
                   T0 + (uint64_t)day * 24 * 3600 * 1000);
        EXPECT(m.state == SERVICE_RUNNING && out.action_count == 0 &&
               out.deadline_ms == SERVICE_NO_DEADLINE);
    }
    feed(&m, SERVICE_EVENT_CONNECTION_OPENED, T0 + 1);
    out = feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, T0 + 2);
    EXPECT(out.deadline_ms == SERVICE_NO_DEADLINE);
    out = feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, T0 + 3);
    EXPECT(out.deadline_ms == T0 + 3 + IDLE_MS);
    out = feed(&m, SERVICE_EVENT_TARGET_WAIT_BEGIN, T0 + 100);
    EXPECT(out.deadline_ms == T0 + 3 + IDLE_MS);
    /* A close too many does not wrap the counter. */
    out = feed(&m, SERVICE_EVENT_CONNECTION_CLOSED, T0 + 101);
    EXPECT(m.open_connections == 0 && out.deadline_ms == T0 + 3 + IDLE_MS);
    return 1;
}

/* A stop during a failing stop still records the failure, answers nobody and
 * does not get more time. */
static int stop_during_a_failing_stop_ends_the_process(void)
{
    struct service_machine m = set_up(FAILING);
    char actions[SERVICE_ACTIONS_MAX + 1];
    struct service_output out = feed(&m, SERVICE_EVENT_STOP, T0 + 200);
    EXPECT(out.action_count == 0 && out.deadline_ms == AWAKE0 + 400);
    out = feed(&m, SERVICE_EVENT_VM_OFF, T0 + 300);
    actions_text(&out, actions);
    EXPECT(strcmp(actions, "RvlX") == 0 && m.state == SERVICE_DONE);
    return 1;
}

static int control_socket_exists_only_with_a_vm(void)
{
    for (int s = 0; s < SETUPS; s++) {
        struct service_machine m = set_up((enum setup)s);
        const char *text = service_machine_control_state(&m);
        const char *want = NULL;
        if (s == BOOTING || s == CONFIGURED || s == CONFIGURED_WAIT)
            want = "starting";
        else if (s >= RUNNING && s <= CHECKING)
            want = "running";
        else if (s >= SLEEPING && s <= FAILING_FORCED)
            want = "stopping";
        EXPECT((text == NULL) == (want == NULL));
        EXPECT(!want || strcmp(text, want) == 0);
    }
    return 1;
}

static int default_limits_fit_launchd(void)
{
    struct service_limits limits = SERVICE_LIMITS_DEFAULT;
    EXPECT(limits.ready_ms == 60000 && limits.hold_ms == 10000);
    EXPECT(limits.stop_ms > 10000); /* init's grace of 10 s, then the disks */
    EXPECT(limits.stop_ms + limits.force_stop_ms < 30000);
    return 1;
}

/* ---- Random runs ---- */

static uint64_t rng_state;

static uint64_t rng(void) /* splitmix64 */
{
    uint64_t z = rng_state += UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ (z >> 30)) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)) * UINT64_C(0x94d049bb133111eb);
    return z ^ (z >> 31);
}

static unsigned pick(unsigned n)
{
    return (unsigned)(rng() % n);
}

#define SERVICES 4

enum vm { VM_NONE, VM_BOOTING, VM_CONNECTED, VM_READY };

/* What the Mac knows of one service, kept without looking at the machine's
 * fields. */
struct model {
    unsigned memory;
    uint64_t idle_ms;

    int alive;              /* a service-run process exists */
    struct service_machine machine;
    enum service_listen listen;
    uint64_t deadline;
    enum service_clock clock; /* of the deadline */
    enum service_action pending; /* the asynchronous step to be answered */
    int has_pending;

    enum vm vm;
    int counted;            /* identity file of a live process: admission */
    int leftovers;          /* files a dead process left */
    int lock_held;
    int stop_requested, forced;
    int cancelled;          /* the forwarded connections, not reported yet */

    unsigned backlog, open, waits;
    uint64_t unused_since;  /* running without a connection since then */
    int resting;            /* no connection since unused_since */

    unsigned failures;      /* what the result file holds */
    uint64_t failed_at;
    int ready;              /* the service is ready and nobody ended it */
    uint64_t ready_at;      /* awake */
    int good_run;           /* it settled or slept, not recorded yet */
    int given_time;         /* the owner or the guest has something to do */
    uint64_t given_at, given_for; /* awake */
    int served;             /* reached RUNNING at least once */
};

struct world {
    step_fn step;
    uint64_t now;   /* elapsed */
    uint64_t awake; /* falls behind when the Mac sleeps */
    unsigned memory_limit;
    struct model services[SERVICES];
    const char *violation;
    unsigned started, slept, refused, cancelled_sleeps, killed, naps, settled;
};

static void pass_time(struct world *w, uint64_t ms)
{
    w->now += ms;
    w->awake += ms;
}

/* How long until the deadline of s, on whatever clock. */
static uint64_t time_left(const struct world *w, const struct model *s)
{
    uint64_t now = s->clock == SERVICE_CLOCK_AWAKE ? w->awake : w->now;
    if (s->deadline == SERVICE_NO_DEADLINE)
        return UINT64_MAX;
    return s->deadline > now ? s->deadline - now : 0;
}

static void violate(struct world *w, const char *what)
{
    if (!w->violation)
        w->violation = what;
}

static void deliver(struct world *w, struct model *s,
                    struct service_event event);

static void deliver_type(struct world *w, struct model *s,
                         enum service_event_type type)
{
    deliver(w, s, (struct service_event){.type = type});
}

static unsigned expected_wait(unsigned failures)
{
    static const unsigned WAITS[] = {0,    1000,  2000,  4000,
                                     8000, 16000, 32000, 60000};
    return WAITS[failures < 7 ? failures : 7];
}

/* The process is gone, and with it its VM, its locks and its connections. */
static void process_ends(struct model *s)
{
    s->leftovers = s->leftovers || s->counted;
    s->alive = s->has_pending = s->counted = s->lock_held = 0;
    s->open = s->waits = 0;
    s->ready = s->good_run = s->given_time = 0;
    s->vm = VM_NONE;
    s->listen = SERVICE_LISTEN_LEAVE;
    s->deadline = SERVICE_NO_DEADLINE;
}

static void give_time(struct world *w, struct model *s, uint64_t ms)
{
    s->given_time = 1;
    s->given_at = w->awake;
    s->given_for = ms;
}

static void launch(struct world *w, struct model *s)
{
    s->alive = 1;
    s->stop_requested = s->forced = s->resting = 0;
    service_machine_init(&s->machine, &LIMITS);
    deliver_type(w, s, SERVICE_EVENT_START);
}

static void perform(struct world *w, struct model *s,
                    const struct service_output *out, enum service_action act,
                    enum service_event_type cause)
{
    switch (act) {
    case SERVICE_ACTION_ACQUIRE_LOCK:
        give_time(w, s, LIMITS.lock_wait_ms);
        /* fall through */
    case SERVICE_ACTION_PREPARE:
    case SERVICE_ACTION_ADMIT:
        if (s->has_pending)
            violate(w, "two steps at once");
        if (act != SERVICE_ACTION_ACQUIRE_LOCK && !s->lock_held)
            violate(w, "a step of the wake without the lifecycle lock");
        s->pending = act;
        s->has_pending = 1;
        break;
    case SERVICE_ACTION_RELEASE_LOCK:
        s->lock_held = 0;
        s->has_pending = 0;
        s->given_time = 0;
        break;
    case SERVICE_ACTION_START_VM: {
        if (cause != SERVICE_EVENT_ADMITTED)
            violate(w, "P1: a VM starts without being admitted");
        if (s->vm != VM_NONE)
            violate(w, "P3: a second VM of one service");
        if (!s->lock_held)
            violate(w, "P3: a VM starts without the lifecycle lock");
        if (s->leftovers)
            violate(w, "P4: a VM starts beside leftovers");
        if (s->stop_requested)
            violate(w, "a VM starts after a stop request");
        if (s->failures > 0 &&
            w->now < s->failed_at + expected_wait(s->failures))
            violate(w, "a VM starts during the wait after a failure");
        give_time(w, s, LIMITS.ready_ms);
        s->vm = VM_BOOTING;
        s->counted = 1;
        s->forced = 0;
        w->started++;
        unsigned used = 0;
        for (int i = 0; i < SERVICES; i++)
            used += w->services[i].vm != VM_NONE ? w->services[i].memory : 0;
        if (used > w->memory_limit)
            violate(w, "P1: more memory than the limit");
        break;
    }
    case SERVICE_ACTION_CONFIGURE_GUEST:
        if (s->vm != VM_CONNECTED)
            violate(w, "a configuration for no guest");
        break;
    case SERVICE_ACTION_STOP_GUEST:
        if (s->vm != VM_CONNECTED && s->vm != VM_READY)
            violate(w, "stop is sent to no guest");
        give_time(w, s, LIMITS.stop_ms);
        break;
    case SERVICE_ACTION_FORCE_STOP:
        give_time(w, s, LIMITS.force_stop_ms);
        s->forced = 1;
        break;
    case SERVICE_ACTION_RELEASE_VM:
        if (s->vm != VM_NONE)
            violate(w, "P1: a VM that runs is no longer counted");
        s->counted = 0;
        s->cancelled = 1;
        s->given_time = 0;
        break;
    case SERVICE_ACTION_RECORD:
        if (out->result == SERVICE_RESULT_NONE)
            violate(w, "a record without a result");
        if (out->failures_changed) {
            if (cause == SERVICE_EVENT_VM_OFF && !s->counted)
                violate(w, "a failure is recorded after the VM is released");
            unsigned before = s->good_run ? 0 : s->failures;
            if (out->failures == 0 ? !s->good_run
                                   : out->failures != before + 1)
                violate(w, "the failures in a row are miscounted");
            s->good_run = 0;
            s->failures = out->failures;
            s->failed_at = w->now;
        }
        break;
    case SERVICE_ACTION_CHECK_BACKLOG:
        if (s->listen != SERVICE_LISTEN_LEAVE)
            violate(w, "the backlog is checked while connections are taken");
        break; /* answered after the output is carried out */
    case SERVICE_ACTION_FAIL_WAITING:
        if (s->vm != VM_NONE)
            violate(w, "a connection is failed while a VM exists");
        if (out->result != SERVICE_RESULT_REFUSED &&
            out->result != SERVICE_RESULT_FAILED)
            violate(w, "a failure answer without a reason");
        s->backlog = 0;
        break;
    case SERVICE_ACTION_EXIT:
        if (s->vm != VM_NONE && !s->forced)
            violate(w, "the process ends beside a VM it did not turn off");
        if (s->good_run && s->failures > 0)
            violate(w, "failures are remembered after a good run");
        process_ends(s);
        break;
    }
}

static void deliver(struct world *w, struct model *s,
                    struct service_event event)
{
    if (!s->alive || w->violation)
        return;
    struct model others[SERVICES];
    int self = (int)(s - w->services);
    memcpy(others, w->services, sizeof(others));

    if (event.type == SERVICE_EVENT_STOP)
        s->stop_requested = 1;
    if (event.type == SERVICE_EVENT_TIMER && s->given_time &&
        w->awake - s->given_at < s->given_for)
        s->given_time = 2; /* nothing may give up on it now */
    if (event.type == SERVICE_EVENT_GUEST_READY) {
        s->given_time = 0;
    } else if (s->ready && (event.type == SERVICE_EVENT_BACKLOG_EMPTY ||
                            event.type == SERVICE_EVENT_STOP ||
                            event.type == SERVICE_EVENT_GUEST_FAILED ||
                            event.type == SERVICE_EVENT_GUEST_PANIC ||
                            event.type == SERVICE_EVENT_GUEST_EXITED ||
                            event.type == SERVICE_EVENT_VM_OFF)) {
        int settled = w->awake - s->ready_at >= 60000;
        w->settled += settled && s->failures > 0;
        s->good_run = settled || event.type == SERVICE_EVENT_BACKLOG_EMPTY;
        s->ready = 0;
    }
    if (event.type == SERVICE_EVENT_GUEST_EXITED)
        s->given_time = 0; /* it powers off untold, in the time of a stop */
    struct service_output out;
    w->step(&s->machine, &event, (struct service_time){w->now, w->awake},
            &out);
    if (s->given_time == 2) {
        if (out.action_count > 0)
            violate(w, "a deadline for work runs while the Mac sleeps");
        s->given_time = 1;
    }
    if (out.action_count > SERVICE_ACTIONS_MAX) {
        violate(w, "too many actions");
        return;
    }
    int was_listening = s->listen == SERVICE_LISTEN_ACCEPT;
    s->listen = out.listen;
    if (event.type == SERVICE_EVENT_GUEST_READY &&
        s->listen == SERVICE_LISTEN_ACCEPT) { /* not while it is stopped */
        s->ready = 1;
        s->ready_at = w->awake;
    }
    s->deadline = out.deadline_ms;
    s->clock = out.deadline_clock;
    if (s->listen == SERVICE_LISTEN_ACCEPT) {
        if (s->vm != VM_READY)
            violate(w, "connections are taken without a ready service");
        if (!was_listening) {
            s->resting = s->open == 0;
            s->unused_since = w->now;
            s->served = 1;
        }
    }
    if (event.type == SERVICE_EVENT_REFUSED) {
        w->refused++;
        for (size_t i = 0; i < out.action_count; i++)
            if (out.actions[i] == SERVICE_ACTION_START_VM)
                violate(w, "P1: a refused VM starts");
    }

    int check = 0;
    for (size_t i = 0; i < out.action_count && s->alive; i++) {
        check |= out.actions[i] == SERVICE_ACTION_CHECK_BACKLOG;
        perform(w, s, &out, out.actions[i], event.type);
    }
    /* The owner cancelled them; their ends arrive as events of their own. */
    while (s->alive && s->cancelled && (s->open > 0 || s->waits > 0)) {
        int connection = s->open > 0;
        s->open -= connection ? 1 : 0;
        s->waits -= connection ? 0 : 1;
        if (s->open == 0 && s->waits == 0)
            s->cancelled = 0;
        deliver_type(w, s, connection ? SERVICE_EVENT_CONNECTION_CLOSED
                                      : SERVICE_EVENT_TARGET_WAIT_END);
    }
    s->cancelled = 0;
    /* P2: nothing about another service changed. */
    for (int i = 0; i < SERVICES; i++)
        if (i != self &&
            memcmp(&others[i], &w->services[i], sizeof(others[i])) != 0)
            violate(w, "P2: a step changed another service");
    if (check) {
        /* The one way to fall asleep. */
        if (s->open > 0 || !s->resting ||
            w->now - s->unused_since < s->idle_ms || s->idle_ms == 0)
            violate(w, "sleep although it was used, or never sleeps");
        if (s->backlog > 0) {
            w->cancelled_sleeps++;
            deliver_type(w, s, SERVICE_EVENT_CONNECTION_WAITING);
            if (s->alive && s->listen != SERVICE_LISTEN_ACCEPT)
                violate(w, "sleep although a connection waits");
        } else {
            w->slept++;
            deliver_type(w, s, SERVICE_EVENT_BACKLOG_EMPTY);
        }
    }
    if (!s->alive || w->violation)
        return;
    if ((s->listen != SERVICE_LISTEN_LEAVE) && s->lock_held)
        violate(w, "the lifecycle lock is kept without a wake");
    /* Something must always be able to move the process on. */
    int moves = s->has_pending || s->deadline != SERVICE_NO_DEADLINE ||
                s->listen != SERVICE_LISTEN_LEAVE || s->waits > 0;
    if (!moves && !check)
        violate(w, "the process waits for nothing");
}

static void answer_pending(struct world *w, struct model *s, int may_fail)
{
    enum service_action step = s->pending;
    s->has_pending = 0;
    s->given_time = 0;
    if (may_fail && pick(10) == 0) {
        deliver_type(w, s, SERVICE_EVENT_STEP_FAILED);
        return;
    }
    if (step == SERVICE_ACTION_ACQUIRE_LOCK) {
        s->lock_held = 1;
        deliver(w, s, (struct service_event){
                          .type = SERVICE_EVENT_LOCKED,
                          .failures = s->failures,
                          .failure_age_ms = (int64_t)(w->now - s->failed_at)});
    } else if (step == SERVICE_ACTION_PREPARE) {
        s->leftovers = 0;
        deliver(w, s, (struct service_event){.type = SERVICE_EVENT_PREPARED,
                                             .idle_ms = s->idle_ms});
    } else {
        /* Like admission: what it can see is counted, nothing else. */
        unsigned counted = 0;
        for (int i = 0; i < SERVICES; i++)
            counted += w->services[i].counted ? w->services[i].memory : 0;
        deliver_type(w, s, counted + s->memory <= w->memory_limit
                               ? SERVICE_EVENT_ADMITTED
                               : SERVICE_EVENT_REFUSED);
    }
}

static void guest_moves(struct world *w, struct model *s)
{
    unsigned what = pick(20);
    if (what == 0) {
        deliver_type(w, s, SERVICE_EVENT_GUEST_PANIC);
    } else if (what == 1) {
        deliver_type(w, s, SERVICE_EVENT_GUEST_FAILED);
    } else if (what == 2 && s->vm == VM_READY) {
        deliver_type(w, s, SERVICE_EVENT_GUEST_EXITED);
    } else if (what <= 4) {
        s->vm = VM_NONE;
        deliver_type(w, s, SERVICE_EVENT_VM_OFF);
    } else if (s->vm == VM_BOOTING) {
        s->vm = VM_CONNECTED;
        deliver_type(w, s, SERVICE_EVENT_GUEST_CONNECTED);
    } else if (s->vm == VM_CONNECTED) {
        s->vm = VM_READY;
        deliver_type(w, s, SERVICE_EVENT_GUEST_READY);
    }
}

static void take_connections(struct world *w, struct model *s)
{
    if (!s->alive) {
        if (s->backlog > 0)
            launch(w, s); /* launchd */
    } else if (s->listen == SERVICE_LISTEN_WATCH && s->backlog > 0) {
        deliver_type(w, s, SERVICE_EVENT_CONNECTION_WAITING);
    } else if (s->listen == SERVICE_LISTEN_ACCEPT && s->backlog > 0) {
        s->backlog--;
        s->open++;
        s->resting = 0;
        deliver_type(w, s, SERVICE_EVENT_CONNECTION_OPENED);
    }
}

static void close_connection(struct world *w, struct model *s)
{
    if (s->open == 0)
        return;
    if (--s->open == 0) {
        s->resting = 1;
        s->unused_since = w->now;
    }
    deliver_type(w, s, SERVICE_EVENT_CONNECTION_CLOSED);
}

static void fire_timer(struct world *w, struct model *s)
{
    if (s->alive && time_left(w, s) == 0)
        deliver_type(w, s, SERVICE_EVENT_TIMER);
}

static void random_event(struct world *w)
{
    struct model *s = &w->services[pick(SERVICES)];
    switch (pick(16)) {
    case 0:
    case 1:
        s->backlog++;
        take_connections(w, s);
        break;
    case 2:
        if (s->backlog > 0)
            s->backlog--; /* a client that gave up */
        break;
    case 3:
    case 4:
        take_connections(w, s);
        break;
    case 5:
    case 6:
        close_connection(w, s);
        break;
    case 7:
    case 8:
        if (s->alive && s->has_pending)
            answer_pending(w, s, 1);
        break;
    case 9:
    case 10:
        if (s->alive && s->vm != VM_NONE)
            guest_moves(w, s);
        break;
    case 11:
        if (s->alive && s->vm != VM_NONE && s->vm != VM_BOOTING) {
            s->waits++;
            deliver_type(w, s, SERVICE_EVENT_TARGET_WAIT_BEGIN);
        }
        break;
    case 12:
        if (s->alive && s->waits > 0) {
            s->waits--;
            deliver_type(w, s, SERVICE_EVENT_TARGET_WAIT_END);
        }
        break;
    case 13:
        if (pick(8) == 0 && s->alive) {
            w->killed++;
            process_ends(s);
        } else if (pick(8) == 0) {
            deliver_type(w, s, SERVICE_EVENT_STOP);
        }
        break;
    default: {
        /* Time: to the next deadline, or a little further. */
        uint64_t next = UINT64_MAX;
        for (int i = 0; i < SERVICES; i++)
            if (w->services[i].alive && time_left(w, &w->services[i]) < next)
                next = time_left(w, &w->services[i]);
        pass_time(w, pick(3) || next == UINT64_MAX ? pick(500) : next);
        if (pick(50) == 0) {
            w->naps++;
            w->now += pick(200000);
        } else if (pick(50) == 0) {
            pass_time(w, pick(120000)); /* nothing happens for long */
        }
        for (int i = 0; i < SERVICES; i++)
            if (pick(4)) /* sometimes the timer is late */
                fire_timer(w, &w->services[i]);
        break;
    }
    }
}

static void world_init(struct world *w, step_fn step)
{
    memset(w, 0, sizeof(*w));
    w->step = step;
    w->now = T0;
    w->awake = AWAKE0;
    w->memory_limit = 1000;
    for (int i = 0; i < SERVICES; i++) {
        struct model *s = &w->services[i];
        s->memory = 200 + 100 * pick(5);
        s->idle_ms = pick(4) == 0 ? 0 : 1000 + pick(3000);
        s->deadline = SERVICE_NO_DEADLINE;
    }
}

struct totals {
    unsigned started, slept, refused, cancelled_sleeps, killed, served, naps,
        settled;
};

/* NULL, or the property that one random run broke. */
static const char *random_run(uint64_t seed, unsigned events, step_fn step,
                              struct totals *totals)
{
    static struct world w;
    rng_state = seed;
    world_init(&w, step);
    for (unsigned i = 0; i < events && !w.violation; i++)
        random_event(&w);
    if (totals) {
        totals->started += w.started;
        totals->slept += w.slept;
        totals->refused += w.refused;
        totals->cancelled_sleeps += w.cancelled_sleeps;
        totals->killed += w.killed;
        totals->naps += w.naps;
        totals->settled += w.settled;
        for (int i = 0; i < SERVICES; i++)
            totals->served += (unsigned)w.services[i].served;
    }
    return w.violation;
}

/* P4. One service goes from asleep to serving one connection and back to
 * sleep, one move at a time and with nothing failing. */
static int calm_move(struct world *w, struct model *s)
{
    if (!s->alive) {
        if (s->backlog == 0)
            return 0;
        launch(w, s);
    } else if (s->has_pending) {
        answer_pending(w, s, 0);
    } else if (s->listen == SERVICE_LISTEN_ACCEPT && s->backlog > 0) {
        take_connections(w, s);
    } else if (s->open > 0) {
        close_connection(w, s);
    } else if (s->listen == SERVICE_LISTEN_LEAVE && s->vm == VM_BOOTING &&
               !s->forced) {
        s->vm = VM_CONNECTED;
        deliver_type(w, s, SERVICE_EVENT_GUEST_CONNECTED);
    } else if (s->machine.state == SERVICE_CONFIGURED) {
        s->vm = VM_READY;
        deliver_type(w, s, SERVICE_EVENT_GUEST_READY);
    } else if (s->machine.state == SERVICE_STOPPING) {
        s->vm = VM_NONE;
        deliver_type(w, s, SERVICE_EVENT_VM_OFF);
    } else {
        pass_time(w, time_left(w, s));
        deliver_type(w, s, SERVICE_EVENT_TIMER);
    }
    return 1;
}

enum interruption { KILLED, STOPPED, VM_LOST, INTERRUPTIONS };

/* The number of moves of a run that is interrupted before move `cut` and then
 * repeated with a new connection, or 0 when its end is not that of an
 * undisturbed run: asleep, nothing left behind, no failure remembered. */
static unsigned interrupted_run(step_fn step, unsigned cut,
                                enum interruption how)
{
    static struct world w;
    rng_state = 1;
    world_init(&w, step);
    struct model *s = &w.services[0];
    s->memory = 500;
    s->idle_ms = 2000;
    s->backlog = 1;
    unsigned moves = 0;
    while (calm_move(&w, s) && moves++ < 100) {
        if (moves != cut)
            continue;
        if (how == KILLED) {
            process_ends(s);
        } else if (how == STOPPED) {
            deliver_type(&w, s, SERVICE_EVENT_STOP);
        } else if (s->vm != VM_NONE) {
            s->vm = VM_NONE;
            deliver_type(&w, s, SERVICE_EVENT_VM_OFF);
        }
        while (how != KILLED && s->alive && moves++ < 100)
            calm_move(&w, s);
        pass_time(&w, SERVICE_BACKOFF_MAX_MS);
        s->served = 0;
        s->backlog = 1;
    }
    if (w.violation || !s->served || s->alive || s->vm != VM_NONE ||
        s->counted || s->leftovers || s->lock_held || s->backlog ||
        s->failures || moves >= 100) {
        fprintf(stderr, "P4: cut before move %u, interruption %d: %s\n", cut,
                (int)how, w.violation ? w.violation : "a different end");
        return 0;
    }
    return moves;
}

static int interrupted_wakes_end_like_undisturbed_ones(void)
{
    unsigned moves = interrupted_run(service_machine_step, 0, KILLED);
    /* start, lock, prepare, admit, connect, ready, take, close, idle, off */
    EXPECT(moves == 10);
    for (unsigned cut = 1; cut <= moves; cut++)
        for (int how = 0; how < INTERRUPTIONS; how++)
            EXPECT(interrupted_run(service_machine_step, cut,
                                   (enum interruption)how) > 0);
    return 1;
}

/* ---- Wrong machines, to see that the checks see them ---- */

static void drop_action(struct service_output *out, enum service_action act)
{
    size_t kept = 0;
    for (size_t i = 0; i < out->action_count; i++)
        if (out->actions[i] != act)
            out->actions[kept++] = out->actions[i];
    out->action_count = kept;
}

static void ignores_the_backlog(struct service_machine *m,
                                const struct service_event *event,
                                struct service_time now,
                                struct service_output *out)
{
    struct service_event changed = *event;
    if (m->state == SERVICE_CHECKING &&
        event->type == SERVICE_EVENT_CONNECTION_WAITING)
        changed.type = SERVICE_EVENT_BACKLOG_EMPTY;
    service_machine_step(m, &changed, now, out);
}

static void admits_what_was_refused(struct service_machine *m,
                                    const struct service_event *event,
                                    struct service_time now,
                                    struct service_output *out)
{
    struct service_event changed = *event;
    if (event->type == SERVICE_EVENT_REFUSED)
        changed.type = SERVICE_EVENT_ADMITTED;
    service_machine_step(m, &changed, now, out);
}

static void ignores_open_connections(struct service_machine *m,
                                     const struct service_event *event,
                                     struct service_time now,
                                     struct service_output *out)
{
    struct service_event changed = *event;
    if (event->type == SERVICE_EVENT_CONNECTION_OPENED)
        changed.type = SERVICE_EVENT_BACKLOG_EMPTY;
    service_machine_step(m, &changed, now, out);
}

static void takes_a_forced_vm_for_off(struct service_machine *m,
                                      const struct service_event *event,
                                      struct service_time now,
                                      struct service_output *out)
{
    service_machine_step(m, event, now, out);
    if (out->action_count != 1 || out->actions[0] != SERVICE_ACTION_FORCE_STOP)
        return;
    struct service_event off = {.type = SERVICE_EVENT_VM_OFF};
    service_machine_step(m, &off, now, out);
    drop_action(out, SERVICE_ACTION_RELEASE_VM);
}

static void forgets_the_wait(struct service_machine *m,
                             const struct service_event *event,

                             struct service_time now,
                             struct service_output *out)
{
    service_machine_step(m, event, now, out);
    m->not_before = 0;
}

static void keeps_the_lock(struct service_machine *m,
                           const struct service_event *event,
                           struct service_time now, struct service_output *out)
{
    service_machine_step(m, event, now, out);
    drop_action(out, SERVICE_ACTION_RELEASE_LOCK);
}

static void uncounts_a_stopping_vm(struct service_machine *m,
                                   const struct service_event *event,
                                   struct service_time now,
                                   struct service_output *out)
{
    service_machine_step(m, event, now, out);
    if (out->action_count == 1 && out->actions[0] == SERVICE_ACTION_STOP_GUEST)
        out->actions[out->action_count++] = SERVICE_ACTION_RELEASE_VM;
}

static void loses_the_stop_deadline(struct service_machine *m,
                                 const struct service_event *event,
                                 struct service_time now,
                                 struct service_output *out)
{
    service_machine_step(m, event, now, out);
    if (m->state == SERVICE_STOPPING)
        out->deadline_ms = m->deadline = SERVICE_NO_DEADLINE;
}

static void records_after_the_release(struct service_machine *m,
                                      const struct service_event *event,
                                      struct service_time now,
                                      struct service_output *out)
{
    service_machine_step(m, event, now, out);
    if (out->action_count > 1 && out->actions[0] == SERVICE_ACTION_RECORD &&
        out->actions[1] == SERVICE_ACTION_RELEASE_VM) {
        out->actions[0] = SERVICE_ACTION_RELEASE_VM;
        out->actions[1] = SERVICE_ACTION_RECORD;
    }
}

/* As if there were one clock, and it ran while the Mac sleeps. */
static void works_while_the_mac_sleeps(struct service_machine *m,
                                       const struct service_event *event,
                                       struct service_time now,
                                       struct service_output *out)
{
    now.awake_ms = now.elapsed_ms;
    service_machine_step(m, event, now, out);
    out->deadline_clock = m->deadline_clock = SERVICE_CLOCK_ELAPSED;
}

static void forgets_failures_when_ready(struct service_machine *m,
                                        const struct service_event *event,
                                        struct service_time now,
                                        struct service_output *out)
{
    service_machine_step(m, event, now, out);
    if (m->state == SERVICE_RUNNING)
        m->failures = 0;
}

static void never_forgets_failures(struct service_machine *m,
                                   const struct service_event *event,
                                   struct service_time now,
                                   struct service_output *out)
{
    service_machine_step(m, event, now, out);
    m->ready_since = now.awake_ms;
}

static int checks_reject_wrong_machines(uint64_t seed)
{
    static const struct {
        const char *name;
        step_fn step;
    } WRONG[] = {
        {"ignores_the_backlog", ignores_the_backlog},
        {"admits_what_was_refused", admits_what_was_refused},
        {"ignores_open_connections", ignores_open_connections},
        {"takes_a_forced_vm_for_off", takes_a_forced_vm_for_off},
        {"forgets_the_wait", forgets_the_wait},
        {"keeps_the_lock", keeps_the_lock},
        {"uncounts_a_stopping_vm", uncounts_a_stopping_vm},
        {"loses_the_stop_deadline", loses_the_stop_deadline},
        {"records_after_the_release", records_after_the_release},
        {"works_while_the_mac_sleeps", works_while_the_mac_sleeps},
        {"forgets_failures_when_ready", forgets_failures_when_ready},
        {"never_forgets_failures", never_forgets_failures},
    };
    int ok = 1;
    for (size_t i = 0; i < sizeof(WRONG) / sizeof(WRONG[0]); i++) {
        const char *violation = NULL;
        unsigned run = 0;
        while (!violation && run < 300)
            violation = random_run(seed + run++, 3000, WRONG[i].step, NULL);
        unsigned rows = table_mismatches(TABLE, WRONG[i].step, 0);
        printf("  %-27s table: %3u, random run %u: %s\n", WRONG[i].name, rows,
               run, violation ? violation : "NOT NOTICED");
        ok = ok && violation && rows > 0;
    }
    return ok;
}

/* Every row matters: with its expected state changed, exactly it fails. */
static int a_wrong_row_is_noticed(void)
{
    static struct row wrong[ROWS];
    for (size_t i = 0; i < ROWS; i++) {
        memcpy(wrong, TABLE, sizeof(wrong));
        wrong[i].state = wrong[i].state == SERVICE_DONE ? SERVICE_HOLDING
                                                        : SERVICE_DONE;
        EXPECT(table_mismatches(wrong, service_machine_step, 0) == 1);
    }
    return 1;
}

int main(int argc, char **argv)
{
    uint64_t seed = argc > 1 ? strtoull(argv[1], NULL, 0)
                             : ((uint64_t)arc4random() << 32) | arc4random();
    int ok = 1;

    printf("test_service_machine: seed %" PRIu64 "\n", seed);
    unsigned wrong = table_mismatches(TABLE, service_machine_step, 1);
    ok &= wrong == 0;
    ok &= a_wrong_row_is_noticed();
    ok &= failures_double_the_wait_up_to_a_minute();
    ok &= ready_and_dead_over_and_over_waits_longer();
    ok &= a_stop_records_that_the_failures_are_over();
    ok &= a_connection_may_outlive_its_vm();
    ok &= a_sleeping_mac_stops_only_the_deadlines_for_work();
    ok &= stored_history_is_bounded();
    ok &= own_history_beats_the_file();
    ok &= overlapping_target_waits_stop_the_deadline();
    ok &= only_open_connections_keep_it_awake();
    ok &= stop_during_a_failing_stop_ends_the_process();
    ok &= control_socket_exists_only_with_a_vm();
    ok &= default_limits_fit_launchd();
    ok &= interrupted_wakes_end_like_undisturbed_ones();

    struct totals totals = {0};
    for (unsigned run = 0; run < 300; run++) {
        const char *violation =
            random_run(seed + run, 3000, service_machine_step, &totals);
        if (violation) {
            fprintf(stderr, "random run with seed %" PRIu64 ": %s\n",
                    seed + run, violation);
            ok = 0;
            break;
        }
    }
    printf("  %u starts, %u refusals, %u sleeps, %u sleeps called off, "
           "%u kills, %u services served, %u naps, %u failures settled\n",
           totals.started, totals.refused, totals.slept,
           totals.cancelled_sleeps, totals.killed, totals.served,
           totals.naps, totals.settled);
    /* A run that never gets anywhere proves nothing. */
    ok &= totals.started > 100 && totals.refused > 100 && totals.slept > 100 &&
          totals.cancelled_sleeps > 10 && totals.killed > 100 &&
          totals.naps > 100 && totals.settled > 10;
    ok &= checks_reject_wrong_machines(seed);

    puts(ok ? "test_service_machine: ok" : "test_service_machine: FAILED");
    return ok ? 0 : 1;
}
