#include "service/observe.h"

#include <errno.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

#include "core/lifecycle.h"
#include "core/log.h"
#include "service/launchd.h"
#include "service/record.h"
#include "vmrun/ctlsock.h"

/* As long as other processes wait for the state of a VM. */
#define OBSERVATION_MS 300
#define COUNT(array) (sizeof(array) / sizeof((array)[0]))

/* ---- JSON ---- */

/* Adds value, which it takes, to object. A value or an object that is missing
 * for want of memory sets *failed, and the caller gives up at the end. */
static cJSON *add(cJSON *object, const char *key, cJSON *value, int *failed)
{
    if (object && value && cJSON_AddItemToObject(object, key, value))
        return value;
    cJSON_Delete(value);
    *failed = 1;
    return NULL;
}

static cJSON *push(cJSON *array, cJSON *value, int *failed)
{
    if (array && value && cJSON_AddItemToArray(array, value))
        return value;
    cJSON_Delete(value);
    *failed = 1;
    return NULL;
}

static cJSON *text_or_null(const char *text)
{
    return text ? cJSON_CreateString(text) : cJSON_CreateNull();
}

static cJSON *number_or_null(double number, int known)
{
    return known ? cJSON_CreateNumber(number) : cJSON_CreateNull();
}

static cJSON *names_array(const struct service_list *names, int *failed)
{
    cJSON *array = cJSON_CreateArray();
    for (size_t index = 0; array && index < names->count; index++)
        push(array, cJSON_CreateString(names->items[index]), failed);
    return array;
}

static cJSON *error_object(const char *reason, int *failed)
{
    cJSON *object = cJSON_CreateObject();
    add(object, "error", cJSON_CreateString(reason), failed);
    return object;
}

/* ---- State ---- */

const char *service_state_word(const struct profile *profile)
{
    static const char *const live[] = { "starting", "running", "stopping" };
    char state[32];
    vm_live_state_readonly(profile, state, sizeof(state));
    for (size_t index = 0; index < COUNT(live); index++) {
        if (strcmp(state, live[index]) == 0)
            return live[index];
    }
    if (strcmp(state, "stopped") != 0)
        return "unknown";
    struct service_job job;
    int registered = service_job_init(&job, profile->name) == 0 ?
        service_job_registered(&job) : -1;
    return registered > 0 ? "asleep" : registered == 0 ? "stopped" : "unknown";
}

static int has_vm(const char *state)
{
    return strcmp(state, "starting") == 0 || strcmp(state, "running") == 0 ||
           strcmp(state, "stopping") == 0;
}

/* The answer of the process that has the VM, or NULL. */
static cJSON *observation(const struct profile *profile, const char *state)
{
    char path[PROFILE_PATH_CAP];
    if (!has_vm(state) ||
        !profile_path(profile, "vmrun.sock", path, sizeof(path)))
        return NULL;
    char *text = malloc(CTLSOCK_OBSERVATION_CAP);
    cJSON *answer = NULL;
    if (text && ctlsock_query_service(path, text, CTLSOCK_OBSERVATION_CAP,
                                      OBSERVATION_MS) == CTLSOCK_QUERY_OK)
        answer = cJSON_ParseWithOpts(text, NULL, 1);
    free(text);
    /* Any answer to this question has the state; one that does not know the
     * question has only "error". */
    if (cJSON_IsString(cJSON_GetObjectItemCaseSensitive(answer, "state")))
        return answer;
    cJSON_Delete(answer);
    return NULL;
}

/* A count or a time of an answer, or null. */
static cJSON *told_number(const cJSON *object, const char *key)
{
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(object, key);
    double value = cJSON_IsNumber(item) ? item->valuedouble : -1;
    return number_or_null(value, value >= 0 && value <= 9007199254740991.0 &&
                          floor(value) == value);
}

/* The entry for name in a list of an answer, or NULL. */
static const cJSON *told_entry(const cJSON *list, const char *name)
{
    const cJSON *item;
    cJSON_ArrayForEach(item, list) {
        const cJSON *entry = cJSON_GetObjectItemCaseSensitive(item, "name");
        if (cJSON_IsString(entry) && strcmp(entry->valuestring, name) == 0)
            return item;
    }
    return NULL;
}

/* ---- Admission ---- */

