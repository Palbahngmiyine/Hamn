#include "core/yaml_scan.h"

#include <errno.h>
#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define PROFILE_KIND_SERVICE_NAME "Service"

int profile_name_valid(const char *name)
{
    if (!name || !name[0] || strlen(name) >= PROFILE_NAME_CAP)
        return 0;
    /* Not isalnum, which asks the locale. */
    static const char allowed[] = "abcdefghijklmnopqrstuvwxyz"
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    if (name[strspn(name, allowed)])
        return 0;
    return strcmp(name, ".") != 0 && strcmp(name, "..") != 0 &&
           strcmp(name, "cache") != 0;
}

int profile_parse_positive(const char *text, unsigned *out)
{
    if (!text || !*text || text[0] == '-')
        return -1;
    char *end = NULL;
    errno = 0;
    unsigned long value = strtoul(text, &end, 10);
    if (errno || !end || *end || value == 0 || value > UINT_MAX)
        return -1;
    *out = (unsigned)value;
    return 0;
}

int profile_path_within(const char *base, const char *path)
{
    size_t length = strlen(base);
    return strncmp(base, path, length) == 0 &&
        (base[length - 1] == '/' || path[length] == '\0' || path[length] == '/');
}

void yaml_fail(struct yaml_parse *parse, const char *format, ...)
{
    if (parse->error[0])
        return;
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(parse->error, sizeof(parse->error), format, arguments);
    va_end(arguments);
    /* A reason can quote a key of the file and is shown on a terminal. */
    for (unsigned char *cursor = (unsigned char *)parse->error; *cursor;
         cursor++) {
        if (*cursor < 0x20 || *cursor > 0x7e)
            *cursor = '?';
    }
}

void reason_set(char *reason, const char *text)
{
    if (reason)
        snprintf(reason, PROFILE_REASON_CAP, "%s", text);
}

static int yaml_event_forbidden(struct yaml_parse *parse,
                                const yaml_event_t *event)
{
    switch (event->type) {
    case YAML_ALIAS_EVENT:
        yaml_fail(parse, "YAML aliases are not supported");
        return 1;
    case YAML_SCALAR_EVENT:
        if (event->data.scalar.anchor || event->data.scalar.tag) {
            yaml_fail(parse, "YAML anchors and tags are not supported");
            return 1;
        }
        return 0;
    case YAML_SEQUENCE_START_EVENT:
        if (event->data.sequence_start.anchor || event->data.sequence_start.tag) {
            yaml_fail(parse, "YAML anchors and tags are not supported");
            return 1;
        }
        return 0;
    case YAML_MAPPING_START_EVENT:
        if (event->data.mapping_start.anchor || event->data.mapping_start.tag) {
            yaml_fail(parse, "YAML anchors and tags are not supported");
            return 1;
        }
        return 0;
    default:
        return 0;
    }
}

int yaml_next(struct yaml_parse *parse, yaml_event_t *event)
{
    memset(event, 0, sizeof(*event));
    if (!yaml_parser_parse(&parse->parser, event)) {
        const char *problem = parse->parser.problem ?
            parse->parser.problem : "invalid YAML";
        yaml_fail(parse, "%s at line %zu", problem,
                  parse->parser.problem_mark.line + 1);
        return -1;
    }
    if (yaml_event_forbidden(parse, event)) {
        yaml_event_delete(event);
        return -1;
    }
    return 0;
}

int profile_path_normalized(const char *path, int allow_root)
{
    if (!path || path[0] != '/' || (!allow_root && strcmp(path, "/") == 0))
        return 0;
    const char *part = path + 1;
    while (*part) {
        const char *end = strchr(part, '/');
        size_t length = end ? (size_t)(end - part) : strlen(part);
        if (length == 0 || (length == 1 && part[0] == '.') ||
            (length == 2 && part[0] == '.' && part[1] == '.') ||
            memchr(part, '\n', length) || memchr(part, '\r', length))
            return 0;
        if (!end)
            break;
        part = end + 1;
    }
    return 1;
}

/* One key of the root mapping and the scalar beside it. */
static void scan_root_pair(struct profile_yaml_root *root, const char *key,
                           const char *value)
{
    if (strcmp(key, "kind") == 0 && !root->has_kind) {
        root->has_kind = 1;
        root->kind = strcmp(value, PROFILE_KIND_SERVICE_NAME) == 0 ?
            PROFILE_KIND_SERVICE : PROFILE_KIND_DOCKER;
        root->is_docker = strcmp(value, PROFILE_DEFINITION_KIND) == 0;
    } else if (strcmp(key, "cpus") == 0) {
        (void)profile_parse_positive(value, &root->cpus);
    } else if (strcmp(key, "memoryMiB") == 0) {
        (void)profile_parse_positive(value, &root->mem_mib);
    }
}

