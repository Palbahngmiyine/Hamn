/*
 * The settings of a service (host/service/definition.h). Limits, key names and
 * rules are written out here from the contract; service_fields is only
 * compared with them.
 *
 *   test_service_definition [SEED]    every case; SEED (decimal) repeats the
 *                                     mutated files of an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "core/lifecycle.h"
#include "core/profile.h"
#include "service/definition.h"
#include "util/proc.h"

static char reason[SERVICE_REASON_CAP];
static char home[64];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; reason: %s\n", __FILE__,    \
                    __LINE__, #condition, strerror(errno), reason);           \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* Values that must never come out of the module. */
#define ENV_VALUE "env-value-marker"
#define SECRET_VALUE "secret-value-marker"
#define ARG_VALUE "arg-value-marker"
#define BUILD_VALUE "build-value-marker"

static void has_no_value(const char *text)
{
    REQUIRE(!strstr(text, "-value-marker"));
}

/* ---- Documents ---- */

struct part {
    const char *key;
    const char *text; /* what follows "  key:" */
};

/* Every key that a definition file can have. */
static const struct part full[] = {
    { "image", "\n    profile: default\n    build:\n      context: web\n"
      "      dockerfile: Dockerfile.prod\n      args: {MODE: " BUILD_VALUE
      "}\n      secrets: [npm_auth]" },
    { "command", " [node, " ARG_VALUE "]" },
    { "args", " [--flag, \"\"]" },
    { "port", " 8080" },
    { "listen", " 127.0.0.1:18080" },
    { "protocol", " http" },
    { "idleSeconds", " 300" },
    { "cpus", " 2" },
    { "memoryMiB", " 512" },
    { "rootGiB", " 4" },
    { "data", " {mountPoint: /data, sizeGiB: 10}" },
    { "connects", " [db, queue]" },
    { "env", " {LEVEL: " ENV_VALUE ", PORT: 80, EMPTY: \"\"}" },
    { "secretEnv", " [DB_PASSWORD, API_KEY]" },
    { "atLogin", " true" },
};
#define PARTS (sizeof(full) / sizeof(full[0]))

struct buffer {
    char text[3 * PROFILE_DEFINITION_CAP];
    size_t length;
};
static struct buffer document;

static void put(struct buffer *buffer, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    int count = vsnprintf(buffer->text + buffer->length,
                          sizeof(buffer->text) - buffer->length, format,
                          arguments);
    va_end(arguments);
    REQUIRE(count >= 0 &&
            (size_t)count < sizeof(buffer->text) - buffer->length);
    buffer->length += (size_t)count;
}

/* The full definition with the text of one key replaced (NULL: left out), and
 * a second one, for rules between two. */
static void compose2(const char *key, const char *text, const char *key2,
                     const char *text2)
{
    document.length = 0;
    put(&document, "apiVersion: hamn/v1\nkind: Service\nmetadata:\n"
        "  name: web\nspec:\n");
    int used = !key, used2 = !key2;
    for (size_t index = 0; index < PARTS; index++) {
        const char *value = full[index].text;
        if (key && strcmp(key, full[index].key) == 0)
            value = text, used = 1;
        if (key2 && strcmp(key2, full[index].key) == 0)
            value = text2, used2 = 1;
        if (value)
            put(&document, "  %s:%s\n", full[index].key, value);
    }
    if (!used)
        put(&document, "  %s:%s\n", key, text);
    if (!used2)
        put(&document, "  %s:%s\n", key2, text2);
}

static void compose(const char *key, const char *text)
{
    compose2(key, text, NULL, NULL);
}

static int parse(struct service_definition *definition)
{
    int rc = service_definition_parse(document.text, document.length,
                                      definition, reason);
    int error = errno;
    has_no_value(reason);
    if (rc != 0) {
        static const struct service_definition empty;
        int is_docker = strstr(document.text, "\nkind: Profile\n") != NULL;
        REQUIRE(rc == -1 && error == (is_docker ? ENOTSUP : EINVAL) &&
                reason[0]);
        REQUIRE(memcmp(definition, &empty, sizeof(empty)) == 0);
        for (const char *cursor = reason; *cursor; cursor++)
            REQUIRE(*cursor >= 0x20 && *cursor < 0x7f);
    }
    return rc;
}

static void accepts(const char *key, const char *text)
{
    struct service_definition definition;
    compose(key, text);
    if (parse(&definition) != 0) {
        fprintf(stderr, "refused %s:%.200s\n", key, text ? text : " (absent)");
        REQUIRE(!"accepted");
    }
    service_definition_free(&definition);
}

/* Refused with a reason that contains mention. */
static void refuses(const char *key, const char *text, const char *mention)
{
    struct service_definition definition;
    compose(key, text);
    if (parse(&definition) == 0 || !strstr(reason, mention)) {
        fprintf(stderr, "%s:%.200s should be refused with \"%s\"\n", key,
                text ? text : " (absent)", mention);
        REQUIRE(!"refused");
    }
}

/* What vm apply adds before it stores a definition. */
static void complete(struct service_definition *definition)
{
    free(definition->image_id);
    free(definition->root_disk);
    REQUIRE((definition->image_id = strdup("sha256:"
        "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff")));
    REQUIRE((definition->root_disk = strdup("root-0123456789abcdef.img")));
    if (definition->build_context) {
        free(definition->build_context);
        free(definition->build_dockerfile);
        REQUIRE((definition->build_context = strdup("/srv/web")));
        REQUIRE((definition->build_dockerfile = strdup("/srv/web/Dockerfile")));
    }
    for (size_t index = 0; index < definition->secret_env.count; index++)
        REQUIRE(service_map_set(&definition->secrets,
                                definition->secret_env.items[index],
                                SECRET_VALUE) == 0);
}

/* The full definition as it is stored. */
static void stored_full(struct service_definition *definition)
{
    compose(NULL, NULL);
    REQUIRE(parse(definition) == 0);
    complete(definition);
}

/* text -> definition -> text is stable, and the definition the same. */
static void round_trip(const struct service_definition *definition)
{
    struct service_definition again;
    char *first, *second;
    size_t first_length, second_length;
    REQUIRE(service_definition_text(definition, &first, &first_length,
                                    reason) == 0);
    REQUIRE(strlen(first) == first_length &&
            strncmp(first, "kind: Service\n", 14) == 0);
    REQUIRE(service_definition_parse_stored(definition->name, first,
                                            first_length, &again,
                                            reason) == 0);
    REQUIRE(service_definition_diff(definition, &again) == 0);
    REQUIRE(service_definition_text(&again, &second, &second_length,
                                    reason) == 0);
    REQUIRE(second_length == first_length && strcmp(first, second) == 0);
    service_definition_free(&again);
    free(first);
    free(second);
}

/* ---- Single settings ---- */

static void every_setting_is_read(void)
{
    struct service_definition web;
    compose(NULL, NULL);
    REQUIRE(parse(&web) == 0);
    REQUIRE(strcmp(web.name, "web") == 0 && !web.dir[0]);
    REQUIRE(strcmp(web.image_profile, "default") == 0);
    REQUIRE(strcmp(web.build_context, "web") == 0 &&
            strcmp(web.build_dockerfile, "Dockerfile.prod") == 0);
    REQUIRE(web.build_args.count == 1 &&
            strcmp(service_map_get(&web.build_args, "MODE"), BUILD_VALUE) == 0);
    REQUIRE(web.build_secrets.count == 1 &&
            strcmp(web.build_secrets.items[0], "npm_auth") == 0);
    REQUIRE(!web.image_reference);
    REQUIRE(web.command.count == 2 &&
            strcmp(web.command.items[0], "node") == 0 &&
            strcmp(web.command.items[1], ARG_VALUE) == 0);
    REQUIRE(web.args.count == 2 && strcmp(web.args.items[0], "--flag") == 0 &&
            web.args.items[1][0] == '\0');
    REQUIRE(web.port == 8080 && strcmp(web.listen, "127.0.0.1:18080") == 0);
    REQUIRE(web.protocol == SERVICE_PROTOCOL_HTTP && web.idle_seconds == 300);
    REQUIRE(web.cpus == 2 && web.mem_mib == 512 && web.root_gib == 4);
    REQUIRE(strcmp(web.data_mount_point, "/data") == 0 && web.data_gib == 10);
    REQUIRE(web.connects.count == 2 &&
            strcmp(web.connects.items[0], "db") == 0 &&
            strcmp(web.connects.items[1], "queue") == 0);
    /* Sorted by name, and a number is its text. */
    REQUIRE(web.env.count == 3 && strcmp(web.env.items[0].name, "EMPTY") == 0 &&
            strcmp(web.env.items[1].name, "LEVEL") == 0 &&
            strcmp(web.env.items[2].value, "80") == 0);
    REQUIRE(web.secret_env.count == 2 && web.secrets.count == 0);
    REQUIRE(web.at_login == 1 && !web.image_id && !web.root_disk);
    complete(&web);
    round_trip(&web);
    service_definition_free(&web);
}

