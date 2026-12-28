/* The policy code of services when memory runs out. The Makefile compiles
 * policy.c, the parser and libyaml's allocator into this test with malloc,
 * calloc, realloc, strdup and free renamed to the functions below; cJSON gets
 * the same ones through its hooks.
 *
 * Out of memory is no rule that a definition breaks: every function must
 * answer HAMN_POLICY_NO_MEMORY for each allocation that can fail, alone and
 * with all that follow it, give nothing out, change nothing it was given and
 * release whatever it had taken. An input that is refused leaves nothing behind
 * either, although no allocation fails. */
#undef malloc
#undef calloc
#undef realloc
#undef strdup
#undef free

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cjson/cJSON.h"
#include "service/policy.h"
#include "yaml.h"

static long allocations; /* calls that ask for memory since the reset */
static long failing;     /* the call that fails, counted from 0; -1: none */
static int lasting;      /* whether every call after it fails as well */
static long held;        /* blocks that nobody has released */
static int nodes_failed; /* the nodes of a document could not grow */

static int fails_now(void)
{
    long call = allocations++;
    int fails = failing >= 0 && (lasting ? call >= failing : call == failing);
    if (fails)
        errno = ENOMEM;
    return fails;
}

void *fault_malloc(size_t size)
{
    void *memory = fails_now() ? NULL : malloc(size);
    held += memory != NULL;
    return memory;
}

void *fault_calloc(size_t count, size_t size)
{
    void *memory = fails_now() ? NULL : calloc(count, size);
    held += memory != NULL;
    return memory;
}

/* libyaml doubles the nodes of a document from 16. */
static int holds_nodes(size_t size)
{
    size_t count = size / sizeof(yaml_node_t);
    return size % sizeof(yaml_node_t) == 0 && count >= 32 &&
        (count & (count - 1)) == 0;
}

void *fault_realloc(void *old, size_t size)
{
    int fails = fails_now(), is_first = old == NULL;
    void *memory = fails ? NULL : realloc(old, size);
    nodes_failed |= fails && holds_nodes(size);
    held += memory != NULL && is_first;
    return memory;
}

char *fault_strdup(const char *text)
{
    size_t size = strlen(text) + 1;
    char *copy = fault_malloc(size);
    return copy ? memcpy(copy, text, size) : NULL;
}

void fault_free(void *memory)
{
    held -= memory != NULL;
    free(memory);
}

static void set_faults(long index, int all)
{
    allocations = 0;
    nodes_failed = 0;
    failing = index;
    lasting = all;
}

static char reason[HAMN_POLICY_REASON_CAP];
static const char *operation = "preparing";

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: %s, fault %ld%s, reason: %s\n",       \
                    __FILE__, __LINE__, #condition, operation, failing,       \
                    lasting ? " and all after it" : "", reason);              \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

#define ID "sha256:" \
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"

static char file[16384]; /* a definition whose stored form is above 8 KiB */

/* What the operations work on. They must leave it as it was. */
static struct hamn_policy_definition *web, *twin, *other;
static struct hamn_policy_set *set;
static char *stored;
static size_t stored_length;

static struct hamn_policy_definition *parsed(const char *text)
{
    struct hamn_policy_definition *definition;
    REQUIRE(hamn_policy_parse(HAMN_POLICY_POSIX, text, strlen(text),
                              &definition, reason) == HAMN_POLICY_OK);
    return definition;
}

static void put(struct hamn_policy_definition *definition, const char *key,
                const char *text)
{
    REQUIRE(hamn_policy_set_text(definition,
                                 hamn_policy_field(key, strlen(key)), text,
                                 strlen(text), reason) == HAMN_POLICY_OK);
}

static struct hamn_policy_definition *complete(void)
{
    struct hamn_policy_definition *definition = parsed(file);
    put(definition, "image.build.context", "/srv");
    put(definition, "image.build.dockerfile", "/srv/Dockerfile");
    put(definition, "stored.imageId", ID);
    put(definition, "stored.rootDisk", "root-1.img");
    REQUIRE(hamn_policy_set_secret(definition, "KEY", 3, "one", 3, reason) ==
            HAMN_POLICY_OK);
    return definition;
}

static struct hamn_policy_definition *small(const char *name,
                                            const char *connects)
{
    char text[512];
    snprintf(text, sizeof(text), "apiVersion: hamn/v1\nkind: Service\n"
             "metadata: {name: %s}\nspec:\n"
             "  image: {profile: default, reference: x}\n  port: 80\n"
             "  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n  connects: [%s]\n",
             name, connects);
    return parsed(text);
}

