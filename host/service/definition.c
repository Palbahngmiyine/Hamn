#include "service/definition.h"

#include <CommonCrypto/CommonDigest.h>
#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <limits.h>
#include <netinet/in.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#include <yaml.h>

#include "core/lifecycle.h"
#include "core/log.h"
#include "service/definition_internal.h"
#include "util/fs.h"
#include "util/proc.h"

/* The symbols have a prefix because other files have a `fail` of their own. */
#define fail(...) service_fail(__VA_ARGS__)
#define no_memory(reason) service_no_memory(reason)

#define CONFIG_FILE "config.yaml"
#define LOCK_POLL_US (100 * 1000)

/* ---- The table ---- */

#define AT(member) offsetof(struct service_definition, member)
#define REQUIRED SERVICE_FIELD_REQUIRED
#define STORED SERVICE_FIELD_STORED
#define SHOWN SERVICE_FIELD_SHOWN
#define PROFILE_NAME_PATTERN "^[A-Za-z0-9_-]+$"
/* A name that a shell can export. */
#define VARIABLE_PATTERN "^[A-Za-z_][A-Za-z0-9_]*$"
/* Some images read names such as discovery.type. No '=': it ends the name. */
#define ENV_PATTERN "^[A-Za-z_][A-Za-z0-9_.-]*$"

static const char *const protocols[] = { "http", "tcp", NULL };

/* The order of the file. The fields of a mapping follow it directly. */
enum {
    FIELD_IMAGE,
    FIELD_IMAGE_PROFILE,
    FIELD_BUILD,
    FIELD_BUILD_CONTEXT,
    FIELD_BUILD_DOCKERFILE,
    FIELD_BUILD_ARGS,
    FIELD_BUILD_SECRETS,
    FIELD_IMAGE_REFERENCE,
    FIELD_COMMAND,
    FIELD_ARGS,
    FIELD_PORT,
    FIELD_LISTEN,
    FIELD_PROTOCOL,
    FIELD_IDLE_SECONDS,
    FIELD_CPUS,
    FIELD_MEMORY_MIB,
    FIELD_ROOT_GIB,
    FIELD_DATA,
    FIELD_DATA_MOUNT_POINT,
    FIELD_DATA_GIB,
    FIELD_CONNECTS,
    FIELD_ENV,
    FIELD_SECRET_ENV,
    FIELD_AT_LOGIN,
    FIELD_STORED,
    FIELD_STORED_IMAGE_ID,
    FIELD_STORED_ROOT_DISK,
    FIELD_STORED_SECRETS,
    FIELD_COUNT,
};
_Static_assert(FIELD_COUNT == SERVICE_FIELDS && SERVICE_FIELDS <= 32,
               "one entry and one bit of a difference for each field");

const struct service_field service_fields[SERVICE_FIELDS] = {
    [FIELD_IMAGE] = { "image", SERVICE_FIELD_OBJECT, REQUIRED,
                      0, 0, 0, NULL, NULL, 0 },
    [FIELD_IMAGE_PROFILE] = { "image.profile", SERVICE_FIELD_TEXT,
                              REQUIRED | SHOWN, 1, PROFILE_NAME_CAP - 1, 0,
                              PROFILE_NAME_PATTERN, NULL, AT(image_profile) },
    [FIELD_BUILD] = { "image.build", SERVICE_FIELD_OBJECT, 0,
                      0, 0, 0, NULL, NULL, 0 },
    [FIELD_BUILD_CONTEXT] = { "image.build.context", SERVICE_FIELD_TEXT,
                              REQUIRED | SHOWN, 1, PROFILE_PATH_CAP - 1, 0,
                              NULL, NULL, AT(build_context) },
    [FIELD_BUILD_DOCKERFILE] = { "image.build.dockerfile", SERVICE_FIELD_TEXT,
                                 SHOWN, 1, PROFILE_PATH_CAP - 1, 0,
                                 NULL, NULL, AT(build_dockerfile) },
    [FIELD_BUILD_ARGS] = { "image.build.args", SERVICE_FIELD_MAP, 0,
                           0, 64, 4096, VARIABLE_PATTERN, NULL,
                           AT(build_args) },
    [FIELD_BUILD_SECRETS] = { "image.build.secrets", SERVICE_FIELD_LIST, SHOWN,
                              0, 64, SERVICE_MAP_NAME_MAX, VARIABLE_PATTERN,
                              NULL, AT(build_secrets) },
    /* Never starts with '-', which a command would take as an option. */
    [FIELD_IMAGE_REFERENCE] = { "image.reference", SERVICE_FIELD_TEXT, SHOWN,
                                1, 512, 0, "^[A-Za-z0-9][A-Za-z0-9._/:@-]*$",
                                NULL, AT(image_reference) },
    [FIELD_COMMAND] = { "command", SERVICE_FIELD_LIST, 0,
                        0, 256, 16384, NULL, NULL, AT(command) },
    [FIELD_ARGS] = { "args", SERVICE_FIELD_LIST, 0,
                     0, 256, 16384, NULL, NULL, AT(args) },
    [FIELD_PORT] = { "port", SERVICE_FIELD_NUMBER, REQUIRED | SHOWN,
                     1, 65535, 0, NULL, NULL, AT(port) },
    [FIELD_LISTEN] = { "listen", SERVICE_FIELD_TEXT, SHOWN, 1, 15, 0,
                       "^(127\\.0\\.0\\.1|\\[::1\\]):[1-9][0-9]{0,4}$",
                       NULL, AT(listen) },
    [FIELD_PROTOCOL] = { "protocol", SERVICE_FIELD_WORD, SHOWN,
                         0, 0, 0, NULL, protocols, AT(protocol) },
    [FIELD_IDLE_SECONDS] = { "idleSeconds", SERVICE_FIELD_NUMBER, SHOWN,
                             10, 31536000, 0, NULL, NULL, AT(idle_seconds) },
    [FIELD_CPUS] = { "cpus", SERVICE_FIELD_NUMBER, REQUIRED | SHOWN,
                     1, 256, 0, NULL, NULL, AT(cpus) },
    [FIELD_MEMORY_MIB] = { "memoryMiB", SERVICE_FIELD_NUMBER,
                           REQUIRED | SHOWN, 128, 1048576, 0,
                           NULL, NULL, AT(mem_mib) },
    /* Both disks: SERVICE_IMAGE_GIB_MAX of service/image.h. */
    [FIELD_ROOT_GIB] = { "rootGiB", SERVICE_FIELD_NUMBER, REQUIRED | SHOWN,
                         1, 1024, 0, NULL, NULL, AT(root_gib) },
    [FIELD_DATA] = { "data", SERVICE_FIELD_OBJECT, 0,
                     0, 0, 0, NULL, NULL, 0 },
    [FIELD_DATA_MOUNT_POINT] = { "data.mountPoint", SERVICE_FIELD_TEXT,
                                 REQUIRED | SHOWN, 2, PROFILE_PATH_CAP - 1, 0,
                                 "^/", NULL, AT(data_mount_point) },
    [FIELD_DATA_GIB] = { "data.sizeGiB", SERVICE_FIELD_NUMBER,
                         REQUIRED | SHOWN, 1, 1024, 0,
                         NULL, NULL, AT(data_gib) },
    /* As many as hamn-init takes (INIT_TARGETS_MAX). */
    [FIELD_CONNECTS] = { "connects", SERVICE_FIELD_LIST, SHOWN,
                         0, 32, PROFILE_NAME_CAP - 1, PROFILE_NAME_PATTERN,
                         NULL, AT(connects) },
    [FIELD_ENV] = { "env", SERVICE_FIELD_MAP, 0,
                    0, 256, 16384, ENV_PATTERN, NULL, AT(env) },
    [FIELD_SECRET_ENV] = { "secretEnv", SERVICE_FIELD_LIST, SHOWN,
                           0, 64, SERVICE_MAP_NAME_MAX, VARIABLE_PATTERN,
                           NULL, AT(secret_env) },
    [FIELD_AT_LOGIN] = { "atLogin", SERVICE_FIELD_BOOLEAN, SHOWN,
                         0, 0, 0, NULL, NULL, AT(at_login) },
    [FIELD_STORED] = { "stored", SERVICE_FIELD_OBJECT, REQUIRED | STORED,
                       0, 0, 0, NULL, NULL, 0 },
    [FIELD_STORED_IMAGE_ID] = { "stored.imageId", SERVICE_FIELD_TEXT,
                                REQUIRED | STORED, 71, 71, 0,
                                "^sha256:[0-9a-f]{64}$", NULL, AT(image_id) },
    [FIELD_STORED_ROOT_DISK] = { "stored.rootDisk", SERVICE_FIELD_TEXT,
                                 REQUIRED | STORED, 10, 73, 0,
                                 "^" SERVICE_ROOT_DISK_PREFIX
                                 "[A-Za-z0-9-]{1,64}\\.img$",
                                 NULL, AT(root_disk) },
    [FIELD_STORED_SECRETS] = { "stored.secrets", SERVICE_FIELD_MAP, STORED,
                               0, 64, 16384, VARIABLE_PATTERN, NULL,
                               AT(secrets) },
};

/* ---- What a pattern of the table accepts ---- */

#define UPPER "ABCDEFGHIJKLMNOPQRSTUVWXYZ"
#define LOWER "abcdefghijklmnopqrstuvwxyz"
#define DIGITS "0123456789"
#define LETTERS UPPER LOWER

/* One byte of first and then none that is not in rest. */
static int is_word(const char *text, const char *first, const char *rest)
{
    return text[0] && strchr(first, text[0]) &&
           !text[1 + strspn(text + 1, rest)];
}

static int is_profile_name(const char *text)
{
    return is_word(text, LETTERS DIGITS "_-", LETTERS DIGITS "_-");
}

