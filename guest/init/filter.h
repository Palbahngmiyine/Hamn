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
 *   - packets of connections this machine opened, and their errors;
 *   - on DEVICE, DHCP answers (UDP 67 to 68, IPv4);
 *   - on DEVICE, IPv6 router and neighbour discovery from the same link
 *     (ICMPv6 134, 135, 136 with an unforwarded hop limit).
 *
 * Call it before DEVICE is up. It needs CAP_NET_ADMIN and the nf_tables and
 * nft_ct modules. Returns 0, or -1 with errno, and then nothing was added.
 */
int filter_install(const char *device);

#endif
