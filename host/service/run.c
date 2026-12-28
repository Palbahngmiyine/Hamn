#include "service/run.h"

#include <IOKit/IOMessage.h>
#include <IOKit/pwr_mgt/IOPMLib.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <signal.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <time.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/log.h"
#include "service/log_tail.h"
#include "service/machine.h"
#include "service/record.h"
#include "service/redact.h"
#include "service/run_forward.h"
#include "service/run_guest.h"
#include "service/run_steps.h"
#include "util/proc.h"
#include "vmrun/owner.h"
#include "vz/vz_shim.h"

/* A test build names an object of its own, and sets shorter times below. */
#ifdef SERVICE_RUN_LIMITS
extern const struct service_limits SERVICE_RUN_LIMITS;
#else
static const struct service_limits default_limits = SERVICE_LIMITS_DEFAULT;
#define SERVICE_RUN_LIMITS default_limits
#endif
#ifndef SERVICE_IDLE_UNIT_MS
#define SERVICE_IDLE_UNIT_MS 1000 /* of idleSeconds */
#endif
/* EXIT waits for the ends of the connections, which the relay reports within
 * twice its drain time of 5 s, and for the last of the VM's logs. */
#ifndef SERVICE_RUN_EXIT_MS
#define SERVICE_RUN_EXIT_MS 11000
#endif
/* From SIGTERM until the process ends in any case: before launchd's SIGKILL
 * (SERVICE_JOB_EXIT_SEC), and after stop_ms and force_stop_ms. */
#ifndef SERVICE_RUN_STOP_MS
#define SERVICE_RUN_STOP_MS 27000
#endif

/* One VM of this process. Never freed: its struct vm_owner must stay. */
struct vm {
    struct vm_owner owner;
    struct service_boot *boot; /* NULL once the VM was created */
    char *config;              /* until it was sent */
    struct service_redactor *texts; /* for what the guest says; until RELEASE_VM */
    unsigned port;
    vz_vm *vz;                 /* NULL: not created, or released */
    struct service_guest *guest;
    int cut;                   /* no connection of it is taken any more */
    int told_to_stop;
    int64_t ready_since_ms;    /* since 1970; 0: not ready yet */
};

/* What the next RECORD says besides the machine's result. */
struct finding {
    char detail[SERVICE_DETAIL_CAP]; /* the first cause; "" for none */
    int exited, code, signal, oom;
    uint16_t ports[SERVICE_GUEST_PORTS_MAX];
    size_t port_count;
    char *refusal;
};

struct event_node {
    struct event_node *next;
    struct service_event event;
};

static struct {
    struct service_machine machine;
    struct service_limits limits;
    char pidfile[PROFILE_PATH_CAP], identity[PROFILE_PATH_CAP],
        control[PROFILE_PATH_CAP], serial_log[PROFILE_PATH_CAP],
        service_log[PROFILE_PATH_CAP], previous_log[PROFILE_PATH_CAP];
    struct service_sockets sockets;
    struct service_forward *forward;

    /* The events that wait, and the output that is being carried out. */
    struct event_node *events;
    struct service_output output;
    size_t next_action;
    int watch_due;                   /* its WATCH waits for its actions */
    enum service_state state_before; /* of the step that gave output */
    enum service_event_type cause;   /* likewise */
    int stepping;                    /* proceed() runs */
    int waiting;                     /* for the worker, inside an action */
    int timer;                       /* a kqueue with at most one timer */

    dispatch_queue_t worker;
    struct service_steps steps;      /* the worker's */
    atomic_uint generation;          /* of the lock: an answer of the worker
                                      * with another one comes too late */

    struct service_boot *boot;       /* from PREPARED to START_VM */
    struct vm *vm;                   /* from START_VM to RELEASE_VM */
    struct finding finding;
    dispatch_group_t logs;           /* entered while a VM's consoles are open */
    unsigned open_logs;
    int stopping;                    /* a stop was asked for */
    int exiting;
} run;

static void proceed(void);

/* ---- Time and events ---- */

static uint64_t clock_ms(enum service_clock clock)
{
    return clock_gettime_nsec_np(clock == SERVICE_CLOCK_AWAKE
                                     ? CLOCK_UPTIME_RAW : CLOCK_MONOTONIC) /
           NSEC_PER_MSEC;
}