static int is_variable(const char *text)
{
    return is_word(text, LETTERS "_", LETTERS DIGITS "_");
}

static int is_env_name(const char *text)
{
    return is_word(text, LETTERS "_", LETTERS DIGITS "_.-");
}

static int is_reference(const char *text)
{
    return is_word(text, LETTERS DIGITS, LETTERS DIGITS "._/:@-");
}

static int is_listen(const char *text)
{
    static const char *const hosts[] = { "127.0.0.1:", "[::1]:" };
    for (size_t index = 0; index < 2; index++) {
        size_t length = strlen(hosts[index]);
        if (strncmp(text, hosts[index], length) == 0)
            return is_word(text + length, "123456789", DIGITS) &&
                   strlen(text + length) <= 5;
    }
    return 0;
}

static int is_absolute(const char *text)
{
    return text[0] == '/';
}

static int is_image_id(const char *text)
{
    static const char prefix[] = "sha256:";
    size_t length = sizeof(prefix) - 1;
    return strncmp(text, prefix, length) == 0 &&
           strspn(text + length, DIGITS "abcdef") == 64 && !text[length + 64];
}

static int is_root_disk(const char *text)
{
    size_t length = strlen(SERVICE_ROOT_DISK_PREFIX);
    if (strncmp(text, SERVICE_ROOT_DISK_PREFIX, length) != 0)
        return 0;
    size_t id = strspn(text + length, LETTERS DIGITS "-");
    return id >= 1 && id <= 64 && strcmp(text + length + id, ".img") == 0;
}

/* The same as the pattern of each entry of service_fields, which stays the
 * text that a schema prints: Windows has no regcomp. An entry here for each
 * pattern there and for no other; test_service_patterns.c compares them. */
static int (*const matchers[SERVICE_FIELDS])(const char *text) = {
    [FIELD_IMAGE_PROFILE] = is_profile_name,
    [FIELD_BUILD_ARGS] = is_variable,
    [FIELD_BUILD_SECRETS] = is_variable,
    [FIELD_IMAGE_REFERENCE] = is_reference,
    [FIELD_LISTEN] = is_listen,
    [FIELD_DATA_MOUNT_POINT] = is_absolute,
    [FIELD_CONNECTS] = is_profile_name,
    [FIELD_ENV] = is_env_name,
    [FIELD_SECRET_ENV] = is_variable,
    [FIELD_STORED_IMAGE_ID] = is_image_id,
    [FIELD_STORED_ROOT_DISK] = is_root_disk,
    [FIELD_STORED_SECRETS] = is_variable,
};

int service_field_matches(size_t field, const char *text)
{
    return !matchers[field] || matchers[field](text);
}

/* The member of a definition that a field describes. */
static void *member(struct service_definition *definition,
                    const struct service_field *field)
{
    return (char *)definition + field->offset;
}

static const void *value_of(const struct service_definition *definition,
                            const struct service_field *field)
{
    return (const char *)definition + field->offset;
}

/* The part of a key below its mapping, and the length of the mapping's own
 * key: "context" and 11 for "image.build.context". */
static const char *last_part(const char *key, size_t *parent_length)
{
    const char *dot = strrchr(key, '.');
    *parent_length = dot ? (size_t)(dot - key) : 0;
    return dot ? dot + 1 : key;
}

static int is_child(const struct service_field *field, const char *parent)
{
    size_t length;
    (void)last_part(field->key, &length);
    return length == strlen(parent) &&
           strncmp(field->key, parent, length) == 0;
}

/* ---- Reasons ---- */

int service_fail(char *reason, int error, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(reason, SERVICE_REASON_CAP, format, arguments);
    va_end(arguments);
    /* It can quote a key or a path and is shown on a terminal. */
    for (unsigned char *cursor = (unsigned char *)reason; *cursor; cursor++) {
        if (*cursor < 0x20 || *cursor > 0x7e)
            *cursor = '?';
    }
    errno = error;
    return -1;
}

int service_no_memory(char *reason)
{
    return fail(reason, ENOMEM, "%s", strerror(ENOMEM));
}

/* ---- Values ---- */

/* strdup, which is not in C11. */
static char *copy_text(const char *text)
{
    size_t size = strlen(text) + 1;
    char *copy = malloc(size);
    return copy ? memcpy(copy, text, size) : NULL;
}

/* Whether two ASCII texts are equal apart from the case of letters. */
static int equal_without_case(const char *a, const char *b)
{
    for (;; a++, b++) {
        char left = *a >= 'A' && *a <= 'Z' ? (char)(*a + ('a' - 'A')) : *a;
        char right = *b >= 'A' && *b <= 'Z' ? (char)(*b + ('a' - 'A')) : *b;
        if (left != right)
            return 0;
        if (!left)
            return 1;
    }
}

void service_list_free(struct service_list *list)
{
    for (size_t index = 0; index < list->count; index++)
        free(list->items[index]);
    free(list->items);
    memset(list, 0, sizeof(*list));
}

static void map_free(struct service_map *map)
{
    for (size_t index = 0; index < map->count; index++) {
        free(map->items[index].name);
        free(map->items[index].value);
    }
    free(map->items);
    memset(map, 0, sizeof(*map));
}

/* Takes text; frees it when there is no memory for the entry. */
static int list_take(struct service_list *list, char *text)
{
    char **items = text ? realloc(list->items, (list->count + 1) *
                                  sizeof(*items)) : NULL;
    if (!items) {
        free(text);
        return -1;
    }
    items[list->count++] = text;
    list->items = items;
    return 0;
}

static int list_has(const struct service_list *list, const char *text)
{
    for (size_t index = 0; index < list->count; index++) {
        if (strcmp(list->items[index], text) == 0)
            return 1;
    }
    return 0;
}

static struct service_pair *map_find(const struct service_map *map,
                                     const char *name)
{
    for (size_t index = 0; index < map->count; index++) {
        if (strcmp(map->items[index].name, name) == 0)
            return &map->items[index];
    }
    return NULL;
}

const char *service_map_get(const struct service_map *map, const char *name)
{
    const struct service_pair *pair = map_find(map, name);
    return pair ? pair->value : NULL;
}

int service_map_set(struct service_map *map, const char *name,
                    const char *value)
{
    char *copy = copy_text(value);
    if (!copy)
        return -1;
    struct service_pair *found = map_find(map, name);
    if (found) {
        free(found->value);
        found->value = copy;
        return 0;
    }
    char *key = copy_text(name);
    struct service_pair *items = key ?
        realloc(map->items, (map->count + 1) * sizeof(*items)) : NULL;
    if (!items) {
        free(key);
        free(copy);
        return -1;
    }
    map->items = items;
    size_t at = map->count++;
    for (; at > 0 && strcmp(items[at - 1].name, name) > 0; at--)
        items[at] = items[at - 1];
    items[at] = (struct service_pair){ .name = key, .value = copy };
    return 0;
}

void service_definition_free(struct service_definition *definition)
{
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        if (field->type == SERVICE_FIELD_TEXT)
            free(*(char **)member(definition, field));
        else if (field->type == SERVICE_FIELD_LIST)
            service_list_free(member(definition, field));
        else if (field->type == SERVICE_FIELD_MAP)
            map_free(member(definition, field));
    }
    memset(definition, 0, sizeof(*definition));
}

static int lists_differ(const struct service_list *a,
                        const struct service_list *b)
{
    if (a->count != b->count)
        return 1;
    for (size_t index = 0; index < a->count; index++) {
        if (strcmp(a->items[index], b->items[index]) != 0)
            return 1;
    }
    return 0;
}

static int maps_differ(const struct service_map *a, const struct service_map *b)
{
    if (a->count != b->count)
        return 1;
    for (size_t index = 0; index < a->count; index++) {
        if (strcmp(a->items[index].name, b->items[index].name) != 0 ||
            strcmp(a->items[index].value, b->items[index].value) != 0)
            return 1;
    }
    return 0;
}

static int fields_differ(const struct service_field *field, const void *a,
                         const void *b)
{
    switch (field->type) {
    case SERVICE_FIELD_NUMBER:
        return *(const unsigned *)a != *(const unsigned *)b;
    case SERVICE_FIELD_BOOLEAN:
        return !*(const int *)a != !*(const int *)b;
    case SERVICE_FIELD_WORD:
        return *(const enum service_protocol *)a !=
               *(const enum service_protocol *)b;
    case SERVICE_FIELD_TEXT: {
        const char *left = *(char *const *)a, *right = *(char *const *)b;
        return !left != !right || (left && strcmp(left, right) != 0);
    }
    case SERVICE_FIELD_LIST:
        return lists_differ(a, b);
    case SERVICE_FIELD_MAP:
        return maps_differ(a, b);
    case SERVICE_FIELD_OBJECT:
        break;
    }
    return 0;
}

uint32_t service_definition_diff(const struct service_definition *a,
                                 const struct service_definition *b)
{
    uint32_t changes = 0;
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        if (fields_differ(field, value_of(a, field), value_of(b, field)))
            changes |= UINT32_C(1) << index;
    }
    return changes;
}

/* Whether the setting is there: an absent one is not written. */
static int field_present(const struct service_definition *definition,
                         size_t index)
{
    const struct service_field *field = &service_fields[index];
    const void *value = value_of(definition, field);
    switch (field->type) {
    case SERVICE_FIELD_NUMBER:
        return *(const unsigned *)value != 0;
    case SERVICE_FIELD_BOOLEAN:
        return 1;
    case SERVICE_FIELD_WORD:
        return *(const enum service_protocol *)value != SERVICE_PROTOCOL_NONE;
    case SERVICE_FIELD_TEXT:
        return *(char *const *)value != NULL;
    case SERVICE_FIELD_LIST:
        return ((const struct service_list *)value)->count != 0;
    case SERVICE_FIELD_MAP:
        return ((const struct service_map *)value)->count != 0;
    case SERVICE_FIELD_OBJECT:
        for (size_t child = 0; child < SERVICE_FIELDS; child++) {
            if (is_child(&service_fields[child], field->key) &&
                field_present(definition, child))
                return 1;
        }
    }
    return 0;
}

