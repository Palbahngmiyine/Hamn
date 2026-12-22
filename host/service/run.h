#ifndef HAMN_SERVICE_RUN_H
#define HAMN_SERVICE_RUN_H

#include "service/definition.h"
#include "service/launchd.h"

/*
 * The process of one service from the moment it has something to do: the owner
 * of service/machine.h. It carries out what the machine says and reports what
 * happens, for one VM after another, until the machine ends the process.
 *
 * Where things run:
 *   main queue  the machine, the VM, the control sockets, the conversation
 *               with the guest and every connection (run_guest.h,
 *               run_forward.h). It never waits: a process whose control
 *               socket is silent for 300 ms is one that no other hamn process
 *               dares to touch.
 *   worker      a serial queue for what waits: locks, files that are synced,
 *               the boot kit, admission (run_steps.h).
 * Events are taken one at a time, and the next one only after everything that
 * the last one asked for was carried out, a write of the worker included.
 *
 * Files in the profile directory, beside those of run_steps.h: vmrun.pid,
 * vmrun.identity and vmrun.sock while a VM exists, logs/serial.log (the
 * kernel's console of the last VM), logs/service.log and the one before it.
 */

/*
 * definition is what the process read at its start, with its version, or an
 * empty one with name and dir when it could not be read. The sockets are of
 * service_sockets_take. Call it on the main thread, before the main queue
 * runs, with SIGTERM, SIGINT and SIGHUP handled by proc_cancel_install and
 * SIGPIPE ignored. Never returns: the process ends with 0, also after
 * failures, which the result file and the log tell.
 */
void service_run(const struct service_definition *definition,
                 const char *version, const struct service_sockets *sockets)
    __attribute__((noreturn));

#endif
