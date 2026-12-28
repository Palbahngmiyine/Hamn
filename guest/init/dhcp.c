#include "init/dhcp.h"

#include <string.h>

enum { DISCOVER = 1, OFFER = 2, REQUEST = 3, ACK = 5, NAK = 6 };

enum {
    OPTION_PAD = 0,
    OPTION_MASK = 1,
    OPTION_ROUTER = 3,
    OPTION_DNS = 6,
    OPTION_REQUESTED = 50,
    OPTION_LEASE = 51,
    OPTION_TYPE = 53,
    OPTION_SERVER = 54,
    OPTION_PARAMETERS = 55,
    OPTION_END = 255,
};

#define OPTIONS_OFFSET 240
#define FAST_ATTEMPTS 5
#define FAST_RETRY_MS 100
#define SLOW_RETRY_MS 3200
#define REQUEST_ATTEMPTS 8
#define RENEW_RETRY_MS 60000  /* RFC 2131 section 4.4.5 */

static const uint8_t cookie[4] = { 0x63, 0x82, 0x53, 0x63 };
static const uint8_t everyone[4] = { 255, 255, 255, 255 };

static uint32_t load32(const uint8_t *bytes)
{
    return (uint32_t)bytes[0] << 24 | (uint32_t)bytes[1] << 16 |
           (uint32_t)bytes[2] << 8 | bytes[3];
}

static void store32(uint8_t *bytes, uint32_t value)
{
    bytes[0] = (uint8_t)(value >> 24);
    bytes[1] = (uint8_t)(value >> 16);
    bytes[2] = (uint8_t)(value >> 8);
    bytes[3] = (uint8_t)value;
}

static uint8_t *put_option(uint8_t *at, uint8_t option, const void *value,
                           uint8_t length)
{
    *at++ = option;
    *at++ = length;
    memcpy(at, value, length);
    return at + length;
}

static void compose(const struct dhcp *dhcp, struct dhcp_output *output)
{
    static const uint8_t parameters[] = { OPTION_MASK, OPTION_ROUTER,
                                          OPTION_DNS, OPTION_LEASE };
    int configured = dhcp->state == DHCP_RENEWING ||
                     dhcp->state == DHCP_REBINDING;
    uint8_t *p = output->packet;
    memset(p, 0, sizeof(output->packet));
    p[0] = 1; /* request over 6-byte Ethernet addresses */
    p[1] = 1;
    p[2] = 6;
    store32(p + 4, dhcp->transaction);
    if (configured)
        memcpy(p + 12, dhcp->lease.address, 4);
    else
        p[10] = 0x80; /* no address yet: answer by broadcast */
    memcpy(p + 28, dhcp->mac, 6);
    memcpy(p + 236, cookie, 4);
    uint8_t type = dhcp->state == DHCP_SELECTING ? DISCOVER : REQUEST;
    uint8_t *at = put_option(p + OPTIONS_OFFSET, OPTION_TYPE, &type, 1);
    if (dhcp->state == DHCP_REQUESTING) {
        at = put_option(at, OPTION_REQUESTED, dhcp->lease.address, 4);
        at = put_option(at, OPTION_SERVER, dhcp->lease.server, 4);
    }
    at = put_option(at, OPTION_PARAMETERS, parameters, sizeof(parameters));
    *at = OPTION_END;
    memcpy(output->server,
           dhcp->state == DHCP_RENEWING ? dhcp->lease.server : everyone, 4);
    output->send = 1;
}

static int64_t retry_delay(unsigned attempt)
{
    int64_t delay = FAST_RETRY_MS;
    for (unsigned i = FAST_ATTEMPTS; i < attempt && delay < SLOW_RETRY_MS; i++)
        delay *= 2;
    return delay;
}

static void select_again(struct dhcp *dhcp, int64_t now,
                         struct dhcp_output *output)
{
    dhcp->state = DHCP_SELECTING;
    dhcp->transaction++;
    dhcp->attempt = 1;
    dhcp->deadline = now + retry_delay(1);
    compose(dhcp, output);
}

void dhcp_start(struct dhcp *dhcp, const uint8_t mac[6], uint32_t transaction,
                int64_t now, struct dhcp_output *output)
{
    memset(dhcp, 0, sizeof(*dhcp));
    memset(output, 0, sizeof(*output));
    memcpy(dhcp->mac, mac, 6);
    dhcp->transaction = transaction;
    select_again(dhcp, now, output);
}

/* The number of leading ones, or 0 when MASK is not a prefix. */
static unsigned mask_prefix(uint32_t mask)
{
    unsigned prefix = 0;
    while (prefix < 32 && (mask & (UINT32_C(0x80000000) >> prefix)))
        prefix++;
    return prefix < 32 && (mask << prefix) != 0 ? 0 : prefix;
}

static int address_usable(const uint8_t address[4])
{
    return address[0] != 0 && address[0] != 127 && address[0] < 224;
}

