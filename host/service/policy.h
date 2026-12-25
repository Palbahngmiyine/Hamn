#ifndef HAMN_SERVICE_POLICY_H
#define HAMN_SERVICE_POLICY_H

#include <stddef.h>
#include <stdint.h>

/* The decisions about services that macOS, Linux and Windows share, for Rust.
 *
 * No global state, file, clock, log or environment; any thread, a handle by
 * one thread at a time. An input text has a length and needs no NUL. Results
 * are return values, never errno. A handle and a text come from C and go back
 * to C: *_free, all of which accept NULL. A `const char *` result is borrowed
 * until its handle is changed or freed. An out pointer is NULL after a
 * failure. reason holds HAMN_POLICY_REASON_CAP bytes: printable ASCII with a
 * NUL, "" on OK. */
typedef int32_t hamn_policy_status;
#define HAMN_POLICY_OK 0
#define HAMN_POLICY_INVALID 1      /* reason, if there is one, names the rule */
#define HAMN_POLICY_NO_MEMORY 2    /* says nothing about the input */
#define HAMN_POLICY_NOT_STORABLE 3 /* text too long or not UTF-8 */
#define HAMN_POLICY_DOCKER_VM 4    /* kind: Profile, which is no service */
#define HAMN_POLICY_REASON_CAP 2048
#define HAMN_POLICY_TEXT_CAP 65536 /* bytes of a definition, both forms */

/* Whose rules: the names of image.profile and the form of a stored path.
 * Every other value of host is INVALID. A definition keeps the one that it was
 * read with. */
#define HAMN_POLICY_POSIX 0
#define HAMN_POLICY_WINDOWS 1

struct hamn_policy_definition;
struct hamn_policy_names;
struct hamn_policy_set;
struct hamn_policy_machine;

/* ---- One definition ---- */

/* The two readers of service/definition.h: a file for vm apply, and the
 * config.yaml of service name. */
hamn_policy_status hamn_policy_parse(int32_t host, const char *text,
    size_t length, struct hamn_policy_definition **definition, char *reason);
hamn_policy_status hamn_policy_parse_stored(int32_t host, const char *name,
    size_t name_length, const char *text, size_t length,
    struct hamn_policy_definition **definition, char *reason);
void hamn_policy_definition_free(struct hamn_policy_definition *definition);
/* config.yaml: NUL-terminated, holds secrets. INVALID for a definition that
 * the reader would refuse, such as one without its stored settings. */
hamn_policy_status hamn_policy_definition_text(
    const struct hamn_policy_definition *definition, char **text,
    size_t *length, char *reason);
/* What may be shown, as JSON; build.args has its values: do not print them. */
hamn_policy_status hamn_policy_definition_json(
    const struct hamn_policy_definition *definition, char **text);
hamn_policy_status hamn_policy_changes_json(
    const struct hamn_policy_definition *before,
    const struct hamn_policy_definition *after, char **text);
/* Clears the bytes, then releases them. */
void hamn_policy_text_free(char *text);

/* The index of a key such as "image.build.context", 0 to 27; -1: unknown. */
int32_t hamn_policy_field(const char *key, size_t length);
/* Bit (1 << index) for each setting that differs. */
uint32_t hamn_policy_diff(const struct hamn_policy_definition *before,
                          const struct hamn_policy_definition *after);

const char *hamn_policy_name(const struct hamn_policy_definition *definition);
/* A number, or a boolean as 0 or 1. Returns 1 when it is set, which a boolean
 * always is: false when the file leaves it out. 0 with *value 0 for an absent
 * number or a field of another type. */
int32_t hamn_policy_number(const struct hamn_policy_definition *definition,
                           int32_t field, uint32_t *value);
/* A text, or a word ("http", "tcp"). NULL when absent or of another type. */
const char *hamn_policy_text(const struct hamn_policy_definition *definition,
                             int32_t field);
/* A list or a map; 0 for another type and for stored.secrets. */
size_t hamn_policy_count(const struct hamn_policy_definition *definition,
                         int32_t field);
