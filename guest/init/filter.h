#ifndef HAMN_INIT_FILTER_H
#define HAMN_INIT_FILTER_H

/*
 * The packet filter that keeps other machines on the shared NAT away from the
 * service (design 5.6 and 7.4). Linux only.
 *
 * filter_install adds, to the caller's network namespace and as one
 * transaction, a table whose input hook drops everything for IPv4 and IPv6
 * except:
 *   - loopback traffic;
 *   - what comes over the cable to the connection targets (mesh.h), where only
 *     init's own sockets are;
 *   - packets of connections this machine opened, and their errors;
 *   - on DEVICE, DHCP answers (UDP 67 to 68, IPv4);
 *   - on DEVICE, IPv6 router and neighbour discovery from the same link
 *     (ICMPv6 134, 135, 136 with an unforwarded hop limit).
 *
 * The kernel remembers a connection it tracks for two minutes after its end,
 * and refuses new ones without a word when its table is full: at 2048 in a VM
 * of 256 MiB. So the traffic that stays inside the VM, a connection for every
 * client and every connection to a target, is not tracked.
 *
 * Call it before DEVICE is up. It needs CAP_NET_ADMIN and the nf_tables and
 * nft_ct modules. Returns 0, or -1 with errno, and then nothing was added.
 */
int filter_install(const char *device);

#endif
