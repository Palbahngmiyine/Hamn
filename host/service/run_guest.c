#include "service/run_guest.h"

#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "cjson/cJSON.h"

#define PROTOCOL 1
#define LINUX_SIGNAL_MAX 64
#define READS_PER_TURN 16

/* ---- The guest's lines ---- */

/* Whether object has exactly the members keys, each once. */
static int has_members(const cJSON *object, const char *const *keys,
                       size_t count)
{
    size_t members = 0;
    const cJSON *item;
    cJSON_ArrayForEach(item, object)
        members++;
    for (size_t i = 0; i < count; i++) {
        size_t found = 0;
        cJSON_ArrayForEach(item, object)
            found += strcmp(item->string, keys[i]) == 0;
        if (found != 1)
            return 0;
    }
    return members == count;
}

static int whole_number(const cJSON *item, int min, int max, int *out)
{
    if (!cJSON_IsNumber(item) || !(item->valuedouble >= min) ||
        !(item->valuedouble <= max) ||
        floor(item->valuedouble) != item->valuedouble)
        return 0;
    *out = (int)item->valuedouble;
    return 1;
}

static int printable(const char *text, size_t length)
{
    for (size_t i = 0; i < length; i++)
        if (text[i] < 0x20 || text[i] > 0x7e)
            return 0;
    return 1;
}

/* Whether init can have written line: printable ASCII, and no escapes but \"
 * and \\. cJSON is lax about control characters, and lets \u0000 end a
 * string. */
static int plain(const char *line, size_t length)
{
    for (size_t i = 0; i < length; i++)
        if (line[i] == '\\' &&
            (++i == length || (line[i] != '"' && line[i] != '\\')))
            return 0;
    return printable(line, length);
}

static int take_hello(const cJSON *object, struct service_guest_message *out)
{
    static const char *const keys[] = { "type", "protocol" };
    int protocol;
    out->type = SERVICE_GUEST_HELLO;
    return has_members(object, keys, 2) &&
           whole_number(cJSON_GetObjectItemCaseSensitive(object, "protocol"),
                        PROTOCOL, PROTOCOL, &protocol);
}

static int take_ready(const cJSON *object, struct service_guest_message *out)
{
    static const char *const keys[] = { "type" };
    out->type = SERVICE_GUEST_READY;
    return has_members(object, keys, 1);
}

static int take_failed(const cJSON *object, struct service_guest_message *out)
{
    static const char *const keys[] = { "type", "stage", "detail" };
    static const char *const stages[] = { "config", "mount", "network",
                                          "exec" };
    out->type = SERVICE_GUEST_FAILED;
    if (!has_members(object, keys, 3))
        return 0;
    const char *stage = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(object, "stage"));
    const char *detail = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(object, "detail"));
    for (size_t i = 0; stage && i < sizeof(stages) / sizeof(stages[0]); i++)
        if (strcmp(stage, stages[i]) == 0)
            out->stage = stages[i];
    if (!out->stage || !detail || strlen(detail) > SERVICE_GUEST_DETAIL_MAX ||
        !printable(detail, strlen(detail)))
        return 0;
    snprintf(out->detail, sizeof(out->detail), "%s", detail);
    return 1;
}

static int take_ports(const cJSON *object, struct service_guest_message *out)
{
    static const char *const keys[] = { "type", "listening" };
    out->type = SERVICE_GUEST_PORTS;
    const cJSON *list = cJSON_GetObjectItemCaseSensitive(object, "listening");
    if (!has_members(object, keys, 2) || !cJSON_IsArray(list) ||
        cJSON_GetArraySize(list) > SERVICE_GUEST_PORTS_MAX)
        return 0;
    const cJSON *item;
    cJSON_ArrayForEach(item, list) {
        int port;
        if (!whole_number(item, 1, 65535, &port))
            return 0;
        out->ports[out->port_count++] = (uint16_t)port;
    }
    return 1;
}