/* Entry index of a list (*name NULL) or a map. 0 out of range. */
int32_t hamn_policy_item(const struct hamn_policy_definition *definition,
    int32_t field, size_t index, const char **name, const char **value);
/* The value of a name in secretEnv; NULL: none. The only way to a secret. */
const char *hamn_policy_secret(const struct hamn_policy_definition *definition,
                               const char *name, size_t length);
/* 1 with the loopback address that listen names; 0 without listen. */
int32_t hamn_policy_listen(const struct hamn_policy_definition *definition,
                           int32_t *is_ipv6, uint16_t *port);

/* image.build.context, image.build.dockerfile, stored.imageId or
 * stored.rootDisk. INVALID for another field, a NUL in text or a text that the
 * field's own rule refuses. definition_text checks the rest. */
hamn_policy_status hamn_policy_set_text(
    struct hamn_policy_definition *definition, int32_t field, const char *text,
    size_t length, char *reason);
hamn_policy_status hamn_policy_set_secret(
    struct hamn_policy_definition *definition, const char *name,
    size_t name_length, const char *value, size_t length, char *reason);

/* ---- Several services ---- */

size_t hamn_policy_names_count(const struct hamn_policy_names *names);
const char *hamn_policy_names_at(const struct hamn_policy_names *names,
                                 size_t index); /* NULL out of range */
void hamn_policy_names_free(struct hamn_policy_names *names);

struct hamn_policy_set *hamn_policy_set_new(void); /* NULL: no memory */
void hamn_policy_set_free(struct hamn_policy_set *set);
/* A set holds a name once: adding it again is INVALID. set_add takes
 * definition, also when it fails. */
hamn_policy_status hamn_policy_set_add(struct hamn_policy_set *set,
    struct hamn_policy_definition *definition);
/* A service that is there and cannot be read, and why, in any bytes. */
hamn_policy_status hamn_policy_set_add_unreadable(struct hamn_policy_set *set,
    const char *name, size_t name_length, const char *why, size_t why_length);
/* A deleted service whose folder is left. */
hamn_policy_status hamn_policy_set_add_deleted(struct hamn_policy_set *set,
    const char *name, size_t name_length);
/* Whether candidate may be registered beside the others: the rules and their
 * order are those of service_set_check. */
hamn_policy_status hamn_policy_set_check(const struct hamn_policy_set *set,
    const struct hamn_policy_definition *candidate, char *reason);
/* What name connects to, in the order of starting; and who connects to it. */
hamn_policy_status hamn_policy_set_targets(const struct hamn_policy_set *set,
    const char *name, size_t length, struct hamn_policy_names **names,
    char *reason);
hamn_policy_status hamn_policy_set_users(const struct hamn_policy_set *set,
    const char *name, size_t length, struct hamn_policy_names **names,
    char *reason);

/* {"schema","example"} of vm schema. */
hamn_policy_status hamn_policy_schema(int32_t host, char **text);

/* ---- Admission ---- */

#define HAMN_POLICY_PRESSURE_NORMAL 1
#define HAMN_POLICY_PRESSURE_WARN 2
#define HAMN_POLICY_PRESSURE_CRITICAL 4
#define HAMN_POLICY_POWER_AC 0
#define HAMN_POLICY_POWER_BATTERY 1
#define HAMN_POLICY_POWER_UPS 2
/* Bits of unread. */
#define HAMN_POLICY_ITEM_PRESSURE 1u
#define HAMN_POLICY_ITEM_TOTAL_MEMORY 2u
#define HAMN_POLICY_ITEM_RUNNING_MEMORY 4u
#define HAMN_POLICY_ITEM_LOAD 8u
#define HAMN_POLICY_ITEM_CPUS 16u
#define HAMN_POLICY_ITEM_POWER 32u
#define HAMN_POLICY_ITEM_BATTERY 64u
/* The host at one moment, as struct admission_snapshot of core/admission.h.
 * A value whose bit is in unread counts for nothing. */