/* ---- Rules that relate settings, or that no pattern can say ---- */

int service_address_split(const char *text, char host[16], uint16_t *port,
                          int *is_ipv6)
{
    static const struct {
        const char *prefix, *host;
    } hosts[] = {
        { "127.0.0.1:", "127.0.0.1" },
        { "[::1]:", "::1" },
    };
    for (size_t index = 0; index < sizeof(hosts) / sizeof(hosts[0]); index++) {
        size_t length = strlen(hosts[index].prefix);
        if (strncmp(text, hosts[index].prefix, length) != 0)
            continue;
        const char *digits = text + length;
        size_t count = strspn(digits, "0123456789");
        if (count == 0 || count > 5 || digits[count] || digits[0] == '0')
            break;
        unsigned long number = strtoul(digits, NULL, 10);
        if (number > 65535)
            break;
        snprintf(host, 16, "%s", hosts[index].host);
        *port = (uint16_t)number;
        *is_ipv6 = index == 1;
        return 0;
    }
    return -1;
}

/* A name that a resolver takes for an address, such as 10 or 0x10: an app
 * would connect to that address instead of the service. */
static int reads_as_number(const char *name)
{
    if (name[0] == '0' && (name[1] == 'x' || name[1] == 'X'))
        return name[2 + strspn(name + 2, "0123456789abcdefABCDEF")] == '\0';
    return name[strspn(name, "0123456789")] == '\0';
}

/* The names that hamn-init gives to the loopback addresses. */
static int is_local_name(const char *name)
{
    return equal_without_case(name, "localhost") ||
           equal_without_case(name, "ip6-localhost") ||
           equal_without_case(name, "ip6-loopback");
}

/* hamn-init mounts its own file systems there. */
static int is_reserved_mount(const char *path)
{
    return profile_path_within("/dev", path) ||
           profile_path_within("/proc", path) ||
           profile_path_within("/sys", path);
}

static int check_connects(const struct service_definition *definition,
                          const char *prefix, char *reason)
{
    const struct service_list *connects = &definition->connects;
    for (size_t index = 0; index < connects->count; index++) {
        const char *name = connects->items[index];
        const char *problem = NULL;
        if (is_local_name(name))
            problem = "always means the VM itself";
        else if (reads_as_number(name))
            problem = "reads as a network address";
        else if (!profile_name_valid(name))
            problem = "is not a valid service name";
        /* The guest compares host names without case. */
        else if (equal_without_case(name, definition->name))
            problem = "is the service itself";
        for (size_t other = 0; !problem && other < index; other++) {
            if (equal_without_case(name, connects->items[other]))
                problem = "is there twice";
        }
        if (problem)
            return fail(reason, EINVAL, "%sconnects: %s %s", prefix, name,
                        problem);
    }
    return 0;
}

static int check_repeats(const struct service_list *list, const char *prefix,
                         const char *key, char *reason)
{
    for (size_t index = 1; index < list->count; index++) {
        for (size_t other = 0; other < index; other++) {
            if (strcmp(list->items[index], list->items[other]) == 0)
                return fail(reason, EINVAL, "%s%s: %s is there twice", prefix,
                            key, list->items[index]);
        }
    }
    return 0;
}

/* The rules between the settings of one definition; those of single fields
 * hold already. stored says that the `stored` part must be complete. */
static int definition_violation(const struct service_definition *definition,
                                const char *prefix, int stored, char *reason)
{
    if (!profile_name_valid(definition->image_profile))
        return fail(reason, EINVAL, "%simage.profile is not a valid profile "
                    "name", prefix);
    if (!definition->build_context == !definition->image_reference)
        return fail(reason, EINVAL, "%simage must have exactly one of build "
                    "and reference", prefix);
    /* An empty first word can never name a program. */
    if (definition->command.count > 0 && !definition->command.items[0][0])
        return fail(reason, EINVAL, "%scommand[0] must not be empty", prefix);
    char host[16];
    uint16_t port;
    int is_ipv6;
    if (definition->listen &&
        service_address_split(definition->listen, host, &port, &is_ipv6) != 0)
        return fail(reason, EINVAL, "%slisten must be 127.0.0.1:<port> or "
                    "[::1]:<port>, with a port from 1 to 65535", prefix);
    if (definition->listen && definition->protocol == SERVICE_PROTOCOL_NONE)
        return fail(reason, EINVAL, "%sprotocol is required with listen: http "
                    "or tcp", prefix);
    const char *mount = definition->data_mount_point;
    if (mount && (!profile_path_normalized(mount, 0) ||
                  mount[strlen(mount) - 1] == '/' || is_reserved_mount(mount)))
        return fail(reason, EINVAL, "%sdata.mountPoint must be a normalized "
                    "absolute path other than /, and not in /dev, /proc or "
                    "/sys", prefix);
    if (check_connects(definition, prefix, reason) != 0 ||
        check_repeats(&definition->build_secrets, prefix,
                      "image.build.secrets", reason) != 0 ||
        check_repeats(&definition->secret_env, prefix, "secretEnv",
                      reason) != 0)
        return -1;
    for (size_t index = 0; index < definition->secret_env.count; index++) {
        const char *name = definition->secret_env.items[index];
        if (map_find(&definition->env, name))
            return fail(reason, EINVAL, "%s%s is in both env and secretEnv",
                        prefix, name);
        if (stored && !map_find(&definition->secrets, name))
            return fail(reason, EINVAL, "stored.secrets has no value for %s",
                        name);
    }
    if (stored && definition->secrets.count != definition->secret_env.count)
        return fail(reason, EINVAL, "stored.secrets holds a name that is not "
                    "in secretEnv");
    if (stored && definition->build_context &&
        (definition->build_context[0] != '/' || !definition->build_dockerfile ||
         definition->build_dockerfile[0] != '/'))
        return fail(reason, EINVAL, "image.build must hold two absolute paths");
    return 0;
}

/* ---- Reading ---- */

struct reader {
    yaml_document_t *document;
    struct service_definition *definition;
    const char *prefix; /* of a key in a reason: "spec." or "" */
    int stored;         /* config.yaml, not a definition file */
    char *reason;
};

static size_t line_of(const yaml_node_t *node)
{
    return node->start_mark.line + 1;
}

/* The text of a scalar without NUL, or NULL. It lives as long as the
 * document. */
static const char *scalar_text(const yaml_node_t *node)
{
    if (node->type != YAML_SCALAR_NODE ||
        memchr(node->data.scalar.value, '\0', node->data.scalar.length))
        return NULL;
    return (const char *)node->data.scalar.value;
}

static int read_number(struct reader *reader, const yaml_node_t *node,
                       const struct service_field *field, unsigned *out)
{
    const char *text = scalar_text(node);
    size_t digits = text ? strspn(text, "0123456789") : 0;
    unsigned long long number = digits > 0 && digits <= 10 ?
        strtoull(text, NULL, 10) : 0;
    if (!text || node->data.scalar.style != YAML_PLAIN_SCALAR_STYLE ||
        digits == 0 || digits > 10 || text[digits] || text[0] == '0' ||
        number < field->min || number > field->max)
        return fail(reader->reason, EINVAL, "%s%s must be a whole number from "
                    "%u to %u (line %zu)", reader->prefix, field->key,
                    field->min, field->max, line_of(node));
    *out = (unsigned)number;
    return 0;
}

static int read_boolean(struct reader *reader, const yaml_node_t *node,
                        const struct service_field *field, int *out)
{
    const char *text = scalar_text(node);
    int is_true = text && strcmp(text, "true") == 0;
    if (!text || node->data.scalar.style != YAML_PLAIN_SCALAR_STYLE ||
        (!is_true && strcmp(text, "false") != 0))
        return fail(reader->reason, EINVAL, "%s%s must be true or false (line "
                    "%zu)", reader->prefix, field->key, line_of(node));
    *out = is_true;
    return 0;
}

static int read_word(struct reader *reader, const yaml_node_t *node,
                     const struct service_field *field,
                     enum service_protocol *out)
{
    const char *text = scalar_text(node);
    char allowed[64] = "";
    for (size_t index = 0; field->words[index]; index++) {
        if (text && strcmp(text, field->words[index]) == 0) {
            *out = (enum service_protocol)(index + 1);
            return 0;
        }
        size_t used = strlen(allowed);
        snprintf(allowed + used, sizeof(allowed) - used, "%s%s",
                 index ? " or " : "", field->words[index]);
    }
    return fail(reader->reason, EINVAL, "%s%s must be %s (line %zu)",
                reader->prefix, field->key, allowed, line_of(node));
}

/* A copy of the node's text when it is a scalar of min to max bytes that
 * matches the pattern of field, otherwise NULL with *invalid set, or without it
 * when there is no memory. */
static char *read_text(const yaml_node_t *node,
                       const struct service_field *field, unsigned min,
                       unsigned max, int *invalid)
{
    const char *text = scalar_text(node);
    *invalid = !text || node->data.scalar.length < min ||
        node->data.scalar.length > max ||
        !service_field_matches((size_t)(field - service_fields), text);
    return *invalid ? NULL : copy_text(text);
}