static void only_the_required_settings_are_required(void)
{
    static const char *const required[] = { "image", "port", "cpus",
                                            "memoryMiB", "rootGiB" };
    char expected[64];
    for (size_t index = 0; index < PARTS; index++) {
        int needed = 0;
        for (size_t at = 0; at < 5; at++)
            needed |= strcmp(full[index].key, required[at]) == 0;
        snprintf(expected, sizeof(expected), "spec.%s is required",
                 full[index].key);
        if (needed)
            refuses(full[index].key, NULL, expected);
        else if (strcmp(full[index].key, "protocol") == 0)
            refuses("protocol", NULL, "spec.protocol is required with listen");
        else
            accepts(full[index].key, NULL);
    }
    /* Without listen there is no protocol to know. */
    struct service_definition definition;
    compose2("listen", NULL, "protocol", NULL);
    REQUIRE(parse(&definition) == 0 && !definition.listen &&
            definition.protocol == SERVICE_PROTOCOL_NONE);
    service_definition_free(&definition);

    refuses("image", " {reference: nginx}", "spec.image.profile is required");
    refuses("image", " {profile: default, build: {dockerfile: x}}",
            "spec.image.build.context is required");
    refuses("data", " {sizeGiB: 1}", "spec.data.mountPoint is required");
    refuses("data", " {mountPoint: /data}", "spec.data.sizeGiB is required");
}

static void every_wrong_type_is_refused(void)
{
    /* The keys in the order of `full`, and for the forms below whether a key
     * takes them: a word, a number, true, a list, a mapping, nothing. */
    static const char *const forms[] = { " word", " 20", " true", " [word]",
                                         " {word: x}", "" };
    static const char takes[PARTS][7] = {
        /* image */ "------", /* command */ "---x--", /* args */ "---x--",
        /* port */ "-x----", /* listen */ "------", /* protocol */ "------",
        /* idleSeconds */ "-x----", /* cpus */ "-x----",
        /* memoryMiB */ "------", /* rootGiB */ "-x----", /* data */ "------",
        /* connects */ "---x--", /* env */ "----x-", /* secretEnv */ "---x--",
        /* atLogin */ "--x---",
    };
    for (size_t index = 0; index < PARTS; index++) {
        for (size_t form = 0; form < 6; form++) {
            if (takes[index][form] == 'x')
                accepts(full[index].key, forms[form]);
            else
                refuses(full[index].key, forms[form], full[index].key);
        }
    }
    static const struct { const char *key, *text, *mention; } nested[] = {
        { "image", " {profile: [a], reference: x}", "image.profile" },
        { "image", " {profile: default, reference: [x]}", "image.reference" },
        { "image", " {profile: default, build: web}", "image.build" },
        { "image", " {profile: default, build: {context: [a]}}", "context" },
        { "image", " {profile: default, build: {context: a, dockerfile: {}}}",
          "dockerfile" },
        { "image", " {profile: default, build: {context: a, args: [A]}}",
          "image.build.args" },
        { "image", " {profile: default, build: {context: a, args: {A: [b]}}}",
          "image.build.args.A" },
        { "image", " {profile: default, build: {context: a, secrets: A}}",
          "image.build.secrets" },
        { "data", " {mountPoint: [/data], sizeGiB: 1}", "data.mountPoint" },
        { "data", " {mountPoint: /data, sizeGiB: x}", "data.sizeGiB" },
        { "command", " [[a]]", "command[0]" },
        { "args", " [a, {b: c}]", "args[1]" },
        { "env", " {A: {b: c}}", "env.A" },
        { "env", " {[a]: b}", "env has an entry" },
        { "connects", " [db, [a]]", "connects[1]" },
        { "secretEnv", " [{a: b}]", "secretEnv[0]" },
        /* A quoted number or truth value is text. */
        { "port", " \"8080\"", "spec.port" },
        { "atLogin", " \"true\"", "spec.atLogin" },
        { "atLogin", " yes", "spec.atLogin" },
        { "cpus", " 2.0", "spec.cpus" },
        { "cpus", " +2", "spec.cpus" },
        { "cpus", " 02", "spec.cpus" },
        { "cpus", " 0x2", "spec.cpus" },
        { "cpus", " -2", "spec.cpus" },
        { "cpus", " 18446744073709551618", "spec.cpus" },
        { "cpus", " 4294967297", "spec.cpus" },
        { "protocol", " HTTP", "http or tcp" },
        { "protocol", " udp", "http or tcp" },
    };
    for (size_t index = 0; index < sizeof(nested) / sizeof(nested[0]); index++)
        refuses(nested[index].key, nested[index].text, nested[index].mention);
}

static const char *list_of(size_t count, const char *prefix)
{
    static struct buffer buffer;
    buffer.length = 0;
    for (size_t index = 0; index < count; index++)
        put(&buffer, "\n    - %s%zu", prefix, index);
    return buffer.text;
}

static const char *map_of(size_t count)
{
    static struct buffer buffer;
    buffer.length = 0;
    for (size_t index = 0; index < count; index++)
        put(&buffer, "\n    n%zu: x", index);
    return buffer.text;
}

/* " " and count times letter, between before and after. */
static const char *long_text(const char *before, size_t count,
                             const char *after)
{
    static struct buffer buffer;
    buffer.length = 0;
    put(&buffer, "%s", before);
    REQUIRE(buffer.length + count < sizeof(buffer.text));
    memset(buffer.text + buffer.length, 'a', count);
    buffer.length += count;
    buffer.text[buffer.length] = '\0';
    put(&buffer, "%s", after);
    return buffer.text;
}

static void every_limit_holds_exactly(void)
{
    static const struct { const char *key; unsigned min, max; } numbers[] = {
        { "port", 1, 65535 },       { "idleSeconds", 10, 31536000 },
        { "cpus", 1, 256 },         { "memoryMiB", 128, 1048576 },
        { "rootGiB", 1, 1024 },
    };
    char text[128];
    for (size_t index = 0; index < 5; index++) {
        const char *key = numbers[index].key;
        const unsigned good[] = { numbers[index].min, numbers[index].max };
        const unsigned bad[] = { numbers[index].min - 1,
                                 numbers[index].max + 1, 0 };
        for (size_t at = 0; at < 2; at++) {
            snprintf(text, sizeof(text), " %u", good[at]);
            accepts(key, text);
        }
        for (size_t at = 0; at < 3; at++) {
            snprintf(text, sizeof(text), " %u", bad[at]);
            refuses(key, text, key);
        }
    }
    accepts("data", " {mountPoint: /data, sizeGiB: 1024}");
    refuses("data", " {mountPoint: /data, sizeGiB: 1025}", "data.sizeGiB");
    refuses("data", " {mountPoint: /data, sizeGiB: 0}", "data.sizeGiB");

    static const struct { const char *key; size_t max; } lists[] = {
        { "command", 256 }, { "args", 256 }, { "connects", 32 },
        { "secretEnv", 64 },
    };
    for (size_t index = 0; index < 4; index++) {
        accepts(lists[index].key, list_of(lists[index].max, "n"));
        refuses(lists[index].key, list_of(lists[index].max + 1, "n"),
                "holds at most");
    }
    accepts("env", map_of(256));
    refuses("env", map_of(257), "spec.env holds at most 256");
    char image[4096];
    snprintf(image, sizeof(image), " {profile: default, build: {context: a, "
             "args: {");
    for (int index = 0; index < 65; index++)
        snprintf(image + strlen(image), sizeof(image) - strlen(image),
                 "n%d: x%s", index, index < 64 ? ", " : "}}}");
    refuses("image", image, "spec.image.build.args holds at most 64");
    snprintf(image, sizeof(image), " {profile: default, build: {context: a, "
             "secrets: [");
    for (int index = 0; index < 65; index++)
        snprintf(image + strlen(image), sizeof(image) - strlen(image),
                 "n%d%s", index, index < 64 ? ", " : "]}}");
    refuses("image", image, "spec.image.build.secrets holds at most 64");

    accepts("command", long_text(" [\"", 16384, "\"]"));
    refuses("command", long_text(" [\"", 16385, "\"]"), "spec.command[0]");
    accepts("args", long_text(" [\"", 16384, "\"]"));
    refuses("args", long_text(" [\"", 16385, "\"]"), "spec.args[0]");
    accepts("env", long_text(" {A: \"", 16384, "\"}"));
    refuses("env", long_text(" {A: \"", 16385, "\"}"), "spec.env.A");
    accepts("env", long_text(" {", 128, ": x}"));
    refuses("env", long_text(" {", 129, ": x}"), "spec.env");
    accepts("secretEnv", long_text(" [", 128, "]"));
    refuses("secretEnv", long_text(" [", 129, "]"), "spec.secretEnv[0]");
    accepts("connects", long_text(" [", 63, "]"));
    refuses("connects", long_text(" [", 64, "]"), "spec.connects[0]");
    accepts("image", long_text(" {profile: default, reference: ", 512, "}"));
    refuses("image", long_text(" {profile: default, reference: ", 513, "}"),
            "spec.image.reference");
    accepts("image", long_text(" {profile: ", 63, ", reference: x}"));
    refuses("image", long_text(" {profile: ", 64, ", reference: x}"),
            "spec.image.profile");
    accepts("image", long_text(" {profile: default, build: {context: ", 1023,
                               "}}"));
    refuses("image", long_text(" {profile: default, build: {context: ", 1024,
                               "}}"), "spec.image.build.context");
    refuses("image", long_text(" {profile: default, build: {context: a, "
                               "dockerfile: ", 1024, "}}"), "dockerfile");
    refuses("image", " {profile: default, build: {context: \"\"}}", "context");
    accepts("data", long_text(" {sizeGiB: 1, mountPoint: /", 1022, "}"));
    refuses("data", long_text(" {sizeGiB: 1, mountPoint: /", 1023, "}"),
            "data.mountPoint");

    /* A whole file of 64 KiB, and one byte more. */
    struct service_definition definition;
    compose(NULL, NULL);
    size_t rest = PROFILE_DEFINITION_CAP - document.length;
    put(&document, "#%s", long_text("", rest - 2, "\n"));
    REQUIRE(document.length == PROFILE_DEFINITION_CAP);
    REQUIRE(parse(&definition) == 0);
    service_definition_free(&definition);
    put(&document, "\n");
    REQUIRE(parse(&definition) == -1 && strstr(reason, "65536 bytes"));
}

