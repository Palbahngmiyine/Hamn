#include "init/message.h"

#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>

#include "json/strict_json.h"

/* 9999-12-31T23:59:59.999Z: anything later is not a clock reading. */
#define TIME_MAX_MS 253402300799999LL
#define SIGNAL_MAX 64 /* the last real-time signal of Linux on arm64 */

/* An object field: its key, and where the caller wants the value. */
struct field {
    const char *key;
    int optional;
    const struct json_value *value;
};

/* Matches OBJECT's members to FIELDS exactly. The parser refused duplicates. */
static int take_fields(const struct json_value *object, struct field *fields,
                       size_t count, const char **reason)
{
    if (!object || object->type != JSON_OBJECT) {
        *reason = "message is not an object";
        return -1;
    }
    for (size_t m = 0; m < object->count; m++) {
        const struct json_member *member = &object->members[m];
        size_t f = 0;
        while (f < count && (strlen(fields[f].key) != member->key_length ||
                             memcmp(fields[f].key, member->key,
                                    member->key_length) != 0))
            f++;
        if (f == count) {
            *reason = "message has an unknown field";
            return -1;
        }
        fields[f].value = member->value;
    }
    for (size_t f = 0; f < count; f++) {
        if (!fields[f].value && !fields[f].optional) {
            *reason = "message lacks a required field";
            return -1;
        }
    }
    return 0;
}

/* Text that survives as a C string: UTF-8, no NUL, at most MAX bytes. */
static int text_valid(const struct json_value *value, size_t max)
{
    return value && value->type == JSON_STRING && value->length <= max &&
           !memchr(value->text, '\0', value->length) &&
           json_utf8_valid(value->text, value->length);
}

static char *copy_text(const struct json_value *value)
{
    char *copy = malloc(value->length + 1);
    if (copy) {
        memcpy(copy, value->text, value->length);
        copy[value->length] = '\0';
    }
    return copy;
}

static int integer_between(const struct json_value *value, long long low,
                           long long high, long long *out)
{
    return json_integer_value(value, out) == 0 && *out >= low && *out <= high;
}

static int name_valid(const struct json_value *value)
{
    if (!text_valid(value, INIT_NAME_CAP - 1) || value->length == 0)
        return 0;
    for (size_t i = 0; i < value->length; i++) {
        char c = value->text[i];
        if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
              (c >= '0' && c <= '9') || c == '-' || c == '_'))
            return 0;
    }
    return 1;
}

static void free_list(char **list)
{
    for (size_t i = 0; list && list[i]; i++)
        free(list[i]);
    free(list);
}

/* A NULL-terminated copy of an array of text, or NULL. */
static char **copy_list(const struct json_value *array, int environment)
{
    if (!array || array->type != JSON_ARRAY)
        return NULL;
    char **list = calloc(array->count + 1, sizeof(*list));
    for (size_t i = 0; list && i < array->count; i++) {
        const struct json_value *item = array->members[i].value;
        int valid = text_valid(item, INIT_HOST_LINE_MAX) &&
                    (!environment || (strchr(item->text, '=') &&
                                      item->text[0] != '='));
        if (!valid || !(list[i] = copy_text(item))) {
            free_list(list);
            return NULL;
        }
    }
    return list;
}

/* Absolute, below "/", without empty, "." or ".." components. */
static int mount_path_valid(const struct json_value *value)
{
    if (!text_valid(value, INIT_PATH_MAX) || value->length < 2 ||
        value->text[0] != '/')
        return 0;
    const char *part = value->text;
    while (*part) {
        size_t length = strcspn(++part, "/");
        if (length == 0 || (length == 1 && part[0] == '.') ||
            (length == 2 && part[0] == '.' && part[1] == '.'))
            return 0;
        part += length;
    }
    return 1;
}