static int read_list(struct reader *reader, const yaml_node_t *node,
                     const struct service_field *field,
                     struct service_list *out)
{
    if (node->type != YAML_SEQUENCE_NODE)
        return fail(reader->reason, EINVAL, "%s%s must be a list (line %zu)",
                    reader->prefix, field->key, line_of(node));
    size_t count = (size_t)(node->data.sequence.items.top -
                            node->data.sequence.items.start);
    if (count > field->max)
        return fail(reader->reason, EINVAL, "%s%s holds at most %u entries "
                    "(line %zu)", reader->prefix, field->key, field->max,
                    line_of(node));
    for (size_t index = 0; index < count; index++) {
        const yaml_node_t *item = yaml_document_get_node(
            reader->document, node->data.sequence.items.start[index]);
        int invalid;
        char *text = read_text(item, field, 0, field->item_max, &invalid);
        if (invalid)
            return fail(reader->reason, EINVAL, "%s%s[%zu] must be %s of at "
                        "most %u bytes (line %zu)", reader->prefix, field->key,
                        index, field->pattern ? "a name" : "text",
                        field->item_max,
                        line_of(item));
        if (list_take(out, text) != 0)
            return no_memory(reader->reason);
    }
    return 0;
}

static int read_map(struct reader *reader, const yaml_node_t *node,
                    const struct service_field *field,
                    struct service_map *out)
{
    if (node->type != YAML_MAPPING_NODE)
        return fail(reader->reason, EINVAL, "%s%s must be a mapping of names "
                    "to values (line %zu)", reader->prefix, field->key,
                    line_of(node));
    if ((size_t)(node->data.mapping.pairs.top -
                 node->data.mapping.pairs.start) > field->max)
        return fail(reader->reason, EINVAL, "%s%s holds at most %u entries "
                    "(line %zu)", reader->prefix, field->key, field->max,
                    line_of(node));
    for (const yaml_node_pair_t *pair = node->data.mapping.pairs.start;
         pair < node->data.mapping.pairs.top; pair++) {
        const yaml_node_t *key =
            yaml_document_get_node(reader->document, pair->key);
        const yaml_node_t *value =
            yaml_document_get_node(reader->document, pair->value);
        int invalid;
        char *name = read_text(key, field, 1, SERVICE_MAP_NAME_MAX, &invalid);
        if (!name)
            return invalid ?
                fail(reader->reason, EINVAL, "%s%s has an entry whose name is "
                     "not a valid one (line %zu)", reader->prefix, field->key,
                     line_of(key)) : no_memory(reader->reason);
        const char *text = scalar_text(value);
        int rc = 0;
        if (map_find(out, name))
            rc = fail(reader->reason, EINVAL, "%s%s.%s is there twice (line "
                      "%zu)", reader->prefix, field->key, name, line_of(key));
        else if (!text || value->data.scalar.length > field->item_max)
            rc = fail(reader->reason, EINVAL, "%s%s.%s must be text of at most "
                      "%u bytes (line %zu)", reader->prefix, field->key, name,
                      field->item_max, line_of(value));
        else if (service_map_set(out, name, text) != 0)
            rc = no_memory(reader->reason);
        free(name);
        if (rc != 0)
            return -1;
    }
    return 0;
}

static int read_object(struct reader *reader, const yaml_node_t *node,
                       const char *path);

static int read_field(struct reader *reader, const yaml_node_t *node,
                      const struct service_field *field)
{
    void *out = member(reader->definition, field);
    switch (field->type) {
    case SERVICE_FIELD_OBJECT:
        return read_object(reader, node, field->key);
    case SERVICE_FIELD_NUMBER:
        return read_number(reader, node, field, out);
    case SERVICE_FIELD_BOOLEAN:
        return read_boolean(reader, node, field, out);
    case SERVICE_FIELD_WORD:
        return read_word(reader, node, field, out);
    case SERVICE_FIELD_LIST:
        return read_list(reader, node, field, out);
    case SERVICE_FIELD_MAP:
        return read_map(reader, node, field, out);
    case SERVICE_FIELD_TEXT:
        break;
    }
    int invalid;
    char *text = read_text(node, field, field->min, field->max, &invalid);
    *(char **)out = text;
    if (invalid && field->offset == AT(listen))
        return fail(reader->reason, EINVAL, "%slisten must be "
                    "127.0.0.1:<port> or [::1]:<port>: only programs on this "
                    "Mac may connect (line %zu)", reader->prefix,
                    line_of(node));
    if (invalid)
        return fail(reader->reason, EINVAL, "%s%s is not a valid value (line "
                    "%zu)", reader->prefix, field->key, line_of(node));
    return text ? 0 : no_memory(reader->reason);
}

/* Whether key is a setting of a Docker VM, whose keys profile_setting_key
 * gives as "docker.daemonJson" and the like. */
static int is_docker_key(const char *key)
{
    for (int setting = 0; setting < PROFILE_SETTING_COUNT; setting++) {
        const char *known = profile_setting_key((enum profile_setting)setting);
        size_t length = strcspn(known, ".");
        if (strlen(key) == length && strncmp(known, key, length) == 0)
            return 1;
    }
    return 0;
}

/* Whether a reason may quote key: only when it can be a misspelt key, and not
 * the `KEY=value` of somebody who mistook the form of a mapping. */
static int is_quotable_key(const char *key)
{
    static const char allowed[] = "abcdefghijklmnopqrstuvwxyz"
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ.0123456789";
    return key[0] && !strchr(".0123456789", key[0]) &&
           !key[strspn(key, allowed)];
}

/* The mapping whose key is path, or with "" the one that holds them all. */
static int read_object(struct reader *reader, const yaml_node_t *node,
                       const char *path)
{
    const char *dot = path[0] ? "." : "";
    char whole[96]; /* the mapping's name in a reason */
    snprintf(whole, sizeof(whole), "%s%s", reader->prefix, path);
    if (!path[0])
        snprintf(whole, sizeof(whole), "%s",
                 reader->stored ? "config.yaml" : "spec");
    if (node->type != YAML_MAPPING_NODE)
        return fail(reader->reason, EINVAL, "%s must be a mapping (line %zu)",
                    whole, line_of(node));
    uint32_t seen = 0;
    int seen_kind = 0;
    for (const yaml_node_pair_t *pair = node->data.mapping.pairs.start;
         pair < node->data.mapping.pairs.top; pair++) {
        const yaml_node_t *key =
            yaml_document_get_node(reader->document, pair->key);
        const char *text = scalar_text(key);
        if (!text || key->data.scalar.length >= 64)
            return fail(reader->reason, EINVAL, "%s has a key that is not a "
                        "short text (line %zu)", whole, line_of(key));
        /* profile_yaml_scan has read its value. */
        if (reader->stored && !path[0] && strcmp(text, "kind") == 0) {
            if (seen_kind++)
                return fail(reader->reason, EINVAL, "kind is there twice (line "
                            "%zu)", line_of(key));
            continue;
        }
        char full[128];
        snprintf(full, sizeof(full), "%s%s%s", path, dot, text);
        size_t index = 0;
        /* A key with a dot in it is no path. */
        while (index < SERVICE_FIELDS &&
               (!is_child(&service_fields[index], path) ||
                strcmp(service_fields[index].key, full) != 0 ||
                (service_fields[index].flags & STORED && !reader->stored)))
            index++;
        if (index == SERVICE_FIELDS && !is_quotable_key(text))
            return fail(reader->reason, EINVAL, "%s has a key that is not a "
                        "valid name (line %zu)", whole, line_of(key));
        if (index == SERVICE_FIELDS)
            return fail(reader->reason, EINVAL, !path[0] && is_docker_key(text) ?
                        "%s%s is a setting of a Docker VM and cannot be used "
                        "in a service (line %zu)" : "unknown key %s%s (line "
                        "%zu)", reader->prefix, full, line_of(key));
        if (seen & UINT32_C(1) << index)
            return fail(reader->reason, EINVAL, "%s%s is there twice (line "
                        "%zu)", reader->prefix, full, line_of(key));
        seen |= UINT32_C(1) << index;
        if (read_field(reader,
                       yaml_document_get_node(reader->document, pair->value),
                       &service_fields[index]) != 0)
            return -1;
    }
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        if (field->flags & REQUIRED && is_child(field, path) &&
            (reader->stored || !(field->flags & STORED)) &&
            !(seen & UINT32_C(1) << index))
            return fail(reader->reason, EINVAL, "%s%s is required",
                        reader->prefix, field->key);
    }
    return 0;
}

/* The metadata mapping: name and nothing else. */
static int read_metadata(struct reader *reader, const yaml_node_t *node)
{
    if (node->type != YAML_MAPPING_NODE)
        return fail(reader->reason, EINVAL, "metadata must be a mapping (line "
                    "%zu)", line_of(node));
    for (const yaml_node_pair_t *pair = node->data.mapping.pairs.start;
         pair < node->data.mapping.pairs.top; pair++) {
        const yaml_node_t *key =
            yaml_document_get_node(reader->document, pair->key);
        const yaml_node_t *value =
            yaml_document_get_node(reader->document, pair->value);
        const char *text = scalar_text(key), *name = scalar_text(value);
        if (!text || strcmp(text, "name") != 0 ||
            pair != node->data.mapping.pairs.start)
            return fail(reader->reason, EINVAL, "metadata holds name and "
                        "nothing else (line %zu)", line_of(key));
        if (!profile_name_valid(name))
            return fail(reader->reason, EINVAL, "metadata.name is not a valid "
                        "profile name (line %zu)", line_of(value));
        snprintf(reader->definition->name, sizeof(reader->definition->name),
                 "%s", name);
    }
    return 0;
}