static void names_and_addresses_are_checked(void)
{
    static const char *const listens[] = {
        "127.0.0.1:1", "127.0.0.1:65535", "\"[::1]:8080\"",
    };
    char text[256];
    for (size_t index = 0; index < 3; index++) {
        snprintf(text, sizeof(text), " %s", listens[index]);
        accepts("listen", text);
    }
    static const char *const bad_listens[] = {
        "0.0.0.0:80", "\"[::]:80\"", "\"*:80\"", "localhost:80", "\":80\"",
        "192.168.0.2:80", "127.0.0.2:80", "127.1:80", "127.0.0.1", "8080",
        "127.0.0.1:0", "127.0.0.1:65536", "127.0.0.1:080", "127.0.0.1:99999",
        "\"127.0.0.1: 80\"", "\"127.0.0.1:80 \"", "\"127.0.0.1:80\\n\"",
        "\"::1:80\"", "\"[::1%lo0]:80\"", "\"[0:0:0:0:0:0:0:1]:80\"",
        "\"127.0.0.1:80\\0\"",
    };
    for (size_t index = 0; index < sizeof(bad_listens) / sizeof(char *);
         index++) {
        snprintf(text, sizeof(text), " %s", bad_listens[index]);
        refuses("listen", text, "127.0.0.1:<port> or [::1]:<port>");
    }
    struct service_address address;
    REQUIRE(service_address_parse("127.0.0.1:18080", &address) == 0 &&
            address.family == AF_INET && address.port == 18080 &&
            strcmp(address.host, "127.0.0.1") == 0);
    REQUIRE(service_address_parse("[::1]:443", &address) == 0 &&
            address.family == AF_INET6 && address.port == 443 &&
            strcmp(address.host, "::1") == 0);
    REQUIRE(service_address_parse("127.0.0.1:", &address) == -1);

    static const struct { const char *names, *mention; } connects[] = {
        { " [localhost]", "the VM itself" }, { " [LocalHost]", "the VM itself" },
        { " [ip6-localhost]", "the VM itself" },
        { " [ip6-loopback]", "the VM itself" },
        { " [\"1\"]", "network address" }, { " [\"0123\"]", "network address" },
        { " [\"0x7f\"]", "network address" }, { " [\"0X\"]", "network address" },
        { " [web]", "the service itself" }, { " [WEB]", "the service itself" },
        { " [db, queue, db]", "twice" }, { " [db, DB]", "twice" },
        { " [\"a.b\"]", "connects[0]" }, { " [\"a b\"]", "connects[0]" },
        { " [\"\"]", "connects[0]" }, { " [\"../x\"]", "connects[0]" },
        { " [\"db\\n\"]", "connects[0]" },
        /* ~/.hamn/cache is no profile. */
        { " [cache]", "not a valid service name" },
    };
    for (size_t index = 0; index < sizeof(connects) / sizeof(connects[0]);
         index++)
        refuses("connects", connects[index].names, connects[index].mention);
    accepts("connects", " [0xdb-1, 1a, a1, 0xg, _]");
    accepts("connects", " []");

    /* These could be a value in the wrong place, so they are not quoted. */
    refuses("secretEnv", " [DB=" SECRET_VALUE "]", "spec.secretEnv[0] must");
    refuses("secretEnv", " [OK, " SECRET_VALUE "]", "spec.secretEnv[1] must");
    refuses("secretEnv", " [1A]", "spec.secretEnv[0]");
    refuses("secretEnv", " [A.B]", "spec.secretEnv[0]");
    refuses("secretEnv", " [A, B, A]", "A is there twice");
    refuses("env", " {\"A=" ENV_VALUE "\": x}", "not a valid one");
    refuses("env", " {\"\": x}", "not a valid one");
    refuses("env", " {A: x, B: y, A: z}", "spec.env.A is there twice");
    refuses("env", " {A: \"x\\0y\"}", "spec.env.A");
    accepts("env", " {discovery.type: single-node, _a-b: x}");
    refuses("env", " {API_KEY: " ENV_VALUE "}", "both env and secretEnv");
    refuses("command", " [\"\", a]", "command[0] must not be empty");
    refuses("image", " {profile: default, build: {context: a, secrets: "
            "[tok=" SECRET_VALUE "]}}", "image.build.secrets[0]");
    refuses("image", " {profile: default, build: {context: a, secrets: "
            "[a, a]}}", "a is there twice");
    refuses("image", " {profile: default, build: {context: a, args: {A-B: x}}}",
            "image.build.args");

    refuses("image", " {profile: default}", "exactly one of build and");
    refuses("image", " {profile: default, reference: x, build: {context: a}}",
            "exactly one of build and");
    refuses("image", " {profile: a/b, reference: x}", "image.profile");
    accepts("image", " {profile: default, reference: "
            "\"localhost:5000/a/b:1.2@sha256:00\"}");
    refuses("image", " {profile: default, reference: --privileged}",
            "image.reference");
    refuses("image", " {profile: default, reference: \"a b\"}",
            "image.reference");

    static const char *const mounts[] = { "/", "data", "/data/", "/a//b",
        "/a/../b", "/a/.", "/dev", "/dev/shm", "/proc", "/sys/fs",
        "\"/a\\nb\"" };
    for (size_t index = 0; index < sizeof(mounts) / sizeof(mounts[0]);
         index++) {
        snprintf(text, sizeof(text), " {mountPoint: %s, sizeGiB: 1}",
                 mounts[index]);
        refuses("data", text, "data.mountPoint");
    }
    accepts("data", " {mountPoint: /devices, sizeGiB: 1}");
}

static void the_document_has_one_form(void)
{
    static const char *const docker[] = { "docker", "mounts", "mountHome",
        "homeReadOnly", "mountInotify", "sshAgent", "provision", "diskGiB",
        "rosetta", "nestedVirtualization" };
    for (size_t index = 0; index < sizeof(docker) / sizeof(char *); index++)
        refuses(docker[index], " true", "is a setting of a Docker VM");
    refuses("stored", " {imageId: x}", "unknown key spec.stored");
    refuses("Port", " 1", "unknown key spec.Port");
    refuses("image.profile", " a", "unknown key spec.image.profile");
    refuses("? [a]\n  ", " a", "not a short text");
    /* KEY=value where a key belongs is not quoted, at any depth. */
    refuses("TOKEN=" SECRET_VALUE, " x", "spec has a key that is not a valid");
    refuses("TOKEN " SECRET_VALUE, " x", "spec has a key that is not a valid");
    refuses("image", " {profile: default, TOKEN=" SECRET_VALUE "}",
            "spec.image has a key that is not a valid name (line ");
    refuses("image", " {profile: default, build: {context: a, TOKEN="
            SECRET_VALUE "}}", "spec.image.build has a key that is not a valid");
    refuses("data", " {TOKEN=" SECRET_VALUE "}",
            "spec.data has a key that is not a valid");
    refuses("data", " {\"=\": 1}", "spec.data has a key that is not a valid");
    refuses("data", " {\"\": 1}", "spec.data has a key that is not a valid");
    refuses("image", " {profile: default, reference: x, tag: y}",
            "unknown key spec.image.tag");
    refuses("data", " {mountPoint: /d, sizeGiB: 1, port: 1}",
            "unknown key spec.data.port");
    /* Each key twice, also within a mapping. */
    for (size_t index = 0; index < PARTS; index++) {
        struct service_definition definition;
        compose(NULL, NULL);
        put(&document, "  %s:%s\n", full[index].key, full[index].text);
        REQUIRE(parse(&definition) == -1 && strstr(reason, "there twice") &&
                strstr(reason, full[index].key));
    }
    refuses("data", " {mountPoint: /d, sizeGiB: 1, sizeGiB: 2}",
            "spec.data.sizeGiB is there twice");

#define HEAD "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\n"
#define SPEC "spec: {image: {profile: a, reference: b}, port: 1, cpus: 1, " \
             "memoryMiB: 128, rootGiB: 1}\n"
    static const struct { const char *text, *mention; } roots[] = {
        { HEAD SPEC, NULL },
        { SPEC "metadata: {name: web}\nkind: Service\napiVersion: hamn/v1\n",
          NULL },
        { HEAD, "spec is required" },
        { "kind: Service\nmetadata: {name: web}\n" SPEC, "apiVersion" },
        { "apiVersion: hamn/v2\nkind: Service\nmetadata: {name: web}\n" SPEC,
          "apiVersion must be hamn/v1" },
        { "apiVersion: hamn/v1\nmetadata: {name: web}\n" SPEC,
          "kind must be Service" },
        { "apiVersion: hamn/v1\nkind: Profile\nmetadata: {name: web}\n" SPEC,
          "kind must be Service" },
        { "apiVersion: hamn/v1\nkind: Service\n" SPEC, "metadata.name" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: {}\n" SPEC,
          "metadata.name" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: web\n" SPEC,
          "metadata" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: a/b}\n" SPEC,
          "metadata.name" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: [a]}\n" SPEC,
          "metadata.name" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: a, name: b}\n"
          SPEC, "metadata" },
        { "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: a, labels: {}}"
          "\n" SPEC, "metadata" },
        { HEAD SPEC "kind: Service\n", "kind is there twice" },
        { HEAD SPEC SPEC, "spec is there twice" },
        { HEAD SPEC "status: {}\n", "nothing else" },
        { HEAD "spec: []\n", "spec must be a mapping" },
        { HEAD SPEC "---\n" HEAD SPEC, "exactly one" },
        { "", "exactly one" },
        { "[kind, Service]\n", "kind must be Service" },
        { "kind: Service\nspec: &a {}\n", "anchors" },
        { "kind: Service\nspec: *a\n", "aliases" },
        { "kind: Service\nspec: !!map {}\n", "tags" },
        { "%TAG ! tag:x,2000:\n---\nkind: Service\n", "tag directives" },
        { "kind: Service\nspec: [[[[[[[[[[[[[[[[[[[[a]]]]]]]]]]]]]]]]]]]]\n",
          "nested too deeply" },
        { "kind: Service\nspec: {a\n", "" },
    };
    for (size_t index = 0; index < sizeof(roots) / sizeof(roots[0]); index++) {
        struct service_definition definition;
        document.length = 0;
        put(&document, "%s", roots[index].text);
        int rc = parse(&definition);
        if ((rc == 0) != !roots[index].mention ||
            (rc != 0 && !strstr(reason, roots[index].mention))) {
            fprintf(stderr, "document: %s\n", roots[index].text);
            REQUIRE(!"the expected answer");
        }
        service_definition_free(&definition);
    }
    /* A NUL ends no text early. */
    struct service_definition definition;
    static const char nul[] = HEAD SPEC "\0: x\n";
    REQUIRE(service_definition_parse(nul, sizeof(nul) - 1, &definition,
                                     reason) == -1);
}

