#ifndef HAMN_INIT_LINK_H
#define HAMN_INIT_LINK_H

/*
 * Interfaces, addresses and routes of the caller's network namespace through
 * rtnetlink. Linux only; needs CAP_NET_ADMIN. Every function returns 0, or -1
 * with errno. Addresses are IPv4 in network byte order.
 */

#include <stdint.h>

#include "init/dhcp.h"

int link_up(const char *device);
int link_mac(const char *device, uint8_t mac[6]);
int link_add_address(const char *device, const uint8_t address[4],
                     unsigned prefix);
/* Adds the lease's address and, when it names one, its default route; otherwise
 * the default route of an earlier lease goes. */
int link_configure(const char *device, const struct dhcp_lease *lease);
/* Removes them again; the kernel drops the route with the address. */
int link_forget(const char *device, const struct dhcp_lease *lease);
/* A cable whose far end, PEER, is created inside the namespace NAMESPACE_FD. */
int link_add_veth(const char *device, const char *peer, int namespace_fd);

#endif