static int take_exited(const cJSON *object, struct service_guest_message *out)
{
    static const char *const keys[] = { "type", "code", "signal", "oom" };
    const cJSON *oom = cJSON_GetObjectItemCaseSensitive(object, "oom");
    out->type = SERVICE_GUEST_EXITED;
    out->oom = cJSON_IsTrue(oom);
    return has_members(object, keys, 4) && cJSON_IsBool(oom) &&
           whole_number(cJSON_GetObjectItemCaseSensitive(object, "code"), 0,
                        255, &out->code) &&
           whole_number(cJSON_GetObjectItemCaseSensitive(object, "signal"), 0,
                        LINUX_SIGNAL_MAX, &out->signal);
}

static int take_refusal(const cJSON *entry, const struct service_list *connects,
                        struct service_guest_message *out)
{
    static const char *const keys[] = { "name", "count", "reason" };
    struct service_guest_refusal *refusal = &out->refused[out->refused_count];
    int count;
    if (!cJSON_IsObject(entry) || !has_members(entry, keys, 3) ||
        !whole_number(cJSON_GetObjectItemCaseSensitive(entry, "count"), 1,
                      SERVICE_GUEST_REFUSED_MAX, &count))
        return 0;
    const char *name = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(entry, "name"));
    const char *reason = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(entry, "reason"));
    if (!name || !reason)
        return 0;
    size_t target = 0;
    while (target < connects->count && strcmp(connects->items[target], name))
        target++;
    if (target == connects->count)
        return 0;
    for (size_t i = 0; i < out->refused_count; i++)
        if (out->refused[i].target == target)
            return 0;
    if (strcmp(reason, "busy") == 0)
        refusal->reason = SERVICE_RELAY_BUSY;
    else if (strcmp(reason, "failed") == 0)
        refusal->reason = SERVICE_RELAY_FAILED;
    else
        return 0;
    refusal->target = target;
    refusal->count = (unsigned)count;
    out->refused_count++;
    return 1;
}

static int take_refused(const cJSON *object, const struct service_list *connects,
                        struct service_guest_message *out)
{
    static const char *const keys[] = { "type", "connects" };
    const cJSON *list = cJSON_GetObjectItemCaseSensitive(object, "connects");
    out->type = SERVICE_GUEST_REFUSED;
    int size = cJSON_IsArray(list) ? cJSON_GetArraySize(list) : 0;
    if (!has_members(object, keys, 2) || size < 1 ||
        size > SERVICE_GUEST_TARGETS_MAX)
        return 0;
    const cJSON *entry;
    cJSON_ArrayForEach(entry, list)
        if (!take_refusal(entry, connects, out))
            return 0;
    return 1;
}

static int refuse_line(const char **reason, const char *why)
{
    *reason = why;
    return -1;
}

int service_guest_parse(const char *line, size_t length,
                        const struct service_list *connects,
                        struct service_guest_message *message,
                        const char **reason)
{
    static const struct {
        const char *type;
        int (*take)(const cJSON *, struct service_guest_message *);
    } types[] = {
        { "hello", take_hello },   { "ready", take_ready },
        { "failed", take_failed }, { "ports", take_ports },
        { "exited", take_exited },
    };
    char text[SERVICE_GUEST_LINE_MAX + 1];

    memset(message, 0, sizeof(*message));
    if (length > SERVICE_GUEST_LINE_MAX)
        return refuse_line(reason, "a line is too long");
    if (!plain(line, length))
        return refuse_line(reason, "a line is not plain ASCII");
    memcpy(text, line, length);
    text[length] = '\0';
    cJSON *object = cJSON_ParseWithOpts(text, NULL, 1);
    int known = 0, valid = 0;
    if (cJSON_IsObject(object)) {
        const char *type = cJSON_GetStringValue(
            cJSON_GetObjectItemCaseSensitive(object, "type"));
        for (size_t i = 0; type && i < sizeof(types) / sizeof(types[0]); i++)
            if (strcmp(type, types[i].type) == 0) {
                known = 1;
                valid = types[i].take(object, message);
            }
        if (type && strcmp(type, "refused") == 0) {
            known = 1;
            valid = take_refused(object, connects, message);
        }
    }
    cJSON_Delete(object);
    if (valid)
        return 0;
    memset(message, 0, sizeof(*message));
    return refuse_line(reason, known ? "a message has a wrong member"
                                     : "a line is no message");
}

/* ---- The configuration ---- */