/* ---- The stored form, differences and JSON ---- */

static void only_storable_text_is_stored(void)
{
    struct service_definition web;
    char *text;
    size_t length;
    /* Every character that YAML treats in its own way. */
    static const char *const values[] = {
        "a: b", "#x", "'", "\"", "\\", " lead and trail ", "\n", "\r\n", "\t",
        "- a", "{}", "~", "null", "%x", "\x01\x1f\x7f", "\xc2\x85", "\xc2\xa0",
        "\xe2\x80\xa8\xe2\x80\xa9", "\xef\xbb\xbf", "\xef\xbf\xbe",
        "\xef\xbf\xbd", "\xed\x95\x9c\xea\xb8\x80", "\xf0\x9f\x9a\x80",
        "\xf4\x8f\xbf\xbf", "\\n", "\\u0041", "$(x)", "*a", "&a", "!!int 3",
    };
    stored_full(&web);
    for (size_t index = 0; index < sizeof(values) / sizeof(values[0]);
         index++) {
        char name[16];
        snprintf(name, sizeof(name), "V%zu", index);
        REQUIRE(service_map_set(&web.env, name, values[index]) == 0);
        REQUIRE(service_map_set(&web.secrets, "API_KEY", values[index]) == 0);
        round_trip(&web);
    }
    /* Not UTF-8: a lone byte, a cut, an overlong form, a surrogate, too big. */
    static const char *const broken[] = { "\xff", "a\xe2\x80", "\xc0\xaf",
        "\xed\xa0\x80", "\xf4\x90\x80\x80", "\x80" };
    for (size_t index = 0; index < sizeof(broken) / sizeof(broken[0]);
         index++) {
        REQUIRE(service_map_set(&web.secrets, "API_KEY", broken[index]) == 0);
        errno = 0;
        REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
                errno == EILSEQ && !text && length == 0);
        REQUIRE(strstr(reason, "stored.secrets") != NULL);
    }
    service_definition_free(&web);

    /* What the reader would refuse is not written. */
    stored_full(&web);
    REQUIRE(service_map_set(&web.secrets, "OTHER", SECRET_VALUE) == 0);
    REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
            errno == EINVAL && strstr(reason, "not in secretEnv"));
    service_definition_free(&web);
    static const char *const disks[] = { "root-a/../../x.img", "root-.img",
        "data.img", "root-a.img.x", "" };
    for (size_t index = 0; index < 5; index++) {
        stored_full(&web);
        free(web.root_disk);
        REQUIRE((web.root_disk = strdup(disks[index])));
        REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
                errno == EINVAL && strstr(reason, "stored.rootDisk"));
        service_definition_free(&web);
    }
    stored_full(&web);
    free(web.image_id);
    web.image_id = NULL;
    REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
            strstr(reason, "stored.imageId is required"));
    service_definition_free(&web);
    stored_full(&web);
    web.port = 65536;
    REQUIRE(service_definition_text(&web, &text, &length, reason) == -1);
    web.port = 1;
    /* A relative path would mean another folder to each process. */
    free(web.build_context);
    REQUIRE((web.build_context = strdup("srv")));
    REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
            strstr(reason, "absolute"));
    service_definition_free(&web);

    /* Too much for config.yaml altogether, though no value is too long. */
    stored_full(&web);
    const char *half = long_text("", 16000, "");
    for (int index = 0; index < 5; index++) {
        char name[8];
        snprintf(name, sizeof(name), "L%d", index);
        REQUIRE(service_map_set(&web.env, name, half) == 0);
    }
    REQUIRE(service_definition_text(&web, &text, &length, reason) == -1 &&
            errno == EOVERFLOW);
    service_definition_free(&web);

    /* `stored` belongs to config.yaml, and must be whole there. */
    static const char *const files[] = {
        "kind: Service\nimage: {profile: a, reference: b}\nport: 1\ncpus: 1\n"
        "memoryMiB: 128\nrootGiB: 1\n",
        "kind: Service\nimage: {profile: a, reference: b}\nport: 1\ncpus: 1\n"
        "memoryMiB: 128\nrootGiB: 1\nstored: {imageId: x, rootDisk: y}\n",
        "kind: Service\napiVersion: hamn/v1\n",
        "cpus: 1\n",
        "kind: Service\nTOKEN=" SECRET_VALUE ": x\n",
        "kind: Service\nstored: {TOKEN=" SECRET_VALUE "}\n",
    };
    static const char *const mentions[] = { "stored is required",
        "stored.imageId", "unknown key apiVersion", "a Docker VM",
        "config.yaml has a key that is not a valid name (line 2)",
        "stored has a key that is not a valid name (line 2)" };
    for (size_t index = 0; index < sizeof(files) / sizeof(files[0]);
         index++) {
        REQUIRE(service_definition_parse_stored(
                    "web", files[index], strlen(files[index]), &web,
                    reason) == -1 && strstr(reason, mentions[index]));
        has_no_value(reason);
    }
}

/* Changes the one field so that it stays valid. */
static void change(struct service_definition *definition,
                   const struct service_field *field)
{
    void *at = (char *)definition + field->offset;
    static const struct { const char *key, *value; } texts[] = {
        { "image.profile", "other" }, { "image.build.context", "/srv/two" },
        { "image.build.dockerfile", "/srv/web/Other" },
        { "image.reference", "nginx:2" }, { "listen", "[::1]:9" },
        { "data.mountPoint", "/var/lib/x" },
        { "stored.imageId", "sha256:ffffffffffffffffffffffffffffffff"
          "ffffffffffffffffffffffffffffffff" },
        { "stored.rootDisk", "root-fedcba9876543210.img" },
    };
    switch (field->type) {
    case SERVICE_FIELD_NUMBER:
        ++*(unsigned *)at;
        return;
    case SERVICE_FIELD_BOOLEAN:
        *(int *)at = !*(int *)at;
        return;
    case SERVICE_FIELD_WORD:
        *(enum service_protocol *)at = SERVICE_PROTOCOL_TCP;
        return;
    case SERVICE_FIELD_LIST: {
        struct service_list *list = at;
        free(list->items[0]);
        REQUIRE((list->items[0] = strdup("changed")));
        return;
    }
    case SERVICE_FIELD_MAP: {
        struct service_map *map = at;
        REQUIRE(service_map_set(map, map->items[0].name, "changed") == 0);
        return;
    }
    case SERVICE_FIELD_TEXT:
        for (size_t index = 0; index < sizeof(texts) / sizeof(texts[0]);
             index++) {
            if (strcmp(texts[index].key, field->key) == 0) {
                free(*(char **)at);
                REQUIRE((*(char **)at = strdup(texts[index].value)));
                return;
            }
        }
        break;
    case SERVICE_FIELD_OBJECT:
        break;
    }
    REQUIRE(!"a value for every text field");
}

