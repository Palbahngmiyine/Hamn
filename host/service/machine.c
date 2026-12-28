#include "service/machine.h"

#include <limits.h>
#include <string.h>

static uint64_t after(uint64_t now, uint64_t delay)
{
    /* SERVICE_NO_DEADLINE itself is not a time. */
    return delay >= SERVICE_NO_DEADLINE - now ? SERVICE_NO_DEADLINE - 1
                                              : now + delay;
}

static void no_deadline(struct service_machine *m)
{
    m->deadline = SERVICE_NO_DEADLINE;
    m->deadline_clock = SERVICE_CLOCK_ELAPSED;
}

static void set_deadline(struct service_machine *m, enum service_clock clock,
                         struct service_time now, uint64_t delay)
{
    m->deadline = after(clock == SERVICE_CLOCK_AWAKE ? now.awake_ms
                                                     : now.elapsed_ms, delay);
    m->deadline_clock = clock;
}

static int deadline_passed(const struct service_machine *m,
                           struct service_time now)
{
    return m->deadline <= (m->deadline_clock == SERVICE_CLOCK_AWAKE
                               ? now.awake_ms : now.elapsed_ms);
}

static int is_time(const struct service_machine *m,
                   const struct service_event *event, struct service_time now)
{
    return event->type == SERVICE_EVENT_TIMER && deadline_passed(m, now);
}

static void act(struct service_output *out, enum service_action action)
{
    out->actions[out->action_count++] = action;
}

static int never_sleeps(const struct service_machine *m)
{
    return m->idle_known && m->idle_ms == 0;
}

static uint64_t backoff_ms(unsigned failures)
{
    if (failures == 0)
        return 0;
    uint64_t wait = SERVICE_BACKOFF_FIRST_MS;
    while (--failures > 0 && wait < SERVICE_BACKOFF_MAX_MS)
        wait *= 2;
    return wait < SERVICE_BACKOFF_MAX_MS ? wait : SERVICE_BACKOFF_MAX_MS;
}

static void release_lock(struct service_machine *m, struct service_output *out)
{
    if (m->lock_held)
        act(out, SERVICE_ACTION_RELEASE_LOCK);
    m->lock_held = 0;
}

static void begin_wake(struct service_machine *m, struct service_time now,
                       struct service_output *out)
{
    m->state = SERVICE_LOCKING;
    set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->limits.lock_wait_ms);
    act(out, SERVICE_ACTION_ACQUIRE_LOCK);
}

static void finish(struct service_machine *m, struct service_output *out)
{
    release_lock(m, out);
    m->state = SERVICE_DONE;
    no_deadline(m);
    act(out, SERVICE_ACTION_EXIT);
}

/* Answers the waiting connections and stays without a VM and without the
 * lock, so that vm start and vm stop need not wait for this process. */
static void hold(struct service_machine *m, struct service_time now,
                 struct service_output *out)
{
    release_lock(m, out);
    act(out, SERVICE_ACTION_FAIL_WAITING);
    if (m->not_before > now.elapsed_ms)
        out->retry_after_ms = m->not_before - now.elapsed_ms;
    m->state = SERVICE_HOLDING;
    if (never_sleeps(m) && out->retry_after_ms > 0)
        set_deadline(m, SERVICE_CLOCK_ELAPSED, now, out->retry_after_ms);
    else
        set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->limits.hold_ms);
}

static void count_failure(struct service_machine *m, struct service_time now,
                          struct service_output *out)
{
    if (m->failures < UINT_MAX)
        m->failures++;
    m->not_before = after(now.elapsed_ms, backoff_ms(m->failures));
    m->forgotten = 0;
    out->failures_changed = 1;
    out->failures = m->failures;
}

static void record(struct service_output *out, enum service_result result,
                   enum service_reason reason)
{
    out->result = result;
    out->reason = reason;
    act(out, SERVICE_ACTION_RECORD);
}

/* An attempt failed while no VM exists. */
static void fail_attempt(struct service_machine *m, enum service_reason reason,
                         struct service_time now, struct service_output *out)
{
    count_failure(m, now, out);
    record(out, SERVICE_RESULT_FAILED, reason);
    hold(m, now, out);
}

static void force_stop(struct service_machine *m, struct service_time now,
                       struct service_output *out)
{
    m->forced = 1;
    set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->limits.force_stop_ms);
    act(out, SERVICE_ACTION_FORCE_STOP);
}

static void forget_failures(struct service_machine *m)
{
    if (m->failures > 0)
        m->forgotten = 1; /* the file still holds them */
    m->failures = 0;
}