static int refuse(char *reason, int error, const char *format, ...)
    __attribute__((format(printf, 3, 4)));

static int refuse(char *reason, int error, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(reason, SERVICE_REASON_CAP, format, arguments);
    va_end(arguments);
    errno = error;
    return -1;
}

/* The number that Linux on arm64 gives a STOPSIGNAL as Docker accepts it:
 * "SIGTERM", "TERM", "15", "SIGRTMIN+3"; 0 for anything else. The numbers of
 * macOS differ. */
static int linux_signal(const char *text)
{
    static const char *const names[] = {
        "HUP",  "INT",  "QUIT", "ILL",  "TRAP", "ABRT",   "BUS",  "FPE",
        "KILL", "USR1", "SEGV", "USR2", "PIPE", "ALRM",   "TERM", "STKFLT",
        "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU",   "URG",  "XCPU",
        "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR",   "SYS",
    };
    enum { RTMIN = 34, RTMAX = LINUX_SIGNAL_MAX };
    size_t digits = strspn(text, "0123456789");
    if (digits > 0) {
        int number = digits <= 2 && !text[digits] ? atoi(text) : 0;
        return number <= LINUX_SIGNAL_MAX ? number : 0;
    }
    if (strncasecmp(text, "SIG", 3) == 0)
        text += 3;
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++)
        if (strcasecmp(text, names[i]) == 0)
            return (int)i + 1;
    if (strcasecmp(text, "IOT") == 0)
        return 6;
    if (strcasecmp(text, "CLD") == 0)
        return 17;
    if (strcasecmp(text, "POLL") == 0)
        return 29;
    int from_min = strncasecmp(text, "RTMIN", 5) == 0;
    if (!from_min && strncasecmp(text, "RTMAX", 5) != 0)
        return 0;
    text += 5;
    int base = from_min ? RTMIN : RTMAX, offset = 0;
    if (*text) {
        digits = strspn(text + 1, "0123456789");
        if (*text != (from_min ? '+' : '-') || !digits || digits > 2 ||
            text[1 + digits])
            return 0;
        offset = atoi(text + 1);
    }
    return offset <= RTMAX - RTMIN ? base + (from_min ? offset : -offset) : 0;
}

/* Over the variables of env. */
static int merge(struct service_map *env, const struct service_map *over)
{
    for (size_t i = 0; i < over->count; i++)
        if (service_map_set(env, over->items[i].name,
                            over->items[i].value) != 0)
            return -1;
    return 0;
}

static int merge_image(struct service_map *env, const struct service_list *list)
{
    for (size_t i = 0; i < list->count; i++) {
        const char *equals = strchr(list->items[i], '=');
        /* Docker gives a process no such variable either. */
        if (!equals || equals == list->items[i])
            continue;
        char *name = strndup(list->items[i], (size_t)(equals - list->items[i]));
        int rc = name ? service_map_set(env, name, equals + 1) : -1;
        free(name);
        if (rc != 0)
            return -1;
    }
    return 0;
}

static void free_map(struct service_map *map)
{
    for (size_t i = 0; i < map->count; i++) {
        free(map->items[i].name);
        free(map->items[i].value);
    }
    free(map->items);
    *map = (struct service_map){ 0 };
}

static int add_text(cJSON *list, const char *text)
{
    cJSON *item = cJSON_CreateString(text);
    if (item && cJSON_AddItemToArray(list, item))
        return 0;
    cJSON_Delete(item);
    return -1;
}

static int add_environment(cJSON *object,
                           const struct service_definition *definition,
                           const struct service_image *image)
{
    cJSON *list = cJSON_AddArrayToObject(object, "env");
    struct service_map env = { 0 };
    int rc = !list || merge_image(&env, &image->env) != 0 ||
             merge(&env, &definition->env) != 0 ||
             merge(&env, &definition->secrets) != 0 ? -1 : 0;
    for (size_t i = 0; rc == 0 && i < env.count; i++) {
        char *text = NULL;
        if (asprintf(&text, "%s=%s", env.items[i].name, env.items[i].value) < 0)
            text = NULL;
        rc = text ? add_text(list, text) : -1;
        free(text);
    }
    free_map(&env);
    return rc;
}