static void a_change_of_each_field_is_seen_and_shown(void)
{
    struct service_definition before, after;
    size_t checked = 0;
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        int reference = strcmp(field->key, "image.reference") == 0;
        if (field->type == SERVICE_FIELD_OBJECT)
            continue;
        stored_full(&before);
        stored_full(&after);
        if (reference) {
            struct service_definition *both[] = { &before, &after };
            for (int at = 0; at < 2; at++) {
                free(both[at]->build_context);
                free(both[at]->build_dockerfile);
                both[at]->build_context = both[at]->build_dockerfile = NULL;
                REQUIRE((both[at]->image_reference = strdup("nginx:1")));
                /* The settings of a build go with it. */
                service_list_free(&both[at]->build_secrets);
            }
        }
        change(&after, field);
        REQUIRE(service_definition_diff(&before, &after) ==
                UINT32_C(1) << index);
        REQUIRE(service_definition_diff(&after, &before) ==
                UINT32_C(1) << index);
        int secret_name = strcmp(field->key, "secretEnv") == 0;
        if (!secret_name && !reference)
            round_trip(&after);

        cJSON *changes = service_definition_changes(&before, &after);
        char *text = cJSON_PrintUnformatted(changes);
        REQUIRE(changes && text);
        has_no_value(text);
        const char *expected =
            strcmp(field->key, "stored.imageId") == 0 ? "image.id" :
            strcmp(field->key, "stored.secrets") == 0 ? "secretEnv" :
            strcmp(field->key, "stored.rootDisk") == 0 ? NULL : field->key;
        REQUIRE(cJSON_GetArraySize(changes) == (expected ? 1 : 0));
        if (expected) {
            const cJSON *item = cJSON_GetArrayItem(changes, 0);
            const cJSON *names = cJSON_GetObjectItemCaseSensitive(item,
                                                                  "names");
            REQUIRE(strcmp(cJSON_GetObjectItemCaseSensitive(
                               item, "key")->valuestring, expected) == 0);
            int is_map = field->type == SERVICE_FIELD_MAP || secret_name;
            int is_hidden = strcmp(field->key, "command") == 0 ||
                strcmp(field->key, "args") == 0;
            REQUIRE(!names == !is_map);
            REQUIRE(!is_map || cJSON_GetArraySize(names) ==
                    (secret_name ? 2 : 1)); /* one goes, one comes */
            REQUIRE(cJSON_HasObjectItem(item, "from") ==
                    (!is_map && !is_hidden));
        }
        cJSON_free(text);
        cJSON_Delete(changes);
        service_definition_free(&before);
        service_definition_free(&after);
        checked++;
    }
    REQUIRE(checked == 24); /* all but image, image.build, data and stored */

    /* Exact results: a number, a setting that goes, one that comes. */
    stored_full(&before);
    stored_full(&after);
    after.mem_mib = 1024;
    after.idle_seconds = 0;
    free(before.data_mount_point);
    before.data_mount_point = NULL;
    before.data_gib = 0;
    REQUIRE(service_map_set(&after.env, "NEW", ENV_VALUE) == 0);
    cJSON *changes = service_definition_changes(&before, &after);
    char *text = cJSON_PrintUnformatted(changes);
    REQUIRE(text && strcmp(text,
        "[{\"key\":\"idleSeconds\",\"from\":300,\"to\":null},"
        "{\"key\":\"memoryMiB\",\"from\":512,\"to\":1024},"
        "{\"key\":\"data.mountPoint\",\"from\":null,\"to\":\"/data\"},"
        "{\"key\":\"data.sizeGiB\",\"from\":null,\"to\":10},"
        "{\"key\":\"env\",\"names\":[\"NEW\"]}]") == 0);
    cJSON_free(text);
    cJSON_Delete(changes);

    /* A dry run knows no image yet, and then says nothing about it. */
    free(after.image_id);
    after.image_id = NULL;
    changes = service_definition_changes(&before, &after);
    text = cJSON_PrintUnformatted(changes);
    REQUIRE(text && !strstr(text, "image.id"));
    cJSON_free(text);
    cJSON_Delete(changes);
    service_definition_free(&before);
    service_definition_free(&after);
}

static void the_json_holds_what_rust_needs_and_no_secret(void)
{
    struct service_definition web;
    stored_full(&web);
    cJSON *value = service_definition_json(&web);
    char *text = cJSON_PrintUnformatted(value);
    REQUIRE(text && strcmp(text,
        "{\"name\":\"web\",\"image\":{\"profile\":\"default\",\"build\":{"
        "\"context\":\"/srv/web\",\"dockerfile\":\"/srv/web/Dockerfile\","
        "\"args\":{\"MODE\":\"" BUILD_VALUE "\"},\"secrets\":[\"npm_auth\"]}},"
        "\"port\":8080,\"listen\":\"127.0.0.1:18080\",\"protocol\":\"http\","
        "\"idleSeconds\":300,\"cpus\":2,\"memoryMiB\":512,\"rootGiB\":4,"
        "\"data\":{\"mountPoint\":\"/data\",\"sizeGiB\":10},"
        "\"connects\":[\"db\",\"queue\"],\"env\":[\"EMPTY\",\"LEVEL\",\"PORT\"],"
        "\"secretEnv\":[\"DB_PASSWORD\",\"API_KEY\"],\"atLogin\":true}") == 0);
    cJSON_free(text);
    cJSON_Delete(value);
    service_definition_free(&web);
}

/* ---- Mutated files ---- */

static uint32_t state;

static uint32_t next_random(uint32_t below)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state % below;
}

static void mutate(struct buffer *buffer)
{
    static const char *const pieces[] = { "\n", "  ", ": ", "- ", "[", "]",
        "{", "}", "\"", "'", "#", "&a ", "*a", "!!str ", "---\n", "\t", "\\x00",
        "|\n", ">\n", "? ", "\xef\xbb\xbf", "\xff", "999999999999", "-1", "~",
        "kind: Service\n", "stored:\n", "%YAML 1.1\n", "<<: ", "" };
    for (uint32_t count = 1 + next_random(4); count > 0; count--) {
        size_t length = buffer->length;
        if (length == 0)
            return;
        size_t at = next_random((uint32_t)length);
        size_t span = 1 + next_random(24);
        if (span > length - at)
            span = length - at;
        const char *piece = pieces[next_random(sizeof(pieces) /
                                               sizeof(pieces[0]))];
        size_t extra = strlen(piece);
        switch (next_random(5)) {
        case 0: /* one byte becomes another */
            buffer->text[at] = (char)next_random(256);
            break;
        case 1: /* a part goes */
            memmove(buffer->text + at, buffer->text + at + span,
                    length - at - span);
            buffer->length -= span;
            break;
        case 2: /* a part comes twice */
            memmove(buffer->text + at + span, buffer->text + at, length - at);
            buffer->length += span;
            break;
        case 3: /* something with a meaning in YAML is put in */
            memmove(buffer->text + at + extra, buffer->text + at, length - at);
            memcpy(buffer->text + at, piece, extra);
            buffer->length += extra;
            break;
        default: /* the end is cut off */
            if (next_random(8) == 0)
                buffer->length = at;
            break;
        }
    }
}

static void mutated_files_are_read_or_refused(uint32_t seed)
{
    struct service_definition web, definition;
    char *config;
    size_t config_length, accepted = 0, refused = 0;
    static struct buffer mutated;
    stored_full(&web);
    REQUIRE(service_definition_text(&web, &config, &config_length,
                                    reason) == 0);
    service_definition_free(&web);
    compose(NULL, NULL);
    state = seed;
    for (int round = 0; round < 20000; round++) {
        int stored = round % 2;
        mutated.length = stored ? config_length : document.length;
        memcpy(mutated.text, stored ? config : document.text, mutated.length);
        mutate(&mutated);
        /* An allocation of the exact size shows a read beyond the end. */
        char *exact = malloc(mutated.length + 1);
        REQUIRE(exact);
        memcpy(exact, mutated.text, mutated.length);
        int rc = stored ?
            service_definition_parse_stored("web", exact, mutated.length,
                                            &definition, reason) :
            service_definition_parse(exact, mutated.length, &definition,
                                     reason);
        if (rc != 0) {
            static const struct service_definition empty;
            REQUIRE(errno == EINVAL && reason[0]);
            REQUIRE(memcmp(&definition, &empty, sizeof(empty)) == 0);
            refused++;
        } else {
            /* Whatever is accepted can be stored, and means the same then. */
            if (!stored)
                complete(&definition);
            round_trip(&definition);
            cJSON *value = service_definition_json(&definition);
            REQUIRE(value);
            cJSON_Delete(value);
            service_definition_free(&definition);
            accepted++;
        }
        /* The same text for the readers of the kind. */
        struct profile_yaml_root root;
        char why[PROFILE_REASON_CAP];
        int scanned = profile_yaml_scan(exact, mutated.length, &root, why);
        REQUIRE(rc != 0 || (scanned == 0 && root.kind == PROFILE_KIND_SERVICE));
        free(exact);
    }
    free(config);
    REQUIRE(accepted > 500 && refused > 5000);
}

/* ---- Files ---- */

static void write_file(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0 && write(fd, text, strlen(text)) == (ssize_t)strlen(text) &&
            close(fd) == 0);
}

static const char *at_home(const char *path)
{
    static char paths[4][256];
    static int next;
    next = (next + 1) % 4;
    snprintf(paths[next], sizeof(paths[next]), "%s/%s", home, path);
    return paths[next];
}

static int resolve(const char *image, const char *path,
                   struct service_definition *definition)
{
    compose("image", image);
    REQUIRE(parse(definition) == 0);
    return service_definition_resolve(definition, path, reason);
}

static void resolve_refuses(const char *image, const char *mention)
{
    struct service_definition definition;
    if (resolve(image, at_home("project/web.yaml"), &definition) == 0 ||
        errno != EINVAL || !strstr(reason, mention)) {
        fprintf(stderr, "image:%s should be refused with \"%s\"\n", image,
                mention);
        REQUIRE(!"refused");
    }
    service_definition_free(&definition);
}