/* init mounts its own file systems here, which would hide the data disk. */
static int mount_path_reserved(const char *path)
{
    static const char *const taken[] = { "/dev", "/proc", "/sys" };
    for (size_t i = 0; i < sizeof(taken) / sizeof(taken[0]); i++) {
        size_t length = strlen(taken[i]);
        if (strncmp(path, taken[i], length) == 0 &&
            (path[length] == '\0' || path[length] == '/'))
            return 1;
    }
    return 0;
}

static int parse_targets(const struct json_value *array,
                         struct init_config *config, const char **reason)
{
    if (array->type != JSON_ARRAY || array->count > INIT_TARGETS_MAX) {
        *reason = "connects is not a list within the limit";
        return -1;
    }
    for (size_t i = 0; i < array->count; i++) {
        struct field fields[] = { { "name", 0, NULL }, { "port", 0, NULL } };
        long long port;
        if (take_fields(array->members[i].value, fields, 2, reason) != 0)
            return -1;
        if (!name_valid(fields[0].value) ||
            !integer_between(fields[1].value, 1, 65535, &port)) {
            *reason = "connects has an invalid name or port";
            return -1;
        }
        struct init_target *target = &config->targets[i];
        memcpy(target->name, fields[0].value->text, fields[0].value->length + 1);
        target->port = (uint16_t)port;
        /* Host names are compared without case, so "DB" would shadow "db". */
        int taken = strcasecmp(target->name, "localhost") == 0 ||
                    strcasecmp(target->name, config->name) == 0;
        for (size_t j = 0; j < i; j++)
            taken |= strcasecmp(target->name, config->targets[j].name) == 0;
        if (taken) {
            *reason = "connects names the same host twice";
            return -1;
        }
        config->target_count++;
    }
    return 0;
}

static int parse_config(const struct json_value *object,
                        struct init_config *config, const char **reason)
{
    enum { TYPE, NAME, ARGV, ENV, USER, WORKDIR, PORT, DATA, CONNECTS, GRACE,
           SIGNAL, TIME, FIELDS };
    struct field f[FIELDS] = {
        [TYPE] = { "type", 0, NULL },
        [NAME] = { "name", 0, NULL },
        [ARGV] = { "argv", 0, NULL },
        [ENV] = { "env", 0, NULL },
        [USER] = { "user", 0, NULL },
        [WORKDIR] = { "workdir", 0, NULL },
        [PORT] = { "port", 0, NULL },
        [DATA] = { "dataMount", 1, NULL },
        [CONNECTS] = { "connects", 0, NULL },
        [GRACE] = { "stopGraceMs", 0, NULL },
        [SIGNAL] = { "stopSignal", 1, NULL },
        [TIME] = { "timeMs", 0, NULL },
    };
    long long port, grace, now, signal = SIGTERM;
    if (take_fields(object, f, FIELDS, reason) != 0)
        return -1;
    if (!name_valid(f[NAME].value)) {
        *reason = "name is not a service name";
        return -1;
    }
    memcpy(config->name, f[NAME].value->text, f[NAME].value->length + 1);
    if (!(config->argv = copy_list(f[ARGV].value, 0)) || !config->argv[0] ||
        !config->argv[0][0]) {
        *reason = "argv is not a command";
        return -1;
    }
    if (!(config->env = copy_list(f[ENV].value, 1))) {
        *reason = "env is not a list of KEY=value";
        return -1;
    }
    if (!text_valid(f[USER].value, INIT_USER_MAX) ||
        !(config->user = copy_text(f[USER].value))) {
        *reason = "user is not text within the limit";
        return -1;
    }
    if (!text_valid(f[WORKDIR].value, INIT_PATH_MAX) ||
        (f[WORKDIR].value->length && f[WORKDIR].value->text[0] != '/') ||
        !(config->workdir = copy_text(f[WORKDIR].value))) {
        *reason = "workdir is not an absolute path";
        return -1;
    }
    if (f[DATA].value &&
        (!mount_path_valid(f[DATA].value) ||
         mount_path_reserved(f[DATA].value->text) ||
         !(config->data_mount = copy_text(f[DATA].value)))) {
        *reason = "dataMount is not a usable absolute path";
        return -1;
    }
    if (!integer_between(f[PORT].value, 1, 65535, &port)) {
        *reason = "port is not from 1 to 65535";
        return -1;
    }
    if (!integer_between(f[GRACE].value, 0, INIT_GRACE_MAX_MS, &grace)) {
        *reason = "stopGraceMs is out of range";
        return -1;
    }
    if (f[SIGNAL].value &&
        !integer_between(f[SIGNAL].value, 1, SIGNAL_MAX, &signal)) {
        *reason = "stopSignal is not from 1 to 64";
        return -1;
    }
    if (!integer_between(f[TIME].value, 1, TIME_MAX_MS, &now)) {
        *reason = "timeMs is out of range";
        return -1;
    }
    config->port = (uint16_t)port;
    config->stop_grace_ms = (unsigned)grace;
    config->stop_signal = (int)signal;
    config->time_ms = now;
    return parse_targets(f[CONNECTS].value, config, reason);
}