static void report_event(const struct service_event *event)
{
    struct event_node *node = calloc(1, sizeof(*node));
    if (!node)
        die("service-run: out of memory");
    node->event = *event;
    struct event_node **last = &run.events;
    while (*last)
        last = &(*last)->next;
    *last = node;
    proceed();
}

static void report(enum service_event_type type)
{
    report_event(&(struct service_event){ .type = type });
}

/* The first cause of a failure is the one to tell. */
static void explain(const char *format, ...)
    __attribute__((format(printf, 1, 2)));

static void explain(const char *format, ...)
{
    char text[SERVICE_REASON_CAP];
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(text, sizeof(text), format, arguments);
    va_end(arguments);
    /* A guest had a hand in some of these. */
    for (unsigned char *cursor = (unsigned char *)text; *cursor; cursor++)
        if (*cursor < 0x20 || *cursor > 0x7e)
            *cursor = '?';
    logmsg("service-run: %s", text);
    if (!run.finding.detail[0])
        snprintf(run.finding.detail, sizeof(run.finding.detail), "%s", text);
}

/* explain with words of the guest, which knows the secrets of the service. */
static void explain_guest(const struct vm *vm, const char *before,
                          const char *words, int was_cut)
{
    char shown[SERVICE_DETAIL_CAP];
    service_redactor_text(vm->texts, words, was_cut, shown, sizeof(shown));
    explain("%s: %s", before, shown);
}

static void forget_finding(void)
{
    cJSON_free(run.finding.refusal);
    memset(&run.finding, 0, sizeof(run.finding));
}

/* A kqueue timer, because dispatch has none that counts the Mac's sleep and
 * does not follow the wall clock when that is set. */
static void set_timer(uint64_t deadline_ms, enum service_clock clock)
{
    struct kevent timer;
    EV_SET(&timer, 0, EVFILT_TIMER, EV_DELETE, 0, 0, NULL);
    kevent(run.timer, &timer, 1, NULL, 0, NULL); /* there may be none */
    if (deadline_ms == SERVICE_NO_DEADLINE)
        return;
    uint64_t now = clock_ms(clock);
    uint64_t left = deadline_ms > now ? deadline_ms - now : 0;
    if (left > INT32_MAX) /* too early does no harm: it is set again */
        left = INT32_MAX;
    EV_SET(&timer, 0, EVFILT_TIMER, EV_ADD | EV_ONESHOT,
           clock == SERVICE_CLOCK_ELAPSED ? NOTE_MACH_CONTINUOUS_TIME : 0,
           (intptr_t)left, NULL);
    if (kevent(run.timer, &timer, 1, NULL, 0, NULL) != 0)
        die("service-run: cannot set a timer: %s", strerror(errno));
}

static void timer_fired(void *context)
{
    (void)context;
    struct kevent fired;
    if (kevent(run.timer, NULL, 0, &fired, 1, &(struct timespec){ 0, 0 }) > 0)
        report(SERVICE_EVENT_TIMER);
}

/* ---- The end of the process ---- */

static void end_process(void)
{
    fflush(NULL);
    /* The worker may be in the middle of a step. */
    _exit(0);
}

static void end_if_done(void)
{
    if (run.exiting && !run.open_logs &&
        service_forward_open(run.forward) == 0)
        end_process();
}

static void all_connections_ended(void *context)
{
    (void)context;
    end_if_done();
}

static void end_anyway(void *context)
{
    logmsg("service-run: ends without waiting for %s", (const char *)context);
    end_process();
}

static void end_after(int64_t milliseconds, char *what)
{
    dispatch_after_f(dispatch_time(DISPATCH_TIME_NOW,
                                   milliseconds * (int64_t)NSEC_PER_MSEC),
                     dispatch_get_main_queue(), what, end_anyway);
}

static void begin_exit(void)
{
    run.exiting = 1;
    end_after(SERVICE_RUN_EXIT_MS, "the last connections or logs");
    end_if_done();
}

static void stop_asked(void)
{
    if (!run.stopping)
        end_after(SERVICE_RUN_STOP_MS, "the stop to finish");
    run.stopping = 1;
    if (!proc_cancelled()) /* after a signal it is set already */
        proc_request_cancel();
    report(SERVICE_EVENT_STOP);
}