void service_host_release(struct service_host *host)
{
    if (host->measured)
        admission_snapshot_release(&host->snapshot);
    memset(host, 0, sizeof(*host));
}

/* The limits that a wake would use. -1 with a reason. */
static int read_limits(const char *dir, struct admission_limits *limits,
                       char reason[SERVICE_REASON_CAP])
{
    struct service_admission stored;
    if (service_admission_load(dir, &stored, reason) < 0)
        return -1;
    if (admission_limits_parse(&stored.settings, limits) == 0)
        return 0;
    snprintf(reason, SERVICE_REASON_CAP, "%s", log_last_error());
    return -1;
}

static cJSON *wake_json(const struct service_definition *definition, int asleep,
                        struct service_host *host, int *failed)
{
    static const struct {
        unsigned bit;
        const char *code;
    } reasons[] = {
        { ADMISSION_REFUSED_UNREAD, "measurementFailed" },
        { ADMISSION_REFUSED_PRESSURE, "memoryPressure" },
        { ADMISSION_REFUSED_MEMORY, "memory" },
        { ADMISSION_REFUSED_LOAD, "load" },
        { ADMISSION_REFUSED_BATTERY, "battery" },
    };
    struct admission_limits limits;
    char reason[SERVICE_REASON_CAP];
    if (read_limits(definition->dir, &limits, reason) != 0)
        return error_object(reason, failed);
    if (!host->measured) {
        /* No profile is left out: this is asked for services without a VM,
         * which count for nothing. */
        admission_measure("", &host->snapshot);
        host->measured = 1;
    }
    struct admission_request request = { definition->cpus,
                                         definition->mem_mib };
    unsigned refused = admission_decide(&host->snapshot, &request, &limits);
    /* vm start registers a stopped service anew, with the program it is. */
    struct service_job job;
    char program[PATH_MAX];
    int gone = asleep && service_job_init(&job, definition->name) == 0 &&
        service_job_program_gone(&job, program);
    cJSON *wake = cJSON_CreateObject();
    add(wake, "admitted", cJSON_CreateBool(refused == 0 && !gone), failed);
    cJSON *codes = add(wake, "reasons", cJSON_CreateArray(), failed);
    if (gone)
        push(codes, cJSON_CreateString("programMissing"), failed);
    for (size_t index = 0; index < COUNT(reasons); index++) {
        if (refused & reasons[index].bit)
            push(codes, cJSON_CreateString(reasons[index].code), failed);
    }
    unsigned unread = host->snapshot.unread;
    add(wake, "runningMemoryMiB",
        number_or_null((double)host->snapshot.running_memory_mib,
                       !(unread & ADMISSION_ITEM_RUNNING_MEMORY)), failed);
    add(wake, "totalMemoryMiB",
        number_or_null((double)host->snapshot.total_memory_mib,
                       !(unread & ADMISSION_ITEM_TOTAL_MEMORY)), failed);
    return wake;
}

static cJSON *limits_json(const char *dir, int *failed)
{
    struct admission_limits limits;
    char reason[SERVICE_REASON_CAP];
    if (read_limits(dir, &limits, reason) != 0)
        return cJSON_CreateNull();
    cJSON *value = cJSON_CreateObject();
    add(value, "memoryReserveMiB",
        cJSON_CreateNumber((double)limits.memory_reserve_mib), failed);
    add(value, "memoryPressure", cJSON_CreateString(
        limits.refused_pressure == ADMISSION_PRESSURE_CRITICAL ? "critical" :
                                                                 "warn"),
        failed);
    add(value, "maxLoadPerCpu",
        number_or_null(limits.max_load_per_cpu,
                       isfinite(limits.max_load_per_cpu)), failed);
    add(value, "minBatteryPercent",
        cJSON_CreateNumber(limits.min_battery_percent), failed);
    return value;
}

/* ---- The last wake ---- */

struct sentence {
    char text[2 * SERVICE_DETAIL_CAP];
    size_t length;
};

__attribute__((format(printf, 2, 3)))
static void say(struct sentence *sentence, const char *format, ...)
{
    size_t room = sizeof(sentence->text) - sentence->length;
    va_list arguments;
    va_start(arguments, format);
    int written = vsnprintf(sentence->text + sentence->length, room, format,
                            arguments);
    va_end(arguments);
    if (written > 0)
        sentence->length += (size_t)written < room ? (size_t)written :
                                                     room - 1;
}