static void prepare(void)
{
    size_t used = (size_t)snprintf(file, sizeof(file),
        "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n"
        "  image: {profile: default, build: {context: ., args: {MODE: fast}, "
        "secrets: [TOKEN]}}\n  port: 80\n  cpus: 1\n  memoryMiB: 128\n"
        "  rootGiB: 1\n  listen: 127.0.0.1:80\n  protocol: http\n"
        "  command: [run, it]\n  secretEnv: [KEY]\n  connects: [queue]\n"
        "  data: {mountPoint: /data, sizeGiB: 1}\n  env:\n    LONG: ");
    memset(file + used, 'a', 9000);
    strcpy(file + used + 9000, "\n    SHORT: b\n");
    web = complete();
    twin = complete();
    other = complete();
    put(other, "stored.rootDisk", "root-2.img");
    put(other, "stored.imageId", ID);
    REQUIRE(hamn_policy_set_secret(other, "KEY", 3, "two", 3, reason) ==
            HAMN_POLICY_OK);
    REQUIRE(hamn_policy_definition_text(web, &stored, &stored_length,
                                        reason) == HAMN_POLICY_OK);
    REQUIRE(stored_length > 8192);
    set = hamn_policy_set_new();
    REQUIRE(set);
    REQUIRE(hamn_policy_set_add(set, small("db", "")) == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_set_add(set, small("queue", "db")) == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_set_add(set, small("web", "queue, db")) ==
            HAMN_POLICY_OK);
}

/* ---- The operations: each releases what it is given ---- */

static hamn_policy_status keep(struct hamn_policy_definition *definition,
                               hamn_policy_status status)
{
    REQUIRE(!definition == (status != HAMN_POLICY_OK));
    hamn_policy_definition_free(definition);
    return status;
}

static hamn_policy_status parse_file(void)
{
    struct hamn_policy_definition *definition;
    hamn_policy_status status = hamn_policy_parse(
        HAMN_POLICY_POSIX, file, strlen(file), &definition, reason);
    return keep(definition, status);
}

static hamn_policy_status parse_stored(void)
{
    struct hamn_policy_definition *definition;
    hamn_policy_status status = hamn_policy_parse_stored(
        HAMN_POLICY_POSIX, "web", 3, stored, stored_length, &definition,
        reason);
    return keep(definition, status);
}

static hamn_policy_status keep_text(char *text, hamn_policy_status status)
{
    REQUIRE(!text == (status != HAMN_POLICY_OK));
    hamn_policy_text_free(text);
    return status;
}

static hamn_policy_status write_text(void)
{
    char *text;
    size_t length;
    hamn_policy_status status =
        hamn_policy_definition_text(web, &text, &length, reason);
    REQUIRE(length == (status == HAMN_POLICY_OK ? stored_length : 0));
    REQUIRE(!text || strcmp(text, stored) == 0);
    return keep_text(text, status);
}

static hamn_policy_status write_json(void)
{
    char *text;
    hamn_policy_status status = hamn_policy_definition_json(web, &text);
    return keep_text(text, status);
}

static hamn_policy_status write_changes(void)
{
    char *text;
    hamn_policy_status status = hamn_policy_changes_json(web, other, &text);
    return keep_text(text, status);
}

static hamn_policy_status write_schema(void)
{
    char *text;
    hamn_policy_status status = hamn_policy_schema(HAMN_POLICY_POSIX, &text);
    return keep_text(text, status);
}

/* These two set another value than web has, and put the old one back when that
 * succeeds, which is never beside a fault and does not count. */
static hamn_policy_status set_text(void)
{
    static const char key[] = "stored.rootDisk";
    int32_t field = hamn_policy_field(key, strlen(key));
    hamn_policy_status status =
        hamn_policy_set_text(web, field, "root-2.img", 10, reason);
    long made = allocations;
    if (status == HAMN_POLICY_OK) {
        REQUIRE(strcmp(hamn_policy_text(web, field), "root-2.img") == 0);
        put(web, key, "root-1.img");
    }
    allocations = made;
    return status;
}

static hamn_policy_status replace_secret(void)
{
    hamn_policy_status status =
        hamn_policy_set_secret(web, "KEY", 3, "two", 3, reason);
    long made = allocations;
    if (status == HAMN_POLICY_OK) {
        REQUIRE(strcmp(hamn_policy_secret(web, "KEY", 3), "two") == 0);
        REQUIRE(hamn_policy_set_secret(web, "KEY", 3, "one", 3, reason) ==
                HAMN_POLICY_OK);
    }
    allocations = made;
    return status;
}