/* ---- The steps of the worker ---- */

struct lock_wait {
    unsigned generation;
};

static int lock_given_up(void *context)
{
    const struct lock_wait *wait = context;
    return proc_cancelled() || atomic_load(&run.generation) != wait->generation;
}

static void signalled(void *context);

/* An answer of the worker that the machine still waits for. The worker sees a
 * signal at once and may give up its step before dispatch reports the signal
 * here: that is a stop, and no failure to record and to tell clients. */
static int is_wanted(unsigned generation)
{
    if (proc_cancelled() && !run.stopping)
        signalled(NULL);
    return atomic_load(&run.generation) == generation;
}

static void acquire_lock(void)
{
    unsigned generation = atomic_fetch_add(&run.generation, 1) + 1;
    int timeout = (int)run.limits.lock_wait_ms;
    forget_finding();
    dispatch_async(run.worker, ^{
        struct lock_wait wait = { generation };
        struct service_event event = { .type = SERVICE_EVENT_LOCKED };
        char *reason = malloc(SERVICE_REASON_CAP);
        if (!reason ||
            service_steps_lock(&run.steps, timeout, lock_given_up, &wait,
                               &event.failures, &event.failure_age_ms,
                               reason) != 0)
            event.type = SERVICE_EVENT_STEP_FAILED;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (is_wanted(generation)) {
                if (event.type == SERVICE_EVENT_STEP_FAILED)
                    explain("%s", reason ? reason : "out of memory");
                report_event(&event);
            }
            free(reason);
        });
    });
}

static void release_lock(void)
{
    atomic_fetch_add(&run.generation, 1);
    service_boot_free(run.boot);
    run.boot = NULL;
    dispatch_async(run.worker, ^{
        service_steps_unlock(&run.steps);
    });
}

static void prepare(void)
{
    unsigned generation = atomic_load(&run.generation);
    dispatch_async(run.worker, ^{
        struct service_boot *boot = NULL;
        int replaced = 0;
        char *reason = malloc(SERVICE_REASON_CAP);
        if (reason)
            (void)service_steps_prepare(&run.steps, run.logs, &boot, &replaced,
                                        reason);
        dispatch_async(dispatch_get_main_queue(), ^{
            if (!is_wanted(generation)) {
                service_boot_free(boot);
            } else if (boot) {
                run.boot = boot;
                report_event(&(struct service_event){
                    .type = SERVICE_EVENT_PREPARED,
                    .idle_ms = (uint64_t)boot->idle_seconds *
                               SERVICE_IDLE_UNIT_MS });
            } else if (replaced) {
                /* No failure: launchd starts a process that knows the new
                 * definition for the connection that still waits. */
                logmsg("service-run: %s", reason);
                stop_asked();
            } else {
                explain("%s", reason ? reason : "out of memory");
                report(SERVICE_EVENT_STEP_FAILED);
            }
            free(reason);
        });
    });
}

static void admit(void)
{
    unsigned generation = atomic_load(&run.generation);
    unsigned cpus = run.boot->cpus, mem_mib = run.boot->mem_mib;
    dispatch_async(run.worker, ^{
        char *refusal = NULL;
        char *reason = malloc(SERVICE_REASON_CAP);
        int rc = reason ? service_steps_admit(&run.steps, cpus, mem_mib,
                                              &refusal, reason)
                        : -1;
        dispatch_async(dispatch_get_main_queue(), ^{
            if (!is_wanted(generation)) {
                cJSON_free(refusal);
            } else if (rc == 0) {
                report(SERVICE_EVENT_ADMITTED);
            } else {
                explain("%s", reason ? reason : "out of memory");
                run.finding.refusal = refusal;
                report(rc == ADMISSION_REFUSED ? SERVICE_EVENT_REFUSED
                                               : SERVICE_EVENT_STEP_FAILED);
            }
            free(reason);
        });
    });
}

/* Goes on with the output that waited for the worker. On the main queue. */
static void resume_output(void)
{
    run.waiting = 0;
    proceed();
}