static void a_build_stays_in_the_folder_of_the_definition(void)
{
    struct service_definition definition;
    char expected[256], real_home[1024];
    REQUIRE(realpath(home, real_home) != NULL);
    REQUIRE(mkdir(at_home("project"), 0700) == 0);
    REQUIRE(mkdir(at_home("project/web"), 0700) == 0);
    REQUIRE(mkdir(at_home("project/docker"), 0700) == 0);
    REQUIRE(mkdir(at_home("outside"), 0700) == 0);
    write_file(at_home("project/web/Dockerfile"), "FROM scratch\n");
    write_file(at_home("project/docker/prod"), "FROM scratch\n");
    write_file(at_home("outside/Dockerfile"), "FROM scratch\n");
    REQUIRE(symlink("web", at_home("project/inner")) == 0);
    REQUIRE(symlink("../outside", at_home("project/outer")) == 0);
    REQUIRE(symlink("..", at_home("project/up")) == 0);
    REQUIRE(symlink("../../outside/Dockerfile",
                    at_home("project/web/linked")) == 0);
    REQUIRE(symlink("project/web.yaml", at_home("elsewhere.yaml")) == 0);

    /* The default Dockerfile, below the context, links followed. */
    static const char *const contexts[] = { "web", "./web", "inner",
                                            "docker/../web" };
    for (size_t index = 0; index < 4; index++) {
        char image[128];
        snprintf(image, sizeof(image),
                 " {profile: default, build: {context: %s}}", contexts[index]);
        REQUIRE(resolve(image, at_home("project/web.yaml"),
                        &definition) == 0);
        snprintf(expected, sizeof(expected), "%s/project/web", real_home);
        REQUIRE(strcmp(definition.build_context, expected) == 0);
        snprintf(expected, sizeof(expected), "%s/project/web/Dockerfile",
                 real_home);
        REQUIRE(strcmp(definition.build_dockerfile, expected) == 0);
        service_definition_free(&definition);
    }
    REQUIRE(resolve(" {profile: default, build: {context: web, dockerfile: "
                    "../docker/prod}}", at_home("project/web.yaml"),
                    &definition) == 0);
    snprintf(expected, sizeof(expected), "%s/project/docker/prod", real_home);
    REQUIRE(strcmp(definition.build_dockerfile, expected) == 0);
    service_definition_free(&definition);
    /* A path without a folder is in the current one. */
    char before[1024];
    REQUIRE(getcwd(before, sizeof(before)) && chdir(at_home("project")) == 0);
    REQUIRE(resolve(" {profile: default, build: {context: web}}", "web.yaml",
                    &definition) == 0);
    service_definition_free(&definition);
    REQUIRE(chdir(before) == 0);
    /* The folder that the name is in counts, not that of a link's target. */
    REQUIRE(resolve(" {profile: default, build: {context: web}}",
                    at_home("elsewhere.yaml"), &definition) == -1);
    service_definition_free(&definition);

    resolve_refuses(" {profile: default, build: {context: outer}}",
                    "must be in the folder");
    resolve_refuses(" {profile: default, build: {context: ../outside}}",
                    "must be in the folder");
    resolve_refuses(" {profile: default, build: {context: up}}", "home folder");
    resolve_refuses(" {profile: default, build: {context: ..}}", "home folder");
    resolve_refuses(" {profile: default, build: {context: ../..}}",
                    "home folder");
    resolve_refuses(" {profile: default, build: {context: /}}", "home folder");
    resolve_refuses(" {profile: default, build: {context: missing}}",
                    "build.context: missing: No such file");
    resolve_refuses(" {profile: default, build: {context: web/Dockerfile}}",
                    "not a folder");
    resolve_refuses(" {profile: default, build: {context: docker}}",
                    "build.dockerfile: Dockerfile: No such file");
    resolve_refuses(" {profile: default, build: {context: web, dockerfile: "
                    "linked}}", "must be in the folder");
    resolve_refuses(" {profile: default, build: {context: web, dockerfile: "
                    ".}}", "not a file");
    /* A definition in HOME itself: HOME is no context, a folder in it is. */
    REQUIRE(resolve(" {profile: default, build: {context: .}}",
                    at_home("web.yaml"), &definition) == -1 &&
            strstr(reason, "home folder"));
    service_definition_free(&definition);
    REQUIRE(resolve(" {profile: default, build: {context: outside}}",
                    at_home("web.yaml"), &definition) == 0);
    service_definition_free(&definition);
    /* Docker offers the folder of the Dockerfile to the build as well, so that
     * one may not be HOME either, also through a link. */
    write_file(at_home("Dockerfile"), "FROM scratch\n");
    REQUIRE(symlink("../Dockerfile", at_home("outside/up")) == 0);
    static const char *const above[] = { "../Dockerfile", "up" };
    for (size_t index = 0; index < 2; index++) {
        char image[128];
        snprintf(image, sizeof(image), " {profile: default, build: {context: "
                 "outside, dockerfile: %s}}", above[index]);
        REQUIRE(resolve(image, at_home("web.yaml"), &definition) == -1 &&
                errno == EINVAL &&
                strstr(reason, "build.dockerfile must not be directly in the "
                               "home folder"));
        service_definition_free(&definition);
    }
    REQUIRE(unlink(at_home("Dockerfile")) == 0);
    /* Nothing to look at without a build. */
    REQUIRE(resolve(" {profile: default, reference: x}", "/missing/x.yaml",
                    &definition) == 0 && !definition.build_dockerfile);
    service_definition_free(&definition);
}

/* Registers service name as vm apply would. */
static void store(const char *name, const char *connects, const char *listen,
                  int at_login)
{
    struct service_definition definition;
    struct profile located;
    char version[SERVICE_VERSION_CAP];
    compose2("connects", connects, "listen", listen);
    REQUIRE(parse(&definition) == 0);
    complete(&definition);
    definition.at_login = at_login;
    memset(&located, 0, sizeof(located));
    snprintf(located.name, sizeof(located.name), "%s", name);
    REQUIRE(profile_locate(&located) == 0);
    snprintf(definition.name, sizeof(definition.name), "%s", name);
    snprintf(definition.dir, sizeof(definition.dir), "%s", located.dir);
    REQUIRE(mkdir(definition.dir, 0700) == 0 || errno == EEXIST);
    if (service_definition_save(&definition, version, reason) != 0)
        REQUIRE(!"saved");
    service_definition_free(&definition);
}

static void a_stored_service_is_read_back(void)
{
    struct service_definition web;
    struct profile profile;
    enum profile_kind kind;
    struct stat status;
    char version[SERVICE_VERSION_CAP], expected[SERVICE_VERSION_CAP] = "";
    char why[PROFILE_REASON_CAP], command[512];
    char failure[PROFILE_FAILURE_CAP];

    REQUIRE(service_definition_read("web", &web, version, reason) == -1 &&
            errno == ENOENT && !version[0]);
    REQUIRE(profile_kind_read("web", &kind, why) == -1 && errno == ENOENT);
    REQUIRE(lstat(at_home(".hamn"), &status) == -1); /* a reader makes none */
    REQUIRE(mkdir(at_home(".hamn"), 0700) == 0);
    store("web", " [db]", " 127.0.0.1:1", 1);
    REQUIRE(service_definition_read("web", &web, version, reason) == 0);
    REQUIRE(strcmp(web.name, "web") == 0 && web.at_login &&
            strcmp(web.dir, at_home(".hamn/web")) == 0 &&
            strcmp(service_map_get(&web.secrets, "API_KEY"),
                   SECRET_VALUE) == 0);
    REQUIRE(lstat(at_home(".hamn/web/config.yaml"), &status) == 0 &&
            (status.st_mode & 0777) == 0600);
    /* Another program agrees on the version. */
    snprintf(command, sizeof(command),
             "/usr/bin/shasum -a 256 '%s/.hamn/web/config.yaml'", home);
    FILE *sum = popen(command, "r");
    REQUIRE(sum && fread(expected, 1, 64, sum) == 64);
    pclose(sum);
    REQUIRE(strcmp(version, expected) == 0);

    service_definition_profile(&web, &profile);
    REQUIRE(profile.kind == PROFILE_KIND_SERVICE && profile.cpus == 2 &&
            profile.mem_mib == 512 && strcmp(profile.dir, web.dir) == 0);
    service_definition_free(&web);

    /* The readers of profile.h: the kind and the size for all, and nothing
     * for an operation on a Docker VM. */
    REQUIRE(profile_kind_read("web", &kind, why) == 0 &&
            kind == PROFILE_KIND_SERVICE);
    REQUIRE(profile_read_existing(&profile, "web") == 0 &&
            profile.kind == PROFILE_KIND_SERVICE && profile.mem_mib == 512 &&
            profile.disk_gib == 0);
    REQUIRE(!profile_storable(&profile) && errno == EINVAL &&
            profile_save(&profile) == -1);
    errno = 0;
    REQUIRE(profile_load(&profile, "web") == -1 && errno == EINVAL);
    REQUIRE(profile_load_explained(&profile, "web", failure) != 0 &&
            strstr(failure, "a service, not a Docker VM"));
    REQUIRE(profile_read_existing_explained(&profile, "web", failure) != 0 &&
            strstr(failure, "a service, not a Docker VM"));

    /* Damage behind the first line leaves the kind. */
    write_file(at_home(".hamn/web/config.yaml"), "kind: Service\ncpus: [\n");
    REQUIRE(profile_kind_read("web", &kind, why) == 0 &&
            kind == PROFILE_KIND_SERVICE);
    REQUIRE(service_definition_read("web", &web, version, reason) == -1 &&
            errno == EINVAL && !version[0]);
    write_file(at_home(".hamn/web/config.yaml"), "cpus: 2\nkind: Service\n");
    REQUIRE(profile_kind_read("web", &kind, why) == 0 &&
            kind == PROFILE_KIND_SERVICE);
    write_file(at_home(".hamn/web/config.yaml"), "cpus: 2\n");
    REQUIRE(profile_kind_read("web", &kind, why) == 0 &&
            kind == PROFILE_KIND_DOCKER);
    REQUIRE(service_definition_read("web", &web, version, reason) == -1 &&
            errno == EINVAL && strstr(reason, "a Docker VM"));
    /* No other file is followed or waited for. */
    REQUIRE(unlink(at_home(".hamn/web/config.yaml")) == 0 &&
            mkfifo(at_home(".hamn/web/config.yaml"), 0600) == 0);
    REQUIRE(service_definition_read("web", &web, version, reason) == -1 &&
            errno == EINVAL);
    REQUIRE(unlink(at_home(".hamn/web/config.yaml")) == 0 &&
            rmdir(at_home(".hamn/web")) == 0);
}

