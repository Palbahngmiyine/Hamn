#include "service/schema.h"

#include <errno.h>
#include <stdio.h>
#include <string.h>

#include "service/definition_internal.h"

/* Adds value, which it takes, to object; without memory sets *failed. */
static cJSON *add(cJSON *object, const char *key, cJSON *value, int *failed)
{
    if (object && value && cJSON_AddItemToObject(object, key, value))
        return value;
    cJSON_Delete(value);
    *failed = 1;
    return NULL;
}

static void add_text(cJSON *object, const char *key, const char *text,
                     int *failed)
{
    add(object, key, cJSON_CreateString(text), failed);
}

static void add_number(cJSON *object, const char *key, double number,
                       int *failed)
{
    add(object, key, cJSON_CreateNumber(number), failed);
}

static void push_text(cJSON *array, const char *text, int *failed)
{
    cJSON *item = cJSON_CreateString(text);
    if (!array || !item || !cJSON_AddItemToArray(array, item)) {
        cJSON_Delete(item);
        *failed = 1;
    }
}

/* What a setting means. The test asks for one for every setting. */
static const char *description(const char *key)
{
    static const struct {
        const char *key;
        const char *text;
    } texts[] = {
        { "image", "The container image that "
          SERVICE_WORDS("becomes the root disk", "the service runs")
          ": exactly one of build and reference." },
        { "image.profile", SERVICE_WORDS(
          "The Docker VM of Hamn that builds or has the "
          "image: a name that vm list shows, such as default. It must run "
          "during vm apply, not later.",
          "default: the Docker Engine of this computer, which builds or has "
          "the image and runs the service.") },
        { "image.build", SERVICE_WORDS(
          "Build the image from a Dockerfile, for "
          "linux/arm64, in that Docker VM. vm apply does it with the docker "
          "command of this Mac, which needs buildx.",
          "Build the image from a Dockerfile in that Docker Engine. vm apply "
          "does it with the docker command, which needs buildx.") },
        { "image.build.context", "The folder that is sent to the build, "
          "relative to the folder of this file and inside it; it cannot be "
          "the home folder." },
        { "image.build.dockerfile", "Relative to context; Dockerfile when "
          "left out." },
        { "image.build.args", "Values of ARG in the Dockerfile. They stay in "
          "the image, and other users of this "
          SERVICE_WORDS("Mac", "computer")
          " can see them during the build, so no secret belongs here." },
        { "image.build.secrets", "Names of environment variables of vm apply "
          "that RUN --mount=type=secret,id=NAME can read." },
        { "image.reference", SERVICE_WORDS(
          "An image that the Docker VM has already, such as postgres:17.",
          "An image that the Docker Engine has already, such as postgres:17; "
          "docker pull gets it.") },
        { "command", "Replaces the image's ENTRYPOINT and CMD." },
        { "args", "Replaces the image's CMD." },
        { "port", "The TCP port in the " SERVICE_WORDS("VM", "container")
          " on which the service answers once "
          "it is ready, within 60 seconds of a start. Hamn connects to it at "
          "127.0.0.1 in the " SERVICE_WORDS("VM", "container") ": listen there or on 0.0.0.0." },
        { "listen", "The address on this "
          SERVICE_WORDS("Mac", "computer") ", 127.0.0.1:<port> or "
          "[::1]:<port> with a port up to 65535. Left out, "
          SERVICE_WORDS("only services that name this one in connects can "
          "reach it.",
          "only services that name this one in connects can reach it, and on "
          "Linux every program of this computer, by the IP address of the "
          "container.") },
        { "protocol", "Required with listen. http: a connection that cannot "
          "be served gets a 503 answer; tcp: it is closed." },
        { "idleSeconds", SERVICE_WORDS("Turn the VM off", "Stop the "
          "container") " after this many seconds without an "
          "open connection; the next connection starts it again. Left out, it "
          "never sleeps." },
        { "cpus", SERVICE_WORDS("Virtual CPUs.",
          "The most CPUs that the container may use at once.") },
        { "memoryMiB", SERVICE_WORDS(
          "Memory of the VM, for the kernel and the service.",
          "The most memory that the container may use.") },
        { "rootGiB", SERVICE_WORDS(
          "Size of the root disk, which vm reset and a new image start "
          "afresh.",
          "Not applied: Docker sets no limit there. Files outside of the data "
          "volume are lost with a new container, which vm reset makes, and a "
          "change of the image, rootGiB, env, secretEnv, command, args, "
          "connects or the place of data.") },
        { "data", SERVICE_WORDS("A second disk", "A Docker volume")
          " that a new image, vm reset and vm delete keep. Its folder starts "
          "empty and belongs to the USER of the first image, other than root, "
          "that finds it empty; a later USER does not get it." },
        { "data.mountPoint", "Absolute and normalized path in the "
          SERVICE_WORDS("VM", "container") "; not /, nor in /dev, /proc or /sys." },
        { "data.sizeGiB", SERVICE_WORDS("Fixed once the disk exists.",
          "Not applied, and fixed once the volume exists: Docker sets no "
          "limit there.") },
        { "connects", "Services of Hamn that this one may reach, by name as "
          "host name at the port that they define. No name twice, whatever "
          "its case, not this service, and no circle." },
        { "env", "Environment variables. Kept in a private file; for a secret "
          "use secretEnv." },
        { "secretEnv", "Names of variables whose values vm apply takes from "
          "its own environment and stores for every later start. A name that is "
          "not set there keeps its stored value. None may be in env too." },
        { "atLogin", "Also open the address after every login of this user." },
    };
    for (size_t index = 0; index < sizeof(texts) / sizeof(texts[0]); index++) {
        if (strcmp(texts[index].key, key) == 0)
            return texts[index].text;
    }
    return NULL;
}