static void record(void)
{
    static const char *const results[] = {
        [SERVICE_RESULT_NONE] = "", [SERVICE_RESULT_READY] = "ready",
        [SERVICE_RESULT_REFUSED] = "refused", [SERVICE_RESULT_FAILED] = "failed",
    };
    const struct finding *finding = &run.finding;
    struct service_outcome *outcome = calloc(1, sizeof(*outcome));
    int changed = run.output.failures_changed;
    /* The machine's deadline may pass just before the worker gives up. */
    if (run.output.reason == SERVICE_REASON_LOCK && !finding->detail[0])
        explain("another hamn command holds the lock of this service");
    if (!outcome) {
        logmsg("service-run: cannot record how the wake ended: out of memory");
        return;
    }
    outcome->result = run.output.result;
    outcome->reason = run.output.reason;
    outcome->failures = run.output.failures;
    if (outcome->result != SERVICE_RESULT_READY) {
        memcpy(outcome->detail, finding->detail, sizeof(outcome->detail));
        outcome->refusal = finding->refusal;
    }
    if (outcome->reason == SERVICE_REASON_EXITED) {
        outcome->exited = finding->exited;
        outcome->exit_code = finding->code;
        outcome->exit_signal = finding->signal;
        outcome->oom = finding->oom;
    } else if (outcome->reason == SERVICE_REASON_NOT_READY) {
        memcpy(outcome->listening, finding->ports, sizeof(finding->ports));
        outcome->listening_count = finding->port_count;
    }
    logmsg("service-run: %s", results[outcome->result]);
    run.waiting = 1;
    dispatch_async(run.worker, ^{
        service_steps_record(&run.steps, outcome, changed);
        dispatch_async(dispatch_get_main_queue(), ^{
            free(outcome); /* its refusal is borrowed */
            resume_output();
        });
    });
}

/* ---- The guest ---- */

static void guest_said(void *context,
                       const struct service_guest_message *message)
{
    struct vm *vm = context;
    switch (message->type) {
    case SERVICE_GUEST_HELLO:
        report(SERVICE_EVENT_GUEST_CONNECTED);
        break;
    case SERVICE_GUEST_READY:
        report(SERVICE_EVENT_GUEST_READY);
        break;
    case SERVICE_GUEST_PORTS:
        memcpy(run.finding.ports, message->ports, sizeof(message->ports));
        run.finding.port_count = message->port_count;
        break;
    case SERVICE_GUEST_REFUSED:
        for (size_t i = 0; i < message->refused_count; i++)
            service_forward_refused(run.forward, message->refused[i].target,
                                    message->refused[i].count,
                                    message->refused[i].reason);
        break;
    case SERVICE_GUEST_FAILED: {
        char before[64];
        snprintf(before, sizeof(before), "the guest failed (%s)",
                 message->stage);
        explain_guest(vm, before, message->detail,
                      strlen(message->detail) == SERVICE_GUEST_DETAIL_MAX);
        report(SERVICE_EVENT_GUEST_FAILED);
        break;
    }
    case SERVICE_GUEST_EXITED:
        /* After a stop it is what was asked for. */
        if (!vm->told_to_stop) {
            run.finding.exited = 1;
            run.finding.code = message->code;
            run.finding.signal = message->signal;
            run.finding.oom = message->oom;
        }
        logmsg("service-run: the service ended: code %d, signal %d%s",
               message->code, message->signal,
               message->oom ? ", out of memory" : "");
        report(SERVICE_EVENT_GUEST_EXITED);
        break;
    }
}

static void guest_ended(void *context, const char *reason)
{
    struct vm *vm = context;
    if (!vm->told_to_stop)
        explain("%s", reason);
    report(SERVICE_EVENT_GUEST_FAILED);
}

static void guest_connected(void *context, int fd)
{
    struct vm *vm = context;
    if (vm->cut) {
        close(fd);
        return;
    }
    vm->guest = service_guest_open(
        fd, service_forward_connects(run.forward),
        &(struct service_guest_events){ guest_said, guest_ended, vm });
    if (!vm->guest) {
        explain("cannot talk to the guest: out of memory");
        report(SERVICE_EVENT_GUEST_FAILED);
    }
}

static void guest_connects(void *context, int fd)
{
    const struct vm *vm = context;
    if (vm->cut)
        close(fd);
    else
        service_forward_from_guest(run.forward, fd);
}

