/*
 * The schema of vm schema (host/service/schema.h) against the reader of vm
 * apply (service_definition_parse): both judge the same definitions, one side
 * of and beyond every limit, and must agree, apart from the differences that
 * the header names. The example is judged by both too.
 *
 *   test_service_schema
 */
#include <errno.h>
#include <regex.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "service/definition.h"
#include "service/machine.h"
#include "service/schema.h"

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s\n", __FILE__, __LINE__,      \
                    #condition, strerror(errno));                             \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* ---- As much of JSON Schema as the schema uses ---- */

static int valid(const cJSON *schema, const cJSON *value);

static int is_type(const cJSON *value, const char *type)
{
    if (strcmp(type, "object") == 0)
        return cJSON_IsObject(value);
    if (strcmp(type, "array") == 0)
        return cJSON_IsArray(value);
    if (strcmp(type, "string") == 0)
        return cJSON_IsString(value);
    if (strcmp(type, "boolean") == 0)
        return cJSON_IsBool(value);
    REQUIRE(strcmp(type, "integer") == 0);
    return cJSON_IsNumber(value) &&
           value->valuedouble == (double)(long long)value->valuedouble;
}

/* A pattern of the schema means the same here as in ECMA-262. */
static int matches(const char *pattern, const char *text)
{
    regex_t regex;
    REQUIRE(regcomp(&regex, pattern, REG_EXTENDED | REG_NOSUB) == 0);
    int rc = regexec(&regex, text, 0, NULL, 0);
    regfree(&regex);
    return rc == 0;
}

static double characters(const char *text)
{
    double count = 0;
    for (; *text; text++)
        count += ((unsigned char)*text & 0xc0) != 0x80;
    return count;
}

static int has(const cJSON *object, const char *key)
{
    return cJSON_GetObjectItemCaseSensitive(object, key) != NULL;
}

static int has_all(const cJSON *object, const cJSON *keys)
{
    const cJSON *key;
    cJSON_ArrayForEach(key, keys) {
        if (!has(object, key->valuestring))
            return 0;
    }
    return 1;
}

static int members_valid(const cJSON *schema, const cJSON *value)
{
    const cJSON *properties =
        cJSON_GetObjectItemCaseSensitive(schema, "properties");
    const cJSON *names =
        cJSON_GetObjectItemCaseSensitive(schema, "propertyNames");
    const cJSON *others =
        cJSON_GetObjectItemCaseSensitive(schema, "additionalProperties");
    const cJSON *member;
    cJSON_ArrayForEach(member, value) {
        cJSON *name = cJSON_CreateString(member->string);
        int named = !names || valid(names, name);
        cJSON_Delete(name);
        const cJSON *known =
            cJSON_GetObjectItemCaseSensitive(properties, member->string);
        if (!named || !valid(known ? known : others, member))
            return 0;
    }
    return 1;
}

static int entries_valid(const cJSON *schema, const cJSON *value)
{
    const cJSON *first =
        cJSON_GetObjectItemCaseSensitive(schema, "prefixItems");
    const cJSON *rest = cJSON_GetObjectItemCaseSensitive(schema, "items");
    int unique = has(schema, "uniqueItems");
    for (int index = 0; index < cJSON_GetArraySize(value); index++) {
        const cJSON *item = cJSON_GetArrayItem(value, index);
        const cJSON *rule = index < cJSON_GetArraySize(first) ?
            cJSON_GetArrayItem(first, index) : rest;
        if (!valid(rule, item))
            return 0;
        for (int other = 0; unique && other < index; other++) {
            if (cJSON_Compare(item, cJSON_GetArrayItem(value, other), 1))
                return 0;
        }
    }
    return 1;
}

