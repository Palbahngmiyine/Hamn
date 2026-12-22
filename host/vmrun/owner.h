#ifndef HAMN_VMRUN_OWNER_H
#define HAMN_VMRUN_OWNER_H

#include <stdatomic.h>
#include <stdint.h>
#include <sys/types.h>

#include "vmrun/console.h"
#include "vmrun/ctlsock.h"

/*
 * What a process that owns a VM shows to the rest of Hamn: its identity
 * files, its control socket, and the guest's console with the kernel panic
 * watch. core/lifecycle.h reads the first two to decide which process runs a
 * profile's VM, so they exist exactly while this process may hold one.
 *
 * The module does not create, start or stop the VM, and never ends the
 * process: the caller does, in its own order and with its own exit status.
 * Each part is optional, and a part that was not opened needs nothing.
 *
 * One struct vm_owner serves one VM of this process. It must be
 * zero-initialized, stay valid until the process ends (static, or allocated
 * and never freed), because timers and the console relay refer to it, and not
 * be reused: a process that creates another VM uses another owner. Its fields
 * are private to owner.c. The paths given to the functions below are kept by
 * reference and must live as long. The functions are for one thread at a
 * time.
 */

typedef void (*vm_owner_panic_fn)(const char *reason);

struct vm_owner;

/* A panic stage's reason, written once before its event is queued. */
struct vm_owner_panic {
    struct vm_owner *owner;
    char reason[CONSOLE_PANIC_REASON_CAP];
};

struct vm_owner {
    const char *identity_file; /* set once this process tries to write it */
    const char *pidfile;       /* likewise */
    char identity_text[192];
    char pid_text[32];
    uint64_t start_sec;        /* 0 until the identity files are written */
    uint64_t start_usec;

    const char *control_socket; /* set while this process's socket is there */
    dev_t control_dev;
    ino_t control_ino;

    const char *panic_record;
    vm_owner_panic_fn on_panic;
    struct vm_owner_panic panic_started, panic_ended;
    atomic_int panic_armed;    /* from the console's opening until its panic is
                                * handled or the owner released */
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
 * from the main queue: status requests report the state of vm and the start
 * time in the identity files (0 without them), stop requests call on_stop on
 * the main queue. Call it once vm exists. Returns 0, or -1 with nothing left
 * at path that this call made.
 */
int vm_owner_serve_control(struct vm_owner *owner, const char *path,
                           vz_vm *vm, ctl_stop_fn on_stop);

/*
 * Creates or truncates serial_log (mode 0644) and starts the relay
 * (vmrun/console.h) that copies the guest's console into it. Returns the
 * close-on-exec descriptor for vz_vm_spec.serial_fd, always above 2, which
 * the caller closes once the VM has its duplicate. Returns -1 on failure,
 * with every descriptor closed and *err a malloc'd message (NULL when memory
 * runs out) that the caller frees.
 *
 * When the guest's kernel panics, on_panic is called once, on the main
 * queue: when the panic report has ended, or 2 seconds after its banner if
 * the end never appears. By then the panic is in panic_record
 * (core/guest_panic.h); a record that cannot be written is logged, and with
 * panic_record NULL none is. The guest then waits forever, so on_panic must
 * stop the VM. reason is console_scan_reason's, "" when the kernel printed
 * none, and stays valid. vm_owner_release ends the watch.
 */
int vm_owner_open_console(struct vm_owner *owner, const char *serial_log,
                          const char *panic_record, vm_owner_panic_fn on_panic,
                          char **err);

/*
 * Removes the identity files and the control socket's path. Call it only
 * when the VM no longer runs or this process is exiting: without them, other
 * Hamn processes take the VM as stopped. A path that holds something other
 * than what this process put there belongs to another process and stays, and
 * so does the pid file when the identity file is no longer this process's.
 * Only the paths go: the console and the control socket itself stay open until
 * the process ends, so a client that connected before can still ask for the
 * state of vm or call on_stop.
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
