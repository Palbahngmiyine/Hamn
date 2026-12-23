#ifndef HAMN_HELPER_ISOLATION_H
#define HAMN_HELPER_ISOLATION_H

/*
 * The check that the engine keeps one bridge from another (design 17.4): one
 * helper receives on the bridge of a service, another one sends to it from the
 * engine's default bridge. PROTOCOL.md says how the host judges their answers.
 *
 * Both first connect to an address of their own, not loopback, and say
 *   ready ADDRESS:PORT
 * so that a container without a network never counts as one that is blocked.
 * That connection does not leave the container. Whether its bridge carries
 * anything shows only later: the kernel looks for the next hop three times, 1 s
 * apart, and then reports that the host is unreachable, and so does the
 * engine's machine for a receiver that it cannot find. Until then a dead
 * network looks like a blocked one, so no timeout is told before
 * ISOLATION_UNREACHABLE_MS.
 *
 * Both end with status 0 when standard input ends; main.c handles SIGTERM. The
 * host sends nothing.
 */

#include <netinet/in.h>
#include <stdint.h>

#define ISOLATION_WAIT_MIN_MS 2000
#define ISOLATION_WAIT_MAX_MS 60000
#define ISOLATION_UNREACHABLE_MS 4000

/* Takes connections on PORT of the container's address until the end, and
 * closes each at once. */
_Noreturn void isolation_receive(uint16_t port);

/*
 * Connects once to PORT of ADDRESS, says one of
 *   result connected
 *   result timeout     no answer at all came in WAIT_MS, nor in
 *                      ISOLATION_UNREACHABLE_MS if that is longer
 *   result failed      anything else, such as a refusal; why is on stderr
 * and ends with status 0. WAIT_MS is ISOLATION_WAIT_MIN_MS to _MAX_MS. The
 * kernel asks a second time after 1 s, so one lost packet is no timeout.
 */
_Noreturn void isolation_send(struct in_addr address, uint16_t port,
                              int wait_ms);

#endif
