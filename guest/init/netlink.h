#ifndef HAMN_INIT_NETLINK_H
#define HAMN_INIT_NETLINK_H

/*
 * Builds netlink messages and runs them as one acknowledged request.
 * Linux only. Not thread-safe: one builder belongs to one caller.
 *
 * A builder is zeroed before use. Appending past its fixed size marks it, and
 * netlink_transact then fails with EMSGSIZE without sending anything.
 */

#include <stddef.h>
#include <stdint.h>

struct netlink_batch {
    char data[8192];
    size_t length;
    size_t message;       /* offset of the message being built */
    int overflow;
    unsigned expected;    /* messages that asked for an acknowledgement */
};

/*
 * Starts a message with a zeroed family header of HEADER bytes and returns
 * that header. Every message asks for an acknowledgement unless ACK is 0.
 */
void *netlink_begin(struct netlink_batch *batch, uint16_t type, uint16_t flags,
                    size_t header, int ack);
void netlink_put(struct netlink_batch *batch, uint16_t type, const void *value,
                 size_t length);
void netlink_put_u32(struct netlink_batch *batch, uint16_t type, uint32_t value);
void netlink_put_text(struct netlink_batch *batch, uint16_t type,
                      const char *text);
size_t netlink_nest(struct netlink_batch *batch, uint16_t type);
void netlink_nest_end(struct netlink_batch *batch, size_t nest);

/*
 * Sends the batch over a new socket of PROTOCOL and waits, at most 2 s, until
 * every message is acknowledged. Returns 0, or -1 with errno of the first
 * message the kernel refused.
 */
int netlink_transact(const struct netlink_batch *batch, int protocol);

#endif