/* port is 0 when it is not known any more. */
static void say_port(struct sentence *sentence, const char *what, unsigned port)
{
    if (port)
        say(sentence, "%s port %u", what, port);
    else
        say(sentence, "%s its port", what);
}

/* A wrong port is the most common mistake, so the open ones are named. */
static void say_not_ready(struct sentence *sentence,
                          const struct service_outcome *outcome, unsigned port)
{
    say_port(sentence, "waited for", port);
    say(sentence, ", but ");
    if (outcome->listening_count == 0) {
        say(sentence, "nothing answered there");
        return;
    }
    for (size_t index = 0; index < outcome->listening_count; index++)
        say(sentence, "%s%u", index ? ", " : "", outcome->listening[index]);
    say(sentence, outcome->listening_count == 1 ? " is open" : " are open");
}

static void say_result(struct sentence *sentence,
                       const struct service_outcome *outcome, unsigned port)
{
    switch (outcome->reason) {
    case SERVICE_REASON_NONE:
        if (outcome->result == SERVICE_RESULT_READY)
            say_port(sentence, "answered on", port);
        else
            say(sentence, "ended without a reason");
        break;
    case SERVICE_REASON_LOCK:
        say(sentence, "another command held the service for too long");
        break;
    case SERVICE_REASON_PREPARE:
        say(sentence, "its files could not be prepared");
        break;
    case SERVICE_REASON_ADMISSION:
        say(sentence, outcome->result == SERVICE_RESULT_REFUSED ?
            "this Mac had no room for the VM" :
            "it could not be decided whether this Mac has room for the VM");
        break;
    case SERVICE_REASON_BACKOFF:
        say(sentence, "not tried again yet after %u failures in a row",
            outcome->failures);
        break;
    case SERVICE_REASON_VM:
        say(sentence, "the VM did not start or went off by itself");
        break;
    case SERVICE_REASON_GUEST:
        say(sentence, "the VM started but could not run the service");
        break;
    case SERVICE_REASON_PANIC:
        say(sentence, "the guest kernel panicked");
        break;
    case SERVICE_REASON_NOT_READY:
        say_not_ready(sentence, outcome, port);
        break;
    case SERVICE_REASON_EXITED:
        say(sentence, "the service ended by itself");
        break;
    }
    if (outcome->exited && outcome->exit_signal)
        say(sentence, ", by signal %d", outcome->exit_signal);
    else if (outcome->exited)
        say(sentence, ", with exit code %d", outcome->exit_code);
    if (outcome->exited && outcome->oom)
        say(sentence, ", after the VM ran out of memory");
    if (outcome->result != SERVICE_RESULT_READY && outcome->detail[0])
        say(sentence, ": %s", outcome->detail);
}

static const char *result_word(enum service_result result)
{
    return result == SERVICE_RESULT_READY ? "ready" :
           result == SERVICE_RESULT_REFUSED ? "refused" : "failed";
}

static const char *reason_word(enum service_reason reason)
{
    switch (reason) {
    case SERVICE_REASON_NONE: return "none";
    case SERVICE_REASON_LOCK: return "lock";
    case SERVICE_REASON_PREPARE: return "prepare";
    case SERVICE_REASON_ADMISSION: return "admission";
    case SERVICE_REASON_BACKOFF: return "backoff";
    case SERVICE_REASON_VM: return "vm";
    case SERVICE_REASON_GUEST: return "guest";
    case SERVICE_REASON_PANIC: return "panic";
    case SERVICE_REASON_NOT_READY: return "notReady";
    case SERVICE_REASON_EXITED: return "exited";
    }
    return "none";
}

/* The result does not say of which definition it is. After a vm apply the port
 * of the present one need not be the port that was waited for. */
static int is_defined_after(const char *dir, int64_t time_ms)
{
    char path[PROFILE_PATH_CAP + sizeof("/config.yaml")];
    struct stat status;
    snprintf(path, sizeof(path), "%s/config.yaml", dir);
    return lstat(path, &status) == 0 &&
           (int64_t)status.st_mtimespec.tv_sec * 1000 +
                   status.st_mtimespec.tv_nsec / 1000000 > time_ms;
}