/* The service stops being ready, for whatever reason. */
static void leave_ready(struct service_machine *m, struct service_time now)
{
    if ((m->state == SERVICE_RUNNING || m->state == SERVICE_CHECKING) &&
        now.awake_ms - m->ready_since >= SERVICE_SETTLED_MS)
        forget_failures(m);
}

/* Leaves BOOTING, CONFIGURED, RUNNING or CHECKING for STOPPING. failure is
 * SERVICE_REASON_NONE when the process should end afterwards. */
static void stop_vm(struct service_machine *m, enum service_reason failure,
                    struct service_time now, struct service_output *out)
{
    int guest_listens = m->state != SERVICE_BOOTING &&
                        failure != SERVICE_REASON_PANIC;

    leave_ready(m, now);
    m->state = SERVICE_STOPPING;
    m->failure = failure;
    m->exit_after_stop = failure == SERVICE_REASON_NONE;
    m->forced = 0;
    if (!guest_listens) {
        force_stop(m, now, out);
        return;
    }
    set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->limits.stop_ms);
    /* After its service ended, init powers off without being told. */
    if (failure != SERVICE_REASON_EXITED)
        act(out, SERVICE_ACTION_STOP_GUEST);
}

/* The VM is off, or the process gives up on it (confirmed is 0). The record
 * comes before RELEASE_VM: once the control socket is gone, a vm start may
 * clear the failure history, and a record after that would bring it back. */
static void vm_gone(struct service_machine *m, int confirmed,
                    struct service_time now,
                    struct service_output *out)
{
    if (m->failure != SERVICE_REASON_NONE) {
        count_failure(m, now, out);
        record(out, SERVICE_RESULT_FAILED, m->failure);
    } else if (m->forgotten) {
        m->forgotten = 0;
        out->failures_changed = 1;
        record(out, SERVICE_RESULT_READY, SERVICE_REASON_NONE);
    }
    if (confirmed)
        act(out, SERVICE_ACTION_RELEASE_VM);
    if (m->exit_after_stop || !confirmed)
        finish(m, out);
    else
        hold(m, now, out);
}

static void run(struct service_machine *m, struct service_time now)
{
    m->state = SERVICE_RUNNING;
    if (m->open_connections == 0 && !never_sleeps(m))
        set_deadline(m, SERVICE_CLOCK_ELAPSED, now, m->idle_ms);
    else
        no_deadline(m);
}

/* Events that end a VM in the same way in every state that has one running. */
static int step_vm_ends(struct service_machine *m,
                        enum service_event_type event, struct service_time now,
                        struct service_output *out)
{
    switch (event) {
    case SERVICE_EVENT_STOP:
        stop_vm(m, SERVICE_REASON_NONE, now, out);
        return 1;
    case SERVICE_EVENT_GUEST_FAILED:
        stop_vm(m, SERVICE_REASON_GUEST, now, out);
        return 1;
    case SERVICE_EVENT_GUEST_PANIC:
        stop_vm(m, SERVICE_REASON_PANIC, now, out);
        return 1;
    case SERVICE_EVENT_GUEST_EXITED:
        stop_vm(m, SERVICE_REASON_EXITED, now, out);
        return 1;
    case SERVICE_EVENT_VM_OFF:
        leave_ready(m, now);
        m->failure = SERVICE_REASON_VM;
        m->exit_after_stop = 0;
        vm_gone(m, 1, now, out);
        return 1;
    default:
        return 0;
    }
}

static void step_locking(struct service_machine *m,
                         const struct service_event *event,
                         struct service_time now,
                         struct service_output *out)
{
    if (event->type == SERVICE_EVENT_LOCKED) {
        m->lock_held = 1;
        if (!m->history_known) {
            uint64_t wait = backoff_ms(event->failures);
            uint64_t age = event->failure_age_ms > 0
                               ? (uint64_t)event->failure_age_ms : 0;
            m->history_known = 1;
            m->failures = event->failures;
            m->not_before = age < wait ? after(now.elapsed_ms, wait - age)
                                       : 0;
        }
        m->state = SERVICE_PREPARING;
        no_deadline(m);
        act(out, SERVICE_ACTION_PREPARE);
    } else if (event->type == SERVICE_EVENT_STEP_FAILED ||
               is_time(m, event, now)) {
        /* RELEASE_LOCK also ends the wait for a lock that is not held. */
        m->lock_held = 1;
        record(out, SERVICE_RESULT_FAILED, SERVICE_REASON_LOCK);
        hold(m, now, out);
    } else if (event->type == SERVICE_EVENT_STOP) {
        m->lock_held = 1;
        finish(m, out);
    }
}

