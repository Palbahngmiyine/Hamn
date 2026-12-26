/*
 * The interface of host/service/policy.h from C: who owns what, what NULL, an
 * unknown number and a NUL within a text do, and what a failure leaves. The
 * rules themselves are those of test_service_definition.c and
 * test_service_machine.c; control/service/policy/tests.rs calls the same
 * functions from Rust. Built with HAMN_TEST_SANITIZERS=1, a use after release
 * or a read beyond a text fails here. A leak does not, since the sanitizer of
 * macOS sees none: test_service_definition_faults.c counts the blocks.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "service/policy.h"

static char reason[HAMN_POLICY_REASON_CAP];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: reason: %s\n", __FILE__, __LINE__,    \
                    #condition, reason);                                      \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

#define ID_A "sha256:" \
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
#define ID_B "sha256:" \
    "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100"

#define HEAD(name) "apiVersion: hamn/v1\nkind: Service\n" \
    "metadata: {name: " name "}\nspec:\n  image: {profile: default, "
#define SIZES "  port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n"
#define SMALL(name) HEAD(name) "reference: \"nginx:1\"}\n" SIZES

static const char full[] =
    HEAD("web") "build: {context: ., args: {MODE: fast}, secrets: [TOKEN]}}\n"
    SIZES
    "  listen: \"[::1]:8080\"\n  protocol: tcp\n  command: [run]\n"
    "  args: [a, \"\"]\n  env: {B: two, A: one}\n"
    "  secretEnv: [KEY]\n  connects: [db]\n";

/* A copy of the exact size: a read beyond the length is one beyond the
 * allocation, and nothing says where the text ends but the length. */
static struct hamn_policy_definition *parse(const char *text)
{
    struct hamn_policy_definition *definition;
    size_t length = strlen(text);
    char *exact = malloc(length);
    REQUIRE(exact);
    memcpy(exact, text, length);
    memset(reason, 'x', sizeof(reason));
    REQUIRE(hamn_policy_parse(HAMN_POLICY_POSIX, exact, length, &definition,
                              reason) == HAMN_POLICY_OK);
    free(exact);
    REQUIRE(definition && !reason[0]);
    return definition;
}

static int32_t field(const char *key)
{
    int32_t index = hamn_policy_field(key, strlen(key));
    REQUIRE(index >= 0);
    return index;
}

static hamn_policy_status set(struct hamn_policy_definition *definition,
                              const char *key, const char *text)
{
    memset(reason, 'x', sizeof(reason));
    return hamn_policy_set_text(definition, field(key), text, strlen(text),
                                reason);
}

static hamn_policy_status set_secret(struct hamn_policy_definition *definition,
                                     const char *name, const char *value)
{
    memset(reason, 'x', sizeof(reason));
    return hamn_policy_set_secret(definition, name, strlen(name), value,
                                  strlen(value), reason);
}

static void complete(struct hamn_policy_definition *definition)
{
    REQUIRE(set(definition, "image.build.context", "/srv") == HAMN_POLICY_OK);
    REQUIRE(set(definition, "image.build.dockerfile", "/srv/Dockerfile") ==
            HAMN_POLICY_OK);
    REQUIRE(set(definition, "stored.imageId", ID_A) == HAMN_POLICY_OK);
    REQUIRE(set(definition, "stored.rootDisk", "root-1.img") ==
            HAMN_POLICY_OK);
    REQUIRE(set_secret(definition, "KEY", "s1") == HAMN_POLICY_OK);
    REQUIRE(!reason[0]);
}

static void null_is_released(void)
{
    hamn_policy_definition_free(NULL);
    hamn_policy_text_free(NULL);
    hamn_policy_names_free(NULL);
    hamn_policy_set_free(NULL);
    hamn_policy_machine_free(NULL);
}