static void configure_guest(void)
{
    struct vm *vm = run.vm;
    service_guest_configure(vm->guest, vm->config);
    free(vm->config);
    vm->config = NULL;
}

static void stop_guest(void)
{
    struct vm *vm = run.vm;
    vm->told_to_stop = 1;
    if (run.cause == SERVICE_EVENT_TIMER &&
        run.state_before == SERVICE_CONFIGURED) {
        explain("the service did not accept a connection on port %u within "
                "%llu s", vm->port,
                (unsigned long long)run.limits.ready_ms / 1000);
        /* init answers this before it carries out the stop. */
        service_guest_ask_ports(vm->guest);
    }
    service_guest_stop(vm->guest);
}

/* ---- The VM ---- */

static void vm_started(void *context, const char *error)
{
    (void)context;
    if (error)
        explain("the VM did not start: %s", error);
}

static void vm_off(void *context, const char *error)
{
    struct vm *vm = context;
    /* What the guest said last came before this, but may still lie unread. */
    service_guest_drain(vm->guest);
    if (error)
        explain("the VM stopped: %s", error);
    else if (!vm->told_to_stop && !vm->cut && !run.finding.exited)
        explain("the VM powered off by itself");
    report(SERVICE_EVENT_VM_OFF);
}

static void guest_panicked(const char *reason, void *context)
{
    /* A kernel that prints no more leaves any part of its line. */
    explain_guest(context, "the guest's kernel panicked", reason, 1);
    report(SERVICE_EVENT_GUEST_PANIC);
}

static const char *control_state(void *context)
{
    (void)context;
    /* NULL while the end of the VM is being recorded: it is still shown. */
    const char *state = service_machine_control_state(&run.machine);
    return state ? state : "stopping";
}

static void control_stop(void *context)
{
    (void)context;
    stop_asked();
}

static char *control_observe(void *context)
{
    const struct vm *vm = context;
    cJSON *reply = cJSON_CreateObject();
    char *text = NULL;
    if (reply && cJSON_AddStringToObject(reply, "state", control_state(NULL)) &&
        (vm->ready_since_ms
             ? cJSON_AddNumberToObject(reply, "readySinceMs",
                                       (double)vm->ready_since_ms)
             : cJSON_AddNullToObject(reply, "readySinceMs")) &&
        service_forward_observe(run.forward, reply) == 0)
        text = cJSON_PrintUnformatted(reply);
    cJSON_Delete(reply);
    return text;
}

static void hide_secrets(void *redactor, const void *bytes, size_t length,
                         service_redacted_fn write, void *context)
{
    service_redactor_next(redactor, bytes, length, write, context);
}

static void hide_the_last_secrets(void *redactor, service_redacted_fn write,
                                  void *context)
{
    service_redactor_end(redactor, write, context);
}

/* A kernel that panics stops wherever it is in a line. */
static void hide_a_cut_secret(void *redactor, service_redacted_fn write,
                              void *context)
{
    service_redactor_end_cut(redactor, write, context);
}

static void free_redactor(void *redactor)
{
    service_redactor_free(redactor);
}

/* Takes *redactor over: the relay that uses it outlives the boot. */
static struct console_filter redacted(struct service_redactor **redactor)
{
    struct console_filter filter = { *redactor, hide_secrets,
                                     hide_the_last_secrets, free_redactor };
    *redactor = NULL;
    return filter;
}

static int open_logs(struct vm *vm, vz_vm_spec *spec, char **error)
{
    struct console_filter console = redacted(&vm->boot->console_redactor);
    console.end = hide_a_cut_secret;
    spec->serial_fd = vm_owner_open_filtered_console(
        &vm->owner, run.serial_log, &console, NULL, guest_panicked, vm, error);
    if (spec->serial_fd < 0)
        return -1;
    const struct console_filter filter = redacted(&vm->boot->redactor);
    spec->output_fd = vm_owner_open_service_log(&vm->owner, run.service_log,
                                                run.previous_log, &filter,
                                                error);
    return spec->output_fd < 0 ? -1 : 0;
}