/* A rule of a setting that its entry in service_fields cannot say. */
static void forbid(cJSON *schema, const char *keyword, const char *text,
                   int *failed)
{
    add_text(add(schema, "not", cJSON_CreateObject(), failed), keyword, text,
             failed);
}

/* The names that definition_parse.c refuses in connects, without case. */
#define ANY_CASE_LOOPBACK \
    "[Ii][Pp]6-([Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt]|" \
    "[Ll][Oo][Oo][Pp][Bb][Aa][Cc][Kk])"
#define NOT_A_TARGET \
    "^([0-9]+|0[xX][0-9a-fA-F]*|cache|" \
    "[Ll][Oo][Cc][Aa][Ll][Hh][Oo][Ss][Tt]|" ANY_CASE_LOOPBACK ")$"
#define PORT_ABOVE_65535 \
    ":(6553[6-9]|655[4-9][0-9]|65[6-9][0-9]{2}|6[6-9][0-9]{3}|[7-9][0-9]{4})$"
/* An empty, "." or ".." part, a line break, or a file system of hamn-init. */
#define NOT_A_MOUNT_POINT \
    "/[.]{0,2}(/|$)|[\n\r]|^/(dev|proc|sys)(/|$)"

/* A text of min to max bytes. key says which rules are added; that of a map
 * is for its names. */
static cJSON *text_schema(const char *key, unsigned min, unsigned max,
                          const char *pattern, int *failed)
{
    cJSON *schema = cJSON_CreateObject();
    add_text(schema, "type", "string", failed);
    if (min > 0)
        add_number(schema, "minLength", min, failed);
    add_number(schema, "maxLength", max, failed);
    if (pattern)
        add_text(schema, "pattern", pattern, failed);
    if (strcmp(key, "metadata.name") == 0)
        forbid(schema, "const", "cache", failed);
    else if (strcmp(key, "connects") == 0)
        forbid(schema, "pattern", NOT_A_TARGET, failed);
    else if (strcmp(key, "listen") == 0)
        forbid(schema, "pattern", PORT_ABOVE_65535, failed);
    else if (strcmp(key, "data.mountPoint") == 0)
        forbid(schema, "pattern", NOT_A_MOUNT_POINT, failed);
    return schema;
}

static cJSON *list_schema(const struct service_field *field, int *failed)
{
    cJSON *schema = cJSON_CreateObject();
    add_text(schema, "type", "array", failed);
    add_number(schema, "maxItems", field->max, failed);
    if (strcmp(field->key, "command") == 0) {
        /* An empty first word can never name a program. */
        cJSON *first = add(schema, "prefixItems", cJSON_CreateArray(), failed);
        cJSON *word = text_schema(field->key, 1, field->item_max,
                                  field->pattern, failed);
        if (!first || !cJSON_AddItemToArray(first, word)) {
            cJSON_Delete(word);
            *failed = 1;
        }
    }
    add(schema, "items", text_schema(field->key, 0, field->item_max,
                                     field->pattern, failed), failed);
    if (field->pattern) /* names */
        add(schema, "uniqueItems", cJSON_CreateTrue(), failed);
    return schema;
}