static int keyword_holds(const cJSON *schema, const cJSON *rule,
                         const cJSON *value)
{
    const char *keyword = rule->string;
    const cJSON *item;
    if (strcmp(keyword, "type") == 0)
        return is_type(value, rule->valuestring);
    if (strcmp(keyword, "const") == 0)
        return cJSON_Compare(rule, value, 1);
    if (strcmp(keyword, "not") == 0)
        return !valid(rule, value);
    if (strcmp(keyword, "enum") == 0) {
        cJSON_ArrayForEach(item, rule) {
            if (cJSON_Compare(item, value, 1))
                return 1;
        }
        return 0;
    }
    if (strcmp(keyword, "oneOf") == 0) {
        int count = 0;
        cJSON_ArrayForEach(item, rule)
            count += valid(item, value);
        return count == 1;
    }
    if (strcmp(keyword, "minimum") == 0)
        return !cJSON_IsNumber(value) ||
               value->valuedouble >= rule->valuedouble;
    if (strcmp(keyword, "maximum") == 0)
        return !cJSON_IsNumber(value) ||
               value->valuedouble <= rule->valuedouble;
    if (strcmp(keyword, "minLength") == 0)
        return !cJSON_IsString(value) ||
               characters(value->valuestring) >= rule->valuedouble;
    if (strcmp(keyword, "maxLength") == 0)
        return !cJSON_IsString(value) ||
               characters(value->valuestring) <= rule->valuedouble;
    if (strcmp(keyword, "pattern") == 0)
        return !cJSON_IsString(value) ||
               matches(rule->valuestring, value->valuestring);
    if (strcmp(keyword, "maxItems") == 0)
        return !cJSON_IsArray(value) ||
               cJSON_GetArraySize(value) <= rule->valuedouble;
    if (strcmp(keyword, "maxProperties") == 0)
        return !cJSON_IsObject(value) ||
               cJSON_GetArraySize(value) <= rule->valuedouble;
    if (strcmp(keyword, "required") == 0)
        return !cJSON_IsObject(value) || has_all(value, rule);
    if (strcmp(keyword, "dependentRequired") == 0) {
        cJSON_ArrayForEach(item, rule) {
            if (has(value, item->string) && !has_all(value, item))
                return 0;
        }
        return 1;
    }
    if (strcmp(keyword, "additionalProperties") == 0)
        return !cJSON_IsObject(value) || members_valid(schema, value);
    if (strcmp(keyword, "items") == 0)
        return !cJSON_IsArray(value) || entries_valid(schema, value);
    /* Judged with the two above, or only said. */
    static const char *const others[] = { "properties", "propertyNames",
        "prefixItems", "uniqueItems", "description", "title", "$schema" };
    for (size_t index = 0; index < sizeof(others) / sizeof(*others); index++) {
        if (strcmp(keyword, others[index]) == 0)
            return 1;
    }
    fprintf(stderr, "this test does not know the keyword %s\n", keyword);
    exit(1);
}

static int valid(const cJSON *schema, const cJSON *value)
{
    if (cJSON_IsBool(schema))
        return cJSON_IsTrue(schema);
    REQUIRE(cJSON_IsObject(schema));
    const cJSON *rule;
    cJSON_ArrayForEach(rule, schema) {
        if (!keyword_holds(schema, rule, value))
            return 0;
    }
    return 1;
}

/* ---- Definitions ---- */

static const cJSON *schema;
static int judged;

/* JSON is YAML, so the text of a definition is its JSON. */
static int parser_accepts(const cJSON *definition, char *reason)
{
    char *text = cJSON_PrintUnformatted(definition);
    struct service_definition parsed;
    int rc = service_definition_parse(text, strlen(text), &parsed, reason);
    service_definition_free(&parsed);
    cJSON_free(text);
    return rc == 0;
}

static cJSON *base(void)
{
    cJSON *definition = cJSON_Parse(
        "{\"apiVersion\":\"hamn/v1\",\"kind\":\"Service\","
        "\"metadata\":{\"name\":\"web\"},\"spec\":{\"image\":"
        "{\"profile\":\"default\",\"reference\":\"nginx\"},\"port\":80,"
        "\"cpus\":1,\"memoryMiB\":256,\"rootGiB\":1,"
        "\"data\":{\"mountPoint\":\"/data\",\"sizeGiB\":1},"
        "\"env\":{\"A\":\"1\"}}}");
    REQUIRE(definition);
    return definition;
}

/* base with value, which it takes, at a path such as "spec.image.profile";
 * NULL removes what is there. */
