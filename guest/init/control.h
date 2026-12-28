#ifndef HAMN_INIT_CONTROL_H
#define HAMN_INIT_CONTROL_H

/*
 * What init says on the control connection (design 7.2.1), and the count of the
 * connections to targets that init refused by itself. Portable POSIX; no loop
 * and no clock. The descriptor must be nonblocking and SIGPIPE ignored; it
 * stays the caller's.
 *
 * A stream takes a part of a line when it has no room for all of it. The rest
 * is kept and goes out before anything else, so the host never sees a line that
 * another one interrupts.
 */

#include <stddef.h>
#include <stdint.h>

#include "init/limits.h"
#include "init/message.h"

struct control_output {
    int fd;
    size_t length;                      /* of what waits; its events: POLLOUT */
    char rest[2 * INIT_GUEST_LINE_MAX];
};

/* Writes what waits, as far as it goes. Returns 0, also when some of it still
 * waits, or -1 when the connection is broken. */
int control_flush(struct control_output *output);
/* Says LINE after what waits. Returns 0, or -1 when the connection is broken or
 * the host has not read for so long that REST is full: no line may be lost. */
int control_say(struct control_output *output, const char *line, size_t length);

/* What the host was not told yet, for each target. */
struct refusals {
    struct {
        uint64_t count;
        enum refusal_reason last;
    } targets[INIT_TARGETS_MAX];
};

void refusals_add(struct refusals *refusals, size_t target,
                  enum refusal_reason reason);
int refusals_pending(const struct refusals *refusals);
/*
 * Says one "refused" line about TARGETS, the list of COUNT that the numbers in
 * REFUSALS stand for, and takes what it said out of REFUSALS; at most
 * INIT_REFUSED_MAX of a target, so some may stay. When earlier bytes still
 * wait, or the connection takes none now, all stays as it was: what comes
 * later is added to it. Never an error: a broken connection shows elsewhere.
 * With LAST, when nothing comes later, the line waits in OUTPUT instead of not
 * being said because the connection takes none now.
 */
void refusals_say(struct refusals *refusals, struct control_output *output,
                  const struct init_target *targets, size_t count, int last);

#endif