static int add_connects(cJSON *object, const struct service_list *connects,
                        const uint16_t *ports)
{
    cJSON *list = cJSON_AddArrayToObject(object, "connects");
    for (size_t i = 0; i < connects->count; i++) {
        cJSON *entry = cJSON_CreateObject();
        if (!list || !entry ||
            !cJSON_AddStringToObject(entry, "name", connects->items[i]) ||
            !cJSON_AddNumberToObject(entry, "port", ports[i]) ||
            !cJSON_AddItemToArray(list, entry)) {
            cJSON_Delete(entry);
            return -1;
        }
    }
    return list ? 0 : -1;
}

static cJSON *config_object(const struct service_definition *definition,
                            const struct service_image *image,
                            const struct service_list *argv,
                            const uint16_t *target_ports, int stop_signal)
{
    cJSON *object = cJSON_CreateObject();
    cJSON *list = NULL;
    int ok = object && cJSON_AddStringToObject(object, "type", "config") &&
             cJSON_AddStringToObject(object, "name", definition->name) &&
             (list = cJSON_AddArrayToObject(object, "argv")) != NULL;
    for (size_t i = 0; ok && i < argv->count; i++)
        ok = add_text(list, argv->items[i]) == 0;
    ok = ok && add_environment(object, definition, image) == 0 &&
         cJSON_AddStringToObject(object, "user",
                                 image->user ? image->user : "") &&
         cJSON_AddStringToObject(object, "workdir",
                                 image->workdir ? image->workdir : "") &&
         cJSON_AddNumberToObject(object, "port", definition->port) &&
         (!definition->data_mount_point ||
          cJSON_AddStringToObject(object, "dataMount",
                                  definition->data_mount_point)) &&
         add_connects(object, &definition->connects, target_ports) == 0 &&
         (!stop_signal ||
          cJSON_AddNumberToObject(object, "stopSignal", stop_signal)) &&
         cJSON_AddNumberToObject(object, "stopGraceMs",
                                 SERVICE_GUEST_GRACE_MS);
    if (ok)
        return object;
    cJSON_Delete(object);
    return NULL;
}

int service_guest_config(const struct service_definition *definition,
                         const struct service_image *image,
                         const uint16_t *target_ports, char **text,
                         char reason[SERVICE_REASON_CAP])
{
    struct service_list argv;
    int stop_signal = 0;
    *text = NULL;
    if (image->stop_signal && image->stop_signal[0] &&
        !(stop_signal = linux_signal(image->stop_signal)))
        return refuse(reason, EINVAL, "the image has a STOPSIGNAL that is no "
                      "signal of Linux");
    if (service_image_argv(image, &definition->command, &definition->args,
                           &argv, reason, SERVICE_REASON_CAP) !=
        SERVICE_IMAGE_OK) {
        errno = EINVAL;
        return -1;
    }
    cJSON *object = config_object(definition, image, &argv, target_ports,
                                  stop_signal);
    service_list_free(&argv);
    char *line = object ? cJSON_PrintUnformatted(object) : NULL;
    cJSON_Delete(object);
    if (!line)
        return refuse(reason, ENOMEM, "out of memory");
    size_t length = strlen(line);
    size_t whole = length + sizeof(",\"timeMs\":253402300799999") - 1;
    if (whole > SERVICE_GUEST_CONFIG_MAX) {
        free(line);
        return refuse(reason, EMSGSIZE, "the command, its arguments and the "
                      "environment take %zu bytes as JSON, more than %d", whole,
                      SERVICE_GUEST_CONFIG_MAX);
    }
    line[length - 1] = '\0'; /* its closing brace */
    *text = line;
    return 0;
}

/* ---- The conversation ---- */

struct service_guest {
    int fd;
    const struct service_list *connects; /* the caller's */
    struct service_guest_events events;
    dispatch_source_t reader;
    dispatch_source_t writer; /* while output waits */
    unsigned sources;         /* that refer to fd and to this */
    int released;             /* by the owner */
    int closed;
    int greeted, configured, ready, over;
    unsigned asked;           /* questions for ports without an answer */
    char line[SERVICE_GUEST_LINE_MAX + 1];
    size_t used;
    char *output;             /* output_used bytes that wait */
    size_t output_used;
    size_t config_left;       /* up to the end of the configuration */
};