static cJSON *with(const char *path, cJSON *value)
{
    cJSON *definition = base(), *object = definition;
    const char *dot;
    char part[64];
    if (strncmp(path, "spec.image.build", 16) == 0) {
        cJSON *image = cJSON_GetObjectItem(cJSON_GetObjectItem(definition,
                                                               "spec"),
                                           "image");
        cJSON_DeleteItemFromObject(image, "reference");
        cJSON_AddItemToObject(image, "build",
                              cJSON_Parse("{\"context\":\".\"}"));
    }
    while ((dot = strchr(path, '.'))) {
        snprintf(part, sizeof(part), "%.*s", (int)(dot - path), path);
        object = cJSON_GetObjectItemCaseSensitive(object, part);
        REQUIRE(object);
        path = dot + 1;
    }
    cJSON_DeleteItemFromObjectCaseSensitive(object, path);
    if (value)
        REQUIRE(cJSON_AddItemToObject(object, path, value));
    return definition;
}

enum verdict { BOTH, NEITHER, SCHEMA_ONLY, PARSER_ONLY };

/* Takes definition. what says which one failed. */
static void judge(cJSON *definition, enum verdict verdict, const char *what)
{
    char reason[SERVICE_REASON_CAP];
    int by_schema = valid(schema, definition);
    int by_parser = parser_accepts(definition, reason);
    if (by_schema != (verdict == BOTH || verdict == SCHEMA_ONLY) ||
        by_parser != (verdict == BOTH || verdict == PARSER_ONLY)) {
        fprintf(stderr, "%s: the schema %s it, vm apply %s it (%s)\n", what,
                by_schema ? "accepts" : "refuses",
                by_parser ? "accepts" : "refuses", reason);
        exit(1);
    }
    judged++;
    cJSON_Delete(definition);
}

static void judge_at(const char *path, cJSON *value, enum verdict verdict)
{
    char *printed = value ? cJSON_PrintUnformatted(value) : NULL;
    char what[256];
    snprintf(what, sizeof(what), "%s = %.120s", path,
             printed ? printed : "(removed)");
    cJSON_free(printed);
    judge(with(path, value), verdict, what);
}

/* length bytes that every pattern but those of special allows. */
static cJSON *text_of(const char *start, size_t length)
{
    char *text = malloc(length + 1);
    REQUIRE(text);
    memset(text, 'a', length);
    memcpy(text, start, strlen(start) < length ? strlen(start) : length);
    text[length] = '\0';
    cJSON *value = cJSON_CreateString(text);
    free(text);
    return value;
}

static cJSON *array_of(size_t count, cJSON *(*entry)(size_t index))
{
    cJSON *array = cJSON_CreateArray();
    for (size_t index = 0; index < count; index++)
        REQUIRE(cJSON_AddItemToArray(array, entry(index)));
    return array;
}

static cJSON *numbered(size_t index)
{
    char text[16];
    snprintf(text, sizeof(text), "N%zu", index);
    return cJSON_CreateString(text);
}

static cJSON *map_of(size_t count)
{
    cJSON *map = cJSON_CreateObject();
    for (size_t index = 0; index < count; index++) {
        char name[16];
        snprintf(name, sizeof(name), "N%zu", index);
        REQUIRE(cJSON_AddStringToObject(map, name, ""));
    }
    return map;
}

static cJSON *one_member(cJSON *name, cJSON *value)
{
    cJSON *map = cJSON_CreateObject();
    REQUIRE(cJSON_AddItemToObject(map, name->valuestring, value));
    cJSON_Delete(name);
    return map;
}

static cJSON *one_entry(cJSON *value)
{
    cJSON *array = cJSON_CreateArray();
    REQUIRE(cJSON_AddItemToArray(array, value));
    return array;
}

/* ---- Cases ---- */

