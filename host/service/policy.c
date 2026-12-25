#include "service/policy.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "core/admission.h"
#include "service/definition.h"
#include "service/definition_internal.h"
#include "service/machine.h"
#include "service/schema.h"

#define COUNT(array) (sizeof(array) / sizeof((array)[0]))

_Static_assert(HAMN_POLICY_REASON_CAP == SERVICE_REASON_CAP,
               "a reason is written into the caller's buffer");
_Static_assert(HAMN_POLICY_TEXT_CAP == PROFILE_DEFINITION_CAP,
               "Rust reads at most this much of a file");
_Static_assert(HAMN_POLICY_REASON_CAP >= ADMISSION_REASON_CAP,
               "and that of a refused setting as well");
_Static_assert(HAMN_POLICY_ACTIONS_MAX == SERVICE_ACTIONS_MAX,
               "an output holds every action");

#define SAME(number, value) \
    _Static_assert((unsigned)(number) == (unsigned)(value), #number)
SAME(HAMN_POLICY_PRESSURE_NORMAL, ADMISSION_PRESSURE_NORMAL);
SAME(HAMN_POLICY_PRESSURE_WARN, ADMISSION_PRESSURE_WARN);
SAME(HAMN_POLICY_PRESSURE_CRITICAL, ADMISSION_PRESSURE_CRITICAL);
SAME(HAMN_POLICY_POWER_AC, ADMISSION_POWER_AC);
SAME(HAMN_POLICY_POWER_BATTERY, ADMISSION_POWER_BATTERY);
SAME(HAMN_POLICY_POWER_UPS, ADMISSION_POWER_UPS);
SAME(HAMN_POLICY_ITEM_PRESSURE, ADMISSION_ITEM_PRESSURE);
SAME(HAMN_POLICY_ITEM_TOTAL_MEMORY, ADMISSION_ITEM_TOTAL_MEMORY);
SAME(HAMN_POLICY_ITEM_RUNNING_MEMORY, ADMISSION_ITEM_RUNNING_MEMORY);
SAME(HAMN_POLICY_ITEM_LOAD, ADMISSION_ITEM_LOAD);
SAME(HAMN_POLICY_ITEM_CPUS, ADMISSION_ITEM_CPUS);
SAME(HAMN_POLICY_ITEM_POWER, ADMISSION_ITEM_POWER);
SAME(HAMN_POLICY_ITEM_BATTERY, ADMISSION_ITEM_BATTERY);
SAME(HAMN_POLICY_POSIX, SERVICE_RULES_POSIX);
SAME(HAMN_POLICY_WINDOWS, SERVICE_RULES_WINDOWS);

struct hamn_policy_definition {
    enum service_rules rules;
    struct service_definition value;
};

struct hamn_policy_names {
    struct service_list list;
};

struct hamn_policy_set {
    struct service_set value;
};

struct hamn_policy_machine {
    struct service_machine value;
};

/* ---- Results and texts ---- */

/* What errno of a failed function of service/definition.h means. */
static hamn_policy_status status_of(int error)
{
    if (error == ENOMEM)
        return HAMN_POLICY_NO_MEMORY;
    if (error == EILSEQ || error == EOVERFLOW)
        return HAMN_POLICY_NOT_STORABLE;
    if (error == ENOTSUP)
        return HAMN_POLICY_DOCKER_VM;
    return HAMN_POLICY_INVALID;
}

static hamn_policy_status refuse(char *reason, const char *text)
{
    snprintf(reason, HAMN_POLICY_REASON_CAP, "%s", text);
    return HAMN_POLICY_INVALID;
}

static hamn_policy_status no_memory(char *reason)
{
    snprintf(reason, HAMN_POLICY_REASON_CAP, "%s", strerror(ENOMEM));
    return HAMN_POLICY_NO_MEMORY;
}

static int host_known(int32_t host)
{
    return host == HAMN_POLICY_POSIX || host == HAMN_POLICY_WINDOWS;
}

/* length bytes of text with a NUL behind them, or NULL without memory. */
static char *text_copy(const char *text, size_t length)
{
    char *copy = length < SIZE_MAX ? malloc(length + 1) : NULL;
    if (!copy)
        return NULL;
    if (length > 0)
        memcpy(copy, text, length);
    copy[length] = '\0';
    return copy;
}

static int has_nul(const char *text, size_t length)
{
    return length > 0 && memchr(text, '\0', length) != NULL;
}

/* The profile name of length bytes at text in name, or -1 for one that is not
 * valid. */
static int name_copy(char name[PROFILE_NAME_CAP], const char *text,
                     size_t length)
{
    if (length == 0 || length >= PROFILE_NAME_CAP || has_nul(text, length))
        return -1;
    memcpy(name, text, length);
    name[length] = '\0';
    return profile_name_valid(name) ? 0 : -1;
}

void hamn_policy_text_free(char *text)
{
    if (!text)
        return;
    /* A compiler may leave out writes to memory that is released next. */
    for (volatile char *cursor = text; *cursor; cursor++)
        *cursor = '\0';
    free(text);
}

/* The text of value, which is released, in *text. */
static hamn_policy_status json_text(cJSON *value, char **text)
{
    *text = value ? cJSON_PrintUnformatted(value) : NULL;
    cJSON_Delete(value);
    return *text ? HAMN_POLICY_OK : HAMN_POLICY_NO_MEMORY;
}

/* ---- One definition ---- */

hamn_policy_status hamn_policy_parse(int32_t host, const char *text,
    size_t length, struct hamn_policy_definition **definition, char *reason)
{
    *definition = NULL;
    if (!host_known(host))
        return refuse(reason, "unknown rules");
    struct hamn_policy_definition *parsed = malloc(sizeof(*parsed));
    if (!parsed)
        return no_memory(reason);
    parsed->rules = (enum service_rules)host;
    if (service_definition_parse_for(parsed->rules, text, length,
                                     &parsed->value, reason) != 0) {
        hamn_policy_status status = status_of(errno);
        free(parsed);
        return status;
    }
    *definition = parsed;
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_parse_stored(int32_t host, const char *name,
    size_t name_length, const char *text, size_t length,
    struct hamn_policy_definition **definition, char *reason)
{
    char service[PROFILE_NAME_CAP];
    *definition = NULL;
    if (!host_known(host))
        return refuse(reason, "unknown rules");
    if (name_copy(service, name, name_length) != 0)
        return refuse(reason, "invalid profile name");
    struct hamn_policy_definition *parsed = malloc(sizeof(*parsed));
    if (!parsed)
        return no_memory(reason);
    parsed->rules = (enum service_rules)host;
    if (service_definition_parse_stored_for(parsed->rules, service, text,
                                            length, &parsed->value,
                                            reason) != 0) {
        hamn_policy_status status = status_of(errno);
        free(parsed);
        return status;
    }
    *definition = parsed;
    return HAMN_POLICY_OK;
}

void hamn_policy_definition_free(struct hamn_policy_definition *definition)
{
    if (!definition)
        return;
    service_definition_free(&definition->value);
    free(definition);
}

hamn_policy_status hamn_policy_definition_text(
    const struct hamn_policy_definition *definition, char **text,
    size_t *length, char *reason)
{
    if (service_definition_text_for(definition->rules, &definition->value, text,
                                    length, reason) != 0)
        return status_of(errno);
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_definition_json(
    const struct hamn_policy_definition *definition, char **text)
{
    return json_text(service_definition_json(&definition->value), text);
}

hamn_policy_status hamn_policy_changes_json(
    const struct hamn_policy_definition *before,
    const struct hamn_policy_definition *after, char **text)
{
    return json_text(service_definition_changes(&before->value, &after->value),
                     text);
}

int32_t hamn_policy_field(const char *key, size_t length)
{
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        if (strlen(service_fields[index].key) == length &&
            memcmp(service_fields[index].key, key, length) == 0)
            return (int32_t)index;
    }
    return -1;
}

uint32_t hamn_policy_diff(const struct hamn_policy_definition *before,
                          const struct hamn_policy_definition *after)
{
    return service_definition_diff(&before->value, &after->value);
}

const char *hamn_policy_name(const struct hamn_policy_definition *definition)
{
    return definition->value.name;
}

/* The entry of service_fields for an index that Rust gives, or NULL. */
static const struct service_field *field_at(int32_t field)
{
    return field >= 0 && field < SERVICE_FIELDS ? &service_fields[field] : NULL;
}

static const void *value_at(const struct hamn_policy_definition *definition,
                            const struct service_field *field)
{
    return (const char *)&definition->value + field->offset;
}

static int is_field(const struct service_field *field, size_t offset)
{
    return field->type != SERVICE_FIELD_OBJECT && field->offset == offset;
}

int32_t hamn_policy_number(const struct hamn_policy_definition *definition,
                           int32_t field, uint32_t *value)
{
    const struct service_field *entry = field_at(field);
    *value = 0;
    if (entry && entry->type == SERVICE_FIELD_BOOLEAN) {
        *value = *(const int *)value_at(definition, entry) != 0;
        return 1;
    }
    if (entry && entry->type == SERVICE_FIELD_NUMBER)
        *value = *(const unsigned *)value_at(definition, entry);
    return *value != 0;
}

const char *hamn_policy_text(const struct hamn_policy_definition *definition,
                             int32_t field)
{
    const struct service_field *entry = field_at(field);
    if (entry && entry->type == SERVICE_FIELD_TEXT)
        return *(char *const *)value_at(definition, entry);
    if (entry && entry->type == SERVICE_FIELD_WORD) {
        enum service_protocol word =
            *(const enum service_protocol *)value_at(definition, entry);
        return word == SERVICE_PROTOCOL_NONE ? NULL : entry->words[word - 1];
    }
    return NULL;
}

/* The list, or the map that is no map of secrets, that field names. At most
 * one of them is set. */
static void entries_at(const struct hamn_policy_definition *definition,
                       int32_t field, const struct service_list **list,
                       const struct service_map **map)
{
    const struct service_field *entry = field_at(field);
    *list = NULL;
    *map = NULL;
    if (entry && entry->type == SERVICE_FIELD_LIST)
        *list = value_at(definition, entry);
    if (entry && entry->type == SERVICE_FIELD_MAP &&
        !is_field(entry, offsetof(struct service_definition, secrets)))
        *map = value_at(definition, entry);
}

size_t hamn_policy_count(const struct hamn_policy_definition *definition,
                         int32_t field)
{
    const struct service_list *list;
    const struct service_map *map;
    entries_at(definition, field, &list, &map);
    return list ? list->count : map ? map->count : 0;
}

int32_t hamn_policy_item(const struct hamn_policy_definition *definition,
    int32_t field, size_t index, const char **name, const char **value)
{
    const struct service_list *list;
    const struct service_map *map;
    entries_at(definition, field, &list, &map);
    *name = NULL;
    *value = NULL;
    if (list && index < list->count) {
        *value = list->items[index];
        return 1;
    }
    if (map && index < map->count) {
        *name = map->items[index].name;
        *value = map->items[index].value;
        return 1;
    }
    return 0;
}

const char *hamn_policy_secret(const struct hamn_policy_definition *definition,
                               const char *name, size_t length)
{
    const struct service_map *secrets = &definition->value.secrets;
    for (size_t index = 0; index < secrets->count; index++) {
        const struct service_pair *pair = &secrets->items[index];
        if (strlen(pair->name) == length &&
            memcmp(pair->name, name, length) == 0)
            return pair->value;
    }
    return NULL;
}

int32_t hamn_policy_listen(const struct hamn_policy_definition *definition,
                           int32_t *is_ipv6, uint16_t *port)
{
    char host[16];
    int ipv6 = 0;
    *is_ipv6 = 0;
    *port = 0;
    if (!definition->value.listen ||
        service_address_split(definition->value.listen, host, port,
                              &ipv6) != 0)
        return 0;
    *is_ipv6 = ipv6;
    return 1;
}

hamn_policy_status hamn_policy_set_text(
    struct hamn_policy_definition *definition, int32_t field, const char *text,
    size_t length, char *reason)
{
    const struct service_field *entry = field_at(field);
    reason[0] = '\0';
    if (!entry ||
        !(is_field(entry, offsetof(struct service_definition, build_context)) ||
          is_field(entry, offsetof(struct service_definition,
                                   build_dockerfile)) ||
          is_field(entry, offsetof(struct service_definition, image_id)) ||
          is_field(entry, offsetof(struct service_definition, root_disk))))
        return refuse(reason, "this setting cannot be set");
    int valid = length >= entry->min && length <= entry->max &&
        !has_nul(text, length);
    char *copy = valid ? text_copy(text, length) : NULL;
    if (valid && !copy)
        return no_memory(reason);
    if (!valid || !service_field_matches(definition->rules,
                                         (size_t)field, copy)) {
        free(copy);
        snprintf(reason, HAMN_POLICY_REASON_CAP, "%s is not a valid value",
                 entry->key);
        return HAMN_POLICY_INVALID;
    }
    char **member = (char **)((char *)&definition->value + entry->offset);
    free(*member);
    *member = copy;
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_set_secret(
    struct hamn_policy_definition *definition, const char *name,
    size_t name_length, const char *value, size_t length, char *reason)
{
    size_t field = 0;
    reason[0] = '\0';
    while (!is_field(&service_fields[field],
                     offsetof(struct service_definition, secrets)))
        field++;
    if (name_length == 0 || name_length > SERVICE_MAP_NAME_MAX ||
        has_nul(name, name_length))
        return refuse(reason, "a secret has a name that is not a valid one");
    if (length > service_fields[field].item_max || has_nul(value, length)) {
        snprintf(reason, HAMN_POLICY_REASON_CAP, "a secret must be text of at "
                 "most %u bytes", service_fields[field].item_max);
        return HAMN_POLICY_INVALID;
    }
    char *name_text = text_copy(name, name_length);
    char *value_text = text_copy(value, length);
    int valid = name_text &&
        service_field_matches(definition->rules, field, name_text);
    int stored = valid && value_text &&
        service_map_set(&definition->value.secrets, name_text,
                        value_text) == 0;
    int refused = name_text && !valid;
    free(name_text);
    hamn_policy_text_free(value_text);
    if (refused)
        return refuse(reason, "a secret has a name that is not a valid one");
    return stored ? HAMN_POLICY_OK : no_memory(reason);
}

/* ---- Several services ---- */

size_t hamn_policy_names_count(const struct hamn_policy_names *names)
{
    return names->list.count;
}

const char *hamn_policy_names_at(const struct hamn_policy_names *names,
                                 size_t index)
{
    return index < names->list.count ? names->list.items[index] : NULL;
}

void hamn_policy_names_free(struct hamn_policy_names *names)
{
    if (!names)
        return;
    service_list_free(&names->list);
    free(names);
}

struct hamn_policy_set *hamn_policy_set_new(void)
{
    return calloc(1, sizeof(struct hamn_policy_set));
}

void hamn_policy_set_free(struct hamn_policy_set *set)
{
    if (!set)
        return;
    service_set_free(&set->value);
    free(set);
}

/* An empty entry for name at the end of the set, or NULL with *status. It
 * counts already: the caller only fills it. */
static struct service_entry *set_append(struct hamn_policy_set *set,
                                        const char *name,
                                        hamn_policy_status *status)
{
    struct service_set *value = &set->value;
    for (size_t index = 0; index < value->count; index++) {
        if (strcmp(value->entries[index].name, name) == 0) {
            *status = HAMN_POLICY_INVALID;
            return NULL;
        }
    }
    struct service_entry *entries =
        realloc(value->entries, (value->count + 1) * sizeof(*entries));
    if (!entries) {
        *status = HAMN_POLICY_NO_MEMORY;
        return NULL;
    }
    value->entries = entries;
    struct service_entry *entry = &entries[value->count++];
    memset(entry, 0, sizeof(*entry));
    snprintf(entry->name, sizeof(entry->name), "%s", name);
    *status = HAMN_POLICY_OK;
    return entry;
}

hamn_policy_status hamn_policy_set_add(struct hamn_policy_set *set,
    struct hamn_policy_definition *definition)
{
    hamn_policy_status status;
    struct service_entry *entry =
        set_append(set, definition->value.name, &status);
    if (!entry) {
        hamn_policy_definition_free(definition);
        return status;
    }
    entry->state = SERVICE_ENTRY_SERVICE;
    entry->definition = definition->value; /* with what it owns */
    free(definition);
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_set_add_unreadable(struct hamn_policy_set *set,
    const char *name, size_t name_length, const char *why, size_t why_length)
{
    char service[PROFILE_NAME_CAP];
    if (name_copy(service, name, name_length) != 0)
        return HAMN_POLICY_INVALID;
    char *copy = text_copy(why, why_length);
    if (!copy)
        return HAMN_POLICY_NO_MEMORY;
    for (size_t index = 0; index < why_length; index++) {
        if (!copy[index])
            copy[index] = '?';
    }
    hamn_policy_status status;
    struct service_entry *entry = set_append(set, service, &status);
    if (!entry) {
        free(copy);
        return status;
    }
    entry->state = SERVICE_ENTRY_UNREADABLE;
    entry->reason = copy;
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_set_add_deleted(struct hamn_policy_set *set,
    const char *name, size_t name_length)
{
    char service[PROFILE_NAME_CAP];
    if (name_copy(service, name, name_length) != 0)
        return HAMN_POLICY_INVALID;
    hamn_policy_status status;
    struct service_entry *entry = set_append(set, service, &status);
    if (entry)
        entry->state = SERVICE_ENTRY_DELETED;
    return status;
}

hamn_policy_status hamn_policy_set_check(const struct hamn_policy_set *set,
    const struct hamn_policy_definition *candidate, char *reason)
{
    return service_set_check(&set->value, &candidate->value, reason) == 0 ?
        HAMN_POLICY_OK : status_of(errno);
}

typedef int (*set_question)(const struct service_set *set, const char *name,
                            struct service_list *names,
                            char reason[SERVICE_REASON_CAP]);

static hamn_policy_status set_names(set_question question,
    const struct hamn_policy_set *set, const char *name, size_t length,
    struct hamn_policy_names **names, char *reason)
{
    char service[PROFILE_NAME_CAP];
    *names = NULL;
    if (name_copy(service, name, length) != 0)
        return refuse(reason, "invalid profile name");
    struct hamn_policy_names *found = calloc(1, sizeof(*found));
    if (!found)
        return no_memory(reason);
    if (question(&set->value, service, &found->list, reason) != 0) {
        hamn_policy_status status = status_of(errno);
        free(found);
        return status;
    }
    *names = found;
    return HAMN_POLICY_OK;
}

hamn_policy_status hamn_policy_set_targets(const struct hamn_policy_set *set,
    const char *name, size_t length, struct hamn_policy_names **names,
    char *reason)
{
    return set_names(service_set_targets, set, name, length, names, reason);
}

hamn_policy_status hamn_policy_set_users(const struct hamn_policy_set *set,
    const char *name, size_t length, struct hamn_policy_names **names,
    char *reason)
{
    return set_names(service_set_users, set, name, length, names, reason);
}

hamn_policy_status hamn_policy_schema(int32_t host, char **text)
{
    *text = NULL;
    if (!host_known(host))
        return HAMN_POLICY_INVALID;
    return json_text(service_schema_for((enum service_rules)host), text);
}

/* ---- Admission ---- */

hamn_policy_status hamn_policy_admission_limits(
    const struct hamn_policy_settings *settings,
    struct hamn_policy_limits *limits, char *reason)
{
    struct admission_limits parsed;
    memset(limits, 0, sizeof(*limits));
    if (admission_limits_explain(
            &(struct admission_settings){
                .memory_reserve_mib = settings->memory_reserve_mib,
                .memory_pressure = settings->memory_pressure,
                .max_load_per_cpu = settings->max_load_per_cpu,
                .min_battery_percent = settings->min_battery_percent,
            }, &parsed, reason) != 0)
        return HAMN_POLICY_INVALID;
    limits->memory_reserve_mib = parsed.memory_reserve_mib;
    limits->max_load_per_cpu = parsed.max_load_per_cpu;
    limits->refused_pressure = (uint32_t)parsed.refused_pressure;
    limits->min_battery_percent = parsed.min_battery_percent;
    return HAMN_POLICY_OK;
}

/* The items whose value no host has. */
static unsigned impossible_items(const struct hamn_policy_snapshot *snapshot)
{
    unsigned items = 0;
    if (snapshot->pressure != HAMN_POLICY_PRESSURE_NORMAL &&
        snapshot->pressure != HAMN_POLICY_PRESSURE_WARN &&
        snapshot->pressure != HAMN_POLICY_PRESSURE_CRITICAL)
        items |= ADMISSION_ITEM_PRESSURE;
    if (snapshot->logical_cpus == 0)
        items |= ADMISSION_ITEM_CPUS;
    if (!(snapshot->load_1m >= 0)) /* also a NaN, which no limit refuses */
        items |= ADMISSION_ITEM_LOAD;
    if (snapshot->power > HAMN_POLICY_POWER_UPS)
        items |= ADMISSION_ITEM_POWER;
    if (snapshot->battery_percent < -1 || snapshot->battery_percent > 100)
        items |= ADMISSION_ITEM_BATTERY;
    return items;
}

uint32_t hamn_policy_admission_decide(
    const struct hamn_policy_snapshot *snapshot, uint32_t memory_mib,
    const struct hamn_policy_limits *limits)
{
    struct admission_snapshot measured = {
        .unread = snapshot->unread | impossible_items(snapshot),
        .pressure = (enum admission_pressure)snapshot->pressure,
        .total_memory_mib = snapshot->total_memory_mib,
        .running_memory_mib = snapshot->running_memory_mib,
        .load_1m = snapshot->load_1m,
        .logical_cpus = snapshot->logical_cpus,
        .power = (enum admission_power)snapshot->power,
        .battery_percent = snapshot->battery_percent,
    };
    return admission_decide(&measured,
                            &(struct admission_request){
                                .memory_mib = memory_mib,
                            },
                            &(struct admission_limits){
                                .memory_reserve_mib =
                                    limits->memory_reserve_mib,
                                .refused_pressure = (enum admission_pressure)
                                    limits->refused_pressure,
                                .max_load_per_cpu = limits->max_load_per_cpu,
                                .min_battery_percent =
                                    limits->min_battery_percent,
                            });
}

const char *hamn_policy_admission_code(uint32_t bit)
{
    return admission_reason_code(bit);
}

/* ---- The state machine ---- */

struct hamn_policy_machine *hamn_policy_machine_new(
    const struct hamn_policy_machine_limits *limits)
{
    struct service_limits values = SERVICE_LIMITS_DEFAULT;
    if (limits)
        values = (struct service_limits){
            .lock_wait_ms = limits->lock_wait_ms,
            .ready_ms = limits->ready_ms,
            .stop_ms = limits->stop_ms,
            .force_stop_ms = limits->force_stop_ms,
            .hold_ms = limits->hold_ms,
        };
    struct hamn_policy_machine *machine = malloc(sizeof(*machine));
    if (machine)
        service_machine_init(&machine->value, &values);
    return machine;
}

void hamn_policy_machine_free(struct hamn_policy_machine *machine)
{
    free(machine);
}

hamn_policy_status hamn_policy_machine_step(
    struct hamn_policy_machine *machine, const struct hamn_policy_event *event,
    uint64_t elapsed_ms, uint64_t awake_ms, struct hamn_policy_output *output)
{
    memset(output, 0, sizeof(*output));
    if (event->type >= SERVICE_EVENT_TYPES)
        return HAMN_POLICY_INVALID;
    struct service_output result;
    service_machine_step(&machine->value,
                         &(struct service_event){
                             .type = (enum service_event_type)event->type,
                             .idle_ms = event->idle_ms,
                             .failures = event->failures,
                             .failure_age_ms = event->failure_age_ms,
                         },
                         (struct service_time){ .elapsed_ms = elapsed_ms,
                                                .awake_ms = awake_ms },
                         &result);
    output->deadline_ms = result.deadline_ms;
    output->retry_after_ms = result.retry_after_ms;
    output->action_count = (uint32_t)result.action_count;
    for (size_t index = 0; index < result.action_count; index++)
        output->actions[index] = (uint32_t)result.actions[index];
    output->listen = (uint32_t)result.listen;
    output->deadline_is_awake = result.deadline_clock == SERVICE_CLOCK_AWAKE;
    output->result = (uint32_t)result.result;
    output->reason = (uint32_t)result.reason;
    output->failures_changed = result.failures_changed != 0;
    output->failures = result.failures;
    output->state = (uint32_t)machine->value.state;
    output->open_connections = machine->value.open_connections;
    return HAMN_POLICY_OK;
}

const char *hamn_policy_machine_name(const char *kind, uint32_t index)
{
#define NAME(prefix, name) [prefix##name] = #name
    static const char *const events[] = {
        NAME(SERVICE_EVENT_, START), NAME(SERVICE_EVENT_, LOCKED),
        NAME(SERVICE_EVENT_, PREPARED), NAME(SERVICE_EVENT_, ADMITTED),
        NAME(SERVICE_EVENT_, REFUSED), NAME(SERVICE_EVENT_, STEP_FAILED),
        NAME(SERVICE_EVENT_, GUEST_CONNECTED),
        NAME(SERVICE_EVENT_, GUEST_READY), NAME(SERVICE_EVENT_, GUEST_FAILED),
        NAME(SERVICE_EVENT_, GUEST_PANIC), NAME(SERVICE_EVENT_, GUEST_EXITED),
        NAME(SERVICE_EVENT_, VM_OFF), NAME(SERVICE_EVENT_, CONNECTION_WAITING),
        NAME(SERVICE_EVENT_, BACKLOG_EMPTY),
        NAME(SERVICE_EVENT_, CONNECTION_OPENED),
        NAME(SERVICE_EVENT_, CONNECTION_CLOSED),
        NAME(SERVICE_EVENT_, TARGET_WAIT_BEGIN),
        NAME(SERVICE_EVENT_, TARGET_WAIT_END), NAME(SERVICE_EVENT_, STOP),
        NAME(SERVICE_EVENT_, TIMER),
    };
    static const char *const actions[] = {
        NAME(SERVICE_ACTION_, ACQUIRE_LOCK), NAME(SERVICE_ACTION_, RELEASE_LOCK),
        NAME(SERVICE_ACTION_, PREPARE), NAME(SERVICE_ACTION_, ADMIT),
        NAME(SERVICE_ACTION_, START_VM), NAME(SERVICE_ACTION_, CONFIGURE_GUEST),
        NAME(SERVICE_ACTION_, STOP_GUEST), NAME(SERVICE_ACTION_, FORCE_STOP),
        NAME(SERVICE_ACTION_, RELEASE_VM), NAME(SERVICE_ACTION_, RECORD),
        NAME(SERVICE_ACTION_, CHECK_BACKLOG),
        NAME(SERVICE_ACTION_, FAIL_WAITING), NAME(SERVICE_ACTION_, EXIT),
    };
    static const char *const listens[] = {
        NAME(SERVICE_LISTEN_, LEAVE), NAME(SERVICE_LISTEN_, WATCH),
        NAME(SERVICE_LISTEN_, ACCEPT),
    };
    static const char *const results[] = {
        NAME(SERVICE_RESULT_, NONE), NAME(SERVICE_RESULT_, READY),
        NAME(SERVICE_RESULT_, REFUSED), NAME(SERVICE_RESULT_, FAILED),
    };
    static const char *const reasons[] = {
        NAME(SERVICE_REASON_, NONE), NAME(SERVICE_REASON_, LOCK),
        NAME(SERVICE_REASON_, PREPARE), NAME(SERVICE_REASON_, ADMISSION),
        NAME(SERVICE_REASON_, BACKOFF), NAME(SERVICE_REASON_, VM),
        NAME(SERVICE_REASON_, GUEST), NAME(SERVICE_REASON_, PANIC),
        NAME(SERVICE_REASON_, NOT_READY), NAME(SERVICE_REASON_, EXITED),
    };
    static const char *const states[] = {
        NAME(SERVICE_, NEW), NAME(SERVICE_, LOCKING), NAME(SERVICE_, PREPARING),
        NAME(SERVICE_, ADMITTING), NAME(SERVICE_, BOOTING),
        NAME(SERVICE_, CONFIGURED), NAME(SERVICE_, RUNNING),
        NAME(SERVICE_, CHECKING), NAME(SERVICE_, STOPPING),
        NAME(SERVICE_, HOLDING), NAME(SERVICE_, DONE),
    };
#undef NAME
    _Static_assert(COUNT(events) == SERVICE_EVENT_TYPES, "every event");
    static const struct {
        const char *kind;
        const char *const *names;
        size_t count;
    } kinds[] = {
        { "event", events, COUNT(events) },
        { "action", actions, COUNT(actions) },
        { "listen", listens, COUNT(listens) },
        { "result", results, COUNT(results) },
        { "reason", reasons, COUNT(reasons) },
        { "state", states, COUNT(states) },
    };
    for (size_t at = 0; at < COUNT(kinds); at++) {
        if (strcmp(kinds[at].kind, kind) == 0)
            return index < kinds[at].count ? kinds[at].names[index] : NULL;
    }
    return NULL;
}

/* ---- Layouts ---- */

size_t hamn_policy_layout(uint32_t which, size_t *values, size_t cap)
{
#define AT(type, member) offsetof(struct type, member)
    static const size_t snapshot[] = {
        sizeof(struct hamn_policy_snapshot),
        AT(hamn_policy_snapshot, total_memory_mib),
        AT(hamn_policy_snapshot, running_memory_mib),
        AT(hamn_policy_snapshot, load_1m),
        AT(hamn_policy_snapshot, unread),
        AT(hamn_policy_snapshot, pressure),
        AT(hamn_policy_snapshot, logical_cpus),
        AT(hamn_policy_snapshot, power),
        AT(hamn_policy_snapshot, battery_percent),
        AT(hamn_policy_snapshot, reserved),
    };
    static const size_t limits[] = {
        sizeof(struct hamn_policy_limits),
        AT(hamn_policy_limits, memory_reserve_mib),
        AT(hamn_policy_limits, max_load_per_cpu),
        AT(hamn_policy_limits, refused_pressure),
        AT(hamn_policy_limits, min_battery_percent),
    };
    static const size_t settings[] = {
        sizeof(struct hamn_policy_settings),
        AT(hamn_policy_settings, memory_reserve_mib),
        AT(hamn_policy_settings, memory_pressure),
        AT(hamn_policy_settings, max_load_per_cpu),
        AT(hamn_policy_settings, min_battery_percent),
    };
    static const size_t machine_limits[] = {
        sizeof(struct hamn_policy_machine_limits),
        AT(hamn_policy_machine_limits, lock_wait_ms),
        AT(hamn_policy_machine_limits, ready_ms),
        AT(hamn_policy_machine_limits, stop_ms),
        AT(hamn_policy_machine_limits, force_stop_ms),
        AT(hamn_policy_machine_limits, hold_ms),
    };
    static const size_t event[] = {
        sizeof(struct hamn_policy_event),
        AT(hamn_policy_event, idle_ms),
        AT(hamn_policy_event, failure_age_ms),
        AT(hamn_policy_event, type),
        AT(hamn_policy_event, failures),
    };
    static const size_t output[] = {
        sizeof(struct hamn_policy_output),
        AT(hamn_policy_output, deadline_ms),
        AT(hamn_policy_output, retry_after_ms),
        AT(hamn_policy_output, actions),
        AT(hamn_policy_output, action_count),
        AT(hamn_policy_output, listen),
        AT(hamn_policy_output, deadline_is_awake),
        AT(hamn_policy_output, result),
        AT(hamn_policy_output, reason),
        AT(hamn_policy_output, failures_changed),
        AT(hamn_policy_output, failures),
        AT(hamn_policy_output, state),
        AT(hamn_policy_output, open_connections),
        AT(hamn_policy_output, reserved),
    };
#undef AT
    static const struct {
        const size_t *values;
        size_t count;
    } layouts[] = {
        [0] = { snapshot, COUNT(snapshot) },
        [1] = { limits, COUNT(limits) },
        [2] = { settings, COUNT(settings) },
        [3] = { machine_limits, COUNT(machine_limits) },
        [4] = { event, COUNT(event) },
        [5] = { output, COUNT(output) },
    };
    if (which >= COUNT(layouts))
        return 0;
    size_t count = layouts[which].count < cap ? layouts[which].count : cap;
    for (size_t index = 0; index < count; index++)
        values[index] = layouts[which].values[index];
    return count;
}