static void step_preparing(struct service_machine *m,
                           const struct service_event *event,
                           struct service_time now,
                           struct service_output *out)
{
    if (event->type == SERVICE_EVENT_PREPARED) {
        m->idle_ms = event->idle_ms;
        m->idle_known = 1;
        if (now.elapsed_ms < m->not_before) {
            out->result = SERVICE_RESULT_FAILED;
            out->reason = SERVICE_REASON_BACKOFF;
            hold(m, now, out);
            return;
        }
        m->state = SERVICE_ADMITTING;
        act(out, SERVICE_ACTION_ADMIT);
    } else if (event->type == SERVICE_EVENT_STEP_FAILED) {
        fail_attempt(m, SERVICE_REASON_PREPARE, now, out);
    } else if (event->type == SERVICE_EVENT_STOP) {
        finish(m, out);
    }
}

static void step_admitting(struct service_machine *m,
                           const struct service_event *event,
                           struct service_time now,
                           struct service_output *out)
{
    if (event->type == SERVICE_EVENT_ADMITTED) {
        m->state = SERVICE_BOOTING;
        m->ready_left = m->limits.ready_ms;
        if (m->target_waits > 0)
            no_deadline(m);
        else
            set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->ready_left);
        act(out, SERVICE_ACTION_START_VM);
    } else if (event->type == SERVICE_EVENT_REFUSED) {
        record(out, SERVICE_RESULT_REFUSED, SERVICE_REASON_ADMISSION);
        hold(m, now, out);
    } else if (event->type == SERVICE_EVENT_STEP_FAILED) {
        fail_attempt(m, SERVICE_REASON_ADMISSION, now, out);
    } else if (event->type == SERVICE_EVENT_STOP) {
        finish(m, out);
    }
}

/* BOOTING and CONFIGURED. target_waits already counts this event. */
static void step_starting(struct service_machine *m,
                          const struct service_event *event,
                          struct service_time now,
                          struct service_output *out)
{
    if (step_vm_ends(m, event->type, now, out))
        return;
    if (event->type == SERVICE_EVENT_GUEST_CONNECTED &&
        m->state == SERVICE_BOOTING) {
        m->state = SERVICE_CONFIGURED;
        act(out, SERVICE_ACTION_CONFIGURE_GUEST);
    } else if (event->type == SERVICE_EVENT_GUEST_READY &&
               m->state == SERVICE_CONFIGURED) {
        m->not_before = 0;
        m->ready_since = now.awake_ms;
        record(out, SERVICE_RESULT_READY, SERVICE_REASON_NONE);
        release_lock(m, out);
        run(m, now);
    } else if (event->type == SERVICE_EVENT_TARGET_WAIT_BEGIN &&
               m->deadline != SERVICE_NO_DEADLINE) {
        m->ready_left = deadline_passed(m, now) ? 0
                                                : m->deadline - now.awake_ms;
        no_deadline(m);
    } else if (event->type == SERVICE_EVENT_TARGET_WAIT_END &&
               m->target_waits == 0 && m->deadline == SERVICE_NO_DEADLINE) {
        set_deadline(m, SERVICE_CLOCK_AWAKE, now, m->ready_left);
    } else if (is_time(m, event, now)) {
        stop_vm(m, SERVICE_REASON_NOT_READY, now, out);
    }
}

static void step_running(struct service_machine *m,
                         const struct service_event *event,
                         struct service_time now,
                         struct service_output *out)
{
    if (step_vm_ends(m, event->type, now, out))
        return;
    if (event->type == SERVICE_EVENT_CONNECTION_OPENED) {
        no_deadline(m);
    } else if (event->type == SERVICE_EVENT_CONNECTION_CLOSED &&
               m->deadline == SERVICE_NO_DEADLINE) {
        run(m, now);
    } else if (is_time(m, event, now)) {
        m->state = SERVICE_CHECKING;
        no_deadline(m);
        act(out, SERVICE_ACTION_CHECK_BACKLOG);
    }
}

static void step_checking(struct service_machine *m,
                          const struct service_event *event,
                          struct service_time now,
                          struct service_output *out)
{
    if (step_vm_ends(m, event->type, now, out))
        return;
    if (event->type == SERVICE_EVENT_BACKLOG_EMPTY) {
        forget_failures(m); /* it did what it is for, however briefly */
        stop_vm(m, SERVICE_REASON_NONE, now, out);
    } else if (event->type == SERVICE_EVENT_CONNECTION_WAITING ||
               event->type == SERVICE_EVENT_CONNECTION_OPENED) {
        run(m, now);
    }
}

