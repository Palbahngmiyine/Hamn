#ifndef HAMN_INIT_NETFILES_H
#define HAMN_INIT_NETFILES_H

/*
 * Text the kernel and the C library exchange with a service about the
 * network: /etc/hosts, /etc/resolv.conf and /proc/net/tcp. Portable.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

#include "init/limits.h"

/* Holds hosts_render with INIT_TARGETS_MAX targets and the longest names. */
#define INIT_HOSTS_CAP 4096
#define INIT_RESOLV_CAP 256
#define INIT_DNS_MAX 3

struct host_address {
    const char *name;
    uint8_t address[4];
};

/*
 * SERVICE names itself on the loopback address, because that is where init
 * delivers its connections. Both return the length, or -1 when OUT is small.
 */
int hosts_render(char *out, size_t capacity, const char *service,
                 const struct host_address *targets, size_t count);
int resolv_render(char *out, size_t capacity, const uint8_t (*servers)[4],
                  size_t count);

/* Ports with a listening TCP socket: ascending, distinct, the lowest ones. */
struct port_set {
    /* Listeners on this local address, as TABLE writes it, are left out; NULL:
     * none are. */
    const char *hidden;
    uint16_t ports[INIT_PORTS_MAX];
    size_t count;
};
/* Adds the listeners in the text of /proc/net/tcp or tcp6 from TABLE. */
void port_set_scan(struct port_set *set, FILE *table);

#endif
