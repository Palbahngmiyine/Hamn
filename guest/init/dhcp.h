#ifndef HAMN_INIT_DHCP_H
#define HAMN_INIT_DHCP_H

/*
 * A DHCPv4 client (RFC 2131) as a state machine without sockets or clock.
 * The caller sends the packets it returns, feeds received UDP payloads and
 * calls dhcp_expire at the deadline. Portable.
 *
 * Received packets are untrusted: anything that is not a well-formed answer to
 * the current transaction is ignored. Times are milliseconds of any monotonic
 * clock; the caller passes the same clock everywhere.
 */

#include <stddef.h>
#include <stdint.h>

#define DHCP_PACKET_BYTES 300
#define DHCP_CLIENT_PORT 68
#define DHCP_SERVER_PORT 67
#define DHCP_DNS_MAX 3

struct dhcp_lease {
    uint8_t address[4];
    uint8_t server[4];
    uint8_t gateway[4];
    uint8_t dns[DHCP_DNS_MAX][4];
    unsigned prefix;          /* 1 to 32 */
    unsigned dns_count;
    int has_gateway;
    uint32_t seconds;         /* UINT32_MAX is forever */
};

enum dhcp_state {
    DHCP_SELECTING,
    DHCP_REQUESTING,
    DHCP_BOUND,
    DHCP_RENEWING,
    DHCP_REBINDING,
};

struct dhcp {
    enum dhcp_state state;
    uint8_t mac[6];
    uint32_t transaction;
    unsigned attempt;
    struct dhcp_lease lease;  /* the offer while requesting, else the lease */
    int64_t rebind_at;
    int64_t expires_at;       /* INT64_MAX when the lease never ends */
    int64_t deadline;         /* call dhcp_expire then; INT64_MAX for never */
};

/* What the caller must do after an event, in this order. */
struct dhcp_output {
    int lost;                 /* remove the configured address */
    int bound;                /* configure lease (again, if it was renewed) */
    int send;                 /* send packet to server:67 */
    uint8_t server[4];        /* 255.255.255.255 for broadcast */
    uint8_t packet[DHCP_PACKET_BYTES];
};

/* TRANSACTION must be random. */
void dhcp_start(struct dhcp *dhcp, const uint8_t mac[6], uint32_t transaction,
                int64_t now, struct dhcp_output *output);
void dhcp_receive(struct dhcp *dhcp, const uint8_t *packet, size_t length,
                  int64_t now, struct dhcp_output *output);
/* Does nothing before the deadline. */
void dhcp_expire(struct dhcp *dhcp, int64_t now, struct dhcp_output *output);
/*
 * Tells the client that MILLISECONDS passed which its clock did not count,
 * because the Mac slept: the lease ends that much earlier.
 */
void dhcp_skip(struct dhcp *dhcp, int64_t milliseconds);

#endif