/* ---- Several services ---- */

/* A set for the pure checks: "name>target,target@port!" joined by ' ';
 * '!' stands for atLogin, '-' before the name for a deleted one, '=' for a
 * Docker profile and '?' for one that cannot be read. */
static void make_set(struct service_set *set, const char *text)
{
    char copy[4096];
    snprintf(copy, sizeof(copy), "%s", text);
    memset(set, 0, sizeof(*set));
    set->entries = calloc(256, sizeof(*set->entries));
    REQUIRE(set->entries);
    char *rest = copy, *word;
    while ((word = strsep(&rest, " "))) {
        struct service_entry *entry = &set->entries[set->count++];
        const char *mark = strchr("-=?", word[0]);
        entry->state = !mark ? SERVICE_ENTRY_SERVICE :
            *mark == '-' ? SERVICE_ENTRY_DELETED :
            *mark == '=' ? SERVICE_ENTRY_DOCKER : SERVICE_ENTRY_UNREADABLE;
        if (entry->state == SERVICE_ENTRY_UNREADABLE)
            REQUIRE((entry->reason = strdup("damaged")));
        word += mark != NULL;
        char *login = strchr(word, '!'), *port, *targets;
        if (login)
            *login = '\0';
        if ((port = strchr(word, '@')))
            *port++ = '\0';
        if ((targets = strchr(word, '>')))
            *targets++ = '\0';
        snprintf(entry->name, sizeof(entry->name), "%s", word);
        struct service_definition *definition = &entry->definition;
        snprintf(definition->name, sizeof(definition->name), "%s", word);
        definition->at_login = login != NULL;
        if (port) {
            char listen[32];
            snprintf(listen, sizeof(listen), "127.0.0.1:%s", port);
            REQUIRE((definition->listen = strdup(listen)));
        }
        char *target;
        while (targets && (target = strsep(&targets, ","))) {
            struct service_list *list = &definition->connects;
            list->items = realloc(list->items,
                                  (list->count + 1) * sizeof(char *));
            REQUIRE(list->items &&
                    (list->items[list->count++] = strdup(target)));
        }
    }
}

/* What the check says to the one service of candidate beside those of set. */
static void set_case(const char *set_text, const char *candidate_text,
                     const char *mention)
{
    struct service_set set, one;
    make_set(&set, set_text);
    make_set(&one, candidate_text);
    int rc = service_set_check(&set, &one.entries[0].definition, reason);
    if ((rc == 0) != !mention || (mention && (errno != EINVAL ||
                                              !strstr(reason, mention)))) {
        fprintf(stderr, "%s beside %s: expected %s\n", candidate_text, set_text,
                mention ? mention : "no objection");
        REQUIRE(!"the expected answer");
    }
    service_set_free(&set);
    service_set_free(&one);
}

static void services_are_checked_beside_each_other(void)
{
    set_case("=default", "web", NULL);
    set_case("db queue", "web>db,queue@80", NULL);
    set_case("queue", "web>db", "there is no service db");
    set_case("Db", "web>db", "there is no service db");
    set_case("-db", "web>db", "db is deleted");
    set_case("=db", "web>db", "db is a Docker profile");
    /* Its own entry is what it replaces, whatever that says. */
    set_case("web>gone@80! db", "web>db@80", NULL);
    set_case("?web db", "web>db", NULL);
    set_case("-web db", "web>db", NULL);
    /* Any other that cannot be read might clash. */
    set_case("?other", "web", "profile other may be a service");
    set_case("a@80 b@81", "web@80", "service a already has 127.0.0.1:80");
    set_case("a@80 b@81", "web@82", NULL);
    set_case("-a@80 =b@80", "web@80", NULL);
    /* atLogin of both sides. */
    set_case("db", "web>db!", "does not have atLogin: true");
    set_case("db!", "web>db!", NULL);
    set_case("db!", "web>db", NULL);
    set_case("web>db! db!", "db", "web has it and connects to db");
    set_case("web>db db!", "db", NULL);
    /* Cycles: closed by the candidate, with the way in the reason. */
    set_case("a>web", "web>a", "web -> a -> web");
    set_case("a>b b>c c>web d>a", "web>a", "web -> a -> b -> c -> web");
    set_case("a>c b>c c", "web>a,b", NULL); /* two ways are no cycle */
    set_case("web>a a>web", "web", NULL);   /* the candidate cuts it */
    set_case("a>b b>a", "web>a", "a -> b -> a");
    set_case("a>b", "web>a", "b is not a registered service");

    /* 200 services in a row, then closed to a ring. The reason is cut, not
     * overrun. */
    char chain[4096] = "";
    for (int index = 0; index < 200; index++)
        snprintf(chain + strlen(chain), sizeof(chain) - strlen(chain),
                 index < 199 ? "s%d>s%d " : "s%d", index, index + 1);
    set_case(chain, "web>s0", NULL);
    snprintf(chain + strlen(chain), sizeof(chain) - strlen(chain), ">web");
    set_case(chain, "web>s0", "web -> s0 -> s1 -> ");
}

static void joined(const struct service_list *names, const char *expected)
{
    char text[256] = "";
    for (size_t index = 0; index < names->count; index++)
        snprintf(text + strlen(text), sizeof(text) - strlen(text), "%s%s",
                 index ? " " : "", names->items[index]);
    if (strcmp(text, expected) != 0) {
        fprintf(stderr, "\"%s\" instead of \"%s\"\n", text, expected);
        REQUIRE(!"the expected names");
    }
}