/* The set and its entries are made with the faults as well. */
static hamn_policy_status fill_set(void)
{
    struct hamn_policy_set *filled = hamn_policy_set_new();
    if (!filled)
        return HAMN_POLICY_NO_MEMORY;
    struct hamn_policy_definition *definition;
    static const char text[] = "apiVersion: hamn/v1\nkind: Service\n"
        "metadata: {name: a}\nspec: {image: {profile: a, reference: b}, "
        "port: 1, cpus: 1, memoryMiB: 128, rootGiB: 1}\n";
    hamn_policy_status status = hamn_policy_parse(
        HAMN_POLICY_POSIX, text, strlen(text), &definition, reason);
    if (status == HAMN_POLICY_OK)
        status = hamn_policy_set_add(filled, definition);
    if (status == HAMN_POLICY_OK)
        status = hamn_policy_set_add_deleted(filled, "b", 1);
    if (status == HAMN_POLICY_OK)
        status = hamn_policy_set_add_unreadable(filled, "c", 1, "why", 3);
    hamn_policy_set_free(filled);
    return status;
}

static hamn_policy_status check_set(void)
{
    return hamn_policy_set_check(set, web, reason);
}

static hamn_policy_status keep_names(struct hamn_policy_names *names,
                                     size_t expected,
                                     hamn_policy_status status)
{
    REQUIRE(!names == (status != HAMN_POLICY_OK));
    REQUIRE(!names || hamn_policy_names_count(names) == expected);
    hamn_policy_names_free(names);
    return status;
}

static hamn_policy_status find_targets(void)
{
    struct hamn_policy_names *names;
    hamn_policy_status status =
        hamn_policy_set_targets(set, "web", 3, &names, reason);
    return keep_names(names, 2, status);
}

static hamn_policy_status find_users(void)
{
    struct hamn_policy_names *names;
    hamn_policy_status status =
        hamn_policy_set_users(set, "db", 2, &names, reason);
    return keep_names(names, 2, status);
}

static hamn_policy_status make_machine(void)
{
    struct hamn_policy_machine *machine = hamn_policy_machine_new(NULL);
    hamn_policy_status status =
        machine ? HAMN_POLICY_OK : HAMN_POLICY_NO_MEMORY;
    hamn_policy_machine_free(machine);
    return status;
}

static const struct {
    const char *name;
    hamn_policy_status (*run)(void);
    long least; /* allocations that it makes at least */
} operations[] = {
    { "parse", parse_file, 40 },
    { "parse_stored", parse_stored, 40 },
    { "definition_text", write_text, 40 }, /* it reads the text again */
    { "definition_json", write_json, 20 },
    { "changes_json", write_changes, 5 },
    { "schema", write_schema, 100 },
    { "set_text", set_text, 1 },
    { "set_secret", replace_secret, 3 },
    { "set_add", fill_set, 10 },
    { "set_check", check_set, 3 },
    { "set_targets", find_targets, 3 },
    { "set_users", find_users, 3 },
    { "machine_new", make_machine, 1 },
};

/* ---- Refused without a fault: each still releases what it is given ---- */

/* The good file with one line more, which is read after all others. */
static hamn_policy_status refuse_file(const char *line)
{
    char text[sizeof(file) + 64];
    struct hamn_policy_definition *definition;
    snprintf(text, sizeof(text), "%s%s\n", file, line);
    hamn_policy_status status = hamn_policy_parse(
        HAMN_POLICY_POSIX, text, strlen(text), &definition, reason);
    return keep(definition, status);
}

static hamn_policy_status refuse_key(void)
{
    return refuse_file("  nothing: here");
}

static hamn_policy_status refuse_relation(void)
{
    return refuse_file("    KEY: also a secret");
}

static hamn_policy_status refuse_yaml(void)
{
    return refuse_file("  args: [");
}

static hamn_policy_status refuse_stored(void)
{
    struct hamn_policy_definition *definition;
    hamn_policy_status status = hamn_policy_parse_stored(
        HAMN_POLICY_WINDOWS, "web", 3, stored, stored_length, &definition,
        reason); /* its paths are those of POSIX */
    return keep(definition, status);
}

static hamn_policy_status refuse_text(void)
{
    struct hamn_policy_definition *definition = parsed(file);
    char *text;
    size_t length;
    hamn_policy_status status =
        hamn_policy_definition_text(definition, &text, &length, reason);
    hamn_policy_definition_free(definition);
    return keep_text(text, status);
}