/* Both sides of each limit in the table, with the right and a wrong type. */
static void every_limit_of_the_table_is_in_the_schema(void)
{
    for (size_t index = 0; index < SERVICE_FIELDS; index++) {
        const struct service_field *field = &service_fields[index];
        if (field->flags & SERVICE_FIELD_STORED) {
            judge_at("spec.stored", cJSON_CreateObject(), NEITHER);
            continue;
        }
        char path[96];
        snprintf(path, sizeof(path), "spec.%s", field->key);
        /* Without the one of the two that the definition has, it has none. */
        int required = field->flags & SERVICE_FIELD_REQUIRED ||
            strcmp(field->key, "image.build") == 0 ||
            strcmp(field->key, "image.reference") == 0;
        const char *start = strcmp(field->key, "data.mountPoint") == 0 ? "/" :
            "";
        if (strcmp(field->key, "listen") != 0)
            judge_at(path, NULL, required ? NEITHER : BOTH);
        if (field->type != SERVICE_FIELD_TEXT) /* where it is the text "null" */
            judge_at(path, cJSON_CreateNull(), NEITHER);
        switch (field->type) {
        case SERVICE_FIELD_OBJECT:
            judge_at(path, cJSON_CreateString("x"), NEITHER);
            judge_at(path, cJSON_CreateObject(), NEITHER);
            break;
        case SERVICE_FIELD_NUMBER:
            judge_at(path, cJSON_CreateNumber((double)field->min - 1),
                     NEITHER);
            judge_at(path, cJSON_CreateNumber(field->min), BOTH);
            judge_at(path, cJSON_CreateNumber(field->max), BOTH);
            judge_at(path, cJSON_CreateNumber((double)field->max + 1),
                     NEITHER);
            judge_at(path, cJSON_CreateNumber(field->min + 0.5), NEITHER);
            judge_at(path, cJSON_CreateString("300"), NEITHER);
            break;
        case SERVICE_FIELD_BOOLEAN:
            judge_at(path, cJSON_CreateTrue(), BOTH);
            judge_at(path, cJSON_CreateFalse(), BOTH);
            judge_at(path, cJSON_CreateString("true"), NEITHER);
            judge_at(path, cJSON_CreateNumber(1), NEITHER);
            break;
        case SERVICE_FIELD_WORD:
            for (size_t word = 0; field->words[word]; word++)
                judge_at(path, cJSON_CreateString(field->words[word]), BOTH);
            judge_at(path, cJSON_CreateString("HTTP"), NEITHER);
            judge_at(path, cJSON_CreateString(""), NEITHER);
            break;
        case SERVICE_FIELD_TEXT:
            if (strcmp(field->key, "listen") == 0)
                break; /* below */
            judge_at(path, cJSON_CreateString(""), NEITHER);
            judge_at(path, text_of(start, field->min), BOTH);
            judge_at(path, text_of(start, field->max), BOTH);
            judge_at(path, text_of(start, field->max + 1), NEITHER);
            judge_at(path, cJSON_CreateArray(), NEITHER);
            break;
        case SERVICE_FIELD_LIST:
            judge_at(path, array_of(0, numbered), BOTH);
            judge_at(path, array_of(field->max, numbered), BOTH);
            judge_at(path, array_of(field->max + 1, numbered), NEITHER);
            judge_at(path, one_entry(text_of("", field->item_max)), BOTH);
            judge_at(path, one_entry(text_of("", field->item_max + 1)),
                     NEITHER);
            judge_at(path, one_entry(cJSON_CreateObject()), NEITHER);
            judge_at(path, cJSON_CreateString("x"), NEITHER);
            break;
        case SERVICE_FIELD_MAP:
            judge_at(path, map_of(0), BOTH);
            judge_at(path, map_of(field->max), BOTH);
            judge_at(path, map_of(field->max + 1), NEITHER);
            judge_at(path, one_member(text_of("", SERVICE_MAP_NAME_MAX),
                                      text_of("", field->item_max)), BOTH);
            judge_at(path, one_member(text_of("", SERVICE_MAP_NAME_MAX + 1),
                                      cJSON_CreateString("")), NEITHER);
            judge_at(path, one_member(text_of("", 1),
                                      text_of("", field->item_max + 1)),
                     NEITHER);
            judge_at(path, one_member(cJSON_CreateString(""),
                                      cJSON_CreateString("")), NEITHER);
            judge_at(path, one_member(cJSON_CreateString("A=1"),
                                      cJSON_CreateString("")), NEITHER);
            judge_at(path, cJSON_CreateArray(), NEITHER);
            break;
        }
    }
}

