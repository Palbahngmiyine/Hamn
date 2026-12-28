#include "helper/probe.h"

void probe_start(struct probe *probe, int64_t now)
{
    *probe = (struct probe){ .waiting = 1, .at = now,
                             .pause = PROBE_PAUSE_MIN_MS };
}

int probe_due(struct probe *probe, int64_t now)
{
    if (!probe->waiting || now < probe->at)
        return 0;
    probe->waiting = 0;
    return 1;
}

void probe_failed(struct probe *probe, int64_t now)
{
    probe->waiting = 1;
    probe->at = now + probe->pause;
    probe->pause = probe->pause * 2 < PROBE_PAUSE_MAX_MS ? probe->pause * 2
                                                         : PROBE_PAUSE_MAX_MS;
}

void probe_stop(struct probe *probe)
{
    probe->waiting = 0;
}

int probe_timeout(const struct probe *probe, int64_t now)
{
    if (!probe->waiting)
        return -1;
    return probe->at > now ? (int)(probe->at - now) : 0;
}