static hamn_policy_status refuse_settings(void)
{
    static const char key[] = "stored.rootDisk";
    REQUIRE(hamn_policy_set_secret(web, "A-B", 3, "x", 1, reason) ==
            HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_secret(web, "KEY", 3, "a\0b", 3, reason) ==
            HAMN_POLICY_INVALID);
    return hamn_policy_set_text(web, hamn_policy_field(key, strlen(key)),
                                "root-/1.img", 11, reason);
}

/* set_add takes the definition although the name is there already. */
static hamn_policy_status refuse_second_entry(void)
{
    REQUIRE(hamn_policy_set_add_deleted(set, "db", 2) == HAMN_POLICY_INVALID);
    REQUIRE(hamn_policy_set_add_unreadable(set, "db", 2, "why", 3) ==
            HAMN_POLICY_INVALID);
    return hamn_policy_set_add(set, small("db", ""));
}

static hamn_policy_status refuse_cycle(void)
{
    struct hamn_policy_definition *candidate = small("db", "web");
    hamn_policy_status status = hamn_policy_set_check(set, candidate, reason);
    hamn_policy_definition_free(candidate);
    return status;
}

/* The walk has names in hand when it meets one that is not there. */
static hamn_policy_status refuse_missing_target(void)
{
    struct hamn_policy_set *broken = hamn_policy_set_new();
    struct hamn_policy_names *names;
    REQUIRE(broken);
    REQUIRE(hamn_policy_set_add(broken, small("db", "")) == HAMN_POLICY_OK);
    REQUIRE(hamn_policy_set_add(broken, small("web", "db, queue")) ==
            HAMN_POLICY_OK);
    hamn_policy_status status =
        hamn_policy_set_targets(broken, "web", 3, &names, reason);
    hamn_policy_set_free(broken);
    return keep_names(names, 0, status);
}

static const struct {
    const char *name;
    hamn_policy_status (*run)(void);
} refusals[] = {
    { "an unknown key", refuse_key },
    { "a broken relation", refuse_relation },
    { "broken YAML", refuse_yaml },
    { "the rules of another system", refuse_stored },
    { "text without the stored settings", refuse_text },
    { "values that are not valid", refuse_settings },
    { "a second entry of a name", refuse_second_entry },
    { "a cycle", refuse_cycle },
    { "a target that is not there", refuse_missing_target },
};

/* What an operation left behind. libyaml itself, which is not changed here,
 * loses one block at one place: yaml_parser_load_mapping (and _sequence) does
 * not release the new list of a node that has no room among the others. */
static int is_allowed(long left)
{
    return left == 0 || (left == 1 && nodes_failed);
}

int main(void)
{
    long lost = 0;
    cJSON_Hooks hooks = { .malloc_fn = fault_malloc, .free_fn = fault_free };
    cJSON_InitHooks(&hooks);
    set_faults(-1, 0);
    prepare();
    for (size_t at = 0; at < sizeof(operations) / sizeof(operations[0]); at++) {
        operation = operations[at].name;
        long before = held;
        set_faults(-1, 0);
        REQUIRE(operations[at].run() == HAMN_POLICY_OK);
        long count = allocations;
        REQUIRE(count >= operations[at].least && held == before);
        for (int all = 0; all < 2; all++) {
            for (long index = 0; index < count; index++) {
                set_faults(index, all);
                reason[0] = '\0';
                REQUIRE(operations[at].run() == HAMN_POLICY_NO_MEMORY);
                REQUIRE(allocations > index);
                REQUIRE(is_allowed(held - before));
                lost += held - before;
                before = held;
                REQUIRE(hamn_policy_diff(web, twin) == 0);
            }
        }
        /* And it works again. */
        set_faults(-1, 0);
        REQUIRE(operations[at].run() == HAMN_POLICY_OK);
        REQUIRE(held == before);
        printf("%s: %ld allocations\n", operation, count);
    }
    for (size_t at = 0; at < sizeof(refusals) / sizeof(refusals[0]); at++) {
        operation = refusals[at].name;
        long before = held;
        REQUIRE(refusals[at].run() == HAMN_POLICY_INVALID);
        REQUIRE(held == before);
        REQUIRE(hamn_policy_diff(web, twin) == 0);
    }
    hamn_policy_definition_free(web);
    hamn_policy_definition_free(twin);
    hamn_policy_definition_free(other);
    hamn_policy_text_free(stored);
    hamn_policy_set_free(set);
    operation = "the end";
    REQUIRE(held == lost);
    puts("service definition faults: ok");
    return 0;
}