static void a_failure_gives_no_handle(void)
{
    struct hamn_policy_definition *definition = (void *)reason;
    char *text = reason;
    REQUIRE(hamn_policy_parse(HAMN_POLICY_POSIX, "", 0, &definition, reason) ==
            HAMN_POLICY_INVALID && !definition && reason[0]);
    definition = (void *)reason;
    REQUIRE(hamn_policy_parse(7, full, strlen(full), &definition, reason) ==
            HAMN_POLICY_INVALID && !definition && reason[0]);
    REQUIRE(hamn_policy_schema(-1, &text) == HAMN_POLICY_INVALID && !text);
    /* One byte more than a definition has room for. */
    char *large = calloc(1, HAMN_POLICY_TEXT_CAP + 1);
    REQUIRE(large);
    memset(large, '#', HAMN_POLICY_TEXT_CAP + 1);
    REQUIRE(hamn_policy_parse(HAMN_POLICY_POSIX, large,
                              HAMN_POLICY_TEXT_CAP + 1, &definition, reason) ==
            HAMN_POLICY_INVALID && strstr(reason, "65536 bytes"));
    free(large);
    static const char stored[] = "kind: Service\n";
    static const struct { const char *name; size_t length; } names[] = {
        { "", 0 }, { "a/b", 3 }, { "cache", 5 }, { "a\0b", 3 },
        { "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          64 },
    };
    for (size_t index = 0; index < 5; index++) {
        definition = (void *)reason;
        REQUIRE(hamn_policy_parse_stored(HAMN_POLICY_POSIX, names[index].name,
                                         names[index].length, stored,
                                         strlen(stored), &definition, reason) ==
                HAMN_POLICY_INVALID && !definition &&
                strcmp(reason, "invalid profile name") == 0);
    }
}

static void each_setting_is_read_by_its_type(void)
{
    struct hamn_policy_definition *web = parse(full);
    uint32_t value = 9;
    uint16_t port;
    int32_t is_ipv6;
    const char *name, *text;
    REQUIRE(strcmp(hamn_policy_name(web), "web") == 0);
    REQUIRE(hamn_policy_number(web, field("cpus"), &value) == 1 && value == 1);
    REQUIRE(hamn_policy_number(web, field("idleSeconds"), &value) == 0 &&
            value == 0);
    REQUIRE(hamn_policy_number(web, field("atLogin"), &value) == 1 &&
            value == 0);
    REQUIRE(hamn_policy_number(web, field("listen"), &value) == 0);
    REQUIRE(strcmp(hamn_policy_text(web, field("protocol")), "tcp") == 0);
    REQUIRE(strcmp(hamn_policy_text(web, field("image.profile")),
                   "default") == 0);
    REQUIRE(!hamn_policy_text(web, field("image.reference")) &&
            !hamn_policy_text(web, field("cpus")) &&
            !hamn_policy_text(web, field("image")));
    REQUIRE(hamn_policy_listen(web, &is_ipv6, &port) == 1 && is_ipv6 == 1 &&
            port == 8080);

    /* A list has values, a map names as well, sorted. */
    REQUIRE(hamn_policy_count(web, field("args")) == 2);
    REQUIRE(hamn_policy_item(web, field("args"), 1, &name, &text) == 1 &&
            !name && text[0] == '\0');
    REQUIRE(hamn_policy_item(web, field("args"), 2, &name, &text) == 0 &&
            !name && !text);
    REQUIRE(hamn_policy_count(web, field("env")) == 2);
    REQUIRE(hamn_policy_item(web, field("env"), 0, &name, &text) == 1 &&
            strcmp(name, "A") == 0 && strcmp(text, "one") == 0);
    REQUIRE(hamn_policy_count(web, field("port")) == 0);

    /* No number outside the table is a setting, and no object has a value. */
    static const int32_t outside[] = { -1, 28, INT32_MAX, INT32_MIN };
    for (size_t index = 0; index < 4; index++) {
        REQUIRE(hamn_policy_number(web, outside[index], &value) == 0);
        REQUIRE(!hamn_policy_text(web, outside[index]));
        REQUIRE(hamn_policy_count(web, outside[index]) == 0);
        REQUIRE(hamn_policy_item(web, outside[index], 0, &name, &text) == 0);
        REQUIRE(hamn_policy_set_text(web, outside[index], "/a", 2, reason) ==
                HAMN_POLICY_INVALID);
    }
    REQUIRE(hamn_policy_field("cpu", 3) == -1 &&
            hamn_policy_field("cpusX", 4) == field("cpus") &&
            hamn_policy_field("", 0) == -1);
    hamn_policy_definition_free(web);

    struct hamn_policy_definition *small = parse(SMALL("db"));
    REQUIRE(hamn_policy_listen(small, &is_ipv6, &port) == 0 && port == 0);
    REQUIRE(!hamn_policy_text(small, field("protocol")));
    hamn_policy_definition_free(small);
}

static void a_secret_is_only_read_by_its_name(void)
{
    struct hamn_policy_definition *web = parse(full);
    const char *name, *text;
    REQUIRE(!hamn_policy_secret(web, "KEY", 3));
    complete(web);
    REQUIRE(strcmp(hamn_policy_secret(web, "KEY", 3), "s1") == 0);
    REQUIRE(!hamn_policy_secret(web, "KE", 2) &&
            !hamn_policy_secret(web, "KEY\0", 4));
    REQUIRE(hamn_policy_count(web, field("stored.secrets")) == 0);
    REQUIRE(hamn_policy_item(web, field("stored.secrets"), 0, &name, &text) ==
            0 && !name && !text);
    char *json;
    REQUIRE(hamn_policy_definition_json(web, &json) == HAMN_POLICY_OK);
    REQUIRE(strstr(json, "\"KEY\"") && !strstr(json, "s1") &&
            !strstr(json, "one") && !strstr(json, "root-1"));
    hamn_policy_text_free(json);
    hamn_policy_definition_free(web);
}

static void only_valid_values_are_set(void)
{
    struct hamn_policy_definition *web = parse(full);
    complete(web);
    REQUIRE(set(web, "stored.imageId", "sha256:0") == HAMN_POLICY_INVALID &&
            strstr(reason, "stored.imageId"));
    REQUIRE(set(web, "stored.rootDisk", "root-/x.img") == HAMN_POLICY_INVALID);
    REQUIRE(set(web, "stored.rootDisk", "") == HAMN_POLICY_INVALID);
    REQUIRE(set(web, "image.build.context", "") == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_text(web, field("image.build.context"), "/a\0b", 4,
                                 reason) == HAMN_POLICY_INVALID);
    /* Not one of the four, although the value is a good one. */
    REQUIRE(set(web, "image.profile", "other") == HAMN_POLICY_INVALID);
    REQUIRE(set(web, "image", "other") == HAMN_POLICY_INVALID);
    REQUIRE(set_secret(web, "A-B", "x") == HAMN_POLICY_INVALID);
    REQUIRE(set_secret(web, "", "x") == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_secret(web, "KEY", 3, "a\0b", 3, reason) ==
            HAMN_POLICY_INVALID && !strstr(reason, "KEY"));
    /* What was there stays. */
    REQUIRE(strcmp(hamn_policy_text(web, field("stored.imageId")), ID_A) == 0);
    REQUIRE(strcmp(hamn_policy_secret(web, "KEY", 3), "s1") == 0);

    char path[1024];
    memset(path, 'a', sizeof(path));
    path[0] = '/';
    int32_t context = field("image.build.context");
    REQUIRE(hamn_policy_set_text(web, context, path, 1024, reason) ==
            HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_text(web, context, path, 1023, reason) ==
            HAMN_POLICY_OK);
    REQUIRE(strlen(hamn_policy_text(web, context)) == 1023);
    hamn_policy_definition_free(web);
}

static void a_definition_is_stored_and_compared(void)
{
    struct hamn_policy_definition *web = parse(full), *again;
    char *text = reason, *json;
    size_t length = 9;
    /* Without what Hamn adds there is nothing to store. */
    REQUIRE(hamn_policy_definition_text(web, &text, &length, reason) ==
            HAMN_POLICY_INVALID && !text && length == 0 && reason[0]);
    complete(web);
    REQUIRE(hamn_policy_definition_text(web, &text, &length, reason) ==
            HAMN_POLICY_OK && !reason[0] && length == strlen(text));
    REQUIRE(hamn_policy_parse_stored(HAMN_POLICY_POSIX, "webX", 3, text,
                                     length, &again, reason) ==
            HAMN_POLICY_OK);
    hamn_policy_text_free(text);
    REQUIRE(strcmp(hamn_policy_name(again), "web") == 0 &&
            hamn_policy_diff(web, again) == 0);
    REQUIRE(set(again, "stored.imageId", ID_B) == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_diff(web, again) ==
            UINT32_C(1) << field("stored.imageId"));
    REQUIRE(hamn_policy_changes_json(web, again, &json) == HAMN_POLICY_OK &&
            strcmp(json, "[{\"key\":\"image.id\",\"from\":\"" ID_A
                   "\",\"to\":\"" ID_B "\"}]") == 0);
    hamn_policy_text_free(json);
    /* Bytes that are no UTF-8 cannot be written, which is no broken rule. */
    REQUIRE(set_secret(again, "KEY", "\xff") == HAMN_POLICY_OK);
    text = reason;
    REQUIRE(hamn_policy_definition_text(again, &text, &length, reason) ==
            HAMN_POLICY_NOT_STORABLE && !text && reason[0]);
    hamn_policy_definition_free(again);
    hamn_policy_definition_free(web);
}

static struct hamn_policy_set *set_of(const char *const *texts, size_t count)
{
    struct hamn_policy_set *set = hamn_policy_set_new();
    REQUIRE(set);
    for (size_t index = 0; index < count; index++)
        REQUIRE(hamn_policy_set_add(set, parse(texts[index])) ==
                HAMN_POLICY_OK);
    return set;
}

static void a_set_owns_what_it_takes(void)
{
    static const char *const texts[] = {
        SMALL("db"), SMALL("queue") "  connects: [db]\n",
    };
    struct hamn_policy_set *set = set_of(texts, 2);
    /* The second one of a name is refused, and released all the same. */
    REQUIRE(hamn_policy_set_add(set, parse(SMALL("db"))) ==
            HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_add_deleted(set, "db", 2) == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_add_unreadable(set, "db", 2, "x", 1) ==
            HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_add_deleted(set, "a/b", 3) == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_add_unreadable(set, "", 0, "x", 1) ==
            HAMN_POLICY_INVALID);

    struct hamn_policy_definition *web = parse(full);
    REQUIRE(hamn_policy_set_check(set, web, reason) == HAMN_POLICY_OK &&
            !reason[0]);
    REQUIRE(hamn_policy_set_add_deleted(set, "old", 3) == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_set_add(set, web) == HAMN_POLICY_OK);

    struct hamn_policy_names *names;
    REQUIRE(hamn_policy_set_users(set, "dbX", 2, &names, reason) ==
            HAMN_POLICY_OK);
    REQUIRE(hamn_policy_names_count(names) == 2 &&
            strcmp(hamn_policy_names_at(names, 0), "queue") == 0 &&
            strcmp(hamn_policy_names_at(names, 1), "web") == 0 &&
            !hamn_policy_names_at(names, 2));
    hamn_policy_names_free(names);
    REQUIRE(hamn_policy_set_targets(set, "db", 2, &names, reason) ==
            HAMN_POLICY_OK && hamn_policy_names_count(names) == 0 &&
            !hamn_policy_names_at(names, 0));
    hamn_policy_names_free(names);
    names = (void *)reason;
    REQUIRE(hamn_policy_set_targets(set, "old", 3, &names, reason) ==
            HAMN_POLICY_INVALID && !names && reason[0]);
    names = (void *)reason;
    REQUIRE(hamn_policy_set_targets(set, "a/b", 3, &names, reason) ==
            HAMN_POLICY_INVALID && !names && reason[0]);

    /* Nothing is certain any more beside one that cannot be read. Its reason
     * can be any bytes and still comes out as printable text. */
    REQUIRE(hamn_policy_set_add_unreadable(set, "torn", 4, "a\0\n\xff", 4) ==
            HAMN_POLICY_OK);
    struct hamn_policy_definition *api = parse(SMALL("api"));
    REQUIRE(hamn_policy_set_check(set, api, reason) == HAMN_POLICY_INVALID &&
            strstr(reason, "torn") && strstr(reason, "a???"));
    names = (void *)reason;
    REQUIRE(hamn_policy_set_users(set, "db", 2, &names, reason) ==
            HAMN_POLICY_INVALID && !names);
    hamn_policy_definition_free(api);
    hamn_policy_set_free(set);
}

/* The host of a definition is that of its parser: what it accepted can be
 * stored and read again under the same rules, and not under the others. */
static void a_definition_keeps_its_host(void)
{
    static const char ubuntu[] =
        "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n"
        "  image: {profile: Ubuntu-24.04, build: {context: .}}\n" SIZES;
    struct hamn_policy_definition *web, *again;
    char *text;
    size_t length;
    REQUIRE(hamn_policy_parse(HAMN_POLICY_POSIX, ubuntu, strlen(ubuntu), &web,
                              reason) == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_parse(HAMN_POLICY_WINDOWS, ubuntu, strlen(ubuntu), &web,
                              reason) == HAMN_POLICY_OK);
    REQUIRE(set(web, "stored.imageId", ID_A) == HAMN_POLICY_OK);
    REQUIRE(set(web, "stored.rootDisk", "root-1.img") == HAMN_POLICY_OK);
    REQUIRE(set(web, "image.build.context", "/srv") == HAMN_POLICY_OK);
    REQUIRE(set(web, "image.build.dockerfile", "C:\\srv\\Dockerfile") ==
            HAMN_POLICY_OK);
    REQUIRE(hamn_policy_definition_text(web, &text, &length, reason) ==
            HAMN_POLICY_INVALID && strstr(reason, "two absolute paths"));
    REQUIRE(set(web, "image.build.context", "C:\\srv") == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_definition_text(web, &text, &length, reason) ==
            HAMN_POLICY_OK);
    REQUIRE(hamn_policy_parse_stored(HAMN_POLICY_WINDOWS, "web", 3, text,
                                     length, &again, reason) ==
            HAMN_POLICY_OK && hamn_policy_diff(web, again) == 0);
    hamn_policy_definition_free(again);
    REQUIRE(hamn_policy_parse_stored(HAMN_POLICY_POSIX, "web", 3, text, length,
                                     &again, reason) == HAMN_POLICY_INVALID);
    hamn_policy_text_free(text);
    hamn_policy_definition_free(web);
}

static void the_schema_is_a_text(void)
{
    char *text;
    REQUIRE(hamn_policy_schema(HAMN_POLICY_WINDOWS, &text) == HAMN_POLICY_OK);
    REQUIRE(strstr(text, "^[A-Za-z0-9._-]+$"));
    hamn_policy_text_free(text);
    REQUIRE(hamn_policy_schema(HAMN_POLICY_POSIX, &text) == HAMN_POLICY_OK);
    REQUIRE(strncmp(text, "{\"schema\":{", 11) == 0);
    hamn_policy_text_free(text);
}

static void the_machine_takes_only_events(void)
{
    struct hamn_policy_machine *machine = hamn_policy_machine_new(NULL);
    REQUIRE(machine);
    struct hamn_policy_output output;
    static const struct hamn_policy_output nothing;
    memset(&output, 0xff, sizeof(output));
    REQUIRE(hamn_policy_machine_step(machine,
                &(struct hamn_policy_event){ .type = 20 }, 1, 1, &output) ==
            HAMN_POLICY_INVALID &&
            memcmp(&output, &nothing, sizeof(output)) == 0);
    /* START takes the lock, for 30 s with the Mac awake. */
    REQUIRE(hamn_policy_machine_step(machine,
                &(struct hamn_policy_event){ .type = 0 }, 1000, 500,
                &output) == HAMN_POLICY_OK);
    REQUIRE(output.action_count == 1 && output.deadline_is_awake == 1 &&
            output.deadline_ms == 30500 && !output.reserved);
    REQUIRE(strcmp(hamn_policy_machine_name("action", output.actions[0]),
                   "ACQUIRE_LOCK") == 0);
    REQUIRE(strcmp(hamn_policy_machine_name("state", output.state),
                   "LOCKING") == 0);
    hamn_policy_machine_free(machine);

    /* Limits of the caller, not the defaults. */
    machine = hamn_policy_machine_new(&(struct hamn_policy_machine_limits){
        .lock_wait_ms = 7, .ready_ms = 1, .stop_ms = 1, .force_stop_ms = 1,
        .hold_ms = 1 });
    REQUIRE(machine);
    REQUIRE(hamn_policy_machine_step(machine,
                &(struct hamn_policy_event){ .type = 0 }, 1000, 500,
                &output) == HAMN_POLICY_OK && output.deadline_ms == 507);
    hamn_policy_machine_free(machine);
    REQUIRE(!hamn_policy_machine_name("event", 20) &&
            !hamn_policy_machine_name("nothing", 0) &&
            !hamn_policy_machine_name("state", UINT32_MAX));
}

/* Admits; each test changes one value of it. */
static const struct hamn_policy_snapshot calm = {
    .total_memory_mib = 16384, .running_memory_mib = 4096, .load_1m = 2.0,
    .pressure = HAMN_POLICY_PRESSURE_NORMAL, .logical_cpus = 8,
    .power = HAMN_POLICY_POWER_BATTERY, .battery_percent = 50,
};

static void a_setting_of_admission_gives_a_limit_or_a_reason(void)
{
    struct hamn_policy_limits limits;
    REQUIRE(hamn_policy_admission_limits(&(struct hamn_policy_settings){ 0 },
                                         &limits, reason) == HAMN_POLICY_OK);
    REQUIRE(!reason[0] && limits.memory_reserve_mib == 0 &&
            limits.refused_pressure == HAMN_POLICY_PRESSURE_CRITICAL &&
            limits.min_battery_percent == 0 && limits.max_load_per_cpu > 1e300);
    REQUIRE(hamn_policy_admission_limits(
                &(struct hamn_policy_settings){ "1024", "warn", "1.5", "20" },
                &limits, reason) == HAMN_POLICY_OK);
    REQUIRE(limits.memory_reserve_mib == 1024 &&
            limits.refused_pressure == HAMN_POLICY_PRESSURE_WARN &&
            limits.min_battery_percent == 20 && limits.max_load_per_cpu == 1.5);
    REQUIRE(hamn_policy_admission_limits(
                &(struct hamn_policy_settings){ "1024", "warn", "1.5", "101" },
                &limits, reason) == HAMN_POLICY_INVALID);
    REQUIRE(strcmp(reason, "HAMN_ADMISSION_MIN_BATTERY_PERCENT must be a "
                   "decimal number from 0 to 100") == 0);
    REQUIRE(limits.memory_reserve_mib == 0 && limits.max_load_per_cpu == 0);
}

static uint32_t decide(struct hamn_policy_snapshot snapshot, uint32_t memory)
{
    struct hamn_policy_limits limits;
    REQUIRE(hamn_policy_admission_limits(
                &(struct hamn_policy_settings){ "1024", "warn", "1.5", "20" },
                &limits, reason) == HAMN_POLICY_OK);
    return hamn_policy_admission_decide(&snapshot, memory, &limits);
}

static void a_start_is_refused_for_each_reason(void)
{
    struct hamn_policy_snapshot host = calm;
    /* 16384 - 1024 - 4096 are free. */
    REQUIRE(decide(calm, 11264) == 0);
    REQUIRE(decide(calm, 11265) == 4);
    host.pressure = HAMN_POLICY_PRESSURE_WARN;
    REQUIRE(decide(host, 1) == 2);
    host = calm;
    host.load_1m = 12.5;
    REQUIRE(decide(host, 1) == 8);
    host = calm;
    host.battery_percent = 19;
    REQUIRE(decide(host, 1) == 16);
    host.power = HAMN_POLICY_POWER_AC;
    REQUIRE(decide(host, 1) == 0);
    host = calm;
    host.unread = HAMN_POLICY_ITEM_TOTAL_MEMORY;
    REQUIRE(decide(host, UINT32_MAX) == 1);

    static const char *const codes[] = { "measurementFailed", "memoryPressure",
                                         "memory", "load", "battery" };
    for (uint32_t index = 0; index < 5; index++)
        REQUIRE(strcmp(hamn_policy_admission_code(UINT32_C(1) << index),
                       codes[index]) == 0);
    REQUIRE(!hamn_policy_admission_code(0) && !hamn_policy_admission_code(3) &&
            !hamn_policy_admission_code(32));
}

/* Such a value is a mistake of the caller; admission must not follow it. */
static void a_value_that_no_host_has_admits_nothing(void)
{
    struct hamn_policy_snapshot host = calm;
    host.logical_cpus = 0;
    REQUIRE(decide(host, 1) == 1);
    host.load_1m = 0; /* 0 of 0 CPUs is no number */
    REQUIRE(decide(host, 1) == 1);
    host = calm;
    host.load_1m = -1;
    REQUIRE(decide(host, 1) == 1);
    host.load_1m = strtod("nan", NULL);
    REQUIRE(decide(host, 1) == 1);
    host = calm;
    host.pressure = 0;
    REQUIRE(decide(host, 1) == 1);
    host = calm;
    host.power = 3;
    REQUIRE(decide(host, 1) == 1);
    /* 255 is what Windows gives for a charge that it does not know. */
    static const int32_t charges[] = { 101, 255, INT32_MAX, -2, INT32_MIN };
    host = calm;
    for (size_t index = 0; index < 5; index++) {
        host.battery_percent = charges[index];
        REQUIRE(decide(host, 1) == 1);
    }
    host.battery_percent = 100;
    REQUIRE(decide(host, 1) == 0);
    /* A power source that does not ask for the charge is not held up by it. */
    host.battery_percent = 255;
    host.power = HAMN_POLICY_POWER_AC;
    REQUIRE(decide(host, 1) == 0);
}

/* A caller that adds the limits of its services can arrive at any number, and
 * one that stops at the largest one must not come out at a small sum. */
static void no_amount_of_running_memory_admits_by_wrapping(void)
{
    static const uint64_t running[] = {
        15361, UINT64_C(1) << 32, UINT64_C(1) << 63, UINT64_MAX - 512,
        UINT64_MAX - 511, UINT64_MAX,
    };
    struct hamn_policy_snapshot host = calm;
    for (size_t index = 0; index < sizeof(running) / sizeof(running[0]);
         index++) {
        host.running_memory_mib = running[index];
        REQUIRE(decide(host, 512) == 4);
        REQUIRE(decide(host, UINT32_MAX) == 4);
    }
    /* All of the 16384 - 1024 can be used, and not 1 MiB more. */
    host.running_memory_mib = 15360;
    REQUIRE(decide(host, 0) == 0);
    REQUIRE(decide(host, 1) == 4);
    host.running_memory_mib = 0;
    REQUIRE(decide(host, 15360) == 0);
    REQUIRE(decide(host, 15361) == 4);
}

static void a_layout_fits_its_buffer(void)
{
    size_t values[16];
    memset(values, 0xff, sizeof(values));
    REQUIRE(hamn_policy_layout(4, values, 2) == 2 &&
            values[0] == sizeof(struct hamn_policy_event) &&
            values[2] == SIZE_MAX);
    REQUIRE(hamn_policy_layout(5, values, 16) == 14);
    REQUIRE(hamn_policy_layout(6, values, 16) == 0 &&
            hamn_policy_layout(UINT32_MAX, values, 16) == 0);
}

int main(void)
{
    null_is_released();
    a_failure_gives_no_handle();
    each_setting_is_read_by_its_type();
    a_secret_is_only_read_by_its_name();
    only_valid_values_are_set();
    a_definition_is_stored_and_compared();
    a_set_owns_what_it_takes();
    a_definition_keeps_its_host();
    the_schema_is_a_text();
    the_machine_takes_only_events();
    a_setting_of_admission_gives_a_limit_or_a_reason();
    a_start_is_refused_for_each_reason();
    a_value_that_no_host_has_admits_nothing();
    no_amount_of_running_memory_admits_by_wrapping();
    a_layout_fits_its_buffer();
    puts("ok: the policy interface owns, refuses and releases as it says");
    return 0;
}