static void free_if_unused(struct service_guest *guest)
{
    if (guest->sources > 0 || !guest->released)
        return;
    free(guest->output);
    free(guest);
}

static void release_source(void *context)
{
    struct service_guest *guest = context;
    if (--guest->sources > 0)
        return;
    close(guest->fd);
    free_if_unused(guest);
}

static void cancel_source(dispatch_source_t *source)
{
    if (!*source)
        return;
    dispatch_source_cancel(*source);
    dispatch_release(*source);
    *source = NULL;
}

static void hang_up(struct service_guest *guest)
{
    if (guest->closed)
        return;
    guest->closed = 1;
    /* The descriptor itself is closed a moment later, when the sources let go
     * of it. This drops what lies unread at once. */
    shutdown(guest->fd, SHUT_RDWR);
    cancel_source(&guest->writer);
    cancel_source(&guest->reader);
}

void service_guest_close(struct service_guest *guest)
{
    if (!guest)
        return;
    guest->released = 1;
    hang_up(guest);
    free_if_unused(guest);
}

/* Nothing more is reported of the guest. */
static void end(struct service_guest *guest, const char *reason)
{
    guest->over = 1;
    guest->events.ended(guest->events.context, reason);
}

/* NULL when message may come now, otherwise what is wrong. */
/* What was not even written cannot have begun a service. */
static int has_config(const struct service_guest *guest)
{
    return guest->configured && guest->config_left == 0;
}

static const char *out_of_turn(const struct service_guest *guest,
                               const struct service_guest_message *message)
{
    if (guest->over)
        return "the guest speaks after its end";
    if (!guest->greeted)
        return message->type == SERVICE_GUEST_HELLO
                   ? NULL : "the guest does not begin with hello";
    switch (message->type) {
    case SERVICE_GUEST_HELLO:
        return "the guest says hello again";
    case SERVICE_GUEST_READY:
        return has_config(guest) && !guest->ready
                   ? NULL : "the guest is ready at a wrong time";
    case SERVICE_GUEST_EXITED:
        return has_config(guest) ? NULL : "a service ended that never began";
    case SERVICE_GUEST_PORTS:
        return guest->asked ? NULL : "the guest names ports without a question";
    case SERVICE_GUEST_REFUSED:
        return has_config(guest)
                   ? NULL : "the guest refuses connections before it has targets";
    case SERVICE_GUEST_FAILED:
        return NULL;
    }
    return "a message is unknown";
}

static void take_line(struct service_guest *guest, size_t length)
{
    struct service_guest_message message;
    const char *wrong = NULL;
    if (service_guest_parse(guest->line, length, guest->connects, &message,
                            &wrong) == 0)
        wrong = out_of_turn(guest, &message);
    if (wrong) {
        char reason[160];
        snprintf(reason, sizeof(reason), "the guest broke the protocol: %s",
                 wrong);
        if (!guest->over)
            end(guest, reason);
        hang_up(guest);
        return;
    }
    guest->greeted = 1;
    guest->ready |= message.type == SERVICE_GUEST_READY;
    guest->asked -= message.type == SERVICE_GUEST_PORTS;
    guest->over = message.type == SERVICE_GUEST_FAILED ||
                  message.type == SERVICE_GUEST_EXITED;
    guest->events.said(guest->events.context, &message);
}

/* The bytes of the guest are always read, whatever they are worth: some KiB
 * that lie unread stop every connection of its VM. */
static void read_lines(struct service_guest *guest, unsigned reads)
{
    while (!guest->closed && reads-- > 0) {
        ssize_t count = read(guest->fd, guest->line + guest->used,
                             sizeof(guest->line) - guest->used);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0 && errno == EAGAIN)
            return;
        if (count <= 0) {
            if (!guest->over)
                end(guest, "the guest closed its control connection");
            /* With the end of input the source would fire for ever. */
            hang_up(guest);
            return;
        }
        guest->used += (size_t)count;
        char *newline;
        while (!guest->closed &&
               (newline = memchr(guest->line, '\n', guest->used))) {
            size_t length = (size_t)(newline - guest->line);
            take_line(guest, length);
            guest->used -= length + 1;
            memmove(guest->line, newline + 1, guest->used);
        }
        if (!guest->closed && guest->used == sizeof(guest->line))
            take_line(guest, guest->used); /* too long, whatever follows */
    }
}

