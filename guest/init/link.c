#include "init/link.h"

#include <errno.h>
#include <linux/if_link.h>
#include <linux/rtnetlink.h>
#include <linux/veth.h>
#include <net/if.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <unistd.h>

#include "init/netlink.h"

/* linux/if_arp.h conflicts with libc headers over its other contents. */
#define HARDWARE_ETHERNET 1

int link_up(const char *device)
{
    unsigned index = if_nametoindex(device);
    if (!index)
        return -1;
    struct netlink_batch batch = { 0 };
    struct ifinfomsg *info =
        netlink_begin(&batch, RTM_NEWLINK, 0, sizeof(*info), 1);
    info->ifi_index = (int)index;
    info->ifi_flags = info->ifi_change = IFF_UP;
    return netlink_transact(&batch, NETLINK_ROUTE);
}

int link_mac(const char *device, uint8_t mac[6])
{
    struct ifreq request = { 0 };
    strncpy(request.ifr_name, device, sizeof(request.ifr_name) - 1);
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0)
        return -1;
    int result = ioctl(fd, SIOCGIFHWADDR, &request);
    int error = errno;
    close(fd);
    errno = error;
    if (result != 0)
        return -1;
    if (request.ifr_hwaddr.sa_family != HARDWARE_ETHERNET) {
        errno = ENOTSUP;
        return -1;
    }
    memcpy(mac, request.ifr_hwaddr.sa_data, 6);
    return 0;
}

static int change_address(uint16_t message, uint16_t flags, const char *device,
                          const uint8_t address[4], unsigned prefix)
{
    unsigned index = if_nametoindex(device);
    if (!index)
        return -1;
    struct netlink_batch batch = { 0 };
    struct ifaddrmsg *info =
        netlink_begin(&batch, message, flags, sizeof(*info), 1);
    info->ifa_family = AF_INET;
    info->ifa_prefixlen = (uint8_t)prefix;
    info->ifa_index = index;
    /*
     * RFC 3927 addresses are only valid on their link. Marked so, the kernel
     * never takes one as the source of a packet on another device, such as a
     * DHCP request, which must have none.
     */
    if (address[0] == 169 && address[1] == 254)
        info->ifa_scope = RT_SCOPE_LINK;
    netlink_put(&batch, IFA_LOCAL, address, 4);
    netlink_put(&batch, IFA_ADDRESS, address, 4);
    if (message == RTM_NEWADDR && prefix < 31) {
        uint8_t broadcast[4];
        for (unsigned i = 0; i < 4; i++) {
            unsigned fixed = prefix > 8 * i ? prefix - 8 * i : 0;
            broadcast[i] = (uint8_t)(address[i] |
                                     (fixed >= 8 ? 0 : 0xff >> fixed));
        }
        netlink_put(&batch, IFA_BROADCAST, broadcast, 4);
    }
    return netlink_transact(&batch, NETLINK_ROUTE);
}

int link_add_address(const char *device, const uint8_t address[4],
                     unsigned prefix)
{
    return change_address(RTM_NEWADDR, NLM_F_CREATE | NLM_F_REPLACE, device,
                          address, prefix);
}

static int add_default_route(const char *device, const uint8_t gateway[4])
{
    struct netlink_batch batch = { 0 };
    struct rtmsg *route =
        netlink_begin(&batch, RTM_NEWROUTE, NLM_F_CREATE | NLM_F_REPLACE,
                      sizeof(*route), 1);
    route->rtm_family = AF_INET;
    route->rtm_table = RT_TABLE_MAIN;
    route->rtm_protocol = RTPROT_DHCP;
    route->rtm_scope = RT_SCOPE_UNIVERSE;
    route->rtm_type = RTN_UNICAST;
    netlink_put(&batch, RTA_GATEWAY, gateway, 4);
    netlink_put_u32(&batch, RTA_OIF, if_nametoindex(device));
    return netlink_transact(&batch, NETLINK_ROUTE);
}

/* The one of an earlier lease; there may be none. */
static int remove_default_route(const char *device)
{
    struct netlink_batch batch = { 0 };
    struct rtmsg *route =
        netlink_begin(&batch, RTM_DELROUTE, 0, sizeof(*route), 1);
    route->rtm_family = AF_INET;
    route->rtm_table = RT_TABLE_MAIN;
    route->rtm_protocol = RTPROT_DHCP;
    route->rtm_scope = RT_SCOPE_NOWHERE; /* any */
    netlink_put_u32(&batch, RTA_OIF, if_nametoindex(device));
    return netlink_transact(&batch, NETLINK_ROUTE) == 0 || errno == ESRCH
               ? 0 : -1;
}

int link_configure(const char *device, const struct dhcp_lease *lease)
{
    if (link_add_address(device, lease->address, lease->prefix) != 0)
        return -1;
    return lease->has_gateway ? add_default_route(device, lease->gateway)
                              : remove_default_route(device);
}

int link_forget(const char *device, const struct dhcp_lease *lease)
{
    return change_address(RTM_DELADDR, 0, device, lease->address,
                          lease->prefix);
}

int link_add_veth(const char *device, const char *peer, int namespace_fd)
{
    struct netlink_batch batch = { 0 };
    netlink_begin(&batch, RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL,
                  sizeof(struct ifinfomsg), 1);
    netlink_put_text(&batch, IFLA_IFNAME, device);
    size_t info = netlink_nest(&batch, IFLA_LINKINFO);
    netlink_put_text(&batch, IFLA_INFO_KIND, "veth");
    size_t data = netlink_nest(&batch, IFLA_INFO_DATA);
    size_t far_end = netlink_nest(&batch, VETH_INFO_PEER);
    struct ifinfomsg none = { 0 };
    /* The peer's header follows its attribute header directly. */
    if (!batch.overflow && sizeof(batch.data) - batch.length >= sizeof(none)) {
        memcpy(batch.data + batch.length, &none, sizeof(none));
        batch.length += sizeof(none);
    } else {
        batch.overflow = 1;
    }
    netlink_put_text(&batch, IFLA_IFNAME, peer);
    netlink_put_u32(&batch, IFLA_NET_NS_FD, (uint32_t)namespace_fd);
    netlink_nest_end(&batch, far_end);
    netlink_nest_end(&batch, data);
    netlink_nest_end(&batch, info);
    return netlink_transact(&batch, NETLINK_ROUTE);
}