struct sample {
    const char *path;
    const char *json; /* NULL: removed */
    enum verdict verdict;
};

static void the_other_rules_agree(void)
{
    static const struct sample samples[] = {
        { "apiVersion", "\"hamn/v2\"", NEITHER },
        { "apiVersion", NULL, NEITHER },
        { "kind", "\"Profile\"", NEITHER },
        { "kind", NULL, NEITHER },
        { "metadata", NULL, NEITHER },
        { "metadata", "{}", NEITHER },
        { "metadata", "{\"name\":\"web\",\"labels\":{}}", NEITHER },
        { "spec", NULL, NEITHER },
        { "status", "{}", NEITHER },
        { "metadata.name", "\"cache\"", NEITHER },
        { "metadata.name", "\"Cache\"", BOTH },
        { "metadata.name", "\"a.b\"", NEITHER },
        { "metadata.name", "\"\"", NEITHER },
        { "spec.mounts", "[]", NEITHER },
        { "spec.data.path", "\"/x\"", NEITHER },
        { "spec.image.profile", "\"cache\"", NEITHER },
        { "spec.image.profile", "\"a b\"", NEITHER },
        { "spec.image", "{\"profile\":\"default\"}", NEITHER },
        { "spec.image", "{\"profile\":\"d\",\"reference\":\"x\",\"build\":"
          "{\"context\":\".\"}}", NEITHER },
        { "spec.image.reference", "\"-v\"", NEITHER },
        { "spec.image.reference", "\"r.io/a/b:1@sha256:0f\"", BOTH },
        { "spec.image.build.secrets", "[\"A\",\"A\"]", NEITHER },
        { "spec.command", "[\"\"]", NEITHER },
        { "spec.command", "[\"sh\",\"\"]", BOTH },
        { "spec.args", "[\"\"]", BOTH },
        { "spec.args", "[\"\\u001b[31m\\n\"]", BOTH },
        { "spec.data.mountPoint", "\"data\"", NEITHER },
        { "spec.data.mountPoint", "\"/\"", NEITHER },
        { "spec.data.mountPoint", "\"/data/\"", NEITHER },
        { "spec.data.mountPoint", "\"//data\"", NEITHER },
        { "spec.data.mountPoint", "\"/a//b\"", NEITHER },
        { "spec.data.mountPoint", "\"/a/./b\"", NEITHER },
        { "spec.data.mountPoint", "\"/a/..\"", NEITHER },
        { "spec.data.mountPoint", "\"/a\\nb\"", NEITHER },
        { "spec.data.mountPoint", "\"/a\\rb\"", NEITHER },
        { "spec.data.mountPoint", "\"/a/.b/...\"", BOTH },
        { "spec.data.mountPoint", "\"/dev\"", NEITHER },
        { "spec.data.mountPoint", "\"/proc/x\"", NEITHER },
        { "spec.data.mountPoint", "\"/sys/x\"", NEITHER },
        { "spec.data.mountPoint", "\"/device\"", BOTH },
        { "spec.data.mountPoint", "\"/srv/dev\"", BOTH },
        { "spec.connects", "[\"db\",\"d-b\",\"0db\",\"0xdg\",\"ip6\"]", BOTH },
        { "spec.connects", "[\"db\",\"db\"]", NEITHER },
        { "spec.connects", "[\"LocalHost\"]", NEITHER },
        { "spec.connects", "[\"IP6-localhost\"]", NEITHER },
        { "spec.connects", "[\"ip6-LOOPBACK\"]", NEITHER },
        { "spec.connects", "[\"10\"]", NEITHER },
        { "spec.connects", "[\"0x\"]", NEITHER },
        { "spec.connects", "[\"0XfF\"]", NEITHER },
        { "spec.connects", "[\"cache\"]", NEITHER },
        { "spec.connects", "[\"a.b\"]", NEITHER },
        { "spec.connects", "[\"\"]", NEITHER },
        { "spec.secretEnv", "[\"API_KEY\",\"API_KEY\"]", NEITHER },
        { "spec.secretEnv", "[\"API_KEY\",\"api_key\"]", BOTH },
        { "spec.secretEnv", "[\"API-KEY\"]", NEITHER },
        { "spec.env", "{\"a.b-c\":\"\"}", BOTH },
        { "spec.env", "{\"1A\":\"\"}", NEITHER },

        /* What the schema cannot say, as its header lists. */
        { "spec.connects", "[\"db\",\"DB\"]", SCHEMA_ONLY },
        { "spec.connects", "[\"web\"]", SCHEMA_ONLY },
        { "spec.secretEnv", "[\"A\"]", SCHEMA_ONLY },
        /* None of them reaches the environment of the docker command. */
        { "spec.image.build.args", "{\"DOCKER_HOST\":\"x\",\"HOME\":\"\"}",
          BOTH },
        { "spec.image.build.secrets", "[\"A\",\"DOCKER_BUILDKIT\"]", BOTH },
        { "spec.image.build", "{\"context\":\".\",\"args\":{\"A\":\"\"},"
          "\"secrets\":[\"A\"]}", BOTH },
        /* They are names like others in the VM. */
        { "spec.env", "{\"PATH\":\"/bin\",\"DOCKER_HOST\":\"x\"}", BOTH },
        { "spec.secretEnv", "[\"DOCKER_HOST\"]", BOTH },
        /* And where vm apply takes the text of what is no text. */
        { "spec.args", "[80,true]", PARSER_ONLY },
        { "spec.env", "{\"PORT\":80}", PARSER_ONLY },
        { "spec.image.profile", "1", PARSER_ONLY },
        { "spec.image.profile", "null", PARSER_ONLY },
    };
    for (size_t index = 0; index < sizeof(samples) / sizeof(*samples);
         index++) {
        const struct sample *sample = &samples[index];
        cJSON *value = sample->json ? cJSON_Parse(sample->json) : NULL;
        REQUIRE(!sample->json || value);
        judge_at(sample->path, value, sample->verdict);
    }
    /* A limit counts bytes: two for each of these characters. */
    char text[2 * 2048 + 3];
    for (size_t index = 0; index < sizeof(text) - 1; index += 2)
        memcpy(text + index, "\xc3\xa9", 2);
    text[4096] = '\0';
    judge_at("spec.image.build.args",
             one_member(cJSON_CreateString("A"), cJSON_CreateString(text)),
             BOTH);
    memcpy(text + 4096, "\xc3\xa9", 3);
    judge_at("spec.image.build.args",
             one_member(cJSON_CreateString("A"), cJSON_CreateString(text)),
             SCHEMA_ONLY);
}

