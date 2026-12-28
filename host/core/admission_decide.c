/* The part of core/admission.h that measures nothing: the decision, and what
 * the settings of a user mean. It is compiled on every system. */
#include "core/admission.h"

#include <errno.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const struct {
    unsigned reason;
    const char *code;
} reasons[] = {
    { ADMISSION_REFUSED_UNREAD, "measurementFailed" },
    { ADMISSION_REFUSED_PRESSURE, "memoryPressure" },
    { ADMISSION_REFUSED_MEMORY, "memory" },
    { ADMISSION_REFUSED_LOAD, "load" },
    { ADMISSION_REFUSED_BATTERY, "battery" },
};

#define COUNT(array) (sizeof(array) / sizeof((array)[0]))

const char *admission_reason_code(unsigned reason)
{
    for (size_t index = 0; index < COUNT(reasons); index++) {
        if (reasons[index].reason == reason)
            return reasons[index].code;
    }
    return NULL;
}

unsigned admission_needed_items(const struct admission_snapshot *snapshot,
                                const struct admission_limits *limits)
{
    unsigned needed = ADMISSION_ITEM_PRESSURE | ADMISSION_ITEM_TOTAL_MEMORY |
                      ADMISSION_ITEM_RUNNING_MEMORY;
    if (isfinite(limits->max_load_per_cpu))
        needed |= ADMISSION_ITEM_LOAD | ADMISSION_ITEM_CPUS;
    if (limits->min_battery_percent > 0) {
        needed |= ADMISSION_ITEM_POWER;
        if (!(snapshot->unread & ADMISSION_ITEM_POWER) &&
            snapshot->power == ADMISSION_POWER_BATTERY)
            needed |= ADMISSION_ITEM_BATTERY;
    }
    return needed;
}

unsigned admission_decide(const struct admission_snapshot *snapshot,
                          const struct admission_request *request,
                          const struct admission_limits *limits)
{
    unsigned unread = snapshot->unread, refused = 0;
    if (unread & admission_needed_items(snapshot, limits))
        refused |= ADMISSION_REFUSED_UNREAD;
    if (!(unread & ADMISSION_ITEM_PRESSURE) &&
        snapshot->pressure >= limits->refused_pressure)
        refused |= ADMISSION_REFUSED_PRESSURE;
    if (!(unread & (ADMISSION_ITEM_TOTAL_MEMORY |
                    ADMISSION_ITEM_RUNNING_MEMORY))) {
        uint64_t available =
            snapshot->total_memory_mib > limits->memory_reserve_mib ?
            snapshot->total_memory_mib - limits->memory_reserve_mib : 0;
        /* No sum: it could wrap to one that fits. */
        if (request->memory_mib > available ||
            snapshot->running_memory_mib > available - request->memory_mib)
            refused |= ADMISSION_REFUSED_MEMORY;
    }
    if (!(unread & (ADMISSION_ITEM_LOAD | ADMISSION_ITEM_CPUS)) &&
        snapshot->load_1m / snapshot->logical_cpus > limits->max_load_per_cpu)
        refused |= ADMISSION_REFUSED_LOAD;
    if (!(unread & (ADMISSION_ITEM_POWER | ADMISSION_ITEM_BATTERY)) &&
        snapshot->power == ADMISSION_POWER_BATTERY &&
        snapshot->battery_percent < (int)limits->min_battery_percent)
        refused |= ADMISSION_REFUSED_BATTERY;
    return refused;
}

/* The setting's text, or NULL when it keeps the default. */
static const char *given(const char *text)
{
    return text && text[0] ? text : NULL;
}

static int decimal(const char *text, uint64_t max, uint64_t *value)
{
    if (text[strspn(text, "0123456789")] != '\0')
        return -1;
    errno = 0;
    char *end = NULL;
    unsigned long long parsed = strtoull(text, &end, 10);
    if (errno || *end || parsed > max)
        return -1;
    *value = parsed;
    return 0;
}

/* A positive decimal fraction such as 1.5: digits with at most one point. */
static int positive_fraction(const char *text, double *value)
{
    const char *point = strchr(text, '.');
    if (text[strspn(text, "0123456789.")] != '\0' ||
        (point && strchr(point + 1, '.')) || strcmp(text, ".") == 0)
        return -1;
    char *end = NULL;
    double parsed = strtod(text, &end);
    if (*end || !isfinite(parsed) || parsed <= 0)
        return -1;
    *value = parsed;
    return 0;
}

static int refuse(char *reason, const char *text)
{
    snprintf(reason, ADMISSION_REASON_CAP, "%s", text);
    return -1;
}

int admission_limits_explain(const struct admission_settings *settings,
                             struct admission_limits *limits,
                             char reason[ADMISSION_REASON_CAP])
{
    reason[0] = '\0';
    *limits = (struct admission_limits){
        .memory_reserve_mib = 0,
        .refused_pressure = ADMISSION_PRESSURE_CRITICAL,
        .max_load_per_cpu = INFINITY,
        .min_battery_percent = 0,
    };
    const char *text;
    uint64_t value;
    if ((text = given(settings->memory_reserve_mib))) {
        if (decimal(text, UINT32_MAX, &value) != 0)
            return refuse(reason, "HAMN_ADMISSION_MEMORY_RESERVE_MIB must be a "
                          "decimal number of MiB from 0 to 4294967295");
        limits->memory_reserve_mib = value;
    }
    if ((text = given(settings->memory_pressure))) {
        if (strcmp(text, "warn") == 0)
            limits->refused_pressure = ADMISSION_PRESSURE_WARN;
        else if (strcmp(text, "critical") != 0)
            return refuse(reason, "HAMN_ADMISSION_MEMORY_PRESSURE must be warn "
                          "or critical");
    }
    if ((text = given(settings->max_load_per_cpu)) &&
        positive_fraction(text, &limits->max_load_per_cpu) != 0)
        return refuse(reason, "HAMN_ADMISSION_MAX_LOAD_PER_CPU must be a "
                      "positive decimal number such as 1.5");
    if ((text = given(settings->min_battery_percent))) {
        if (decimal(text, 100, &value) != 0)
            return refuse(reason, "HAMN_ADMISSION_MIN_BATTERY_PERCENT must be "
                          "a decimal number from 0 to 100");
        limits->min_battery_percent = (unsigned)value;
    }
    return 0;
}
