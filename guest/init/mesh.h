#ifndef HAMN_INIT_MESH_H
#define HAMN_INIT_MESH_H

/*
 * Addresses inside the VM for the services this one may connect to (design
 * 5.6). Linux only; needs CAP_NET_ADMIN and CAP_SYS_ADMIN, the veth module
 * when TARGET_COUNT is not 0, and a single-threaded caller, because it moves
 * the calling thread between network namespaces.
 *
 * Every target gets its own address and a listening socket on its port. The
 * sockets live in a second network namespace joined by a virtual cable, so a
 * target may use the same port as the service or as another target. No process
 * stays there: the sockets keep the namespace.
 */

#include <stddef.h>
#include <stdint.h>

#include "init/message.h"

/* The service's end of the cable. The filter trusts what comes from it. */
#define MESH_DEVICE "hamn0"

/*
 * 169.254.77.0/24. Link-local addresses never leave a link and DHCP or DNS do
 * not hand them out, so the range cannot hide a machine on the NAT or behind
 * it. The service side is .1, target N (from 0) is .2+N.
 */
void mesh_address(size_t target, uint8_t address[4]);

/*
 * Fills LISTENERS with one nonblocking, close-on-exec socket per target.
 * Returns 0, or -1 with errno and WHAT naming the failed step; the caller must
 * then stop using the network, because the setup may be incomplete.
 */
int mesh_open(const struct init_target *targets, size_t count, int *listeners,
              const char **what);

#endif