static cJSON *result_json(const char *dir, unsigned port, int detailed,
                          int *failed)
{
    struct service_outcome outcome;
    char reason[SERVICE_REASON_CAP];
    int found = service_outcome_read(dir, &outcome, reason);
    if (found == 0)
        return cJSON_CreateNull();
    if (found < 0)
        return error_object(reason, failed);
    struct sentence sentence = { .length = 0 };
    say_result(&sentence, &outcome,
               is_defined_after(dir, outcome.time_ms) ? 0 : port);
    cJSON *value = cJSON_CreateObject();
    add(value, "result", cJSON_CreateString(result_word(outcome.result)),
        failed);
    add(value, "reason", cJSON_CreateString(reason_word(outcome.reason)),
        failed);
    add(value, "timeMs", cJSON_CreateNumber((double)outcome.time_ms), failed);
    add(value, "message", cJSON_CreateString(sentence.text), failed);
    add(value, "exitCode",
        number_or_null(outcome.exit_code,
                       outcome.exited && !outcome.exit_signal), failed);
    add(value, "signal",
        number_or_null(outcome.exit_signal,
                       outcome.exited && outcome.exit_signal), failed);
    add(value, "outOfMemory", cJSON_CreateBool(outcome.oom), failed);
    cJSON *ports = add(value, "listeningPorts", cJSON_CreateArray(), failed);
    for (size_t index = 0; index < outcome.listening_count; index++)
        push(ports, cJSON_CreateNumber(outcome.listening[index]), failed);
    add(value, "failures", cJSON_CreateNumber(outcome.failures), failed);
    add(value, "lastFailureMs",
        number_or_null((double)outcome.last_failure_ms, outcome.failures > 0),
        failed);
    if (detailed) {
        add(value, "detail", cJSON_CreateString(outcome.detail), failed);
        add(value, "refusal", outcome.refusal ? cJSON_Parse(outcome.refusal) :
                                                cJSON_CreateNull(), failed);
    }
    service_outcome_free(&outcome);
    return value;
}

/* ---- The row ---- */

static cJSON *image_json(const struct service_definition *definition,
                         int *failed)
{
    cJSON *image = cJSON_CreateObject();
    add(image, "profile", cJSON_CreateString(definition->image_profile),
        failed);
    if (definition->image_reference) {
        add(image, "reference",
            cJSON_CreateString(definition->image_reference), failed);
    } else {
        cJSON *build = add(image, "build", cJSON_CreateObject(), failed);
        add(build, "context", cJSON_CreateString(definition->build_context),
            failed);
        add(build, "dockerfile",
            cJSON_CreateString(definition->build_dockerfile), failed);
    }
    add(image, "id", cJSON_CreateString(definition->image_id), failed);
    return image;
}

static cJSON *data_json(const struct service_definition *definition,
                        int *failed)
{
    if (!definition->data_mount_point)
        return cJSON_CreateNull();
    char path[PROFILE_PATH_CAP + sizeof(SERVICE_DATA_DISK) + 1];
    snprintf(path, sizeof(path), "%s/%s", definition->dir, SERVICE_DATA_DISK);
    cJSON *data = cJSON_CreateObject();
    add(data, "mountPoint", cJSON_CreateString(definition->data_mount_point),
        failed);
    add(data, "sizeGiB", cJSON_CreateNumber(definition->data_gib), failed);
    add(data, "path", cJSON_CreateString(path), failed);
    return data;
}