/* The four keys of a definition file, in any order. */
static int read_file_root(struct reader *reader, const yaml_node_t *node)
{
    static const char *const keys[] = { "apiVersion", "kind", "metadata",
                                        "spec" };
    const yaml_node_t *values[4] = { NULL };
    if (node->type != YAML_MAPPING_NODE)
        return fail(reader->reason, EINVAL, "expected a mapping");
    for (const yaml_node_pair_t *pair = node->data.mapping.pairs.start;
         pair < node->data.mapping.pairs.top; pair++) {
        const yaml_node_t *key =
            yaml_document_get_node(reader->document, pair->key);
        const char *text = scalar_text(key);
        size_t index = 0;
        while (index < 4 && (!text || strcmp(text, keys[index]) != 0))
            index++;
        if (index == 4)
            return fail(reader->reason, EINVAL, "a service definition holds "
                        "apiVersion, kind, metadata and spec, and nothing else "
                        "(line %zu)", line_of(key));
        if (values[index])
            return fail(reader->reason, EINVAL, "%s is there twice (line %zu)",
                        text, line_of(key));
        values[index] = yaml_document_get_node(reader->document, pair->value);
    }
    const char *version = values[0] ? scalar_text(values[0]) : NULL;
    if (!version || strcmp(version, "hamn/v1") != 0)
        return fail(reader->reason, EINVAL, "apiVersion must be hamn/v1");
    if (values[2] && read_metadata(reader, values[2]) != 0)
        return -1;
    if (!reader->definition->name[0])
        return fail(reader->reason, EINVAL, "metadata.name is required");
    if (!values[3])
        return fail(reader->reason, EINVAL, "spec is required");
    return read_object(reader, values[3], "");
}

/* Reads a definition file or config.yaml into *definition, whose name the
 * caller has set for the latter. *definition is emptied on failure. */
static int definition_read_text(const char *text, size_t length, int stored,
                                struct service_definition *definition,
                                char *reason)
{
    struct profile_yaml_root root;
    char fault[PROFILE_REASON_CAP] = "";
    yaml_parser_t parser;
    yaml_document_t document;
    int rc = -1, error;
    /* This refuses what yaml_parser_load would resolve or ignore (aliases,
     * tags, a second document) and bounds the depth. */
    if (profile_yaml_scan(text, length, &root, fault) != 0) {
        fail(reason, errno, "%s", fault);
        goto fail;
    }
    if (root.kind != PROFILE_KIND_SERVICE) {
        fail(reason, EINVAL, stored ?
             "without kind: Service it is that of a Docker VM" :
             "kind must be Service");
        goto fail;
    }
    if (!yaml_parser_initialize(&parser)) {
        no_memory(reason);
        goto fail;
    }
    yaml_parser_set_input_string(&parser, (const unsigned char *)text, length);
    if (!yaml_parser_load(&parser, &document)) {
        /* The scan has read the same text, so this is not its fault. */
        no_memory(reason);
        yaml_parser_delete(&parser);
        goto fail;
    }
    struct reader reader = {
        .document = &document,
        .definition = definition,
        .prefix = stored ? "" : "spec.",
        .stored = stored,
        .reason = reason,
    };
    const yaml_node_t *node = yaml_document_get_root_node(&document);
    rc = stored ? read_object(&reader, node, "") :
        read_file_root(&reader, node);
    if (rc == 0)
        rc = definition_violation(definition, reader.prefix, stored, reason);
    error = errno;
    yaml_document_delete(&document);
    yaml_parser_delete(&parser);
    errno = error;
    if (rc == 0)
        return 0;
fail:
    error = errno;
    service_definition_free(definition);
    errno = error;
    return -1;
}

int service_definition_parse(const char *text, size_t length,
                             struct service_definition *definition,
                             char reason[SERVICE_REASON_CAP])
{
    memset(definition, 0, sizeof(*definition));
    reason[0] = '\0';
    if (length > PROFILE_DEFINITION_CAP)
        return fail(reason, EINVAL, "a definition holds at most %d bytes",
                    PROFILE_DEFINITION_CAP);
    return definition_read_text(text, length, 0, definition, reason);
}

int service_definition_parse_stored(const char *name, const char *text,
                                    size_t length,
                                    struct service_definition *definition,
                                    char reason[SERVICE_REASON_CAP])
{
    memset(definition, 0, sizeof(*definition));
    reason[0] = '\0';
    if (!profile_name_valid(name))
        return fail(reason, EINVAL, "invalid profile name");
    if (length > PROFILE_DEFINITION_CAP)
        return fail(reason, EINVAL, "config.yaml is larger than %d bytes",
                    PROFILE_DEFINITION_CAP);
    snprintf(definition->name, sizeof(definition->name), "%s", name);
    return definition_read_text(text, length, 1, definition, reason);
}

void service_text_version(const char *text, size_t length,
                          char version[SERVICE_VERSION_CAP])
{
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(text, (CC_LONG)length, digest);
    for (size_t index = 0; index < sizeof(digest); index++)
        snprintf(version + 2 * index, 3, "%02x", digest[index]);
}

int service_definition_read(const char *name,
                            struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP])
{
    memset(definition, 0, sizeof(*definition));
    if (version)
        version[0] = '\0';
    reason[0] = '\0';
    struct profile located = { .kind = PROFILE_KIND_SERVICE };
    if (!profile_name_valid(name))
        return fail(reason, EINVAL, "invalid profile name");
    snprintf(located.name, sizeof(located.name), "%s", name);
    if (profile_locate(&located) != 0)
        return errno == EINVAL ?
            fail(reason, EINVAL, "~/.hamn is not a directory that only this "
                 "user can write") :
            fail(reason, errno, "%s", strerror(errno));
    int private = profile_directory_private(&located);
    if (private < 0)
        return fail(reason, errno, "%s", strerror(errno));
    if (!private)
        return fail(reason, EINVAL, "the profile directory is not a directory "
                    "that only this user can write");
    char *text, why[PROFILE_REASON_CAP] = "";
    size_t length;
    if (profile_config_read(&located, &text, &length, why) != 0)
        return fail(reason, errno, "%s", why[0] ? why : strerror(errno));
    int rc = service_definition_parse_stored(name, text, length, definition,
                                             reason);
    int error = errno;
    if (rc == 0) {
        memcpy(definition->dir, located.dir, sizeof(definition->dir));
        if (version)
            service_text_version(text, length, version);
    }
    free(text);
    errno = error;
    return rc;
}

/* ---- The files of a build ---- */

/* Whether directory holds HOME or is it, whatever spelling led there. Also
 * when HOME cannot be found, which leaves the question open. */
static int holds_home(const struct stat *directory)
{
    char path[PATH_MAX];
    const char *home = getenv("HOME");
    if (!home || !realpath(home, path))
        return 1;
    for (;;) {
        struct stat status;
        if (stat(path, &status) == 0 && status.st_dev == directory->st_dev &&
            status.st_ino == directory->st_ino)
            return 1;
        char *slash = strrchr(path, '/');
        if (!slash || !path[1])
            return 0;
        slash[slash == path] = '\0';
    }
}

/* Replaces *text with the path it names from base, links followed. */
static int resolve_path(const char *base, char **text, const char *key,
                        struct stat *status, char *reason)
{
    char joined[2 * PATH_MAX], resolved[PATH_MAX];
    snprintf(joined, sizeof(joined), "%s%s%s", (*text)[0] == '/' ? "" : base,
             (*text)[0] == '/' ? "" : "/", *text);
    if (!realpath(joined, resolved) || stat(resolved, status) != 0)
        return fail(reason, EINVAL, "spec.image.build.%s: %s: %s", key, *text,
                    strerror(errno));
    char *copy = strdup(resolved);
    if (!copy)
        return no_memory(reason);
    free(*text);
    *text = copy;
    return 0;
}

int service_definition_resolve(struct service_definition *definition,
                               const char *path,
                               char reason[SERVICE_REASON_CAP])
{
    reason[0] = '\0';
    if (!definition->build_context)
        return 0;
    /* The folder that holds the name path, not one that a link leads to. */
    char parent[PATH_MAX], folder[PATH_MAX];
    const char *slash = strrchr(path, '/');
    int length = slash ? (int)(slash - path) : 0;
    if (slash == path)
        length = 1;
    if (length >= (int)sizeof(parent))
        return fail(reason, EINVAL, "the path of the definition is too long");
    snprintf(parent, sizeof(parent), "%.*s", length ? length : 1,
             length ? path : ".");
    if (!realpath(parent, folder))
        return fail(reason, EINVAL, "cannot resolve the folder of the "
                    "definition: %s", strerror(errno));
    struct stat status;
    if (resolve_path(folder, &definition->build_context, "context", &status,
                     reason) != 0)
        return -1;
    if (!S_ISDIR(status.st_mode))
        return fail(reason, EINVAL, "spec.image.build.context is not a folder");
    if (holds_home(&status))
        return fail(reason, EINVAL, "spec.image.build.context must not be the "
                    "home folder or a folder above it: a build would get all "
                    "of its files");
    if (!profile_path_within(folder, definition->build_context))
        return fail(reason, EINVAL, "spec.image.build.context must be in the "
                    "folder of the definition file");
    if (!definition->build_dockerfile &&
        !(definition->build_dockerfile = strdup("Dockerfile")))
        return no_memory(reason);
    if (resolve_path(definition->build_context, &definition->build_dockerfile,
                     "dockerfile", &status, reason) != 0)
        return -1;
    if (!S_ISREG(status.st_mode))
        return fail(reason, EINVAL, "spec.image.build.dockerfile is not a "
                    "file");
    /* A build can ask for every file beside the Dockerfile as well. */
    snprintf(parent, sizeof(parent), "%s", definition->build_dockerfile);
    char *name = strrchr(parent, '/');
    name[name == parent] = '\0';
    if (stat(parent, &status) != 0)
        return fail(reason, errno, "spec.image.build.dockerfile: %s",
                    strerror(errno));
    if (holds_home(&status))
        return fail(reason, EINVAL, "spec.image.build.dockerfile must not be "
                    "directly in the home folder or a folder above it: a "
                    "build could get all files beside it");
    if (!profile_path_within(folder, definition->build_dockerfile))
        return fail(reason, EINVAL, "spec.image.build.dockerfile must be in "
                    "the folder of the definition file");
    return 0;
}