/* The VM up to its start. After a failure RELEASE_VM undoes the rest. */
static int create_vm(struct vm *vm, char **error)
{
    const struct service_boot *boot = vm->boot;
    vz_vm_spec spec = {
        .cpus = boot->cpus,
        .mem_bytes = (uint64_t)boot->mem_mib << 20,
        .disk_img = boot->root_disk,
        .data_img = boot->data_disk[0] ? boot->data_disk : NULL,
        .mac_addr = boot->mac,
        .kernel = boot->kit.kernel,
        .initrd = boot->kit.initrd,
        .serial_fd = -1,
        .output_fd = -1,
    };
    if (open_logs(vm, &spec, error) == 0)
        vm->vz = vz_vm_create(&spec, NULL, NULL, error);
    if (spec.serial_fd >= 0)
        close(spec.serial_fd);
    if (spec.output_fd >= 0)
        close(spec.output_fd);
    if (!vm->vz)
        return -1;
    if (vm_owner_serve_control(&vm->owner, run.control,
                               &(struct ctlsock_handlers){
                                   control_state, control_stop,
                                   control_observe, vm }) != 0) {
        if (asprintf(error, "cannot open the control socket: %s",
                     strerror(errno)) < 0)
            *error = NULL;
        return -1;
    }
    if (vz_vm_listen(vm->vz, SERVICE_PORT_CONTROL, 1, guest_connected, vm) == 0 &&
        vz_vm_listen(vm->vz, SERVICE_PORT_OUTGOING, 0, guest_connects, vm) == 0)
        return 0;
    *error = strdup("the VM has no vsock device");
    return -1;
}

/* The rest of START_VM, once the worker wrote the identity files. */
static void start_vm(struct vm *vm, const char *problem)
{
    char *error = NULL;
    int created = !problem && create_vm(vm, &error) == 0;
    if (problem)
        explain("%s", problem);
    else if (!created)
        explain("cannot create the VM: %s", error ? error : "out of memory");
    else
        service_forward_begin(run.forward, vm->vz);
    free(error);
    vm->config = vm->boot->config;
    vm->boot->config = NULL;
    vm->port = vm->boot->port;
    service_boot_free(vm->boot);
    vm->boot = NULL;
    /* Other starts count this VM from its identity files and socket on. */
    dispatch_async(run.worker, ^{
        service_steps_admitted(&run.steps);
    });
    if (created)
        vz_vm_start_async(vm->vz, (int)run.limits.ready_ms,
                          &(struct vz_vm_events){ vm_started, vm_off, vm });
    else
        report(SERVICE_EVENT_VM_OFF);
}

static void begin_vm(void)
{
    struct vm *vm = calloc(1, sizeof(*vm));
    if (!vm)
        die("service-run: out of memory");
    vm->owner.name = "service-run";
    vm->boot = run.boot;
    run.boot = NULL;
    vm->texts = vm->boot->text_redactor;
    vm->boot->text_redactor = NULL;
    run.vm = vm;
    run.waiting = 1;
    dispatch_async(run.worker, ^{
        char *reason = malloc(SERVICE_REASON_CAP);
        int rc = reason ? service_steps_identify(&vm->owner, run.pidfile,
                                                 run.identity, reason)
                        : -1;
        dispatch_async(dispatch_get_main_queue(), ^{
            start_vm(vm, rc == 0 ? NULL : reason ? reason : "out of memory");
            free(reason);
            resume_output();
        });
    });
}

static void force_stopped(void *context, const char *error)
{
    (void)context;
    if (error)
        logmsg("service-run: the VM is not known to be off: %s", error);
}

/* No byte of the guest's connections may lie unread, or the VM cannot end. */
static void cut_connections(struct vm *vm, int abort)
{
    vm->cut = 1;
    service_forward_end(run.forward, abort);
    service_guest_close(vm->guest);
    vm->guest = NULL;
}

static void force_stop(void)
{
    struct vm *vm = run.vm;
    if (run.cause == SERVICE_EVENT_TIMER)
        explain(run.state_before == SERVICE_BOOTING
                    ? "the guest did not say hello in time"
                    : "the guest did not power off in time");
    cut_connections(vm, 1);
    if (vm->vz) /* otherwise its end was reported already */
        vz_vm_force_stop_async(vm->vz, (int)run.limits.force_stop_ms,
                               force_stopped, vm);
}