static cJSON *row_of(const struct service_definition *definition,
                     const char *state, const cJSON *told,
                     struct service_host *host, int detailed, int *failed)
{
    static const char *const protocols[] = {
        [SERVICE_PROTOCOL_NONE] = NULL,
        [SERVICE_PROTOCOL_HTTP] = "http",
        [SERVICE_PROTOCOL_TCP] = "tcp",
    };
    cJSON *row = cJSON_CreateObject();
    add(row, "kind", cJSON_CreateString("Service"), failed);
    add(row, "name", cJSON_CreateString(definition->name), failed);
    add(row, "state", cJSON_CreateString(state), failed);
    add(row, "directory", cJSON_CreateString(definition->dir), failed);
    add(row, "address", text_or_null(definition->listen), failed);
    add(row, "protocol", text_or_null(protocols[definition->protocol]),
        failed);
    add(row, "port", cJSON_CreateNumber(definition->port), failed);
    add(row, "image", image_json(definition, failed), failed);
    add(row, "cpus", cJSON_CreateNumber(definition->cpus), failed);
    add(row, "memoryMiB", cJSON_CreateNumber(definition->mem_mib), failed);
    add(row, "rootGiB", cJSON_CreateNumber(definition->root_gib), failed);
    add(row, "idleSeconds", number_or_null(definition->idle_seconds,
                                           definition->idle_seconds > 0),
        failed);
    add(row, "atLogin", cJSON_CreateBool(definition->at_login), failed);
    add(row, "data", data_json(definition, failed), failed);
    add(row, "connects", names_array(&definition->connects, failed), failed);
    add(row, "openConnections", told_number(told, "openConnections"), failed);
    add(row, "lastActivityMs", told_number(told, "lastActivityMs"), failed);
    add(row, "readySinceMs", told_number(told, "readySinceMs"), failed);
    int asleep = strcmp(state, "asleep") == 0;
    add(row, "wake", asleep || strcmp(state, "stopped") == 0 ?
        wake_json(definition, asleep, host, failed) : cJSON_CreateNull(),
        failed);
    add(row, "lastResult", result_json(definition->dir, definition->port,
                                       detailed, failed), failed);
    return row;
}

static cJSON *finish(cJSON *value, int failed, char *reason)
{
    if (!failed)
        return value;
    cJSON_Delete(value);
    snprintf(reason, SERVICE_REASON_CAP, "%s", strerror(ENOMEM));
    errno = ENOMEM;
    return NULL;
}

cJSON *service_row(const char *name, struct service_host *host,
                   char reason[SERVICE_REASON_CAP])
{
    struct service_definition definition;
    if (service_definition_read(name, &definition, NULL, reason) != 0)
        return NULL;
    struct profile profile;
    service_definition_profile(&definition, &profile);
    const char *state = service_state_word(&profile);
    cJSON *told = observation(&profile, state);
    int failed = 0;
    cJSON *row = row_of(&definition, state, told, host, 0, &failed);
    cJSON_Delete(told);
    service_definition_free(&definition);
    return finish(row, failed, reason);
}

/* ---- The status ---- */

/* An argument of a build can hold a credential: its name must do. */
static cJSON *definition_json(const struct service_definition *definition,
                              int *failed)
{
    cJSON *value = service_definition_json(definition);
    cJSON *build = cJSON_GetObjectItemCaseSensitive(
        cJSON_GetObjectItemCaseSensitive(value, "image"), "build");
    cJSON_DeleteItemFromObjectCaseSensitive(value, "name");
    if (!cJSON_GetObjectItemCaseSensitive(build, "args"))
        return value;
    cJSON *names = cJSON_CreateArray();
    for (size_t index = 0; index < definition->build_args.count; index++)
        push(names, cJSON_CreateString(definition->build_args.items[index].name),
             failed);
    cJSON_DeleteItemFromObjectCaseSensitive(build, "args");
    add(build, "args", names, failed);
    return value;
}

static const struct service_entry *entry_of(const struct service_set *set,
                                            const char *name)
{
    for (size_t index = 0; index < set->count; index++) {
        if (strcmp(set->entries[index].name, name) == 0)
            return &set->entries[index];
    }
    return NULL;
}