static int parse_object(const struct json_value *object,
                        struct host_message *message, const char **reason)
{
    const struct json_value *type =
        object->type == JSON_OBJECT ? json_object_get(object, "type") : NULL;
    if (type && json_string_equals(type, "config")) {
        message->type = HOST_CONFIG;
        return parse_config(object, &message->config, reason);
    }
    struct field fields[] = { { "type", 0, NULL }, { "timeMs", 0, NULL } };
    size_t count = 1;
    if (type && json_string_equals(type, "ports")) {
        message->type = HOST_PORTS;
    } else if (type && json_string_equals(type, "stop")) {
        message->type = HOST_STOP;
    } else if (type && json_string_equals(type, "time")) {
        message->type = HOST_TIME;
        count = 2;
    } else {
        *reason = "message has an unknown type";
        return -1;
    }
    if (take_fields(object, fields, count, reason) != 0)
        return -1;
    long long now = 0;
    if (count == 2 && !integer_between(fields[1].value, 1, TIME_MAX_MS, &now)) {
        *reason = "timeMs is out of range";
        return -1;
    }
    message->time_ms = now;
    return 0;
}

int host_message_parse(const char *line, size_t length,
                       struct host_message *message, const char **reason)
{
    memset(message, 0, sizeof(*message));
    if (length > INIT_HOST_LINE_MAX) {
        *reason = "message is too long";
        return -1;
    }
    struct json_error error;
    struct json_value *object = json_parse(line, length, &error);
    if (!object) {
        *reason = error.kind == JSON_ERROR_MEMORY ? "out of memory"
                                                  : "message is not strict JSON";
        return -1;
    }
    int result = parse_object(object, message, reason);
    json_free(object);
    if (result != 0)
        host_message_clear(message);
    return result;
}

void host_message_clear(struct host_message *message)
{
    free_list(message->config.argv);
    free_list(message->config.env);
    free(message->config.user);
    free(message->config.workdir);
    free(message->config.data_mount);
    memset(message, 0, sizeof(*message));
}

enum connect_answer connect_answer_parse(const char *line, size_t length)
{
    static const char *const reasons[] = {
        "notAllowed", "stopped", "refused", "failed", "busy",
    };
    struct json_error error;
    struct json_value *object =
        length <= INIT_CONNECT_LINE_MAX ? json_parse(line, length, &error) : NULL;
    if (!object)
        return CONNECT_MALFORMED;
    struct field fields[] = { { "ok", 0, NULL }, { "reason", 1, NULL } };
    const char *ignored;
    enum connect_answer answer = CONNECT_MALFORMED;
    if (take_fields(object, fields, 2, &ignored) == 0) {
        if (fields[0].value->type == JSON_TRUE && !fields[1].value) {
            answer = CONNECT_OK;
        } else if (fields[0].value->type == JSON_FALSE && fields[1].value) {
            for (size_t i = 0; i < sizeof(reasons) / sizeof(reasons[0]); i++)
                if (json_string_equals(fields[1].value, reasons[i]))
                    answer = CONNECT_REFUSED;
        }
    }
    json_free(object);
    return answer;
}

