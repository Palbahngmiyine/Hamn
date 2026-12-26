#include "init/control.h"

#include <errno.h>
#include <string.h>
#include <unistd.h>

/* One write. Returns the bytes taken, 0 for no room now, or -1. */
static ssize_t write_now(int fd, const char *bytes, size_t length)
{
    ssize_t n;
    do
        n = write(fd, bytes, length);
    while (n < 0 && errno == EINTR);
    return n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) ? 0 : n;
}

int control_flush(struct control_output *output)
{
    while (output->length > 0) {
        ssize_t n = write_now(output->fd, output->rest, output->length);
        if (n <= 0)
            return (int)n;
        output->length -= (size_t)n;
        memmove(output->rest, output->rest + n, output->length);
    }
    return 0;
}

static int keep(struct control_output *output, const char *bytes, size_t length)
{
    if (length > sizeof(output->rest) - output->length)
        return -1;
    memcpy(output->rest + output->length, bytes, length);
    output->length += length;
    return 0;
}

int control_say(struct control_output *output, const char *line, size_t length)
{
    return keep(output, line, length) == 0 ? control_flush(output) : -1;
}

void refusals_add(struct refusals *refusals, size_t target,
                  enum refusal_reason reason)
{
    refusals->targets[target].count++;
    refusals->targets[target].last = reason;
}

int refusals_pending(const struct refusals *refusals)
{
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        if (refusals->targets[i].count > 0)
            return 1;
    return 0;
}

void refusals_say(struct refusals *refusals, struct control_output *output,
                  const struct init_target *targets, size_t count, int last)
{
    struct refusal said[INIT_TARGETS_MAX];
    char line[INIT_GUEST_LINE_MAX + 2];
    size_t entries = 0;
    if (control_flush(output) != 0 || output->length > 0)
        return;
    for (size_t i = 0; i < count; i++) {
        uint64_t number = refusals->targets[i].count;
        if (number > 0)
            said[entries++] = (struct refusal){
                .name = targets[i].name,
                .count = number < INIT_REFUSED_MAX ? (unsigned)number
                                                   : INIT_REFUSED_MAX,
                .reason = refusals->targets[i].last,
            };
    }
    int length = entries ? message_refused(line, sizeof(line), said, entries)
                         : -1;
    if (length < 0)
        return;
    ssize_t n = write_now(output->fd, line, (size_t)length);
    if (n < 0 || (n == 0 && !last))
        return;
    /* Nothing waited, so the rest of one line fits. */
    (void)keep(output, line + n, (size_t)(length - n));
    for (size_t i = 0; i < count; i++) {
        uint64_t *number = &refusals->targets[i].count;
        *number -= *number < INIT_REFUSED_MAX ? *number : INIT_REFUSED_MAX;
    }
}