static void logs_ended(void *context)
{
    (void)context;
    run.open_logs--;
    dispatch_group_leave(run.logs);
    end_if_done();
}

static void release_vm(void)
{
    struct vm *vm = run.vm;
    run.vm = NULL;
    cut_connections(vm, 0);
    vm_owner_release(&vm->owner);
    if (vm->vz)
        vz_vm_release(vm->vz);
    vm->vz = NULL;
    free(vm->config);
    vm->config = NULL;
    service_redactor_free(vm->texts);
    vm->texts = NULL;
    run.open_logs++;
    dispatch_group_enter(run.logs);
    vm_owner_when_logs_end(&vm->owner, logs_ended, vm);
}

/* ---- The machine ---- */

static void carry_out(enum service_action action)
{
    switch (action) {
    case SERVICE_ACTION_ACQUIRE_LOCK:
        acquire_lock();
        break;
    case SERVICE_ACTION_RELEASE_LOCK:
        release_lock();
        break;
    case SERVICE_ACTION_PREPARE:
        prepare();
        break;
    case SERVICE_ACTION_ADMIT:
        admit();
        break;
    case SERVICE_ACTION_START_VM:
        begin_vm();
        break;
    case SERVICE_ACTION_CONFIGURE_GUEST:
        configure_guest();
        break;
    case SERVICE_ACTION_STOP_GUEST:
        stop_guest();
        break;
    case SERVICE_ACTION_FORCE_STOP:
        force_stop();
        break;
    case SERVICE_ACTION_RELEASE_VM:
        release_vm();
        break;
    case SERVICE_ACTION_RECORD:
        if (run.output.result == SERVICE_RESULT_READY && run.vm &&
            run.cause == SERVICE_EVENT_GUEST_READY)
            run.vm->ready_since_ms =
                (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) /
                          NSEC_PER_MSEC);
        record();
        break;
    case SERVICE_ACTION_CHECK_BACKLOG:
        report(service_forward_waiting(&run.sockets)
                   ? SERVICE_EVENT_CONNECTION_WAITING
                   : SERVICE_EVENT_BACKLOG_EMPTY);
        break;
    case SERVICE_ACTION_FAIL_WAITING:
        service_forward_fail_waiting(run.forward, run.output.result,
                                     run.output.retry_after_ms);
        break;
    case SERVICE_ACTION_EXIT:
        begin_exit();
        break;
    }
}

static void take_event(void)
{
    struct event_node *node = run.events;
    run.events = node->next;
    run.state_before = run.machine.state;
    run.cause = node->event.type;
    service_machine_step(&run.machine, &node->event,
                         (struct service_time){
                             clock_ms(SERVICE_CLOCK_ELAPSED),
                             clock_ms(SERVICE_CLOCK_AWAKE) },
                         &run.output);
    free(node);
    run.next_action = 0;
    set_timer(run.output.deadline_ms, run.output.deadline_clock);
    /* A connection that FAIL_WAITING is still to answer is no new one. */
    run.watch_due = run.output.listen == SERVICE_LISTEN_WATCH;
    service_forward_listen(run.forward, run.watch_due ? SERVICE_LISTEN_LEAVE
                                                      : run.output.listen);
}

/* Goes on until nothing is left to do or an action waits for the worker. What
 * an action reports comes back here and stays in the list of events. */
static void proceed(void)
{
    if (run.stepping)
        return;
    run.stepping = 1;
    while (!run.waiting) {
        if (run.next_action < run.output.action_count)
            carry_out(run.output.actions[run.next_action++]);
        else if (run.events)
            take_event();
        else
            break;
    }
    if (!run.waiting && run.watch_due) {
        run.watch_due = 0;
        service_forward_listen(run.forward, SERVICE_LISTEN_WATCH);
    }
    run.stepping = 0;
}

/* ---- The start ---- */

static void forward_reports(void *context, enum service_event_type type)
{
    (void)context;
    report(type);
}

static void signalled(void *context)
{
    (void)context;
    if (!run.stopping)
        logmsg("service-run: asked to stop");
    stop_asked();
}