/* ---- Writing ---- */

/* The character at text and its length in bytes, or 0 for text that is not
 * UTF-8. */
static size_t utf8_decode(const unsigned char *text, uint32_t *character)
{
    static const uint32_t least[] = { 0, 0, 0x80, 0x800, 0x10000 };
    size_t length = text[0] < 0x80 ? 1 : (text[0] & 0xe0) == 0xc0 ? 2 :
        (text[0] & 0xf0) == 0xe0 ? 3 : (text[0] & 0xf8) == 0xf0 ? 4 : 0;
    if (length < 2) {
        *character = text[0];
        return length;
    }
    uint32_t value = text[0] & (0x7f >> length);
    for (size_t index = 1; index < length; index++) {
        if ((text[index] & 0xc0) != 0x80)
            return 0;
        value = value << 6 | (text[index] & 0x3f);
    }
    if (value < least[length] || value > 0x10ffff ||
        (value >= 0xd800 && value <= 0xdfff))
        return 0;
    *character = value;
    return length;
}

/* What YAML does not take as itself between double quotes: controls, its other
 * line breaks, the byte order mark and the two non-characters. */
static int needs_escape(uint32_t character)
{
    return character < 0x20 || (character >= 0x7f && character < 0xa0) ||
           character == 0x2028 || character == 0x2029 || character == 0xfeff ||
           character == 0xfffe || character == 0xffff;
}

/* A text that grows; its bytes always end with a NUL. After `failed` nothing is
 * added any more. */
struct buffer {
    char *data;
    size_t length, capacity;
    int failed; /* no memory */
};

static void put(struct buffer *out, const char *bytes, size_t length)
{
    if (out->failed)
        return;
    size_t needed = out->length + length + 1;
    if (needed > out->capacity) {
        size_t capacity = needed < 2048 ? 4096 : 2 * needed;
        char *data = realloc(out->data, capacity);
        if (!data) {
            out->failed = 1;
            return;
        }
        out->data = data;
        out->capacity = capacity;
    }
    memcpy(out->data + out->length, bytes, length);
    out->length += length;
    out->data[out->length] = '\0';
}

static void put_text(struct buffer *out, const char *text)
{
    put(out, text, strlen(text));
}

static void put_indent(struct buffer *out, int columns)
{
    for (int column = 0; column < columns; column++)
        put(out, " ", 1);
}

static int write_quoted(struct buffer *out, const char *value)
{
    put(out, "\"", 1);
    for (const char *cursor = value; *cursor;) {
        uint32_t character;
        size_t length = utf8_decode((const unsigned char *)cursor, &character);
        char escape[8];
        if (length == 0)
            return -1;
        if (needs_escape(character)) {
            snprintf(escape, sizeof(escape), "\\u%04x", (unsigned)character);
            put_text(out, escape);
        } else {
            if (character == '"' || character == '\\')
                put(out, "\\", 1);
            put(out, cursor, length);
        }
        cursor += length;
    }
    put(out, "\"", 1);
    return 0;
}

static int write_field(struct buffer *out,
                       const struct service_definition *definition,
                       const struct service_field *field)
{
    const void *value = value_of(definition, field);
    size_t parent;
    const char *key = last_part(field->key, &parent);
    int indent = 0;
    for (size_t index = 0; index <= parent && parent; index++)
        indent += field->key[index] == '.' ? 2 : 0;
    put_indent(out, indent);
    put_text(out, key);
    put_text(out, ":");
    int rc = 0;
    switch (field->type) {
    case SERVICE_FIELD_OBJECT:
        break;
    case SERVICE_FIELD_NUMBER: {
        char number[16];
        snprintf(number, sizeof(number), " %u", *(const unsigned *)value);
        put_text(out, number);
        break;
    }
    case SERVICE_FIELD_BOOLEAN:
        put_text(out, *(const int *)value ? " true" : " false");
        break;
    case SERVICE_FIELD_WORD:
        put_text(out, " ");
        put_text(out,
                 field->words[*(const enum service_protocol *)value - 1]);
        break;
    case SERVICE_FIELD_TEXT:
        put_text(out, " ");
        rc = write_quoted(out, *(char *const *)value);
        break;
    case SERVICE_FIELD_LIST: {
        const struct service_list *list = value;
        for (size_t index = 0; index < list->count && rc == 0; index++) {
            put_text(out, "\n");
            put_indent(out, indent + 2);
            put_text(out, "- ");
            rc = write_quoted(out, list->items[index]);
        }
        break;
    }
    case SERVICE_FIELD_MAP: {
        const struct service_map *map = value;
        for (size_t index = 0; index < map->count && rc == 0; index++) {
            put_text(out, "\n");
            put_indent(out, indent + 2);
            rc = write_quoted(out, map->items[index].name);
            put_text(out, ": ");
            if (rc == 0)
                rc = write_quoted(out, map->items[index].value);
        }
        break;
    }
    }
    put_text(out, "\n");
    return rc;
}

int service_definition_text(const struct service_definition *definition,
                            char **text, size_t *length,
                            char reason[SERVICE_REASON_CAP])
{
    *text = NULL;
    *length = 0;
    reason[0] = '\0';
    /* An index for `words` must be in range before it is written. */
    if ((unsigned)definition->protocol > SERVICE_PROTOCOL_TCP)
        return fail(reason, EINVAL, "protocol must be http or tcp");
    struct buffer out = { NULL, 0, 0, 0 };
    /* First: a file that is damaged further down still shows its kind. */
    put_text(&out, "kind: Service\n");
    const struct service_field *bad = NULL;
    for (size_t index = 0; index < SERVICE_FIELDS && !bad; index++) {
        if (field_present(definition, index) &&
            write_field(&out, definition, &service_fields[index]) != 0)
            bad = &service_fields[index];
    }
    *text = out.data;
    *length = out.length;
    if (out.failed) {
        no_memory(reason);
        goto fail;
    }
    if (bad) {
        fail(reason, EILSEQ, "%s holds text that is not UTF-8", bad->key);
        goto fail;
    }
    if (*length > PROFILE_DEFINITION_CAP) {
        fail(reason, EOVERFLOW, "its settings do not fit in config.yaml, which "
             "holds %d bytes", PROFILE_DEFINITION_CAP);
        goto fail;
    }
    /* The reader is the judge of what may be stored, and what it finds must be
     * what was meant. */
    struct service_definition stored;
    memset(&stored, 0, sizeof(stored));
    memcpy(stored.name, definition->name, sizeof(stored.name));
    if (definition_read_text(*text, *length, 1, &stored, reason) != 0)
        goto fail;
    uint32_t changes = service_definition_diff(definition, &stored);
    service_definition_free(&stored);
    if (changes) {
        fail(reason, EILSEQ, "a setting cannot be stored in config.yaml");
        goto fail;
    }
    return 0;
fail:;
    int error = errno;
    free(*text);
    *text = NULL;
    *length = 0;
    errno = error;
    return -1;
}

int service_definition_save(const struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP])
{
    char *text;
    size_t length;
    version[0] = '\0';
    if (service_definition_text(definition, &text, &length, reason) != 0)
        return -1;
    char path[PROFILE_PATH_CAP + sizeof("/" CONFIG_FILE)];
    snprintf(path, sizeof(path), "%s/" CONFIG_FILE, definition->dir);
    int rc = fs_write_file_atomic(path, text, length, 0600);
    if (rc == 0)
        service_text_version(text, length, version);
    else
        fail(reason, errno, "%s", strerror(errno));
    int error = errno;
    free(text);
    errno = error;
    return rc;
}

/* ---- JSON ---- */

static cJSON *list_json(const struct service_list *list)
{
    cJSON *array = cJSON_CreateArray();
    for (size_t index = 0; array && index < list->count; index++) {
        cJSON *item = cJSON_CreateString(list->items[index]);
        if (!item || !cJSON_AddItemToArray(array, item)) {
            cJSON_Delete(item);
            cJSON_Delete(array);
            return NULL;
        }
    }
    return array;
}

/* The value, or NULL without memory. Not for OBJECT and MAP. */
static cJSON *value_json(const struct service_definition *definition,
                         size_t index)
{
    const struct service_field *field = &service_fields[index];
    const void *value = value_of(definition, field);
    if (!field_present(definition, index))
        return cJSON_CreateNull();
    switch (field->type) {
    case SERVICE_FIELD_NUMBER:
        return cJSON_CreateNumber(*(const unsigned *)value);
    case SERVICE_FIELD_BOOLEAN:
        return cJSON_CreateBool(*(const int *)value);
    case SERVICE_FIELD_WORD:
        return cJSON_CreateString(
            field->words[*(const enum service_protocol *)value - 1]);
    case SERVICE_FIELD_TEXT:
        return cJSON_CreateString(*(char *const *)value);
    case SERVICE_FIELD_LIST:
        return list_json(value);
    default:
        return NULL;
    }
}

/* Adds value, which it takes, to parent under key. */
static int json_add(cJSON *parent, const char *key, cJSON *value)
{
    if (value && cJSON_AddItemToObject(parent, key, value))
        return 0;
    cJSON_Delete(value);
    return -1;
}

static int json_add_name(cJSON *array, const char *name)
{
    cJSON *item = cJSON_CreateString(name);
    if (item && cJSON_AddItemToArray(array, item))
        return 0;
    cJSON_Delete(item);
    return -1;
}