static void addresses_agree(void)
{
    static const struct {
        const char *listen;
        enum verdict verdict;
    } samples[] = {
        { "127.0.0.1:1", BOTH }, { "127.0.0.1:65535", BOTH },
        { "[::1]:8080", BOTH }, { "[::1]:65535", BOTH },
        { "127.0.0.1:65530", BOTH }, { "127.0.0.1:59999", BOTH },
        { "127.0.0.1:0", NEITHER }, { "127.0.0.1:080", NEITHER },
        { "127.0.0.1:65536", NEITHER }, { "127.0.0.1:65540", NEITHER },
        { "127.0.0.1:65600", NEITHER }, { "127.0.0.1:66000", NEITHER },
        { "127.0.0.1:70000", NEITHER }, { "127.0.0.1:99999", NEITHER },
        { "127.0.0.1:100000", NEITHER }, { "0.0.0.0:80", NEITHER },
        { "127.0.0.2:80", NEITHER }, { "localhost:80", NEITHER },
        { ":80", NEITHER }, { "80", NEITHER }, { "127.0.0.1:", NEITHER },
        { "::1:80", NEITHER }, { "127.0.0.1:80\n", NEITHER },
    };
    for (size_t index = 0; index < sizeof(samples) / sizeof(*samples);
         index++) {
        cJSON *definition = with("spec.protocol", cJSON_CreateString("tcp"));
        cJSON_AddStringToObject(cJSON_GetObjectItem(definition, "spec"),
                                "listen", samples[index].listen);
        judge(definition, samples[index].verdict, samples[index].listen);
    }
    judge_at("spec.listen", cJSON_CreateString("127.0.0.1:80"), NEITHER);
}