/* A signal from before the source watched is known to proc_cancelled only. */
static void watch_begins(void *context)
{
    (void)context;
    if (proc_cancelled() && !run.stopping)
        signalled(NULL);
}

static int watch_signals(void)
{
    static const int numbers[] = { SIGTERM, SIGINT, SIGHUP };
    for (size_t i = 0; i < sizeof(numbers) / sizeof(numbers[0]); i++) {
        dispatch_source_t source = dispatch_source_create(
            DISPATCH_SOURCE_TYPE_SIGNAL, (uintptr_t)numbers[i], 0,
            dispatch_get_main_queue());
        if (!source)
            return -1;
        dispatch_source_set_event_handler_f(source, signalled);
        dispatch_source_set_registration_handler_f(source, watch_begins);
        dispatch_resume(source);
    }
    return 0;
}

static io_connect_t power;

/* The guest's clocks stood still while the Mac slept. */
static void power_changed(void *context, io_service_t service,
                          uint32_t type, void *argument)
{
    (void)context;
    (void)service;
    if (type == kIOMessageCanSystemSleep || type == kIOMessageSystemWillSleep)
        IOAllowPowerChange(power, (intptr_t)argument);
    else if (type == kIOMessageSystemHasPoweredOn && run.vm && run.vm->guest)
        service_guest_send_time(run.vm->guest);
}

static void watch_power(void)
{
    IONotificationPortRef port = NULL;
    io_object_t notifier;
    power = IORegisterForSystemPower(NULL, &port, power_changed, &notifier);
    if (power == MACH_PORT_NULL)
        logmsg("service-run: cannot watch for the Mac's sleep; the guest's "
               "clock will be late after it");
    else
        IONotificationPortSetDispatchQueue(port, dispatch_get_main_queue());
}

static int set_paths(const char *dir)
{
    const struct {
        const char *name;
        char *path;
    } paths[] = {
        { "vmrun.pid", run.pidfile },
        { "vmrun.identity", run.identity },
        { "vmrun.sock", run.control },
        { SERVICE_LOG_DIRECTORY "/serial.log", run.serial_log },
        { SERVICE_LOG_DIRECTORY "/" SERVICE_LOG_FILE, run.service_log },
        { SERVICE_LOG_DIRECTORY "/" SERVICE_LOG_PREVIOUS_FILE,
          run.previous_log },
    };
    for (size_t i = 0; i < sizeof(paths) / sizeof(paths[0]); i++) {
        int length = snprintf(paths[i].path, PROFILE_PATH_CAP, "%s/%s", dir,
                              paths[i].name);
        if (length < 0 || length >= PROFILE_PATH_CAP) {
            errno = ENAMETOOLONG;
            return -1;
        }
    }
    return 0;
}

static int set_up(const struct service_definition *definition,
                  const char *version, const struct service_sockets *sockets)
{
    run.limits = SERVICE_RUN_LIMITS;
    service_machine_init(&run.machine, &run.limits);
    run.sockets = *sockets;
    run.steps.admission.fd = -1;
    run.steps.listen_address = sockets->listen_address;
    snprintf(run.steps.version, sizeof(run.steps.version), "%s", version);
    service_definition_profile(definition, &run.steps.profile);
    run.logs = dispatch_group_create();
    run.worker = dispatch_queue_create("dev.hamn.service.worker", NULL);
    run.timer = kqueue();
    dispatch_source_t timer = run.timer < 0 ? NULL : dispatch_source_create(
        DISPATCH_SOURCE_TYPE_READ, (uintptr_t)run.timer, 0,
        dispatch_get_main_queue());
    if (!timer || !run.logs || !run.worker || set_paths(definition->dir) != 0)
        return -1;
    dispatch_source_set_event_handler_f(timer, timer_fired);
    dispatch_resume(timer);
    return service_forward_create(
        definition, sockets,
        &(struct service_forward_events){ forward_reports,
                                          all_connections_ended, NULL },
        &run.forward);
}

void service_run(const struct service_definition *definition,
                 const char *version, const struct service_sockets *sockets)
{
    if (set_up(definition, version, sockets) != 0 || watch_signals() != 0)
        die("service-run: cannot begin: %s", strerror(errno));
    watch_power();
    report(SERVICE_EVENT_START);
    vz_runloop();
}
