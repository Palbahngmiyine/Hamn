#include "init/filter.h"

#include <arpa/inet.h>
#include <linux/netfilter.h>
#include <linux/netfilter/nf_conntrack_common.h>
#include <linux/netfilter/nf_tables.h>
#include <linux/netfilter/nfnetlink.h>
#include <linux/netfilter_ipv4.h>
#include <linux/netlink.h>
#include <net/if.h>
#include <netinet/in.h>
#include <string.h>

#include "init/mesh.h"
#include "init/netlink.h"

#define TABLE "hamn"
#define CT_STATE_BIT(state) (UINT32_C(1) << ((state) % IP_CT_IS_REPLY + 1))

static void begin(struct netlink_batch *batch, uint16_t message, uint16_t flags)
{
    struct nfgenmsg *header =
        netlink_begin(batch, (uint16_t)(NFNL_SUBSYS_NFTABLES << 8 | message),
                      flags, sizeof(*header), 1);
    header->nfgen_family = NFPROTO_INET;
}

/* Marks the start and end of the transaction; the kernel answers neither. */
static void boundary(struct netlink_batch *batch, uint16_t type)
{
    struct nfgenmsg *header =
        netlink_begin(batch, type, 0, sizeof(*header), 0);
    header->res_id = htons(NFNL_SUBSYS_NFTABLES);
}

static void put_be32(struct netlink_batch *batch, uint16_t type, uint32_t value)
{
    netlink_put_u32(batch, type, htonl(value));
}

struct expression {
    size_t element;
    size_t data;
};

static struct expression open_expression(struct netlink_batch *batch,
                                         const char *name)
{
    struct expression e;
    e.element = netlink_nest(batch, NFTA_LIST_ELEM);
    netlink_put_text(batch, NFTA_EXPR_NAME, name);
    e.data = netlink_nest(batch, NFTA_EXPR_DATA);
    return e;
}

static void close_expression(struct netlink_batch *batch, struct expression e)
{
    netlink_nest_end(batch, e.data);
    netlink_nest_end(batch, e.element);
}

static void put_data(struct netlink_batch *batch, uint16_t type,
                     const void *value, size_t length)
{
    size_t nest = netlink_nest(batch, type);
    netlink_put(batch, NFTA_DATA_VALUE, value, length);
    netlink_nest_end(batch, nest);
}

/* The rule goes on only when register 1 compares as OPERATION with VALUE. */
static void compare(struct netlink_batch *batch, uint32_t operation,
                    const void *value, size_t length)
{
    struct expression e = open_expression(batch, "cmp");
    put_be32(batch, NFTA_CMP_SREG, NFT_REG_1);
    put_be32(batch, NFTA_CMP_OP, operation);
    put_data(batch, NFTA_CMP_DATA, value, length);
    close_expression(batch, e);
}

static void match_meta(struct netlink_batch *batch, uint32_t key,
                       const void *value, size_t length)
{
    struct expression e = open_expression(batch, "meta");
    put_be32(batch, NFTA_META_KEY, key);
    put_be32(batch, NFTA_META_DREG, NFT_REG_1);
    close_expression(batch, e);
    compare(batch, NFT_CMP_EQ, value, length);
}

/* DIRECTION is NFT_META_IIFNAME or NFT_META_OIFNAME. */
static void match_device(struct netlink_batch *batch, uint32_t direction,
                         const char *device)
{
    char name[IFNAMSIZ] = "";
    strncpy(name, device, sizeof(name) - 1);
    match_meta(batch, direction, name, sizeof(name));
}

static void match_protocol(struct netlink_batch *batch, uint8_t family,
                           uint8_t protocol)
{
    match_meta(batch, NFT_META_NFPROTO, &family, sizeof(family));
    match_meta(batch, NFT_META_L4PROTO, &protocol, sizeof(protocol));
}

static void load_payload(struct netlink_batch *batch, uint32_t base,
                         uint32_t offset, uint32_t length)
{
    struct expression e = open_expression(batch, "payload");
    put_be32(batch, NFTA_PAYLOAD_DREG, NFT_REG_1);
    put_be32(batch, NFTA_PAYLOAD_BASE, base);
    put_be32(batch, NFTA_PAYLOAD_OFFSET, offset);
    put_be32(batch, NFTA_PAYLOAD_LEN, length);
    close_expression(batch, e);
}

static void match_known_connection(struct netlink_batch *batch)
{
    const uint32_t mask =
        CT_STATE_BIT(IP_CT_ESTABLISHED) | CT_STATE_BIT(IP_CT_RELATED);
    const uint32_t none = 0;
    struct expression e = open_expression(batch, "ct");
    put_be32(batch, NFTA_CT_KEY, NFT_CT_STATE);
    put_be32(batch, NFTA_CT_DREG, NFT_REG_1);
    close_expression(batch, e);
    e = open_expression(batch, "bitwise");
    put_be32(batch, NFTA_BITWISE_SREG, NFT_REG_1);
    put_be32(batch, NFTA_BITWISE_DREG, NFT_REG_1);
    put_be32(batch, NFTA_BITWISE_LEN, sizeof(mask));
    put_data(batch, NFTA_BITWISE_MASK, &mask, sizeof(mask));
    put_data(batch, NFTA_BITWISE_XOR, &none, sizeof(none));
    close_expression(batch, e);
    compare(batch, NFT_CMP_NEQ, &none, sizeof(none));
}