/* Returns the message type, or 0 for anything but an answer to DHCP. */
static int parse_answer(const struct dhcp *dhcp, const uint8_t *packet,
                        size_t length, struct dhcp_lease *lease)
{
    if (length < OPTIONS_OFFSET || packet[0] != 2 || packet[1] != 1 ||
        packet[2] != 6 || load32(packet + 4) != dhcp->transaction ||
        memcmp(packet + 28, dhcp->mac, 6) != 0 ||
        memcmp(packet + 236, cookie, 4) != 0)
        return 0;
    memset(lease, 0, sizeof(*lease));
    memcpy(lease->address, packet + 16, 4);
    int type = 0;
    size_t i = OPTIONS_OFFSET;
    while (i < length && packet[i] != OPTION_END) {
        if (packet[i] == OPTION_PAD) {
            i++;
            continue;
        }
        if (length - i < 2 || length - i - 2 < packet[i + 1])
            return 0;
        const uint8_t *value = packet + i + 2;
        size_t size = packet[i + 1];
        switch (packet[i]) {
        case OPTION_TYPE:
            type = size == 1 ? value[0] : 0;
            break;
        case OPTION_MASK:
            lease->prefix = size == 4 ? mask_prefix(load32(value)) : 0;
            break;
        case OPTION_ROUTER:
            if (size >= 4 && address_usable(value)) {
                memcpy(lease->gateway, value, 4);
                lease->has_gateway = 1;
            }
            break;
        case OPTION_DNS:
            for (size_t j = 0; j + 4 <= size; j += 4)
                if (lease->dns_count < DHCP_DNS_MAX && address_usable(value + j))
                    memcpy(lease->dns[lease->dns_count++], value + j, 4);
            break;
        case OPTION_LEASE:
            lease->seconds = size == 4 ? load32(value) : 0;
            break;
        case OPTION_SERVER:
            if (size == 4)
                memcpy(lease->server, value, 4);
            break;
        default:
            break;
        }
        i += 2 + size;
    }
    /* RFC 2131, section 4.1 and table 3: a packet without its end was cut, and
     * a refusal, which costs the address, names its server too. */
    if (i >= length || !address_usable(lease->server))
        return 0;
    if (type == NAK)
        return NAK;
    int complete = address_usable(lease->address) && lease->prefix > 0 &&
                   lease->seconds > 0;
    return (type == OFFER || type == ACK) && complete ? type : 0;
}

static void bind_lease(struct dhcp *dhcp, const struct dhcp_lease *lease,
                       int64_t now, struct dhcp_output *output)
{
    int held = dhcp->state != DHCP_REQUESTING;
    output->lost = held && memcmp(dhcp->lease.address, lease->address, 4) != 0;
    output->bound = 1;
    dhcp->lease = *lease;
    dhcp->state = DHCP_BOUND;
    dhcp->attempt = 0;
    dhcp->expires_at = dhcp->rebind_at = dhcp->deadline = INT64_MAX;
    if (lease->seconds != UINT32_MAX) {
        int64_t span = (int64_t)lease->seconds * 1000;
        dhcp->expires_at = now + span;
        dhcp->rebind_at = now + span / 8 * 7;
        dhcp->deadline = now + span / 2;
    }
}

void dhcp_receive(struct dhcp *dhcp, const uint8_t *packet, size_t length,
                  int64_t now, struct dhcp_output *output)
{
    struct dhcp_lease lease;
    memset(output, 0, sizeof(*output));
    if (dhcp->state == DHCP_BOUND)
        return;
    int type = parse_answer(dhcp, packet, length, &lease);
    if (dhcp->state == DHCP_SELECTING) {
        if (type != OFFER)
            return;
        dhcp->lease = lease;
        dhcp->state = DHCP_REQUESTING;
        dhcp->attempt = 1;
        dhcp->deadline = now + retry_delay(1);
        compose(dhcp, output);
    } else if (type == ACK) {
        bind_lease(dhcp, &lease, now, output);
    } else if (type == NAK) {
        output->lost = dhcp->state != DHCP_REQUESTING;
        select_again(dhcp, now, output);
    }
}

/* RFC 2131 section 4.4.5: half of what remains, but at least a minute. */
static int64_t renew_deadline(int64_t now, int64_t limit)
{
    int64_t half = (limit - now) / 2;
    int64_t next = now + (half > RENEW_RETRY_MS ? half : RENEW_RETRY_MS);
    return next < limit ? next : limit;
}

void dhcp_expire(struct dhcp *dhcp, int64_t now, struct dhcp_output *output)
{
    memset(output, 0, sizeof(*output));
    if (now < dhcp->deadline)
        return;
    switch (dhcp->state) {
    case DHCP_REQUESTING:
        if (dhcp->attempt >= REQUEST_ATTEMPTS) {
            select_again(dhcp, now, output);
            return;
        }
        /* fall through */
    case DHCP_SELECTING:
        dhcp->attempt++;
        dhcp->deadline = now + retry_delay(dhcp->attempt);
        compose(dhcp, output);
        return;
    case DHCP_BOUND:
        dhcp->transaction++;
        dhcp->state = DHCP_RENEWING;
        break;
    case DHCP_RENEWING:
    case DHCP_REBINDING:
        break;
    }
    if (now >= dhcp->expires_at) {
        output->lost = 1;
        select_again(dhcp, now, output);
        return;
    }
    if (now >= dhcp->rebind_at)
        dhcp->state = DHCP_REBINDING;
    dhcp->deadline = renew_deadline(now, dhcp->state == DHCP_REBINDING
                                             ? dhcp->expires_at
                                             : dhcp->rebind_at);
    compose(dhcp, output);
}

void dhcp_skip(struct dhcp *dhcp, int64_t milliseconds)
{
    if (dhcp->state < DHCP_BOUND || dhcp->expires_at == INT64_MAX ||
        milliseconds <= 0)
        return;
    /* A lease lasts at most 2^32 s, so a longer sleep changes nothing. */
    int64_t most = INT64_C(4294967296000);
    int64_t skip = milliseconds < most ? milliseconds : most;
    dhcp->deadline -= skip;
    dhcp->rebind_at -= skip;
    dhcp->expires_at -= skip;
}