struct hamn_policy_snapshot {
    uint64_t total_memory_mib;
    uint64_t running_memory_mib;
    double load_1m;
    uint32_t unread;
    uint32_t pressure;
    uint32_t logical_cpus; /* at least 1 */
    uint32_t power;
    int32_t battery_percent; /* 0 to 100; -1: none */
    uint32_t reserved;       /* 0 */
};
/* From hamn_policy_admission_limits; struct admission_limits. */
struct hamn_policy_limits {
    uint64_t memory_reserve_mib;
    double max_load_per_cpu; /* infinity: no limit */
    uint32_t refused_pressure;
    uint32_t min_battery_percent;
};
/* The texts of HAMN_ADMISSION_*; NULL or "": the default. Unlike other texts
 * they need a NUL at the end. */
struct hamn_policy_settings {
    const char *memory_reserve_mib;
    const char *memory_pressure;
    const char *max_load_per_cpu;
    const char *min_battery_percent;
};
/* INVALID: reason names the variable and the rule, and *limits is all 0. */
hamn_policy_status hamn_policy_admission_limits(
    const struct hamn_policy_settings *settings,
    struct hamn_policy_limits *limits, char *reason);
/* Whether a service of memory_mib may start: 0 admits, else every reason that
 * refuses, as bits. The rules are those of admission_decide. A value that no
 * host has (no CPU, a load below 0 or that is no number, a pressure or a power
 * source without a number here, a charge outside -1 to 100) counts as
 * unread. */
uint32_t hamn_policy_admission_decide(
    const struct hamn_policy_snapshot *snapshot, uint32_t memory_mib,
    const struct hamn_policy_limits *limits);
/* "memory" and so on for one bit; NULL for another value. Static. */
const char *hamn_policy_admission_code(uint32_t bit);

/* ---- The state machine: service/machine.h has its contract ---- */

struct hamn_policy_machine_limits {
    uint64_t lock_wait_ms, ready_ms, stop_ms, force_stop_ms, hold_ms;
};
struct hamn_policy_event {
    uint64_t idle_ms;
    int64_t failure_age_ms;
    uint32_t type;
    uint32_t failures;
};
#define HAMN_POLICY_ACTIONS_MAX 4
struct hamn_policy_output {
    uint64_t deadline_ms; /* UINT64_MAX: none */
    uint64_t retry_after_ms;
    uint32_t actions[HAMN_POLICY_ACTIONS_MAX];
    uint32_t action_count;
    uint32_t listen;
    uint32_t deadline_is_awake; /* 0: the clock that counts sleep */
    uint32_t result;
    uint32_t reason;
    uint32_t failures_changed;
    uint32_t failures;
    uint32_t state; /* after the event */
    uint32_t open_connections;
    uint32_t reserved;
};
/* limits NULL: the defaults of machine.h. NULL without memory. */
struct hamn_policy_machine *hamn_policy_machine_new(
    const struct hamn_policy_machine_limits *limits);
void hamn_policy_machine_free(struct hamn_policy_machine *machine);
/* INVALID for a type that is no event; *output is then all 0. */
hamn_policy_status hamn_policy_machine_step(
    struct hamn_policy_machine *machine, const struct hamn_policy_event *event,
    uint64_t elapsed_ms, uint64_t awake_ms, struct hamn_policy_output *output);
/* The name of value index of a kind ("event", "action", "listen", "result",
 * "reason", "state"; with a NUL at the end), such as "GUEST_READY"; NULL past
 * the last one and for another kind. Rust's
 * test compares its enums with these, so no order can drift. Static. */
const char *hamn_policy_machine_name(const char *kind, uint32_t index);

/* Size, then the offset of each member, of struct number which (0 snapshot, 1
 * limits, 2 settings, 3 machine limits, 4 event, 5 output); returns how many
 * values it wrote, at most cap, and 0 for another number. For the layout
 * test. */
size_t hamn_policy_layout(uint32_t which, size_t *values, size_t cap);

#endif