static size_t open_rule(struct netlink_batch *batch, const char *chain)
{
    begin(batch, NFT_MSG_NEWRULE, NLM_F_CREATE | NLM_F_APPEND);
    netlink_put_text(batch, NFTA_RULE_TABLE, TABLE);
    netlink_put_text(batch, NFTA_RULE_CHAIN, chain);
    return netlink_nest(batch, NFTA_RULE_EXPRESSIONS);
}

static void accept_rule(struct netlink_batch *batch, size_t rule)
{
    struct expression e = open_expression(batch, "immediate");
    put_be32(batch, NFTA_IMMEDIATE_DREG, NFT_REG_VERDICT);
    size_t data = netlink_nest(batch, NFTA_IMMEDIATE_DATA);
    size_t verdict = netlink_nest(batch, NFTA_DATA_VERDICT);
    put_be32(batch, NFTA_VERDICT_CODE, NF_ACCEPT);
    netlink_nest_end(batch, verdict);
    netlink_nest_end(batch, data);
    close_expression(batch, e);
    netlink_nest_end(batch, rule);
}

/* Packets of DEVICE are not tracked. */
static void untracked_rule(struct netlink_batch *batch, const char *chain,
                           uint32_t direction, const char *device)
{
    size_t rule = open_rule(batch, chain);
    match_device(batch, direction, device);
    close_expression(batch, open_expression(batch, "notrack"));
    netlink_nest_end(batch, rule);
}

static void add_chain(struct netlink_batch *batch, const char *name,
                      uint32_t hook_number, int32_t priority, uint32_t policy)
{
    begin(batch, NFT_MSG_NEWCHAIN, NLM_F_CREATE | NLM_F_EXCL);
    netlink_put_text(batch, NFTA_CHAIN_TABLE, TABLE);
    netlink_put_text(batch, NFTA_CHAIN_NAME, name);
    size_t hook = netlink_nest(batch, NFTA_CHAIN_HOOK);
    put_be32(batch, NFTA_HOOK_HOOKNUM, hook_number);
    put_be32(batch, NFTA_HOOK_PRIORITY, (uint32_t)priority);
    netlink_nest_end(batch, hook);
    put_be32(batch, NFTA_CHAIN_POLICY, policy);
    netlink_put_text(batch, NFTA_CHAIN_TYPE, "filter");
}

int filter_install(const char *device)
{
    struct netlink_batch batch = { 0 };
    boundary(&batch, NFNL_MSG_BATCH_BEGIN);
    begin(&batch, NFT_MSG_NEWTABLE, NLM_F_CREATE | NLM_F_EXCL);
    netlink_put_text(&batch, NFTA_TABLE_NAME, TABLE);

    /* A packet keeps the mark over loopback, but not over the cable. */
    add_chain(&batch, "output", NF_INET_LOCAL_OUT, NF_IP_PRI_RAW, NF_ACCEPT);
    untracked_rule(&batch, "output", NFT_META_OIFNAME, "lo");
    untracked_rule(&batch, "output", NFT_META_OIFNAME, MESH_DEVICE);
    add_chain(&batch, "prerouting", NF_INET_PRE_ROUTING, NF_IP_PRI_RAW,
              NF_ACCEPT);
    untracked_rule(&batch, "prerouting", NFT_META_IIFNAME, MESH_DEVICE);

    add_chain(&batch, "input", NF_INET_LOCAL_IN, NF_IP_PRI_FILTER, NF_DROP);
    size_t rule = open_rule(&batch, "input");
    match_device(&batch, NFT_META_IIFNAME, "lo");
    accept_rule(&batch, rule);

    rule = open_rule(&batch, "input");
    match_device(&batch, NFT_META_IIFNAME, MESH_DEVICE);
    accept_rule(&batch, rule);

    rule = open_rule(&batch, "input");
    match_known_connection(&batch);
    accept_rule(&batch, rule);

    const uint8_t dhcp_ports[4] = { 0, 67, 0, 68 }; /* source, destination */
    rule = open_rule(&batch, "input");
    match_device(&batch, NFT_META_IIFNAME, device);
    match_protocol(&batch, NFPROTO_IPV4, IPPROTO_UDP);
    load_payload(&batch, NFT_PAYLOAD_TRANSPORT_HEADER, 0, sizeof(dhcp_ports));
    compare(&batch, NFT_CMP_EQ, dhcp_ports, sizeof(dhcp_ports));
    accept_rule(&batch, rule);

    /* A router lowers the hop limit, so 255 proves the sender is on the link. */
    const uint8_t hop_limit = 255, first = 134, last = 136;
    rule = open_rule(&batch, "input");
    match_device(&batch, NFT_META_IIFNAME, device);
    match_protocol(&batch, NFPROTO_IPV6, IPPROTO_ICMPV6);
    load_payload(&batch, NFT_PAYLOAD_NETWORK_HEADER, 7, sizeof(hop_limit));
    compare(&batch, NFT_CMP_EQ, &hop_limit, sizeof(hop_limit));
    load_payload(&batch, NFT_PAYLOAD_TRANSPORT_HEADER, 0, sizeof(first));
    compare(&batch, NFT_CMP_GTE, &first, sizeof(first));
    compare(&batch, NFT_CMP_LTE, &last, sizeof(last));
    accept_rule(&batch, rule);

    boundary(&batch, NFNL_MSG_BATCH_END);
    return netlink_transact(&batch, NETLINK_NETFILTER);
}
