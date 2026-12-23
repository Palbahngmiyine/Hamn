#ifndef HAMN_INIT_LIMITS_H
#define HAMN_INIT_LIMITS_H

/*
 * Fixed numbers of the host/guest protocol (design 7.2.1) and of hamn-init.
 * The protocol numbers are a contract with the host process: change both
 * sides together. Line limits count the bytes before the newline.
 */

/* vsock ports. */
#define INIT_CONTROL_PORT 1024  /* host listens; init connects once at boot */
#define INIT_SERVICE_PORT 1025  /* init listens; one connection per client */
#define INIT_CONNECT_PORT 1026  /* host listens; one connection per app connect */

#define INIT_PROTOCOL 1
#define INIT_HOST_LINE_MAX (256 * 1024)
#define INIT_GUEST_LINE_MAX (4 * 1024)
#define INIT_CONNECT_LINE_MAX 512
#define INIT_DETAIL_MAX 200
#define INIT_PORTS_MAX 32
#define INIT_REFUSED_MAX 1000000 /* "count" in one entry of "refused" */

/* A profile name: 1 to 63 of [A-Za-z0-9_-], as profile_name_valid() on the host. */
#define INIT_NAME_CAP 64
#define INIT_USER_MAX 255
#define INIT_PATH_MAX 4095
#define INIT_TARGETS_MAX 32     /* entries in "connects" */
#define INIT_GRACE_MAX_MS 600000

/*
 * Concurrent connections, in both directions together. One more is accepted and
 * closed at once; when it was for a target, init tells the host the number of
 * those ("refused"). How many may go to one target is not init's business: the
 * host answers "busy" and counts what it refuses.
 *
 * The limit is there because the macOS process that runs a VM crashes, and the
 * VM with it, near 250 vsock connections (macOS 27.2: 246 one after another).
 * It crashed earlier, below 200, when init opened 64 at once, but not with 16,
 * so only so many open at once and the rest wait in the listener's queue. The
 * likely cause, not proven, is a limit of 256 descriptors in that process. init
 * sees a host connection only after that process holds it, so the host must
 * keep to the limit as well.
 */
#define INIT_CONNECTIONS_MAX 200
#define INIT_OPENING_MAX 16

/*
 * Deadlines in milliseconds. The host gives a service 60 s to become ready,
 * so init must give up on the network earlier to report why. INIT_END_MS runs
 * from the end of the service's first process: until then its other processes
 * are to be gone and its last answers read. The host turns the VM off by force
 * 15 s after "stop"; the usual grace of 10 s, this and the waits for the last
 * message, INIT_LAST_LINE_MS and 1 s in vm.c, fit into that.
 */
#define INIT_NETWORK_DEADLINE_MS 30000
#define INIT_END_MS 3000
#define INIT_LAST_LINE_MS 500
/* Between two "refused" messages; the last one may come earlier. */
#define INIT_REFUSED_PAUSE_MS 1000

#endif