static void targets_and_users_are_found(void)
{
    struct service_set set;
    struct service_list names;
    make_set(&set, "web>api,queue api>db,queue db queue =default -old>db");
    REQUIRE(service_set_targets(&set, "web", &names, reason) == 0);
    joined(&names, "db queue api"); /* each after its own targets */
    service_list_free(&names);
    REQUIRE(service_set_targets(&set, "db", &names, reason) == 0);
    joined(&names, "");
    service_list_free(&names);
    REQUIRE(service_set_targets(&set, "default", &names, reason) == -1);
    REQUIRE(service_set_users(&set, "queue", &names, reason) == 0);
    joined(&names, "web api");
    service_list_free(&names);
    REQUIRE(service_set_users(&set, "db", &names, reason) == 0);
    joined(&names, "api"); /* a deleted one uses nothing */
    service_list_free(&names);
    service_set_free(&set);
    make_set(&set, "a>b b>a ?x");
    REQUIRE(service_set_targets(&set, "a", &names, reason) == -1 &&
            strstr(reason, "a -> b -> a"));
    REQUIRE(service_set_users(&set, "a", &names, reason) == -1 &&
            strstr(reason, "profile x"));
    service_set_free(&set);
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

static void the_set_is_what_the_directories_hold(void)
{
    struct service_set set;
    store("db", " []", NULL, 0);
    store("web", " [db]", " 127.0.0.1:1", 0);
    store("old", " [db]", NULL, 0);
    write_file(at_home(".hamn/old/deleted"), "soft-deleted\n");
    store("bad", " []", NULL, 0);
    write_file(at_home(".hamn/bad/config.yaml"), "kind: Service\nport: x\n");
    REQUIRE(mkdir(at_home(".hamn/docker"), 0700) == 0);
    /* A Docker profile that cannot be used is still no service. */
    write_file(at_home(".hamn/docker/config.yaml"), "cpus: none\n");
    REQUIRE(mkdir(at_home(".hamn/broken"), 0700) == 0);
    write_file(at_home(".hamn/broken/config.yaml"), "{\n");
    REQUIRE(mkdir(at_home(".hamn/empty"), 0700) == 0);
    REQUIRE(mkdir(at_home(".hamn/.locks"), 0700) == 0 || errno == EEXIST);
    write_file(at_home(".hamn/file"), "x");
    REQUIRE(symlink("web", at_home(".hamn/link")) == 0);

    REQUIRE(service_set_read(&set, reason) == 0);
    REQUIRE(set.count == 6);
    REQUIRE(entry_of(&set, "db")->state == SERVICE_ENTRY_SERVICE &&
            entry_of(&set, "web")->state == SERVICE_ENTRY_SERVICE &&
            entry_of(&set, "web")->definition.connects.count == 1 &&
            entry_of(&set, "old")->state == SERVICE_ENTRY_DELETED &&
            entry_of(&set, "docker")->state == SERVICE_ENTRY_DOCKER &&
            entry_of(&set, "broken")->state == SERVICE_ENTRY_UNREADABLE &&
            entry_of(&set, "bad")->state == SERVICE_ENTRY_UNREADABLE);
    REQUIRE(strstr(entry_of(&set, "bad")->reason, "port"));
    service_set_free(&set);
}

/* Any file of a service beside a config.yaml that holds nothing valid. */
static void a_service_is_one_without_its_kind_too(void)
{
    static const char *const damaged[] = { "apiVersion: hamn/v1\n", "[", "" };
    static const char *const files[] = { "root-0a.img", "data.img",
        "service-result.json", "service.plist" };
    char path[64];
    REQUIRE(mkdir(at_home(".hamn/lost"), 0700) == 0);
    REQUIRE(!service_kind_lost("lost", reason) &&
            !service_kind_lost("none", reason));
    for (size_t i = 0; i < 3; i++) {
        write_file(at_home(".hamn/lost/config.yaml"), damaged[i]);
        write_file(at_home(".hamn/lost/disk.img"), "");
        REQUIRE(!service_kind_lost("lost", reason));
        for (size_t j = 0; j < 4; j++) {
            struct service_set set;
            snprintf(path, sizeof(path), ".hamn/lost/%s", files[j]);
            write_file(at_home(path), "");
            REQUIRE(service_kind_lost("lost", reason) == 1 && reason[0]);
            REQUIRE(service_set_read(&set, reason) == 0);
            REQUIRE(entry_of(&set, "lost")->state == SERVICE_ENTRY_UNREADABLE &&
                    entry_of(&set, "lost")->reason[0]);
            service_set_free(&set);
            REQUIRE(unlink(at_home(path)) == 0);
        }
    }
    /* A valid file counts, whatever lies beside it. */
    write_file(at_home(".hamn/lost/data.img"), "");
    write_file(at_home(".hamn/lost/config.yaml"), "cpus: 2\n");
    REQUIRE(!service_kind_lost("lost", reason));
    write_file(at_home(".hamn/lost/config.yaml"), "kind: Service\nport: x\n");
    REQUIRE(!service_kind_lost("lost", reason));
    /* Behind a link the files are those of somebody else. */
    write_file(at_home(".hamn/lost/config.yaml"), "[");
    REQUIRE(service_kind_lost("lost", reason) &&
            symlink("lost", at_home(".hamn/behind")) == 0 &&
            !service_kind_lost("behind", reason) &&
            unlink(at_home(".hamn/behind")) == 0);
    REQUIRE(unlink(at_home(".hamn/lost/data.img")) == 0 &&
            unlink(at_home(".hamn/lost/disk.img")) == 0 &&
            unlink(at_home(".hamn/lost/config.yaml")) == 0 &&
            rmdir(at_home(".hamn/lost")) == 0);
}

/* Only what has a config.yaml is a profile. The rest of ~/.hamn, whoever may
 * write to it, says nothing about services. */
static void a_directory_without_a_configuration_is_no_profile(void)
{
    struct service_set set;
    REQUIRE(mkdir(at_home(".hamn/backup"), 0700) == 0);
    REQUIRE(chmod(at_home(".hamn/backup"), 0775) == 0);
    REQUIRE(service_set_read(&set, reason) == 0);
    REQUIRE(!entry_of(&set, "backup"));
    service_set_free(&set);
    /* With one, it may be a service, and somebody else can change it. */
    write_file(at_home(".hamn/backup/config.yaml"), "cpus: 1\n");
    REQUIRE(service_set_read(&set, reason) == 0);
    REQUIRE(entry_of(&set, "backup") &&
            entry_of(&set, "backup")->state == SERVICE_ENTRY_UNREADABLE);
    service_set_free(&set);
    REQUIRE(unlink(at_home(".hamn/backup/config.yaml")) == 0 &&
            rmdir(at_home(".hamn/backup")) == 0);
}

/* A directory of which the volume says nothing for now is no missing one:
 * whoever removes unused disks would take its disks for unused. */
static void a_profile_that_cannot_be_looked_at_is_not_left_out(void)
{
    struct service_set set;
    REQUIRE(chmod(at_home(".hamn"), 0600) == 0);
    int rc = service_set_read(&set, reason);
    REQUIRE(chmod(at_home(".hamn"), 0700) == 0);
    REQUIRE(rc == 0 && entry_of(&set, "web") &&
            entry_of(&set, "web")->state == SERVICE_ENTRY_UNREADABLE &&
            strcmp(entry_of(&set, "web")->reason, strerror(EACCES)) == 0);
    service_set_free(&set);
}

static void a_long_directory_has_no_room_for_sockets(void)
{
    /* sun_path holds 104 bytes with the NUL; "/vmrun.sock" takes 11. */
    char dir[128];
    memset(dir, 'a', sizeof(dir));
    dir[92] = '\0';
    REQUIRE(service_socket_paths_fit(dir));
    dir[92] = 'a';
    dir[93] = '\0';
    REQUIRE(!service_socket_paths_fit(dir));
}

/* ---- The registration lock ---- */

static void wait_for(pid_t child, int expected)
{
    int status;
    REQUIRE(waitpid(child, &status, 0) == child);
    REQUIRE(WIFEXITED(status) && WEXITSTATUS(status) == expected);
}

static void the_registration_lock_excludes_and_can_be_cancelled(void)
{
    struct service_registration_lock lock;
    int waiting[2];
    char line[256];
    REQUIRE(service_registration_lock_acquire(&lock) == 0);
    REQUIRE(fcntl(lock.fd, F_GETFD) & FD_CLOEXEC);
    /* The child says that it waits; then it is cancelled. */
    REQUIRE(pipe(waiting) == 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        alarm(30);
        if (dup2(waiting[1], 1) < 0 || proc_cancel_install() != 0)
            _exit(90);
        struct service_registration_lock second;
        int rc = service_registration_lock_acquire(&second);
        _exit(rc == -1 && errno == ECANCELED && second.fd == -1 ? 0 : 91);
    }
    close(waiting[1]);
    ssize_t count = read(waiting[0], line, sizeof(line) - 1);
    REQUIRE(count > 0);
    line[count] = '\0';
    REQUIRE(strstr(line, "waiting for another change of a service"));
    REQUIRE(kill(child, SIGTERM) == 0);
    wait_for(child, 0);
    close(waiting[0]);
    /* Another one gets it once it is free. */
    child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        alarm(30);
        close(lock.fd);
        struct service_registration_lock second;
        _exit(service_registration_lock_acquire(&second) == 0 ? 0 : 92);
    }
    service_registration_lock_release(&lock);
    REQUIRE(lock.fd == -1);
    service_registration_lock_release(&lock);
    wait_for(child, 0);
}

/* ---- The table, for whoever makes a schema of it ---- */

static void the_table_is_in_the_order_of_its_mappings(void)
{
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const char *key = service_fields[index].key;
        const char *dot = strrchr(key, '.');
        REQUIRE(!service_fields[index].words ==
                (service_fields[index].type != SERVICE_FIELD_WORD));
        if (!dot)
            continue;
        /* The mapping comes before its fields, with only its own between. */
        size_t parent = index;
        while (parent-- > 0 &&
               strncmp(service_fields[parent].key, key,
                       (size_t)(dot - key) + 1) == 0)
            ;
        REQUIRE(parent < index &&
                strlen(service_fields[parent].key) == (size_t)(dot - key) &&
                strncmp(service_fields[parent].key, key,
                        (size_t)(dot - key)) == 0 &&
                service_fields[parent].type == SERVICE_FIELD_OBJECT);
    }
}

static void cases(uint32_t seed)
{
    every_setting_is_read();
    only_the_required_settings_are_required();
    every_wrong_type_is_refused();
    every_limit_holds_exactly();
    names_and_addresses_are_checked();
    the_document_has_one_form();
    only_storable_text_is_stored();
    a_change_of_each_field_is_seen_and_shown();
    the_json_holds_what_rust_needs_and_no_secret();
    the_table_is_in_the_order_of_its_mappings();
    a_build_stays_in_the_folder_of_the_definition();
    a_stored_service_is_read_back();
    services_are_checked_beside_each_other();
    targets_and_users_are_found();
    the_set_is_what_the_directories_hold();
    a_service_is_one_without_its_kind_too();
    a_directory_without_a_configuration_is_no_profile();
    a_profile_that_cannot_be_looked_at_is_not_left_out();
    a_long_directory_has_no_room_for_sockets();
    the_registration_lock_excludes_and_can_be_cancelled();
    mutated_files_are_read_or_refused(seed);
}

int main(int argc, char **argv)
{
    uint32_t seed = argc > 1 ? (uint32_t)strtoul(argv[1], NULL, 10) :
        (uint32_t)time(NULL) ^ (uint32_t)getpid();
    if (seed == 0)
        seed = 1;
    printf("service definition: seed %u\n", seed);
    fflush(stdout);
    snprintf(home, sizeof(home), "%s", "/tmp/hamn-service-definition-XXXXXX");
    REQUIRE(mkdtemp(home) && setenv("HOME", home, 1) == 0);
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        alarm(300);
        cases(seed);
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner);
    char command[128];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", home);
    int removed = system(command) == 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service definitions (wait status %d, seed %u)\n",
                status, seed);
        return 1;
    }
    REQUIRE(removed);
    puts("PASS: service definitions are read, stored and compared exactly");
    return 0;
}