void service_guest_drain(struct service_guest *guest)
{
    if (guest)
        read_lines(guest, UINT_MAX);
}

/* The source fires again for what is left: a guest that never stops speaking
 * must not keep the main queue to itself. */
static void read_event(void *context)
{
    read_lines(context, READS_PER_TURN);
}

/* Sends what waits as far as the guest takes it. */
static void write_event(void *context)
{
    struct service_guest *guest = context;
    size_t sent = 0;
    while (!guest->closed && sent < guest->output_used) {
        ssize_t count = write(guest->fd, guest->output + sent,
                              guest->output_used - sent);
        if (count < 0 && errno == EINTR)
            continue;
        if (count < 0 && errno == EAGAIN)
            break;
        if (count < 0) {
            sent = guest->output_used; /* the reader finds the end */
            break;
        }
        sent += (size_t)count;
        guest->config_left -= (size_t)count < guest->config_left
                                  ? (size_t)count : guest->config_left;
    }
    guest->output_used -= sent;
    memmove(guest->output, guest->output + sent, guest->output_used);
    if (guest->output_used == 0)
        cancel_source(&guest->writer);
}

static dispatch_source_t open_source(struct service_guest *guest,
                                     dispatch_source_type_t type,
                                     dispatch_function_t handler)
{
    dispatch_source_t source = dispatch_source_create(
        type, (uintptr_t)guest->fd, 0, dispatch_get_main_queue());
    if (!source)
        return NULL;
    guest->sources++;
    dispatch_set_context(source, guest);
    dispatch_source_set_event_handler_f(source, handler);
    dispatch_source_set_cancel_handler_f(source, release_source);
    dispatch_resume(source);
    return source;
}

static void send_text(struct service_guest *guest, const char *format, ...)
    __attribute__((format(printf, 2, 3)));

static void send_text(struct service_guest *guest, const char *format, ...)
{
    if (guest->closed)
        return;
    char *text = NULL;
    va_list arguments;
    va_start(arguments, format);
    int length = vasprintf(&text, format, arguments);
    va_end(arguments);
    char *output = length < 0 ? NULL :
        realloc(guest->output, guest->output_used + (size_t)length);
    if (output) {
        guest->output = output;
        memcpy(output + guest->output_used, text, (size_t)length);
        guest->output_used += (size_t)length;
        if (!guest->writer)
            guest->writer = open_source(guest, DISPATCH_SOURCE_TYPE_WRITE,
                                        write_event);
    }
    if (length >= 0)
        free(text);
    /* A guest that misses a message cannot be led any more. */
    if (!output || !guest->writer)
        hang_up(guest);
}

static long long now_ms(void)
{
    return (long long)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000);
}

struct service_guest *service_guest_open(
    int fd, const struct service_list *connects,
    const struct service_guest_events *events)
{
    struct service_guest *guest = calloc(1, sizeof(*guest));
    int flags = fcntl(fd, F_GETFL);
    if (guest && flags >= 0 && fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0) {
        guest->fd = fd;
        guest->connects = connects;
        guest->events = *events;
        guest->reader = open_source(guest, DISPATCH_SOURCE_TYPE_READ,
                                    read_event);
        if (guest->reader)
            return guest;
    }
    free(guest);
    close(fd);
    return NULL;
}

void service_guest_configure(struct service_guest *guest, const char *config)
{
    guest->configured = 1;
    send_text(guest, "%s,\"timeMs\":%lld}\n", config, now_ms());
    guest->config_left = guest->output_used;
}

void service_guest_ask_ports(struct service_guest *guest)
{
    guest->asked++;
    send_text(guest, "{\"type\":\"ports\"}\n");
}

void service_guest_send_time(struct service_guest *guest)
{
    if (guest->configured)
        send_text(guest, "{\"type\":\"time\",\"timeMs\":%lld}\n", now_ms());
}

void service_guest_stop(struct service_guest *guest)
{
    send_text(guest, "{\"type\":\"stop\"}\n");
}