/* Adds the names that only one map has or that have another value there. */
static int json_add_changed(cJSON *names, const struct service_map *a,
                            const struct service_map *b)
{
    for (size_t index = 0; index < a->count; index++) {
        const char *other = service_map_get(b, a->items[index].name);
        if ((!other || strcmp(other, a->items[index].value) != 0) &&
            json_add_name(names, a->items[index].name) != 0)
            return -1;
    }
    for (size_t index = 0; index < b->count; index++) {
        if (!map_find(a, b->items[index].name) &&
            json_add_name(names, b->items[index].name) != 0)
            return -1;
    }
    return 0;
}

/* Adds the names of secretEnv that come, go or get another value. A name
 * without a value yet, in a definition file, counts as unchanged when the
 * other side has it. */
static int json_add_changed_secrets(cJSON *names,
                                    const struct service_definition *before,
                                    const struct service_definition *after)
{
    for (size_t index = 0; index < before->secret_env.count; index++) {
        const char *name = before->secret_env.items[index];
        const char *old = service_map_get(&before->secrets, name);
        const char *new = service_map_get(&after->secrets, name);
        if ((!list_has(&after->secret_env, name) ||
             (old && new && strcmp(old, new) != 0)) &&
            json_add_name(names, name) != 0)
            return -1;
    }
    for (size_t index = 0; index < after->secret_env.count; index++) {
        const char *name = after->secret_env.items[index];
        if (!list_has(&before->secret_env, name) &&
            json_add_name(names, name) != 0)
            return -1;
    }
    return 0;
}

static int json_add_change(cJSON *changes, size_t index,
                           const struct service_definition *before,
                           const struct service_definition *after)
{
    const struct service_field *field = &service_fields[index];
    cJSON *change = cJSON_CreateObject();
    if (!change || !cJSON_AddItemToArray(changes, change)) {
        cJSON_Delete(change);
        return -1;
    }
    if (!cJSON_AddStringToObject(change, "key",
                                 index == FIELD_STORED_IMAGE_ID ? "image.id" :
                                 field->key))
        return -1;
    if (index == FIELD_SECRET_ENV) {
        cJSON *names = cJSON_AddArrayToObject(change, "names");
        return names ? json_add_changed_secrets(names, before, after) : -1;
    }
    if (field->type == SERVICE_FIELD_MAP) {
        cJSON *names = cJSON_AddArrayToObject(change, "names");
        return names ? json_add_changed(names, value_of(before, field),
                                        value_of(after, field)) : -1;
    }
    if (!(field->flags & SHOWN) && index != FIELD_STORED_IMAGE_ID)
        return 0;
    return json_add(change, "from", value_json(before, index)) == 0 &&
           json_add(change, "to", value_json(after, index)) == 0 ? 0 : -1;
}

cJSON *service_definition_changes(const struct service_definition *before,
                                  const struct service_definition *after)
{
    uint32_t changed = service_definition_diff(before, after);
    /* A secret's value has no entry of its own; a file knows none yet. */
    if (changed & UINT32_C(1) << FIELD_STORED_SECRETS && after->secrets.count)
        changed |= UINT32_C(1) << FIELD_SECRET_ENV;
    changed &= ~(UINT32_C(1) << FIELD_STORED_SECRETS |
                 UINT32_C(1) << FIELD_STORED_ROOT_DISK);
    if (!after->image_id)
        changed &= ~(UINT32_C(1) << FIELD_STORED_IMAGE_ID);
    cJSON *changes = cJSON_CreateArray();
    for (size_t index = 0; changes && index < SERVICE_FIELDS; index++) {
        if (changed & UINT32_C(1) << index &&
            json_add_change(changes, index, before, after) != 0) {
            cJSON_Delete(changes);
            return NULL;
        }
    }
    return changes;
}

/* The members of the mapping path below object. */
static int json_add_fields(cJSON *object, const char *path,
                           const struct service_definition *definition)
{
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        size_t parent;
        const char *key = last_part(field->key, &parent);
        if (!is_child(field, path) || field->flags & STORED ||
            !field_present(definition, index))
            continue;
        int rc = 0;
        if (field->type == SERVICE_FIELD_OBJECT) {
            cJSON *child = cJSON_AddObjectToObject(object, key);
            rc = child ? json_add_fields(child, field->key, definition) : -1;
        } else if (index == FIELD_BUILD_ARGS) {
            cJSON *child = cJSON_AddObjectToObject(object, key);
            const struct service_map *args = &definition->build_args;
            for (size_t at = 0; child && at < args->count; at++) {
                if (!cJSON_AddStringToObject(child, args->items[at].name,
                                             args->items[at].value))
                    child = NULL;
            }
            rc = child ? 0 : -1;
        } else if (index == FIELD_ENV) {
            cJSON *names = cJSON_AddArrayToObject(object, key);
            for (size_t at = 0; names && rc == 0 && at < definition->env.count;
                 at++)
                rc = json_add_name(names, definition->env.items[at].name);
            rc = names ? rc : -1;
        } else if (field->flags & SHOWN) {
            rc = json_add(object, key, value_json(definition, index));
        }
        if (rc != 0)
            return -1;
    }
    return 0;
}

cJSON *service_definition_json(const struct service_definition *definition)
{
    cJSON *value = cJSON_CreateObject();
    if (value &&
        (!cJSON_AddStringToObject(value, "name", definition->name) ||
         json_add_fields(value, "", definition) != 0)) {
        cJSON_Delete(value);
        return NULL;
    }
    return value;
}

/* ---- Beside the rest of Hamn ---- */

int service_address_parse(const char *text, struct service_address *address)
{
    struct service_address parsed;
    int is_ipv6;
    memset(&parsed, 0, sizeof(parsed));
    if (service_address_split(text, parsed.host, &parsed.port, &is_ipv6) != 0) {
        errno = EINVAL;
        return -1;
    }
    parsed.family = is_ipv6 ? AF_INET6 : AF_INET;
    *address = parsed;
    return 0;
}

void service_definition_profile(const struct service_definition *definition,
                                struct profile *profile)
{
    memset(profile, 0, sizeof(*profile));
    memcpy(profile->name, definition->name, sizeof(profile->name));
    memcpy(profile->dir, definition->dir, sizeof(profile->dir));
    profile->kind = PROFILE_KIND_SERVICE;
    profile->cpus = definition->cpus;
    profile->mem_mib = definition->mem_mib;
}

int service_socket_paths_fit(const char *dir)
{
    return strlen(dir) + strlen("/vmrun.sock") <
           sizeof(((struct sockaddr_un *)0)->sun_path);
}

/* ---- Several services ---- */

void service_set_free(struct service_set *set)
{
    for (size_t index = 0; index < set->count; index++) {
        service_definition_free(&set->entries[index].definition);
        free(set->entries[index].reason);
    }
    free(set->entries);
    memset(set, 0, sizeof(*set));
}

static int has_prefix(const char *text, const char *prefix)
{
    return strncmp(text, prefix, strlen(prefix)) == 0;
}

int service_file_name(const char *file)
{
    return has_prefix(file, SERVICE_ROOT_DISK_PREFIX) ||
        has_prefix(file, SERVICE_DATA_DISK) || has_prefix(file, "service-") ||
        has_prefix(file, "service.plist");
}

int service_kind_lost(const char *name, char reason[SERVICE_REASON_CAP])
{
    struct profile profile;
    enum profile_kind kind;
    if (profile_kind_read(name, &kind, reason) == 0 ?
            kind == PROFILE_KIND_SERVICE : errno == ENOENT)
        return 0;
    if (profile_read_existing_reason(&profile, name, reason) == 0)
        return 0;
    memset(&profile, 0, sizeof(profile));
    snprintf(profile.name, sizeof(profile.name), "%s", name);
    DIR *directory = profile_locate(&profile) == 0 ? opendir(profile.dir) :
        NULL;
    if (!directory)
        return 0;
    int found = 0;
    for (struct dirent *entry; !found && (entry = readdir(directory));)
        found = service_file_name(entry->d_name);
    closedir(directory);
    return found;
}

/* One directory entry of ~/.hamn. *found says whether it is a profile. */
static int read_entry(const char *name, struct service_entry *entry,
                      int *found, char *reason)
{
    memset(entry, 0, sizeof(*entry));
    *found = 0;
    struct profile located;
    memset(&located, 0, sizeof(located));
    snprintf(located.name, sizeof(located.name), "%s", name);
    if (profile_locate(&located) != 0)
        return fail(reason, errno, "%s", strerror(errno));
    struct stat status;
    /* Every reader refuses a profile behind a link, and a file is none. */
    if (lstat(located.dir, &status) != 0 || !S_ISDIR(status.st_mode))
        return 0;
    snprintf(entry->name, sizeof(entry->name), "%s", name);
    char marker[PROFILE_PATH_CAP + sizeof("/deleted")];
    snprintf(marker, sizeof(marker), "%s/deleted", located.dir);
    if (lstat(marker, &status) == 0) {
        entry->state = SERVICE_ENTRY_DELETED;
        *found = 1;
        return 0;
    }
    enum profile_kind kind;
    char why[SERVICE_REASON_CAP] = "";
    int rc = -1;
    if (errno == ENOENT) {
        /* Before the readers, which refuse a directory that others can write
         * to: without this file it is no profile, and theirs to use. */
        char config[PROFILE_PATH_CAP + sizeof("/" CONFIG_FILE)];
        snprintf(config, sizeof(config), "%s/" CONFIG_FILE, located.dir);
        if (lstat(config, &status) != 0 && errno == ENOENT)
            return 0;
        rc = profile_kind_read(name, &kind, why);
    }
    if (rc == 0 && kind == PROFILE_KIND_DOCKER) {
        if (!service_kind_lost(name, why)) {
            entry->state = SERVICE_ENTRY_DOCKER;
            *found = 1;
            return 0;
        }
        errno = EINVAL;
        rc = -1;
    }
    if (rc == 0)
        rc = service_definition_read(name, &entry->definition, NULL, why);
    if (rc == 0) {
        entry->state = SERVICE_ENTRY_SERVICE;
        *found = 1;
        return 0;
    }
    int error = errno;
    if (error == ENOENT)
        return 0;
    /* These say nothing about this profile, and the next would fare the
     * same. */
    if (error == ENOMEM || error == EMFILE || error == ENFILE)
        return fail(reason, error, "%s", strerror(error));
    entry->state = SERVICE_ENTRY_UNREADABLE;
    entry->reason = strdup(why[0] ? why : strerror(error));
    if (!entry->reason)
        return no_memory(reason);
    *found = 1;
    return 0;
}