static cJSON *target_json(const struct service_set *set, const char *name,
                          const cJSON *told, int *failed)
{
    static const char *const failures[] = {
        "notAllowed", "stopped", "refused", "failed", "busy" };
    const struct service_entry *entry = entry_of(set, name);
    const char *state = "missing";
    const char *address = NULL;
    if (entry && entry->state == SERVICE_ENTRY_SERVICE) {
        struct profile profile;
        service_definition_profile(&entry->definition, &profile);
        state = service_state_word(&profile);
        address = entry->definition.listen;
    } else if (entry && entry->state == SERVICE_ENTRY_UNREADABLE) {
        state = "unknown";
    }
    const cJSON *counts =
        told_entry(cJSON_GetObjectItemCaseSensitive(told, "connects"), name);
    const cJSON *failure =
        cJSON_GetObjectItemCaseSensitive(counts, "lastFailure");
    const char *word = NULL;
    for (size_t index = 0; index < COUNT(failures); index++) {
        if (cJSON_IsString(failure) &&
            strcmp(failure->valuestring, failures[index]) == 0)
            word = failures[index];
    }
    cJSON *target = cJSON_CreateObject();
    add(target, "name", cJSON_CreateString(name), failed);
    add(target, "state", cJSON_CreateString(state), failed);
    add(target, "address", text_or_null(address), failed);
    add(target, "openConnections", told_number(counts, "open"), failed);
    add(target, "totalConnections", told_number(counts, "total"), failed);
    add(target, "failedConnections", told_number(counts, "failed"), failed);
    add(target, "lastActivityMs", told_number(counts, "lastActivityMs"),
        failed);
    add(target, "lastFailure", text_or_null(word), failed);
    return target;
}

static cJSON *from_json(const cJSON *told, int *failed)
{
    const cJSON *list = cJSON_GetObjectItemCaseSensitive(told, "from"), *item;
    if (!cJSON_IsArray(list))
        return cJSON_CreateNull();
    cJSON *from = cJSON_CreateArray();
    cJSON_ArrayForEach(item, list) {
        const cJSON *name = cJSON_GetObjectItemCaseSensitive(item, "name");
        if (!cJSON_IsString(name) || !profile_name_valid(name->valuestring))
            continue;
        cJSON *sender = push(from, cJSON_CreateObject(), failed);
        add(sender, "name", cJSON_CreateString(name->valuestring), failed);
        add(sender, "openConnections", told_number(item, "open"), failed);
    }
    return from;
}

static cJSON *users_json(const struct service_set *set, const char *name,
                         int *failed)
{
    struct service_list users;
    char reason[SERVICE_REASON_CAP];
    if (service_set_users(set, name, &users, reason) != 0)
        return cJSON_CreateNull();
    cJSON *array = names_array(&users, failed);
    service_list_free(&users);
    return array;
}

static cJSON *replacement_json(const char *name, int *failed)
{
    struct service_replacement replacement;
    char reason[SERVICE_REASON_CAP];
    int found = service_replacement_read(name, &replacement, reason);
    if (found == 0)
        return cJSON_CreateNull();
    if (found < 0)
        return error_object(reason, failed);
    cJSON *value = cJSON_CreateObject();
    add(value, "active",
        cJSON_CreateBool(service_process_alive(&replacement.process)), failed);
    add(value, "wasStopped", cJSON_CreateBool(replacement.was_stopped),
        failed);
    add(value, "previousImageId",
        cJSON_CreateString(replacement.previous.image_id), failed);
    service_replacement_free(&replacement);
    return value;
}

cJSON *service_status(const char *name, char reason[SERVICE_REASON_CAP])
{
    struct service_definition definition;
    char version[SERVICE_VERSION_CAP];
    if (service_definition_read(name, &definition, version, reason) != 0)
        return NULL;
    struct service_set set;
    if (service_set_read(&set, reason) != 0) {
        int error = errno;
        service_definition_free(&definition);
        errno = error;
        return NULL;
    }
    struct profile profile;
    service_definition_profile(&definition, &profile);
    const char *state = service_state_word(&profile);
    cJSON *told = observation(&profile, state);
    struct service_host host = { 0 };
    int failed = 0;
    cJSON *status = row_of(&definition, state, told, &host, 1, &failed);
    service_host_release(&host);
    add(status, "definitionVersion", cJSON_CreateString(version), &failed);
    add(status, "definition", definition_json(&definition, &failed), &failed);
    add(status, "limits", limits_json(definition.dir, &failed), &failed);
    cJSON *targets = add(status, "targets", cJSON_CreateArray(), &failed);
    for (size_t index = 0; index < definition.connects.count; index++)
        push(targets, target_json(&set, definition.connects.items[index], told,
                                  &failed), &failed);
    add(status, "from", from_json(told, &failed), &failed);
    add(status, "usedBy", users_json(&set, name, &failed), &failed);
    add(status, "replacement", replacement_json(name, &failed), &failed);
    cJSON_Delete(told);
    service_set_free(&set);
    service_definition_free(&definition);
    return finish(status, failed, reason);
}