static int line_print(char *out, size_t capacity, const char *format, ...)
    __attribute__((format(printf, 3, 4)));

static int line_print(char *out, size_t capacity, const char *format, ...)
{
    va_list args;
    va_start(args, format);
    int length = vsnprintf(out, capacity, format, args);
    va_end(args);
    return length < 0 || (size_t)length >= capacity ? -1 : length;
}

int message_hello(char *out, size_t capacity)
{
    return line_print(out, capacity, "{\"type\":\"hello\",\"protocol\":%d}\n",
                      INIT_PROTOCOL);
}

int message_ready(char *out, size_t capacity)
{
    return line_print(out, capacity, "{\"type\":\"ready\"}\n");
}

int message_failed(char *out, size_t capacity, enum failure_stage stage,
                   const char *detail)
{
    static const char *const stages[] = {
        [FAILED_CONFIG] = "config",
        [FAILED_MOUNT] = "mount",
        [FAILED_NETWORK] = "network",
        [FAILED_EXEC] = "exec",
    };
    char safe[2 * INIT_DETAIL_MAX + 1];
    size_t used = 0;
    for (size_t i = 0; i < INIT_DETAIL_MAX && detail[i]; i++) {
        char c = detail[i] >= 0x20 && detail[i] < 0x7f ? detail[i] : '?';
        if (c == '"' || c == '\\')
            safe[used++] = '\\';
        safe[used++] = c;
    }
    safe[used] = '\0';
    return line_print(out, capacity,
                      "{\"type\":\"failed\",\"stage\":\"%s\",\"detail\":\"%s\"}\n",
                      stages[stage], safe);
}

int message_listening(char *out, size_t capacity, const uint16_t *ports,
                      size_t count)
{
    char list[INIT_PORTS_MAX * 6 + 1] = "";
    size_t used = 0;
    if (count > INIT_PORTS_MAX)
        return -1;
    for (size_t i = 0; i < count; i++)
        used += (size_t)snprintf(list + used, sizeof(list) - used, "%s%u",
                                 i ? "," : "", (unsigned)ports[i]);
    return line_print(out, capacity,
                      "{\"type\":\"ports\",\"listening\":[%s]}\n", list);
}

int message_exited(char *out, size_t capacity, int code, int signal, int oom)
{
    return line_print(out, capacity,
                      "{\"type\":\"exited\",\"code\":%d,\"signal\":%d,"
                      "\"oom\":%s}\n",
                      code, signal, oom ? "true" : "false");
}

int message_refused(char *out, size_t capacity, const struct refusal *refusals,
                    size_t count)
{
    static const char *const reasons[] = {
        [REFUSAL_BUSY] = "busy",
        [REFUSAL_FAILED] = "failed",
    };
    char list[INIT_GUEST_LINE_MAX] = "";
    size_t used = 0;
    for (size_t i = 0; i < count; i++) {
        int length = line_print(list + used, sizeof(list) - used,
                                "%s{\"name\":\"%s\",\"count\":%u,"
                                "\"reason\":\"%s\"}", i ? "," : "",
                                refusals[i].name, refusals[i].count,
                                reasons[refusals[i].reason]);
        if (length < 0)
            return -1;
        used += (size_t)length;
    }
    return line_print(out, capacity,
                      "{\"type\":\"refused\",\"connects\":[%s]}\n", list);
}

int message_connect(char *out, size_t capacity, const char *name)
{
    return line_print(out, capacity, "{\"connect\":\"%s\"}\n", name);
}