/* Descriptions are what a reader without other help has. */
static void every_setting_is_described(const cJSON *object, const char *path)
{
    const cJSON *member;
    cJSON_ArrayForEach(member,
                       cJSON_GetObjectItemCaseSensitive(object, "properties")) {
        char below[128];
        snprintf(below, sizeof(below), "%s.%s", path, member->string);
        if (strncmp(below, ".spec.", 6) == 0 && !has(member, "description")) {
            fprintf(stderr, "no description of %s\n", below);
            exit(1);
        }
        every_setting_is_described(member, below);
    }
}

static void the_example_is_a_definition(const cJSON *example)
{
    const char *text =
        cJSON_GetObjectItem(example, "definition")->valuestring;
    char reason[SERVICE_REASON_CAP];
    struct service_definition parsed;
    if (service_definition_parse(text, strlen(text), &parsed, reason) != 0) {
        fprintf(stderr, "the example is refused: %s\n", reason);
        exit(1);
    }
    REQUIRE(strcmp(parsed.name,
                   cJSON_GetObjectItem(example, "name")->valuestring) == 0);
    /* Nothing that has to be made first but the Dockerfile beside it, which
     * is part of the example. */
    REQUIRE(parsed.build_context && strcmp(parsed.build_context, ".") == 0 &&
            !parsed.image_reference && parsed.build_secrets.count == 0 &&
            parsed.listen && parsed.secret_env.count == 0 &&
            parsed.connects.count == 0 && parsed.data_mount_point);
    const char *dockerfile =
        cJSON_GetObjectItem(example, "dockerfile")->valuestring;
    REQUIRE(strncmp(dockerfile, "FROM ", 5) == 0);
    /* In the JSON form of the reader the same settings hold for the schema. */
    cJSON *spec = service_definition_json(&parsed);
    cJSON_DeleteItemFromObject(spec, "name");
    cJSON_ReplaceItemInObject(spec, "env", cJSON_CreateObject());
    cJSON *definition = base();
    cJSON_ReplaceItemInObject(definition, "spec", spec);
    judge(definition, BOTH, "the example");
    service_definition_free(&parsed);
    REQUIRE(cJSON_GetArraySize(example) == 3);
}

static const char *description_of(const char *name)
{
    const cJSON *spec = cJSON_GetObjectItem(
        cJSON_GetObjectItem(schema, "properties"), "spec");
    return cJSON_GetStringValue(cJSON_GetObjectItem(
        cJSON_GetObjectItem(cJSON_GetObjectItem(spec, "properties"), name),
        "description"));
}

/* What no error would tell before a start failed. */
static void the_texts_say_what_a_service_has_to_do(void)
{
    static const struct service_limits limits = SERVICE_LIMITS_DEFAULT;
    char time[64];
    snprintf(time, sizeof(time), "within %llu seconds",
             (unsigned long long)limits.ready_ms / 1000);
    REQUIRE(strstr(description_of("port"), time) &&
            strstr(description_of("port"), "127.0.0.1 in the VM") &&
            strstr(description_of("data"), "belongs to the USER") &&
            strstr(description_of("data"), "a later USER does not get it"));
}

int main(void)
{
    cJSON *value = service_schema();
    REQUIRE(value);
    schema = cJSON_GetObjectItem(value, "schema");
    judge(base(), BOTH, "the first definition");
    every_limit_of_the_table_is_in_the_schema();
    the_other_rules_agree();
    addresses_agree();
    every_setting_is_described(schema, "");
    the_texts_say_what_a_service_has_to_do();
    the_example_is_a_definition(cJSON_GetObjectItem(value, "example"));
    cJSON_Delete(value);
    printf("PASS: the schema and vm apply agree on %d definitions\n", judged);
    return 0;
}