static cJSON *map_schema(const struct service_field *field, int *failed)
{
    cJSON *schema = cJSON_CreateObject();
    add_text(schema, "type", "object", failed);
    add_number(schema, "maxProperties", field->max, failed);
    add(schema, "propertyNames",
        text_schema(field->key, 1, SERVICE_MAP_NAME_MAX, field->pattern,
                    failed), failed);
    add(schema, "additionalProperties",
        text_schema("", 0, field->item_max, NULL, failed), failed);
    return schema;
}

/* image.profile: the names that image_profile_valid of definition_parse.c
 * refuses although they match the pattern. */
static void forbid_profiles(cJSON *schema, enum service_rules rules,
                            int *failed)
{
    if (rules == SERVICE_RULES_POSIX) {
        forbid(schema, "const", "cache", failed);
        return;
    }
    cJSON *names = add(add(schema, "not", cJSON_CreateObject(), failed),
                       "enum", cJSON_CreateArray(), failed);
    push_text(names, "cache", failed);
    push_text(names, ".", failed);
    push_text(names, "..", failed);
}

static cJSON *object_schema(enum service_rules rules, const char *path,
                            int *failed);

static cJSON *field_schema(enum service_rules rules,
                           const struct service_field *field, int *failed)
{
    cJSON *schema = NULL;
    switch (field->type) {
    case SERVICE_FIELD_OBJECT:
        schema = object_schema(rules, field->key, failed);
        break;
    case SERVICE_FIELD_NUMBER:
        schema = cJSON_CreateObject();
        add_text(schema, "type", "integer", failed);
        add_number(schema, "minimum", field->min, failed);
        add_number(schema, "maximum", field->max, failed);
        break;
    case SERVICE_FIELD_BOOLEAN:
        schema = cJSON_CreateObject();
        add_text(schema, "type", "boolean", failed);
        break;
    case SERVICE_FIELD_WORD: {
        schema = cJSON_CreateObject();
        cJSON *words = add(schema, "enum", cJSON_CreateArray(), failed);
        for (size_t index = 0; field->words[index]; index++)
            push_text(words, field->words[index], failed);
        break;
    }
    case SERVICE_FIELD_TEXT:
        schema = text_schema(field->key, field->min, field->max,
                             service_field_pattern(rules, (size_t)(field -
                                                          service_fields)),
                             failed);
        if (strcmp(field->key, "image.profile") == 0)
            forbid_profiles(schema, rules, failed);
        break;
    case SERVICE_FIELD_LIST:
        schema = list_schema(field, failed);
        break;
    case SERVICE_FIELD_MAP:
        schema = map_schema(field, failed);
        break;
    }
    const char *text = description(field->key);
    if (text)
        add_text(schema, "description", text, failed);
    return schema;
}

/* An object with nothing but the given members, all of them required. */
static cJSON *closed_object(cJSON **properties, cJSON **required, int *failed)
{
    cJSON *schema = cJSON_CreateObject();
    add_text(schema, "type", "object", failed);
    *properties = add(schema, "properties", cJSON_CreateObject(), failed);
    *required = add(schema, "required", cJSON_CreateArray(), failed);
    add(schema, "additionalProperties", cJSON_CreateFalse(), failed);
    return schema;
}

/* The mapping whose key is path, or with "" the one of all settings. */
static cJSON *object_schema(enum service_rules rules, const char *path,
                            int *failed)
{
    cJSON *properties, *required;
    cJSON *schema = closed_object(&properties, &required, failed);
    size_t length = strlen(path);
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        const char *dot = strrchr(field->key, '.');
        if ((dot ? (size_t)(dot - field->key) : 0) != length ||
            strncmp(field->key, path, length) != 0 ||
            field->flags & SERVICE_FIELD_STORED)
            continue;
        const char *name = dot ? dot + 1 : field->key;
        add(properties, name, field_schema(rules, field, failed), failed);
        if (field->flags & SERVICE_FIELD_REQUIRED)
            push_text(required, name, failed);
    }
    if (!path[0]) {
        cJSON *dependent = add(schema, "dependentRequired",
                               cJSON_CreateObject(), failed);
        push_text(add(dependent, "listen", cJSON_CreateArray(), failed),
                  "protocol", failed);
    } else if (strcmp(path, "image") == 0) {
        static const char *const choices[] = { "build", "reference" };
        cJSON *either = add(schema, "oneOf", cJSON_CreateArray(), failed);
        for (size_t index = 0; index < 2; index++) {
            cJSON *choice = cJSON_CreateObject();
            push_text(add(choice, "required", cJSON_CreateArray(), failed),
                      choices[index], failed);
            if (!either || !cJSON_AddItemToArray(either, choice)) {
                cJSON_Delete(choice);
                *failed = 1;
            }
        }
    }
    return schema;
}