/* Walks the events of a document. Iterative: the depth of the text costs no
 * stack. */
static int scan_document(struct yaml_parse *parse,
                         struct profile_yaml_root *root)
{
    int depth = 0, documents = 0, root_is_mapping = 0, expects_key = 0;
    char key[64] = "";
    for (;;) {
        yaml_event_t event;
        if (yaml_next(parse, &event) != 0)
            return -1;
        int failed = 0, ended = 0, node = 0;
        switch (event.type) {
        case YAML_STREAM_END_EVENT:
            ended = 1;
            break;
        case YAML_DOCUMENT_START_EVENT:
            if (event.data.document_start.tag_directives.start !=
                event.data.document_start.tag_directives.end) {
                yaml_fail(parse, "YAML tag directives are not supported");
                failed = 1;
            } else if (documents++ > 0) {
                failed = 1;
            }
            break;
        case YAML_MAPPING_START_EVENT:
        case YAML_SEQUENCE_START_EVENT:
            if (depth == 0)
                root_is_mapping = expects_key =
                    event.type == YAML_MAPPING_START_EVENT;
            node = depth == 1;
            if (++depth > PROFILE_YAML_DEPTH) {
                yaml_fail(parse, "the YAML is nested too deeply at line %zu",
                          event.start_mark.line + 1);
                failed = 1;
            }
            if (node)
                key[0] = '\0';
            break;
        case YAML_MAPPING_END_EVENT:
        case YAML_SEQUENCE_END_EVENT:
            depth--;
            break;
        case YAML_SCALAR_EVENT: {
            node = depth == 1;
            const char *text = (const char *)event.data.scalar.value;
            size_t length = event.data.scalar.length;
            int usable = length < sizeof(key) && !memchr(text, '\0', length);
            if (node && root_is_mapping && expects_key)
                snprintf(key, sizeof(key), "%s", usable ? text : "");
            else if (node && root_is_mapping && usable)
                scan_root_pair(root, key, text);
            break;
        }
        default:
            break;
        }
        if (node)
            expects_key = !expects_key;
        yaml_event_delete(&event);
        if (failed)
            return -1;
        if (ended)
            return documents == 1 ? 0 : -1;
    }
}

int profile_yaml_scan(const char *text, size_t length,
                      struct profile_yaml_root *root,
                      char reason[PROFILE_REASON_CAP])
{
    memset(root, 0, sizeof(*root));
    struct yaml_parse parse;
    memset(&parse, 0, sizeof(parse));
    if (!yaml_parser_initialize(&parse.parser)) {
        reason_set(reason, strerror(ENOMEM));
        errno = ENOMEM;
        return -1;
    }
    yaml_parser_set_input_string(&parse.parser, (const unsigned char *)text,
                                 length);
    int rc = scan_document(&parse, root);
    int error = parse.parser.error == YAML_MEMORY_ERROR ? ENOMEM : EINVAL;
    yaml_parser_delete(&parse.parser);
    if (rc == 0)
        return 0;
    if (error == ENOMEM)
        reason_set(reason, strerror(ENOMEM));
    else
        reason_set(reason, parse.error[0] ? parse.error :
                   "expected exactly one YAML configuration document");
    errno = error;
    return -1;
}

const char *profile_setting_key(enum profile_setting setting)
{
    static const char *const keys[PROFILE_SETTING_COUNT] = {
        [PROFILE_SETTING_CPUS] = "cpus",
        [PROFILE_SETTING_MEMORY_MIB] = "memoryMiB",
        [PROFILE_SETTING_DISK_GIB] = "diskGiB",
        [PROFILE_SETTING_MOUNT_HOME] = "mountHome",
        [PROFILE_SETTING_HOME_READ_ONLY] = "homeReadOnly",
        [PROFILE_SETTING_MOUNT_INOTIFY] = "mountInotify",
        [PROFILE_SETTING_DOCKER_DAEMON_JSON] = "docker.daemonJson",
        [PROFILE_SETTING_ROSETTA] = "rosetta",
        [PROFILE_SETTING_NESTED_VIRTUALIZATION] = "nestedVirtualization",
        [PROFILE_SETTING_SSH_AGENT] = "sshAgent",
        [PROFILE_SETTING_MOUNTS] = "mounts",
        [PROFILE_SETTING_PROVISION] = "provision",
    };
    return (unsigned)setting < PROFILE_SETTING_COUNT ? keys[setting] : NULL;
}