static void step_stopping(struct service_machine *m,
                          const struct service_event *event,
                          struct service_time now,
                          struct service_output *out)
{
    if (event->type == SERVICE_EVENT_VM_OFF) {
        vm_gone(m, 1, now, out);
    } else if (event->type == SERVICE_EVENT_STOP) {
        m->exit_after_stop = 1;
    } else if ((event->type == SERVICE_EVENT_GUEST_PANIC ||
                is_time(m, event, now)) &&
               !m->forced) {
        force_stop(m, now, out);
    } else if (is_time(m, event, now)) {
        vm_gone(m, 0, now, out);
    }
}

static void step_holding(struct service_machine *m,
                         const struct service_event *event,
                         struct service_time now,
                         struct service_output *out)
{
    if (event->type == SERVICE_EVENT_CONNECTION_WAITING) {
        if (now.elapsed_ms < m->not_before) {
            out->result = SERVICE_RESULT_FAILED;
            out->reason = SERVICE_REASON_BACKOFF;
            hold(m, now, out);
        } else {
            begin_wake(m, now, out);
        }
    } else if (is_time(m, event, now)) {
        if (never_sleeps(m))
            begin_wake(m, now, out);
        else
            finish(m, out);
    } else if (event->type == SERVICE_EVENT_STOP) {
        finish(m, out);
    }
}

/* A close without an open would be the owner's mistake; it must not make the
 * counter wrap and keep the VM awake for good. */
static void count_event(struct service_machine *m,
                        enum service_event_type event)
{
    if (event == SERVICE_EVENT_CONNECTION_OPENED)
        m->open_connections++;
    else if (event == SERVICE_EVENT_CONNECTION_CLOSED && m->open_connections)
        m->open_connections--;
    else if (event == SERVICE_EVENT_TARGET_WAIT_BEGIN)
        m->target_waits++;
    else if (event == SERVICE_EVENT_TARGET_WAIT_END && m->target_waits)
        m->target_waits--;
}

static enum service_listen listen_mode(enum service_state state)
{
    if (state == SERVICE_RUNNING)
        return SERVICE_LISTEN_ACCEPT;
    return state == SERVICE_HOLDING ? SERVICE_LISTEN_WATCH
                                    : SERVICE_LISTEN_LEAVE;
}

void service_machine_init(struct service_machine *machine,
                          const struct service_limits *limits)
{
    memset(machine, 0, sizeof(*machine));
    machine->state = SERVICE_NEW;
    machine->limits = *limits;
    no_deadline(machine);
}

void service_machine_step(struct service_machine *machine,
                          const struct service_event *event,
                          struct service_time now,
                          struct service_output *output)
{
    memset(output, 0, sizeof(*output));
    count_event(machine, event->type);
    switch (machine->state) {
    case SERVICE_NEW:
        if (event->type == SERVICE_EVENT_START)
            begin_wake(machine, now, output);
        else if (event->type == SERVICE_EVENT_STOP)
            finish(machine, output);
        break;
    case SERVICE_LOCKING:
        step_locking(machine, event, now, output);
        break;
    case SERVICE_PREPARING:
        step_preparing(machine, event, now, output);
        break;
    case SERVICE_ADMITTING:
        step_admitting(machine, event, now, output);
        break;
    case SERVICE_BOOTING:
    case SERVICE_CONFIGURED:
        step_starting(machine, event, now, output);
        break;
    case SERVICE_RUNNING:
        step_running(machine, event, now, output);
        break;
    case SERVICE_CHECKING:
        step_checking(machine, event, now, output);
        break;
    case SERVICE_STOPPING:
        step_stopping(machine, event, now, output);
        break;
    case SERVICE_HOLDING:
        step_holding(machine, event, now, output);
        break;
    case SERVICE_DONE:
        break;
    }
    output->listen = listen_mode(machine->state);
    output->deadline_ms = machine->deadline;
    output->deadline_clock = machine->deadline_clock;
}

const char *service_machine_control_state(const struct service_machine *machine)
{
    switch (machine->state) {
    case SERVICE_BOOTING:
    case SERVICE_CONFIGURED:
        return "starting";
    case SERVICE_RUNNING:
    case SERVICE_CHECKING:
        return "running";
    case SERVICE_STOPPING:
        return "stopping";
    default:
        return NULL;
    }
}