static cJSON *constant(const char *text, int *failed)
{
    cJSON *schema = cJSON_CreateObject();
    add_text(schema, "const", text, failed);
    return schema;
}

static cJSON *file_schema(enum service_rules rules, int *failed)
{
    cJSON *properties, *required, *names;
    cJSON *schema = closed_object(&properties, &required, failed);
    add_text(schema, "$schema", "https://json-schema.org/draft/2020-12/schema",
             failed);
    add_text(schema, "title", "Hamn service", failed);
    add_text(schema, "description", "The YAML file of vm apply --file for "
             "kind: Service, at most 65536 bytes. Limits of texts count bytes "
             "in UTF-8, and no text holds a NUL. YAML anchors, aliases and "
             "tags are refused.", failed);
    add(properties, "apiVersion", constant("hamn/v1", failed), failed);
    add(properties, "kind", constant("Service", failed), failed);
    cJSON *metadata = closed_object(&names, &required, failed);
    cJSON *name = text_schema("metadata.name", 1, PROFILE_NAME_CAP - 1,
                              "^[A-Za-z0-9_-]+$", failed);
    add_text(name, "description", "The name that --profile gives.", failed);
    add(names, "name", name, failed);
    push_text(required, "name", failed);
    add(properties, "metadata", metadata, failed);
    add(properties, "spec", object_schema(rules, "", failed), failed);
    required = cJSON_GetObjectItemCaseSensitive(schema, "required");
    push_text(required, "apiVersion", failed);
    push_text(required, "kind", failed);
    push_text(required, "metadata", failed);
    push_text(required, "spec", failed);
    return schema;
}

/* Works as it is, on macOS with a Docker VM that is called default and runs:
 * http://127.0.0.1:20080 says hello. The base is small, public and has a web
 * server. */
static const char example_definition[] =
    "apiVersion: hamn/v1\n"
    "kind: Service\n"
    "metadata:\n"
    "  name: web\n"
    "spec:\n"
    "  image:\n"
    "    # " SERVICE_WORDS("The Docker VM that builds the image. It has to run.",
                            "The Docker Engine of this computer.") "\n"
    "    profile: default\n"
    "    build:\n"
    "      # The folder of this file, with the Dockerfile\n"
    "      context: .\n"
    "      args:\n"
    "        GREETING: hello\n"
    "  port: 8080\n"
    "  listen: 127.0.0.1:20080\n"
    "  protocol: http\n"
    "  idleSeconds: 300\n"
    "  cpus: 1\n"
    "  memoryMiB: 256\n"
    "  rootGiB: 1\n"
    "  # Only files under this folder outlive a new image.\n"
    "  data:\n"
    "    mountPoint: /data\n"
    "    sizeGiB: 1\n"
    "  env:\n"
    "    LANG: C.UTF-8\n";
static const char example_dockerfile[] =
    "FROM busybox:1.37\n"
    "ARG GREETING\n"
    "RUN mkdir /www && echo \"$GREETING\" > /www/index.html\n"
    "CMD [\"httpd\", \"-f\", \"-p\", \"8080\", \"-h\", \"/www\"]\n";

cJSON *service_schema_for(enum service_rules rules)
{
    int failed = 0;
    cJSON *value = cJSON_CreateObject();
    add(value, "schema", file_schema(rules, &failed), &failed);
    cJSON *example = add(value, "example", cJSON_CreateObject(), &failed);
    add_text(example, "name", "web", &failed);
    add_text(example, "definition", example_definition, &failed);
    add_text(example, "dockerfile", example_dockerfile, &failed);
    if (!failed)
        return value;
    cJSON_Delete(value);
    errno = ENOMEM;
    return NULL;
}

cJSON *service_schema(void)
{
    return service_schema_for(SERVICE_RULES_POSIX);
}
