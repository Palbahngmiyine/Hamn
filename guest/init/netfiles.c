#include "init/netfiles.h"

#include <string.h>

#define TCP_STATE_LISTEN 0x0a

static int append(char *out, size_t capacity, size_t *used, const char *address,
                  const char *name)
{
    int n = snprintf(out + *used, capacity - *used, "%s %s\n", address, name);
    if (n < 0 || (size_t)n >= capacity - *used)
        return -1;
    *used += (size_t)n;
    return 0;
}

static void address_text(char out[16], const uint8_t address[4])
{
    snprintf(out, 16, "%u.%u.%u.%u", address[0], address[1], address[2],
             address[3]);
}

int hosts_render(char *out, size_t capacity, const char *service,
                 const struct host_address *targets, size_t count)
{
    size_t used = 0;
    char address[16];
    if (append(out, capacity, &used, "127.0.0.1", "localhost") != 0 ||
        append(out, capacity, &used, "::1",
               "localhost ip6-localhost ip6-loopback") != 0 ||
        append(out, capacity, &used, "127.0.0.1", service) != 0)
        return -1;
    for (size_t i = 0; i < count; i++) {
        address_text(address, targets[i].address);
        if (append(out, capacity, &used, address, targets[i].name) != 0)
            return -1;
    }
    return (int)used;
}

int resolv_render(char *out, size_t capacity, const uint8_t (*servers)[4],
                  size_t count)
{
    size_t used = 0;
    char address[16];
    if (capacity)
        out[0] = '\0';
    for (size_t i = 0; i < count; i++) {
        address_text(address, servers[i]);
        if (append(out, capacity, &used, "nameserver", address) != 0)
            return -1;
    }
    return (int)used;
}

static void port_set_add(struct port_set *set, uint16_t port)
{
    size_t at = 0;
    while (at < set->count && set->ports[at] < port)
        at++;
    if (at == INIT_PORTS_MAX || (at < set->count && set->ports[at] == port))
        return;
    size_t kept = set->count < INIT_PORTS_MAX ? set->count : INIT_PORTS_MAX - 1;
    memmove(&set->ports[at + 1], &set->ports[at],
            (kept - at) * sizeof(set->ports[0]));
    set->ports[at] = port;
    set->count = kept + 1;
}

void port_set_scan(struct port_set *set, FILE *table)
{
    char line[512], address[33];
    unsigned port, state;
    while (fgets(line, sizeof(line), table)) {
        /* "  0: 0100007F:1F90 00000000:0000 0A ..."; the heading has no ':'. */
        if (sscanf(line, " %*u: %32[0-9A-Fa-f]:%x %*[0-9A-Fa-f]:%*x %x",
                   address, &port, &state) == 3 &&
            state == TCP_STATE_LISTEN && port > 0 && port <= 65535 &&
            !(set->hidden && strcmp(address, set->hidden) == 0))
            port_set_add(set, (uint16_t)port);
    }
}