int service_set_read(struct service_set *set, char reason[SERVICE_REASON_CAP])
{
    char root[PROFILE_PATH_CAP];
    memset(set, 0, sizeof(*set));
    reason[0] = '\0';
    if (!hamn_home(root, sizeof(root)))
        return fail(reason, EPERM, "~/.hamn is not a directory that only this "
                    "user can write");
    DIR *directory = opendir(root);
    if (!directory)
        return errno == ENOENT ? 0 :
            fail(reason, errno, "cannot list ~/.hamn: %s", strerror(errno));
    int rc = 0;
    while (rc == 0) {
        errno = 0;
        struct dirent *item = readdir(directory);
        if (!item) {
            if (errno)
                rc = fail(reason, errno, "cannot list ~/.hamn: %s",
                          strerror(errno));
            break;
        }
        if (!profile_name_valid(item->d_name))
            continue;
        struct service_entry entry;
        int found;
        rc = read_entry(item->d_name, &entry, &found, reason);
        if (rc != 0 || !found)
            continue;
        struct service_entry *entries =
            realloc(set->entries, (set->count + 1) * sizeof(*entries));
        if (!entries) {
            service_definition_free(&entry.definition);
            free(entry.reason);
            rc = no_memory(reason);
            break;
        }
        entries[set->count++] = entry;
        set->entries = entries;
    }
    int error = errno;
    closedir(directory);
    if (rc != 0)
        service_set_free(set);
    errno = error;
    return rc;
}

static const struct service_entry *set_find(const struct service_set *set,
                                            const char *name)
{
    for (size_t index = 0; index < set->count; index++) {
        if (strcmp(set->entries[index].name, name) == 0)
            return &set->entries[index];
    }
    return NULL;
}

/* A walk along connects. candidate, unless NULL, stands for the entry of its
 * name. */
struct walk {
    const struct service_set *set;
    const struct service_definition *candidate;
    struct service_list path; /* from the start to here */
    struct service_list done; /* left behind: each after its own targets */
    char *reason;
};

static const struct service_definition *walk_find(const struct walk *walk,
                                                  const char *name)
{
    if (walk->candidate && strcmp(walk->candidate->name, name) == 0)
        return walk->candidate;
    const struct service_entry *entry = set_find(walk->set, name);
    return entry && entry->state == SERVICE_ENTRY_SERVICE ?
        &entry->definition : NULL;
}

static int walk_cycle(const struct walk *walk, const char *name)
{
    char path[SERVICE_REASON_CAP - 64] = "";
    size_t used = 0;
    int inside = 0;
    for (size_t index = 0; index < walk->path.count; index++) {
        inside |= strcmp(walk->path.items[index], name) == 0;
        if (inside && used < sizeof(path))
            used += (size_t)snprintf(path + used, sizeof(path) - used,
                                     "%s -> ", walk->path.items[index]);
    }
    return fail(walk->reason, EINVAL, "connects makes a cycle: %s%s", path,
                name);
}

/* Visits name and what it connects to. The depth is the longest chain of
 * different services; a frame is small. */
static int walk_visit(struct walk *walk, const char *name)
{
    if (list_has(&walk->done, name))
        return 0;
    if (list_has(&walk->path, name))
        return walk_cycle(walk, name);
    const struct service_definition *service = walk_find(walk, name);
    if (!service)
        return fail(walk->reason, EINVAL, "%s is not a registered service",
                    name);
    if (list_take(&walk->path, copy_text(name)) != 0)
        return no_memory(walk->reason);
    for (size_t index = 0; index < service->connects.count; index++) {
        if (walk_visit(walk, service->connects.items[index]) != 0)
            return -1;
    }
    char *left = walk->path.items[--walk->path.count];
    return list_take(&walk->done, left) == 0 ? 0 : no_memory(walk->reason);
}

int service_set_targets(const struct service_set *set, const char *name,
                        struct service_list *names,
                        char reason[SERVICE_REASON_CAP])
{
    struct walk walk = { .set = set, .reason = reason };
    memset(names, 0, sizeof(*names));
    reason[0] = '\0';
    int rc = walk_visit(&walk, name);
    int error = errno;
    service_list_free(&walk.path);
    if (rc == 0) {
        /* The start is the last one left behind. */
        free(walk.done.items[--walk.done.count]);
        *names = walk.done;
        if (names->count == 0)
            service_list_free(names);
    } else {
        service_list_free(&walk.done);
    }
    errno = error;
    return rc;
}

static int check_unreadable(const struct service_set *set, const char *except,
                            char *reason)
{
    for (size_t index = 0; index < set->count; index++) {
        const struct service_entry *entry = &set->entries[index];
        if (entry->state == SERVICE_ENTRY_UNREADABLE &&
            strcmp(entry->name, except) != 0)
            return fail(reason, EINVAL, "profile %s may be a service, and its "
                        "connections and address are unknown because its "
                        "configuration cannot be read: %s", entry->name,
                        entry->reason);
    }
    return 0;
}

int service_set_users(const struct service_set *set, const char *name,
                      struct service_list *names,
                      char reason[SERVICE_REASON_CAP])
{
    memset(names, 0, sizeof(*names));
    reason[0] = '\0';
    if (check_unreadable(set, name, reason) != 0)
        return -1;
    for (size_t index = 0; index < set->count; index++) {
        const struct service_entry *entry = &set->entries[index];
        if (entry->state == SERVICE_ENTRY_SERVICE &&
            list_has(&entry->definition.connects, name) &&
            list_take(names, copy_text(entry->name)) != 0) {
            service_list_free(names);
            return no_memory(reason);
        }
    }
    return 0;
}

static int check_target(const struct service_set *set,
                        const struct service_definition *candidate,
                        const char *name, char *reason)
{
    const struct service_entry *entry = set_find(set, name);
    if (!entry)
        return fail(reason, EINVAL, "spec.connects: there is no service %s; "
                    "register it first", name);
    if (entry->state == SERVICE_ENTRY_DELETED)
        return fail(reason, EINVAL, "spec.connects: %s is deleted; register it "
                    "first", name);
    if (entry->state == SERVICE_ENTRY_DOCKER)
        return fail(reason, EINVAL, "spec.connects: %s is a Docker profile, "
                    "not a service", name);
    if (candidate->at_login && !entry->definition.at_login)
        return fail(reason, EINVAL, "spec.atLogin: %s connects to %s, which "
                    "does not have atLogin: true", candidate->name, name);
    return 0;
}

static int check_other(const struct service_definition *other,
                       const struct service_definition *candidate,
                       char *reason)
{
    if (candidate->listen && other->listen &&
        strcmp(candidate->listen, other->listen) == 0)
        return fail(reason, EINVAL, "spec.listen: service %s already has %s",
                    other->name, candidate->listen);
    if (other->at_login && !candidate->at_login &&
        list_has(&other->connects, candidate->name))
        return fail(reason, EINVAL, "spec.atLogin must be true: %s has it and "
                    "connects to %s", other->name, candidate->name);
    return 0;
}

int service_set_check(const struct service_set *set,
                      const struct service_definition *candidate,
                      char reason[SERVICE_REASON_CAP])
{
    reason[0] = '\0';
    if (check_unreadable(set, candidate->name, reason) != 0)
        return -1;
    for (size_t index = 0; index < candidate->connects.count; index++) {
        if (check_target(set, candidate, candidate->connects.items[index],
                         reason) != 0)
            return -1;
    }
    for (size_t index = 0; index < set->count; index++) {
        const struct service_entry *entry = &set->entries[index];
        if (entry->state == SERVICE_ENTRY_SERVICE &&
            strcmp(entry->name, candidate->name) != 0 &&
            check_other(&entry->definition, candidate, reason) != 0)
            return -1;
    }
    struct walk walk = { .set = set, .candidate = candidate,
                         .reason = reason };
    int rc = walk_visit(&walk, candidate->name);
    int error = errno;
    service_list_free(&walk.path);
    service_list_free(&walk.done);
    errno = error;
    return rc;
}

/* ---- The registration lock ---- */

int service_registration_lock_acquire(struct service_registration_lock *lock)
{
    lock->fd = -1;
    int fd = vm_lock_file_open(".services.lock");
    if (fd < 0)
        return -1;
    for (int waited = 0;; waited = 1) {
        if (flock(fd, LOCK_EX | LOCK_NB) == 0) {
            lock->fd = fd;
            return 0;
        }
        if (errno != EWOULDBLOCK && errno != EINTR)
            break;
        if (!waited)
            logmsg("waiting for another change of a service to finish ...");
        /* A blocking flock would miss a cancellation signal that arrives
         * just before it; polling sees the flag on the next pass. */
        if (proc_cancelled()) {
            errno = ECANCELED;
            break;
        }
        usleep(LOCK_POLL_US);
    }
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

void service_registration_lock_release(struct service_registration_lock *lock)
{
    if (lock->fd >= 0)
        close(lock->fd);
    lock->fd = -1;
}
