#ifndef HAMN_HELPER_PROBE_H
#define HAMN_HELPER_PROBE_H

/*
 * When the inner helper tries to connect to the service while it is starting
 * (design 17.3): at once, then 20 ms after a failure, then after twice the
 * pause of before, at most 200 ms. Pure; the caller has the clock, in
 * milliseconds that never go back, and makes the connections, one at a time.
 *
 * It does not know the deadline: the host does, and calls it off.
 */

#include <stdint.h>

#define PROBE_PAUSE_MIN_MS 20
#define PROBE_PAUSE_MAX_MS 200

struct probe {
    int waiting;       /* an attempt is to be made at AT */
    int64_t at;
    int pause;         /* after the next failure */
};

void probe_start(struct probe *probe, int64_t now);
/* 1 once per attempt: make it now, and report a failure. */
int probe_due(struct probe *probe, int64_t now);
void probe_failed(struct probe *probe, int64_t now);
/* After a connection was made, or when the host calls it off. */
void probe_stop(struct probe *probe);
/* For poll(2): milliseconds until the next attempt, or -1 for none. */
int probe_timeout(const struct probe *probe, int64_t now);

#endif
