#include "init/netlink.h"

#include <errno.h>
#include <linux/netlink.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#define ANSWER_TIMEOUT_S 2

/* Zeroed, aligned space at the end of the batch, or NULL. */
static void *reserve(struct netlink_batch *batch, size_t length)
{
    size_t aligned = NLMSG_ALIGN(length);
    if (batch->overflow || aligned > sizeof(batch->data) - batch->length) {
        batch->overflow = 1;
        return NULL;
    }
    void *space = batch->data + batch->length;
    memset(space, 0, aligned);
    batch->length += aligned;
    if (batch->message < batch->length) {
        struct nlmsghdr header;
        memcpy(&header, batch->data + batch->message, sizeof(header));
        header.nlmsg_len = (uint32_t)(batch->length - batch->message);
        memcpy(batch->data + batch->message, &header, sizeof(header));
    }
    return space;
}

void *netlink_begin(struct netlink_batch *batch, uint16_t type, uint16_t flags,
                    size_t header, int ack)
{
    static union {
        max_align_t align;
        char bytes[256];
    } discarded;
    batch->message = batch->length;
    struct nlmsghdr *message = reserve(batch, NLMSG_HDRLEN);
    void *family = reserve(batch, header);
    if (!message || !family) {
        /* The caller fills its header without a check; the batch is refused. */
        return &discarded;
    }
    message->nlmsg_type = type;
    message->nlmsg_flags =
        (uint16_t)(NLM_F_REQUEST | flags | (ack ? NLM_F_ACK : 0));
    message->nlmsg_seq = ack ? ++batch->expected : 0;
    return family;
}

void netlink_put(struct netlink_batch *batch, uint16_t type, const void *value,
                 size_t length)
{
    struct nlattr *attribute = reserve(batch, NLA_HDRLEN + length);
    if (!attribute)
        return;
    attribute->nla_type = type;
    attribute->nla_len = (uint16_t)(NLA_HDRLEN + length);
    if (length)
        memcpy((char *)attribute + NLA_HDRLEN, value, length);
}

void netlink_put_u32(struct netlink_batch *batch, uint16_t type, uint32_t value)
{
    netlink_put(batch, type, &value, sizeof(value));
}

void netlink_put_text(struct netlink_batch *batch, uint16_t type,
                      const char *text)
{
    netlink_put(batch, type, text, strlen(text) + 1);
}

size_t netlink_nest(struct netlink_batch *batch, uint16_t type)
{
    size_t at = batch->length;
    netlink_put(batch, (uint16_t)(type | NLA_F_NESTED), NULL, 0);
    return at;
}

void netlink_nest_end(struct netlink_batch *batch, size_t nest)
{
    if (!batch->overflow)
        ((struct nlattr *)(void *)(batch->data + nest))->nla_len =
            (uint16_t)(batch->length - nest);
}

/* Reads acknowledgements until EXPECTED arrived. */
static int read_answers(int fd, unsigned expected)
{
    union {
        struct nlmsghdr header;
        char bytes[8192];
    } answer;
    while (expected > 0) {
        ssize_t n = recv(fd, answer.bytes, sizeof(answer.bytes), 0);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0) {
            errno = n == 0 ? EPIPE : errno;
            return -1;
        }
        for (size_t at = 0; at + NLMSG_HDRLEN <= (size_t)n;) {
            struct nlmsghdr *m = (struct nlmsghdr *)(void *)(answer.bytes + at);
            if (m->nlmsg_len < NLMSG_HDRLEN)
                break;
            at += NLMSG_ALIGN(m->nlmsg_len);
            if (m->nlmsg_type != NLMSG_ERROR)
                continue;
            const struct nlmsgerr *result = NLMSG_DATA(m);
            if (result->error) {
                errno = -result->error;
                return -1;
            }
            expected--;
        }
    }
    return 0;
}

int netlink_transact(const struct netlink_batch *batch, int protocol)
{
    if (batch->overflow) {
        errno = EMSGSIZE;
        return -1;
    }
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, protocol);
    if (fd < 0)
        return -1;
    struct timeval timeout = { .tv_sec = ANSWER_TIMEOUT_S };
    struct sockaddr_nl kernel = { .nl_family = AF_NETLINK };
    int result = -1;
    if (setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0 &&
        sendto(fd, batch->data, batch->length, 0, (struct sockaddr *)&kernel,
               sizeof(kernel)) == (ssize_t)batch->length)
        result = read_answers(fd, batch->expected);
    int error = errno;
    close(fd);
    errno = error;
    return result;
}
