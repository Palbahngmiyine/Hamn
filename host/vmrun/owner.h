#ifndef HAMN_VMRUN_OWNER_H
#define HAMN_VMRUN_OWNER_H

#include <stdatomic.h>
#include <stdint.h>
#include <sys/types.h>

#include <dispatch/dispatch.h>

#include "vmrun/console.h"
#include "vmrun/ctlsock.h"

/*
 * What a process that owns a VM shows to the rest of Hamn: its identity
 * files, its control socket, the guest's console with the kernel panic watch,
 * and the log of a service VM's output. core/lifecycle.h reads the first two to
 * decide which process runs a profile's VM, so they exist exactly while this
 * process may hold one.
 *
 * The module does not create, start or stop the VM, and never ends the
 * process: the caller does, in its own order and with its own exit status.
 * Each part is optional, and a part that was not opened needs nothing.
 *
 * One struct vm_owner serves one VM of this process. It must be
 * zero-initialized except for name, stay valid until the process ends (static,
 * or allocated and never freed), because timers and the console relay refer to
 * it, and not be reused: a process that creates another VM uses another owner.
 * Its other fields are private to owner.c. The paths given to the functions
 * below are kept by reference and must live as long. The functions are for one
 * thread at a time.
 */

typedef void (*vm_owner_panic_fn)(const char *reason, void *context);

/* service.log and the one before it hold at most this many bytes each. */
#define VM_OWNER_SERVICE_LOG_CAP (10u << 20)

struct vm_owner;

/*
 * What changes the output of a service before it is written to its log, such as
 * what hides secrets there. next is called with each piece in order and end
 * after the last; both hand on with write(context, ...) what is to be written,
 * any number of times during the call. free is the last call. All are for one
 * thread at a time, and none may wait: the guest's output waits for them. With
 * next NULL the output is written as it is.
 */
struct vm_owner_filter {
    void *self;
    void (*next)(void *self, const void *bytes, size_t length,
                 void (*write)(void *context, const void *bytes, size_t length),
                 void *context);
    void (*end)(void *self,
                void (*write)(void *context, const void *bytes, size_t length),
                void *context);
    void (*free)(void *self);
};

/* A panic stage's reason, written once before its event is queued. */
struct vm_owner_panic {
    struct vm_owner *owner;
    char reason[CONSOLE_PANIC_REASON_CAP];
};

struct vm_owner {
    /* Begins the log lines of this module, such as "vmrun"; a constant.
     * Needed by the two consoles. */
    const char *name;

    const char *identity_file; /* set once this process tries to write it */
    const char *pidfile;       /* likewise */
    char identity_text[192];
    char pid_text[32];
    uint64_t start_sec;        /* 0 until the identity files are written */
    uint64_t start_usec;

    const char *control_socket; /* set while this process's socket is there */
    struct ctlsock control;

    const char *panic_record;
    vm_owner_panic_fn on_panic;
    void *panic_context;
    struct vm_owner_panic panic_started, panic_ended;
    atomic_int panic_armed;    /* from the console's opening until its panic is
                                * handled or the owner released */

    struct capped_log *service_log; /* its relay's, once that runs */
    struct vm_owner_filter filter;  /* likewise */
    dispatch_group_t logs;     /* entered for each console not at its end */
};

/*
 * Writes this process's identity, "pid start_sec start_usec uuid\n", to
 * identity_file and then "pid\n" to pidfile, each atomically and with mode
 * 0600, replacing what was there. Call it when this process is about to
 * create a VM, and before vm_owner_serve_control. Returns 0, or -1 when either
 * could not be written or synced to disk; a file may be in place even so, and
 * vm_owner_release then removes what this call put there.
 */
int vm_owner_write_identity(struct vm_owner *owner, const char *pidfile,
                            const char *identity_file);

/*
 * Serves the control socket (vmrun/ctlsock.h) at path, which must not exist,
 * from the main queue: requests are answered by handlers, with the start time
 * in the identity files (0 without them). Their context is the way to tell
 * this VM from the next one of the process: after vm_owner_release they are
 * not called any more, not even for a client that connected before. Call it
 * once the VM exists. Returns 0, or -1 with nothing left at path that this
 * call made.
 */
int vm_owner_serve_control(struct vm_owner *owner, const char *path,
                           const struct ctlsock_handlers *handlers);

/*
 * Begins serial_log anew (mode 0644) and starts the relay (vmrun/console.h)
 * that copies the guest's console into it. What is there in place of a file of
 * its own, such as a link, is replaced and not written through. Returns the
 * close-on-exec descriptor for vz_vm_spec.serial_fd, always above 2, which
 * the caller closes once the VM has its duplicate. Returns -1 on failure,
 * with every descriptor closed and *err a malloc'd message (NULL when memory
 * runs out) that the caller frees.
 *
 * When the guest's kernel panics, on_panic is called once with context, on the
 * main queue: when the panic report has ended, or 2 seconds after its banner if
 * the end never appears. By then the panic is in panic_record
 * (core/guest_panic.h); a record that cannot be written is logged, and with
 * panic_record NULL none is. The guest then waits forever, so on_panic must
 * stop the VM. reason is console_scan_reason's, "" when the kernel printed
 * none, and stays valid. vm_owner_release ends the watch.
 */
int vm_owner_open_console(struct vm_owner *owner, const char *serial_log,
                          const char *panic_record, vm_owner_panic_fn on_panic,
                          void *context, char **err);

/*
 * Opens path (vmrun/capped_log.h: appended to, at most
 * VM_OWNER_SERVICE_LOG_CAP bytes, then renamed to previous) and starts the
 * relay that copies what the service prints into it, through *filter unless that
 * is NULL. The filter is copied and taken over in every case: after an error its
 * free was called. Returns the descriptor for vz_vm_spec.output_fd, and errors,
 * as vm_owner_open_console does. The guest's output is read whatever happens to
 * the file.
 */
int vm_owner_open_service_log(struct vm_owner *owner, const char *path,
                              const char *previous,
                              const struct vm_owner_filter *filter, char **err);

/*
 * Calls ended(context) once, on the main queue, when both consoles are at
 * their end and their logs hold everything and are closed; without an open
 * console, soon. The end comes when the VM and the caller have closed their
 * descriptors (vz_vm_release). Until then another VM's consoles must not be
 * opened with the same files, and a process that ends loses what the service
 * printed last. This has no deadline: a caller sets its own.
 */
void vm_owner_when_logs_end(struct vm_owner *owner, void (*ended)(void *),
                            void *context);

/*
 * Removes the identity files and the control socket's path. Call it only
 * when the VM no longer runs or this process is exiting: without them, other
 * Hamn processes take the VM as stopped. A path that holds something other
 * than what this process put there belongs to another process and stays, and
 * so does the pid file when the identity file is another process's.
 * The control socket ends with its path (ctlsock_close). The consoles are
 * read on until the VM closes them.
 *
 * It also ends the panic watch, so that a panic of this VM cannot stop the
 * next one: called on the main queue (or by the main thread before that queue
 * runs), no panic is recorded and on_panic is not called after it returns.
 * Called elsewhere, a panic already being handed over may still finish.
 * on_panic may call it.
 *
 * Calling it again, or for an owner with nothing open, does nothing.
 */
void vm_owner_release(struct vm_owner *owner);

#endif
