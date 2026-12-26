/*
 * Contract tests for the portable part of hamn-init (guest/init). Expected
 * values come from design 7.2.1, RFC 2131, Docker's documented USER rules and
 * the kernel's documented text formats, not from running this code.
 *
 *   test_init [SEED]   repeats the random parts of an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "init/control.h"
#include "init/dhcp.h"
#include "init/frame.h"
#include "init/lines.h"
#include "init/message.h"
#include "init/netfiles.h"
#include "init/outcome.h"
#include "init/policy.h"
#include "init/relay.h"
#include "init/user.h"
#include "tests/init_frame_golden.h"

static int failures;
static uint64_t random_state;

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d: %s\n", __FILE__, __LINE__,          \
                    #condition);                                             \
            failures++;                                                      \
        }                                                                    \
    } while (0)

/* splitmix64: small, seedable and the same on every platform. */
static uint64_t random_next(void)
{
    uint64_t z = random_state += UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ z >> 30) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ z >> 27) * UINT64_C(0x94d049bb133111eb);
    return z ^ z >> 31;
}

static size_t random_below(size_t limit)
{
    return (size_t)(random_next() % limit);
}

/* ---- host messages ---- */

#define EXAMPLE                                                              \
    "{\"type\":\"config\",\"name\":\"web\",\"argv\":[\"node\",\"server.js\"]," \
    "\"env\":[\"K=V\"],\"user\":\"1000:1000\",\"workdir\":\"/app\","         \
    "\"port\":8080,\"dataMount\":\"/data\","                                 \
    "\"connects\":[{\"name\":\"db\",\"port\":5432}],\"stopGraceMs\":10000,"  \
    "\"timeMs\":1797900000000}"

#define OTHER_SIGNAL                                                         \
    "{\"type\":\"config\",\"name\":\"web\",\"argv\":[\"nginx\"],\"env\":[],"    \
    "\"user\":\"\",\"workdir\":\"\",\"port\":80,\"connects\":[],"            \
    "\"stopGraceMs\":10000,\"stopSignal\":3,\"timeMs\":1797900000000}"

static int parses(const char *text)
{
    struct host_message message;
    const char *reason = NULL;
    int result = host_message_parse(text, strlen(text), &message, &reason);
    if (result != 0 && !reason) {
        fprintf(stderr, "FAIL: no reason for refusing %.80s\n", text);
        failures++;
    }
    host_message_clear(&message);
    return result == 0;
}

/* EXAMPLE with the first FROM replaced by TO. */
static int parses_with(const char *from, const char *to)
{
    static char text[INIT_HOST_LINE_MAX + 1024];
    const char *at = strstr(EXAMPLE, from);
    if (!at) {
        fprintf(stderr, "FAIL: the example has no %s\n", from);
        failures++;
        return -1;
    }
    snprintf(text, sizeof(text), "%.*s%s%s", (int)(at - EXAMPLE), EXAMPLE, to,
             at + strlen(from));
    return parses(text);
}

static void test_config(void)
{
    struct host_message message;
    const char *reason = NULL;
    CHECK(host_message_parse(EXAMPLE, strlen(EXAMPLE), &message, &reason) == 0);
    const struct init_config *c = &message.config;
    CHECK(message.type == HOST_CONFIG && strcmp(c->name, "web") == 0);
    CHECK(strcmp(c->argv[0], "node") == 0 &&
          strcmp(c->argv[1], "server.js") == 0 && !c->argv[2]);
    CHECK(strcmp(c->env[0], "K=V") == 0 && !c->env[1]);
    CHECK(strcmp(c->user, "1000:1000") == 0 && strcmp(c->workdir, "/app") == 0);
    CHECK(c->port == 8080 && strcmp(c->data_mount, "/data") == 0);
    CHECK(c->target_count == 1 && strcmp(c->targets[0].name, "db") == 0 &&
          c->targets[0].port == 5432);
    CHECK(c->stop_grace_ms == 10000 && c->time_ms == INT64_C(1797900000000));
    CHECK(c->stop_signal == 15); /* SIGTERM without a stopSignal */
    host_message_clear(&message);
    CHECK(host_message_parse(OTHER_SIGNAL, strlen(OTHER_SIGNAL), &message,
                             &reason) == 0);
    CHECK(message.config.stop_signal == 3);
    host_message_clear(&message);
    host_message_clear(&message);

    CHECK(parses_with("\"dataMount\":\"/data\",", ""));
    CHECK(parses_with("\"1000:1000\"", "\"\""));
    CHECK(parses_with("\"/app\"", "\"\""));
    CHECK(parses_with("[\"K=V\"]", "[]"));
    CHECK(parses_with("\"K=V\"", "\"K=\""));
    CHECK(parses_with("[{\"name\":\"db\",\"port\":5432}]", "[]"));
    CHECK(parses_with(":10000", ":0"));
    CHECK(parses_with("\"/data\"", "\"/var/lib/my data\""));
    CHECK(parses_with("\"/data\"", "\"/process\""));
    CHECK(parses_with(":8080", ":1") && parses_with(":8080", ":65535"));
    CHECK(parses_with(":10000", ":10000,\"stopSignal\":1") &&
          parses_with(":10000", ":10000,\"stopSignal\":64"));
}

static void test_config_refusals(void)
{
    static const char *const changes[][2] = {
        /* wrong types and ranges */
        { ":8080", ":0" }, { ":8080", ":65536" }, { ":8080", ":-1" },
        { ":8080", ":\"8080\"" }, { ":8080", ":8080.0" },
        { ":8080", ":99999999999999999999" },
        { "[\"node\",\"server.js\"]", "[]" },
        { "[\"node\",\"server.js\"]", "\"node\"" },
        { "\"node\"", "\"\"" }, { "\"server.js\"", "7" },
        { "\"server.js\"", "null" }, { "\"K=V\"", "\"KV\"" },
        { "\"K=V\"", "\"=V\"" }, { "\"K=V\"", "\"\"" }, { "\"K=V\"", "{}" },
        { ":10000", ":600001" }, { ":10000", ":-1" }, { ":10000", ":true" },
        { ":10000", ":10000,\"stopSignal\":0" },
        { ":10000", ":10000,\"stopSignal\":65" },
        { ":10000", ":10000,\"stopSignal\":-3" },
        { ":10000", ":10000,\"stopSignal\":3.5" },
        { ":10000", ":10000,\"stopSignal\":\"SIGQUIT\"" },
        { ":10000", ":10000,\"stopSignal\":null" },
        { ":10000", ":10000,\"stopSignal\":3,\"stopSignal\":3" },
        { ":1797900000000", ":0" }, { ":1797900000000", ":-5" },
        { ":1797900000000", ":253402300800000" },
        /* characters that cannot survive a C string */
        { "\"K=V\"", "\"K=\\u0000V\"" }, { "\"node\"", "\"no\\u0000de\"" },
        { "\"node\"", "\"\\ud800\"" }, { "\"/app\"", "\"/a\\u0000b\"" },
        /* names */
        { "\"web\"", "\"\"" }, { "\"web\"", "\"we b\"" },
        { "\"web\"", "\"we\\nb\"" }, { "\"web\"", "\"w\\u00e9b\"" },
        { "\"db\"", "\"\"" }, { "\"db\"", "\"d.b\"" },
        { "\"db\"", "\"localhost\"" }, { "\"db\"", "\"LocalHost\"" },
        { "\"db\"", "\"web\"" }, { "\"db\"", "\"WEB\"" },
        { ":5432}", ":5432},{\"name\":\"DB\",\"port\":1}" },
        { ":5432", ":0" }, { ",\"port\":5432", "" },
        { ":5432", ":5432,\"x\":1" }, { "{\"name\":\"db\",\"port\":5432}", "1" },
        /* paths */
        { "\"/app\"", "\"app\"" }, { "\"/data\"", "\"data\"" },
        { "\"/data\"", "\"/\"" }, { "\"/data\"", "\"\"" },
        { "\"/data\"", "\"/data/\"" }, { "\"/data\"", "\"//data\"" },
        { "\"/data\"", "\"/a/../b\"" }, { "\"/data\"", "\"/a/.\"" },
        { "\"/data\"", "\"/..\"" }, { "\"/data\"", "\"/proc\"" },
        { "\"/data\"", "\"/dev/shm\"" }, { "\"/data\"", "\"/sys/x\"" },
        { "\"/data\"", "null" },
        /* fields */
        { "\"type\":\"config\"", "\"type\":\"Config\"" },
        { "\"type\":\"config\"", "\"type\":1" },
        { "\"type\":\"config\",", "" },
        { "\"port\":8080", "\"port\":8080,\"port\":8080" },
        { "\"port\":8080", "\"port\":8080,\"extra\":1" },
        { "\"port\":8080", "\"Port\":8080" },
        { "\"timeMs\":1797900000000}", "\"timeMs\":1797900000000} {}" },
    };
    for (size_t i = 0; i < sizeof(changes) / sizeof(changes[0]); i++)
        if (parses_with(changes[i][0], changes[i][1]) != 0) {
            fprintf(stderr, "FAIL: accepted %s as %s\n", changes[i][0],
                    changes[i][1]);
            failures++;
        }
    static const char *const required[] = {
        "\"name\":\"web\",", "\"argv\":[\"node\",\"server.js\"],",
        "\"env\":[\"K=V\"],", "\"user\":\"1000:1000\",",
        "\"workdir\":\"/app\",", "\"port\":8080,",
        "\"connects\":[{\"name\":\"db\",\"port\":5432}],",
        "\"stopGraceMs\":10000,", ",\"timeMs\":1797900000000",
    };
    for (size_t i = 0; i < sizeof(required) / sizeof(required[0]); i++)
        CHECK(!parses_with(required[i], ""));

    char cut[sizeof(EXAMPLE)];
    for (size_t length = 0; length < strlen(EXAMPLE); length++) {
        memcpy(cut, EXAMPLE, length);
        cut[length] = '\0';
        CHECK(!parses(cut));
    }
}

static void test_other_messages(void)
{
    struct host_message message;
    const char *reason;
    const char *time_line = "{\"type\":\"time\",\"timeMs\":1797900000000}";
    CHECK(parses("{\"type\":\"ports\"}") && parses(" {\"type\" : \"stop\"}\r"));
    CHECK(host_message_parse(time_line, strlen(time_line), &message, &reason) ==
              0 &&
          message.type == HOST_TIME && message.time_ms == INT64_C(1797900000000));
    static const char *const refused[] = {
        "", " ", "null", "[]", "7", "\"stop\"", "{}", "stop",
        "{\"type\":\"stop\",\"now\":true}", "{\"type\":\"time\"}",
        "{\"type\":\"time\",\"timeMs\":\"1\"}", "{\"type\":\"time\",\"timeMs\":0}",
        "{\"type\":\"ports\",\"timeMs\":1}", "{\"type\":\"hello\",\"protocol\":1}",
        "{\"type\":\"stop\",\"type\":\"stop\"}", "{\"type\":null}",
    };
    for (size_t i = 0; i < sizeof(refused) / sizeof(refused[0]); i++)
        CHECK(!parses(refused[i]));
}

static void test_limits(void)
{
    static char text[INIT_HOST_LINE_MAX + 64];
    struct host_message message;
    const char *reason;
    for (size_t length = INIT_HOST_LINE_MAX; length <= INIT_HOST_LINE_MAX + 1;
         length++) {
        memset(text, ' ', length);
        memcpy(text, "{\"type\":\"stop\"}", 15);
        CHECK((host_message_parse(text, length, &message, &reason) == 0) ==
              (length == INIT_HOST_LINE_MAX));
    }
    static char list[INIT_HOST_LINE_MAX];
    for (int count = INIT_TARGETS_MAX; count <= INIT_TARGETS_MAX + 1; count++) {
        size_t used = 0;
        for (int i = 0; i < count; i++)
            used += (size_t)snprintf(list + used, sizeof(list) - used,
                                     "%s{\"name\":\"t%d\",\"port\":80}",
                                     i ? "," : "", i);
        CHECK(parses_with("{\"name\":\"db\",\"port\":5432}", list) ==
              (count == INIT_TARGETS_MAX));
    }
    for (int length = 63; length <= 64; length++) {
        snprintf(list, sizeof(list), "\"%0*d\"", length, 0);
        CHECK(parses_with("\"web\"", list) == (length == 63));
        CHECK(parses_with("\"db\"", list) == (length == 63));
    }
    for (int length = 255; length <= 256; length++) {
        snprintf(list, sizeof(list), "\"%0*d\"", length, 0);
        CHECK(parses_with("\"1000:1000\"", list) == (length == 255));
    }
    for (int length = 4095; length <= 4096; length++) {
        snprintf(list, sizeof(list), "\"/%0*d\"", length - 1, 0);
        CHECK(parses_with("\"/app\"", list) == (length == 4095));
        CHECK(parses_with("\"/data\"", list) == (length == 4095));
    }
}

/* What every accepted message promises its reader. */
static int config_holds(const struct init_config *c)
{
    if (!c->argv || !c->argv[0] || !c->argv[0][0] || !c->env || !c->user ||
        !c->workdir || !c->name[0] || strlen(c->name) >= INIT_NAME_CAP ||
        c->port == 0 || c->target_count > INIT_TARGETS_MAX ||
        c->stop_grace_ms > INIT_GRACE_MAX_MS || c->time_ms <= 0 ||
        (c->workdir[0] && c->workdir[0] != '/') ||
        (c->data_mount && (c->data_mount[0] != '/' || !c->data_mount[1] ||
                           strstr(c->data_mount, "/../"))))
        return 0;
    for (size_t i = 0; c->env[i]; i++)
        if (!strchr(c->env[i], '=') || c->env[i][0] == '=')
            return 0;
    for (size_t i = 0; i < c->target_count; i++)
        if (!c->targets[i].name[0] || !c->targets[i].port)
            return 0;
    return 1;
}

/* Changed copies of valid lines, in a heap block of the exact size so that
 * the sanitizers see any read past the end. */
static void test_random_messages(void)
{
    static const char *const seeds[] = {
        EXAMPLE, "{\"type\":\"ports\"}", "{\"type\":\"stop\"}",
        "{\"type\":\"time\",\"timeMs\":1797900000000}",
        "{\"ok\":false,\"reason\":\"busy\"}", "{\"ok\":true}",
    };
    static const char tokens[] = "{}[]\",:\\0129-+.eEtrufalsn /\n\t\x01\x7f\x80\xc3\xff";
    unsigned accepted = 0;
    for (int round = 0; round < 60000; round++) {
        const char *seed = seeds[random_below(6)];
        size_t length = strlen(seed);
        char *line = malloc(length * 2 + 16);
        memcpy(line, seed, length);
        for (size_t edits = random_below(4) + 1; edits > 0; edits--) {
            size_t at = random_below(length + 1);
            switch (random_below(4)) {
            case 0: /* change */
                if (at < length)
                    line[at] = tokens[random_below(sizeof(tokens))];
                break;
            case 1: /* insert */
                if (length < strlen(seed) + 8) {
                    memmove(line + at + 1, line + at, length - at);
                    line[at] = tokens[random_below(sizeof(tokens))];
                    length++;
                }
                break;
            case 2: /* remove a stretch */
                if (at < length) {
                    size_t gone = random_below(length - at) % 12 + 1;
                    if (gone > length - at)
                        gone = length - at;
                    memmove(line + at, line + at + gone, length - at - gone);
                    length -= gone;
                }
                break;
            default: /* cut */
                if (random_below(4) == 0)
                    length = at;
                break;
            }
        }
        char *exact = malloc(length ? length : 1);
        memcpy(exact, line, length);
        struct host_message message;
        const char *reason = NULL;
        if (host_message_parse(exact, length, &message, &reason) == 0) {
            accepted++;
            CHECK(message.type != HOST_CONFIG || config_holds(&message.config));
        } else {
            CHECK(reason != NULL);
        }
        host_message_clear(&message);
        (void)connect_answer_parse(exact, length);
        free(exact);
        free(line);
    }
    CHECK(accepted > 100); /* the changes must not always break the line */
}

static void test_answers(void)
{
    struct { const char *text; enum connect_answer answer; } cases[] = {
        { "{\"ok\":true}", CONNECT_OK },
        { "{\"ok\":false,\"reason\":\"notAllowed\"}", CONNECT_REFUSED },
        { "{\"ok\":false,\"reason\":\"stopped\"}", CONNECT_REFUSED },
        { "{\"ok\":false,\"reason\":\"refused\"}", CONNECT_REFUSED },
        { "{\"ok\":false,\"reason\":\"failed\"}", CONNECT_REFUSED },
        { "{\"ok\":false,\"reason\":\"busy\"}", CONNECT_REFUSED },
        { "{\"ok\":false,\"reason\":\"other\"}", CONNECT_MALFORMED },
        { "{\"ok\":false}", CONNECT_MALFORMED },
        { "{\"ok\":true,\"reason\":\"busy\"}", CONNECT_MALFORMED },
        { "{\"ok\":1}", CONNECT_MALFORMED }, { "{}", CONNECT_MALFORMED },
        { "", CONNECT_MALFORMED }, { "{\"ok\":true,\"x\":1}", CONNECT_MALFORMED },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++)
        CHECK(connect_answer_parse(cases[i].text, strlen(cases[i].text)) ==
              cases[i].answer);
    char padded[INIT_CONNECT_LINE_MAX + 1];
    memset(padded, ' ', sizeof(padded));
    memcpy(padded, "{\"ok\":true}", 11);
    CHECK(connect_answer_parse(padded, INIT_CONNECT_LINE_MAX) == CONNECT_OK);
    CHECK(connect_answer_parse(padded, sizeof(padded)) == CONNECT_MALFORMED);
}

static void test_writers(void)
{
    char line[INIT_GUEST_LINE_MAX + 2];
    message_hello(line, sizeof(line));
    CHECK(strcmp(line, "{\"type\":\"hello\",\"protocol\":1}\n") == 0);
    message_ready(line, sizeof(line));
    CHECK(strcmp(line, "{\"type\":\"ready\"}\n") == 0);
    message_exited(line, sizeof(line), 1, 0, 0);
    CHECK(strcmp(line, "{\"type\":\"exited\",\"code\":1,\"signal\":0,"
                       "\"oom\":false}\n") == 0);
    message_exited(line, sizeof(line), 0, 9, 1);
    CHECK(strcmp(line, "{\"type\":\"exited\",\"code\":0,\"signal\":9,"
                       "\"oom\":true}\n") == 0);
    message_connect(line, sizeof(line), "db");
    CHECK(strcmp(line, "{\"connect\":\"db\"}\n") == 0);
    message_failed(line, sizeof(line), FAILED_EXEC, "no \"x\" \\ \n \xc3\xa9");
    CHECK(strcmp(line, "{\"type\":\"failed\",\"stage\":\"exec\",\"detail\":"
                       "\"no \\\"x\\\" \\\\ ? ??\"}\n") == 0);
    const uint16_t ports[] = { 80, 3000 };
    message_listening(line, sizeof(line), ports, 2);
    CHECK(strcmp(line, "{\"type\":\"ports\",\"listening\":[80,3000]}\n") == 0);
    message_listening(line, sizeof(line), ports, 0);
    CHECK(strcmp(line, "{\"type\":\"ports\",\"listening\":[]}\n") == 0);

    /* The longest of each kind stays within the protocol's limits. */
    uint16_t all[INIT_PORTS_MAX + 1];
    for (size_t i = 0; i <= INIT_PORTS_MAX; i++)
        all[i] = 65535;
    CHECK(message_listening(line, INIT_GUEST_LINE_MAX, all, INIT_PORTS_MAX) > 0);
    CHECK(message_listening(line, sizeof(line), all, INIT_PORTS_MAX + 1) == -1);
    char detail[2 * INIT_DETAIL_MAX];
    memset(detail, '"', sizeof(detail) - 1);
    detail[sizeof(detail) - 1] = '\0';
    int length = message_failed(line, INIT_GUEST_LINE_MAX, FAILED_NETWORK, detail);
    size_t quotes = 0;
    for (int i = 0; i < length; i++)
        quotes += line[i] == '\\';
    CHECK(quotes == INIT_DETAIL_MAX);
    CHECK(message_hello(line, 5) == -1);
    char name[INIT_NAME_CAP];
    memset(name, 'n', sizeof(name) - 1);
    name[sizeof(name) - 1] = '\0';
    CHECK(message_connect(line, INIT_CONNECT_LINE_MAX, name) > 0);

    struct refusal refusals[INIT_TARGETS_MAX] = {
        { "db", 12, REFUSAL_BUSY }, { "cache", 1, REFUSAL_FAILED },
    };
    message_refused(line, sizeof(line), refusals, 2);
    CHECK(strcmp(line, "{\"type\":\"refused\",\"connects\":["
                       "{\"name\":\"db\",\"count\":12,\"reason\":\"busy\"},"
                       "{\"name\":\"cache\",\"count\":1,"
                       "\"reason\":\"failed\"}]}\n") == 0);
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        refusals[i] = (struct refusal){ name, INIT_REFUSED_MAX, REFUSAL_FAILED };
    CHECK(message_refused(line, INIT_GUEST_LINE_MAX, refusals,
                          INIT_TARGETS_MAX) > 0);
}

/* ---- lines ---- */

static void test_lines(void)
{
    struct line_reader reader = { .limit = 5 };
    const char *line, *rest;
    size_t length;
    CHECK(line_reader_next(&reader, &line, &length) == 0);
    CHECK(line_reader_feed(&reader, "ab", 2) == 0 &&
          line_reader_next(&reader, &line, &length) == 0);
    CHECK(line_reader_feed(&reader, "cde\n\nxy", 7) == 0);
    CHECK(line_reader_next(&reader, &line, &length) == 1 && length == 5 &&
          memcmp(line, "abcde", 5) == 0);
    CHECK(line_reader_next(&reader, &line, &length) == 1 && length == 0);
    CHECK(line_reader_next(&reader, &line, &length) == 0);
    CHECK(line_reader_rest(&reader, &rest) == 2 && memcmp(rest, "xy", 2) == 0);
    CHECK(line_reader_feed(&reader, "123", 3) == 0 &&
          line_reader_next(&reader, &line, &length) == 0);
    CHECK(line_reader_feed(&reader, "6", 1) == 0 &&
          line_reader_next(&reader, &line, &length) == -1);
    line_reader_free(&reader);
    CHECK(line_reader_feed(&reader, "123456\n", 7) == 0 &&
          line_reader_next(&reader, &line, &length) == -1);
    line_reader_free(&reader);
    CHECK(line_reader_rest(&reader, &rest) == 0);
}

/* However a stream is cut into reads, the lines are the same. */
static void test_random_lines(void)
{
    for (int round = 0; round < 500; round++) {
        char text[600];
        size_t total = random_below(sizeof(text)), fed = 0, start = 0;
        for (size_t i = 0; i < total; i++)
            text[i] = random_below(9) == 0 ? '\n' : (char)('a' + random_below(26));
        struct line_reader reader = { .limit = sizeof(text) };
        const char *line;
        size_t length;
        while (fed < total) {
            size_t part = random_below(total - fed) % 40 + 1;
            CHECK(line_reader_feed(&reader, text + fed, part) == 0);
            fed += part;
            while (random_below(3) &&
                   line_reader_next(&reader, &line, &length) == 1) {
                CHECK(memcmp(text + start, line, length) == 0 &&
                      text[start + length] == '\n');
                start += length + 1;
            }
        }
        while (line_reader_next(&reader, &line, &length) == 1) {
            CHECK(memcmp(text + start, line, length) == 0);
            start += length + 1;
        }
        CHECK(!memchr(text + start, '\n', total - start));
        CHECK(line_reader_rest(&reader, &line) == total - start);
        line_reader_free(&reader);
    }
}

/* ---- frames ---- */

/* One event of the bytes at *AT, which advance. */
static enum frame_event next_event(struct frame_reader *reader,
                                   struct frame_writer *writer,
                                   const unsigned char **at, size_t *left,
                                   const char **data, size_t *length)
{
    const char *input = (const char *)*at;
    enum frame_event event = frame_read(reader, writer, &input, left, data,
                                        length);
    *at = (const unsigned char *)input;
    return event;
}

static void test_golden_frames(void)
{
    unsigned char out[FRAME_CREDIT_SIZE];
    struct frame_writer writer = { 0 };
    struct frame_reader reader = { 0 };
    CHECK(FRAME_WINDOW_IN == 65536 && FRAME_WINDOW_OUT == 262144);
    CHECK(frame_room(&writer) == 65536);
    frame_data(&writer, 65536, out);
    CHECK(memcmp(out, GOLDEN_DATA_65536, 4) == 0);
    frame_data(&writer, 2748, out);
    CHECK(memcmp(out, GOLDEN_DATA_2748, 4) == 0);
    frame_end(out);
    CHECK(memcmp(out, GOLDEN_END, 4) == 0);
    frame_reset(out);
    CHECK(memcmp(out, GOLDEN_RESET, 4) == 0);

    /* Cut in two at every place, and one byte at a time. */
    for (size_t cut = 0; cut <= sizeof(GOLDEN_STREAM); cut++) {
        char text[32] = "", order[32] = "";
        writer = (struct frame_writer){ 0 };
        reader = (struct frame_reader){ 0 };
        frame_data(&writer, 65536, out);
        for (size_t at = 0, size; at < sizeof(GOLDEN_STREAM); at += size) {
            size = cut == 0 ? 1 : at == 0 ? cut : sizeof(GOLDEN_STREAM) - cut;
            const unsigned char *input = GOLDEN_STREAM + at;
            const char *data;
            size_t left = size, length;
            enum frame_event event;
            while ((event = next_event(&reader, &writer, &input, &left, &data,
                                       &length)) != FRAME_NONE) {
                if (event == FRAME_DATA)
                    strncat(text, data, length);
                else
                    strcat(order, event == FRAME_END     ? "E"
                                  : event == FRAME_RESET ? "R" : "?");
                if (event == FRAME_ERROR || event == FRAME_RESET)
                    break;
            }
        }
        CHECK(strcmp(text, "hello, world") == 0 && strcmp(order, "ER") == 0);
        CHECK(writer.in_flight == 0);
    }
}

static void test_malformed_frames(void)
{
    size_t count = sizeof(GOLDEN_MALFORMED) / sizeof(GOLDEN_MALFORMED[0]);
    for (size_t i = 0; i < count; i++) {
        unsigned char out[FRAME_HEADER];
        struct frame_writer writer = { 0 };
        struct frame_reader reader = { 0 };
        size_t at = 0;
        frame_data(&writer, 1, out);
        for (; at < GOLDEN_MALFORMED[i].length; at++) {
            const unsigned char *input = GOLDEN_MALFORMED[i].bytes + at;
            const char *data;
            size_t left = 1, length;
            enum frame_event event;
            while ((event = next_event(&reader, &writer, &input, &left, &data,
                                       &length)) > FRAME_NONE)
                ;
            if (event == FRAME_ERROR)
                break;
        }
        if (at != GOLDEN_MALFORMED[i].length - 1) {
            fprintf(stderr, "FAIL: %s: error at byte %zu\n",
                    GOLDEN_MALFORMED[i].what, at);
            failures++;
        }
    }
}

/* The window from the host, to the byte, and when a credit is due. */
static void test_frame_window(void)
{
    static const unsigned char half[4] = { 1, 0, 0x80, 0 };
    static const unsigned char one[4] = { 1, 0, 0, 1 };
    static const char zeros[32768];
    struct frame_writer writer = { 0 };
    struct frame_reader reader = { 0 };
    unsigned char out[FRAME_CREDIT_SIZE];
    const char *data;
    size_t left, length;
    for (int i = 0; i < 2; i++) {
        const unsigned char *input = half;
        left = 4;
        CHECK(next_event(&reader, &writer, &input, &left, &data, &length) ==
              FRAME_NONE);
        input = (const unsigned char *)zeros;
        left = sizeof(zeros);
        CHECK(next_event(&reader, &writer, &input, &left, &data, &length) ==
                  FRAME_DATA && length == sizeof(zeros));
    }
    struct frame_reader full = reader;
    const unsigned char *input = one;
    left = 4;
    CHECK(next_event(&full, &writer, &input, &left, &data, &length) ==
          FRAME_ERROR);
    frame_delivered(&reader, 16383);
    CHECK(frame_credit(&reader, out) == 0);
    frame_delivered(&reader, 802);
    CHECK(frame_credit(&reader, out) == 8 &&
          memcmp(out, GOLDEN_CREDIT_17185, 8) == 0);
    CHECK(frame_credit(&reader, out) == 0);
    input = one;
    left = 4;
    CHECK(next_event(&reader, &writer, &input, &left, &data, &length) ==
          FRAME_NONE);

    /* The other way: no more than the host allowed. */
    for (int i = 0; i < 4; i++) {
        CHECK(frame_room(&writer) == 65536);
        frame_data(&writer, 65536, out);
    }
    CHECK(frame_room(&writer) == 0);
    input = GOLDEN_CREDIT_74565;
    left = 8;
    CHECK(next_event(&reader, &writer, &input, &left, &data, &length) ==
          FRAME_DATA); /* still the content of the frame above */
    CHECK(next_event(&reader, &writer, &input, &left, &data, &length) ==
          FRAME_ERROR); /* and what follows is out of step */
}

/* Any bytes at all: never more content than the window, never a wild pointer,
 * and an answer to every call. Mostly frames, some of them damaged. */
static void test_random_frames(void)
{
    static unsigned char bytes[200000];
    int errors = 0, resets = 0;
    for (int round = 0; round < 2000; round++) {
        struct frame_writer writer = { .in_flight = random_below(262145) };
        struct frame_reader reader = { 0 };
        size_t used = 0, content = 0, at = 0;
        while (used < 60000 && random_below(12)) {
            size_t type = random_below(9) ? 1 + random_below(2)
                                          : random_below(6);
            size_t size = type == 1 ? 1 + random_below(9000)
                                    : type == 2 ? 4 : 0;
            if (!random_below(40))
                size = random_below(70000);
            const unsigned char head[4] = { (unsigned char)type,
                (unsigned char)(size >> 16), (unsigned char)(size >> 8),
                (unsigned char)size };
            memcpy(bytes + used, head, 4);
            memset(bytes + used + 4, 0, size);
            if (type == 2)
                bytes[used + 7] = (unsigned char)random_below(200);
            used += 4 + size;
        }
        for (enum frame_event event = FRAME_NONE;
             at < used && event != FRAME_ERROR && event != FRAME_RESET;) {
            size_t part = 1 + random_below(random_below(2) ? 5 : 9000);
            size_t left = part < used - at ? part : used - at, length;
            unsigned char *exact = malloc(left); /* for the sanitizer */
            memcpy(exact, bytes + at, left);
            at += left;
            const unsigned char *input = exact, *end = exact + left;
            const char *data;
            while ((event = next_event(&reader, &writer, &input, &left, &data,
                                       &length)) > FRAME_NONE &&
                   event != FRAME_RESET) {
                if (event != FRAME_DATA)
                    continue;
                CHECK(length > 0 && (const unsigned char *)data >= exact &&
                      (const unsigned char *)data + length <= end);
                content += length;
            }
            CHECK(event == FRAME_ERROR || event == FRAME_RESET || left == 0);
            errors += event == FRAME_ERROR;
            resets += event == FRAME_RESET;
            free(exact);
        }
        CHECK(content <= 65536 && writer.in_flight <= 262144);
    }
    CHECK(errors > 300 && resets > 50);
}

/* ---- relay ---- */

struct end {
    int fd;
    size_t to_send, sent, received;
    int finished, saw_end;
};

static unsigned char pattern(int side, size_t at)
{
    return (unsigned char)(at * 131 + at / 257 + (size_t)side * 77);
}

static void nonblocking_pair(int pair[2])
{
    int small = 2048;
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) != 0)
        abort();
    for (int i = 0; i < 2; i++) {
        fcntl(pair[i], F_SETFL, O_NONBLOCK);
        setsockopt(pair[i], SOL_SOCKET, SO_SNDBUF, &small, sizeof(small));
    }
}

/* ---- what init says on the control connection ---- */

struct listener {
    int fd;
    struct line_reader lines;
    uint64_t told[INIT_TARGETS_MAX]; /* the sum of the refusals told */
    char last[INIT_TARGETS_MAX][8];
    unsigned refused, others;        /* lines */
};

/* The targets of these tests: long names, so that one line does not fit the
 * socket. Their number is their first two digits. */
static void name_targets(struct init_target targets[INIT_TARGETS_MAX])
{
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        snprintf(targets[i].name, INIT_NAME_CAP, "%02zu%061d", i, 0);
}

/* Reads at most LENGTH bytes and checks each whole line. Lines that are not
 * "refused" have to be "ports" with the numbers 1, 2, 3... */
static void hear(struct listener *host, size_t length)
{
    static const char before[] = "{\"type\":\"refused\",\"connects\":[";
    char bytes[9000];
    const char *line;
    ssize_t n = read(host->fd, bytes, length < sizeof(bytes) ? length
                                                             : sizeof(bytes));
    if (n <= 0)
        return;
    CHECK(line_reader_feed(&host->lines, bytes, (size_t)n) == 0);
    while (line_reader_next(&host->lines, &line, &length) == 1) {
        char text[INIT_GUEST_LINE_MAX + 1];
        snprintf(text, sizeof(text), "%.*s", (int)length, line);
        if (strncmp(text, before, sizeof(before) - 1) != 0) {
            char want[64];
            snprintf(want, sizeof(want), "{\"type\":\"ports\",\"listening\":[%u]}",
                     ++host->others);
            CHECK(strcmp(text, want) == 0);
            continue;
        }
        host->refused++;
        const char *at = text + sizeof(before) - 1;
        int previous = -1, used;
        do {
            unsigned target = 0, count = 0;
            char reason[8] = "";
            used = 0;
            sscanf(at, "{\"name\":\"%2u%*61[0]\",\"count\":%u,"
                       "\"reason\":\"%7[a-z]\"}%n", &target, &count, reason,
                   &used);
            CHECK(used > 0 && target < INIT_TARGETS_MAX && count >= 1 &&
                  count <= INIT_REFUSED_MAX && (int)target > previous &&
                  (!strcmp(reason, "busy") || !strcmp(reason, "failed")));
            if (used == 0 || target >= INIT_TARGETS_MAX)
                return;
            previous = (int)target;
            host->told[target] += count;
            snprintf(host->last[target], sizeof(host->last[target]), "%s",
                     reason);
            at += used;
        } while (*at++ == ',');
        CHECK(strcmp(at - 1, "]}") == 0);
    }
}

static void say_number(struct control_output *output, unsigned number)
{
    char line[64];
    uint16_t port = (uint16_t)number;
    int length = message_listening(line, sizeof(line), &port, 1);
    CHECK(control_say(output, line, (size_t)length) == 0);
}

/* A host that reads slowly gets every line whole, in order, and in the end
 * every refusal exactly once. */
static void test_random_control(void)
{
    static struct init_target targets[INIT_TARGETS_MAX];
    unsigned cut = 0, kept = 0;
    name_targets(targets);
    for (int round = 0; round < 300; round++) {
        int pair[2];
        unsigned numbers = 0;
        uint64_t added[INIT_TARGETS_MAX] = { 0 };
        enum refusal_reason last[INIT_TARGETS_MAX] = { 0 };
        size_t count = 1 + random_below(INIT_TARGETS_MAX);
        nonblocking_pair(pair);
        struct control_output output = { .fd = pair[0] };
        struct refusals refusals = { 0 };
        struct listener host = { .fd = pair[1],
                                 .lines.limit = INIT_GUEST_LINE_MAX };
        for (int step = 0; step < 200; step++) {
            size_t target = random_below(count);
            switch (random_below(6)) {
            case 0:
            case 1:
                for (size_t i = random_below(40); i > 0; i--) {
                    target = random_below(count);
                    last[target] = random_below(2) ? REFUSAL_BUSY
                                                   : REFUSAL_FAILED;
                    refusals_add(&refusals, target, last[target]);
                    added[target]++;
                }
                break;
            case 2:
                refusals_say(&refusals, &output, targets, count, 0);
                cut += output.length > 0;
                kept += refusals_pending(&refusals);
                break;
            case 3:
                if (output.length < INIT_GUEST_LINE_MAX)
                    say_number(&output, ++numbers);
                break;
            case 4:
                CHECK(control_flush(&output) == 0);
                break;
            default:
                hear(&host, 1 + random_below(3000));
            }
        }
        for (int i = 0; i < 1000 && (output.length > 0 ||
                                     refusals_pending(&refusals)); i++) {
            hear(&host, sizeof(output.rest));
            CHECK(control_flush(&output) == 0);
            refusals_say(&refusals, &output, targets, count, 0);
        }
        CHECK(output.length == 0 && !refusals_pending(&refusals));
        for (int i = 0; i < 100; i++)
            hear(&host, sizeof(output.rest));
        CHECK(host.others == numbers && line_reader_rest(&host.lines,
                                                  &(const char *){ 0 }) == 0);
        for (size_t i = 0; i < count; i++)
            CHECK(host.told[i] == added[i] &&
                  (added[i] == 0 || strcmp(host.last[i], last[i] == REFUSAL_BUSY
                                               ? "busy" : "failed") == 0));
        line_reader_free(&host.lines);
        close(pair[0]);
        close(pair[1]);
    }
    /* Both of these must have happened for the test to mean anything. */
    CHECK(cut > 0 && kept > 0);
}

/* Until not even one byte more goes in. */
static void fill(int fd)
{
    char bytes[1024] = { 0 };
    for (size_t size = sizeof(bytes); size > 0; size /= 2)
        while (write(fd, bytes, size) > 0)
            ;
}

static void test_control(void)
{
    static struct init_target targets[INIT_TARGETS_MAX];
    int pair[2];
    char filler[1024];
    name_targets(targets);
    nonblocking_pair(pair);
    struct control_output output = { .fd = pair[0] };
    struct refusals refusals = { 0 };
    struct listener host = { .fd = pair[1], .lines.limit = INIT_GUEST_LINE_MAX };

    /* Nothing to say is no line. */
    refusals_say(&refusals, &output, targets, 2, 0);
    CHECK(read(pair[1], filler, 1) == -1 && errno == EAGAIN);

    /* More than one line may name stays for the next. */
    refusals_add(&refusals, 1, REFUSAL_FAILED);
    refusals.targets[1].count = 2 * (uint64_t)INIT_REFUSED_MAX + 1;
    for (int i = 0; i < 3; i++) {
        CHECK(refusals_pending(&refusals));
        refusals_say(&refusals, &output, targets, 2, 0);
        hear(&host, sizeof(output.rest));
    }
    CHECK(!refusals_pending(&refusals) && host.refused == 3 &&
          host.told[1] == 2 * (uint64_t)INIT_REFUSED_MAX + 1);

    /* A full connection: nothing of it is written, and what comes later is
     * added. */
    fill(pair[0]);
    refusals_add(&refusals, 0, REFUSAL_BUSY);
    refusals_say(&refusals, &output, targets, 2, 0);
    CHECK(refusals_pending(&refusals) && output.length == 0);
    refusals_add(&refusals, 0, REFUSAL_FAILED);
    while (read(pair[1], filler, sizeof(filler)) > 0)
        ;
    refusals_say(&refusals, &output, targets, 2, 0);
    hear(&host, sizeof(output.rest));
    CHECK(host.refused == 4 && host.told[0] == 2 &&
          strcmp(host.last[0], "failed") == 0);

    /* The last time nothing comes later, so it waits like any other line, and
     * goes out before what is said after it. */
    fill(pair[0]);
    refusals_add(&refusals, 0, REFUSAL_BUSY);
    refusals_say(&refusals, &output, targets, 2, 1);
    CHECK(!refusals_pending(&refusals) && output.length > 0);
    say_number(&output, 1);
    while (read(pair[1], filler, sizeof(filler)) > 0)
        ;
    CHECK(control_flush(&output) == 0 && output.length == 0);
    hear(&host, sizeof(output.rest));
    CHECK(host.refused == 5 && host.told[0] == 3 && host.others == 1);

    /* Other lines are queued instead, until there are too many. */
    fill(pair[0]);
    char line[INIT_GUEST_LINE_MAX];
    memset(line, 'x', sizeof(line));
    CHECK(control_say(&output, line, sizeof(line)) == 0 &&
          control_say(&output, line, sizeof(line)) == 0 &&
          control_say(&output, line, 1) == -1);
    output.length = 0;
    /* A host that is gone is an error for them, but not for the refusals. */
    close(pair[1]);
    refusals_add(&refusals, 0, REFUSAL_BUSY);
    refusals_say(&refusals, &output, targets, 2, 0);
    CHECK(refusals_pending(&refusals));
    CHECK(control_say(&output, "x\n", 2) == -1);
    close(pair[0]);
    line_reader_free(&host.lines);
}

/* Side 0 is the local one: a TCP peer, here on a Unix socket. */
static void end_send(struct end *end)
{
    unsigned char bytes[3000];
    size_t part = random_below(sizeof(bytes)) + 1;
    if (part > end->to_send - end->sent)
        part = end->to_send - end->sent;
    for (size_t i = 0; i < part; i++)
        bytes[i] = pattern(0, end->sent + i);
    ssize_t n = part ? write(end->fd, bytes, part) : 0;
    if (n > 0)
        end->sent += (size_t)n;
    if (end->sent == end->to_send && !end->finished) {
        end->finished = 1;
        shutdown(end->fd, SHUT_WR);
    }
}

/* Side 1 is the host, as design 7.2.1 describes it, written apart from the
 * code under test. */
struct host_end {
    int fd;
    size_t to_send, sent, received;
    size_t may_send;     /* content the relay allowed and that is not sent */
    size_t uncredited;   /* content received and not yet credited */
    int said_end, got_end, got_reset, saw_close, broken;
    int any_bytes;       /* it does not expect the pattern */
    unsigned char in[4 + 65536];
    size_t in_length;
    unsigned char out[4 + 3000];
    size_t out_length, out_at;
};

static void host_queue(struct host_end *host, int type, size_t size)
{
    const unsigned char head[4] = { (unsigned char)type, 0,
                                    (unsigned char)(size >> 8),
                                    (unsigned char)size };
    memcpy(host->out, head, 4);
    host->out_length = 4 + size;
    host->out_at = 0;
}

static void host_credit(struct host_end *host, size_t credit)
{
    host_queue(host, 2, 4);
    for (int i = 0; i < 4; i++)
        host->out[4 + i] = (unsigned char)(credit >> (24 - 8 * i));
    host->uncredited -= credit;
}

static void host_send(struct host_end *host)
{
    if (host->out_at == host->out_length) {
        size_t part = random_below(3000) + 1;
        if (part > host->to_send - host->sent)
            part = host->to_send - host->sent;
        if (part > host->may_send)
            part = host->may_send;
        if (host->uncredited && random_below(2)) {
            host_credit(host, random_below(host->uncredited) + 1);
        } else if (part && !host->said_end) {
            host_queue(host, 1, part);
            for (size_t i = 0; i < part; i++)
                host->out[4 + i] = pattern(1, host->sent + i);
            host->sent += part;
            host->may_send -= part;
        } else if (host->sent == host->to_send && !host->said_end) {
            host_queue(host, 3, 0);
            host->said_end = 1;
        }
    }
    size_t left = host->out_length - host->out_at;
    ssize_t n = left ? write(host->fd, host->out + host->out_at,
                             random_below(left) + 1) : 0;
    if (n > 0)
        host->out_at += (size_t)n;
}

static void host_broken(struct host_end *host, const char *what)
{
    fprintf(stderr, "FAIL: the relay sent %s\n", what);
    failures++;
    host->broken = 1;
}

static void host_receive(struct host_end *host)
{
    ssize_t n = read(host->fd, host->in + host->in_length,
                     random_below(sizeof(host->in) - host->in_length) + 1);
    if (n == 0)
        host->saw_close = 1;
    if (n > 0)
        host->in_length += (size_t)n;
    while (host->in_length >= 4 && !host->broken) {
        const unsigned char *in = host->in;
        size_t size = (size_t)in[1] << 16 | (size_t)in[2] << 8 | in[3];
        size_t credit = 0;
        if (size > 65536) {
            host_broken(host, "an oversized frame");
            return;
        }
        if (host->in_length < 4 + size)
            return;
        switch (in[0]) {
        case 1:
            if (host->got_end || size == 0 ||
                host->uncredited + size > 262144)
                host_broken(host, "DATA beyond the window or END");
            for (size_t i = 0; i < size && !host->any_bytes; i++)
                if (in[4 + i] != pattern(0, host->received + i)) {
                    host_broken(host, "a changed byte");
                    break;
                }
            host->received += size;
            host->uncredited += size;
            break;
        case 2:
            for (size_t i = 0; i < size; i++)
                credit = credit << 8 | in[4 + i];
            if (size != 4 || credit == 0 || credit + host->may_send > 65536)
                host_broken(host, "a wrong CREDIT");
            host->may_send += credit;
            break;
        case 3:
            if (host->got_end || size)
                host_broken(host, "a wrong END");
            host->got_end = 1;
            break;
        case 4:
            host->got_reset = 1;
            break;
        default:
            host_broken(host, "an unknown frame");
        }
        host->in_length -= 4 + size;
        memmove(host->in, host->in + 4 + size, host->in_length);
    }
}

static void end_receive(struct end *end, const struct host_end *host)
{
    unsigned char bytes[2500];
    ssize_t n = read(end->fd, bytes, random_below(sizeof(bytes)) + 1);
    for (ssize_t i = 0; i < n; i++)
        if (bytes[i] != pattern(1, end->received + (size_t)i)) {
            fprintf(stderr, "FAIL: relay changed byte %zu\n",
                    end->received + (size_t)i);
            failures++;
            return;
        }
    if (n > 0)
        end->received += (size_t)n;
    if (n == 0) {
        /* An end of input may only follow every byte, and only the peer's own. */
        CHECK(host->said_end && end->received == host->to_send);
        end->saw_end = 1;
    }
}

struct joined {
    struct relay relay;
    struct end local;
    struct host_end host;
    int inner[2];
    enum relay_state state;
};

static void join(struct joined *j)
{
    int local[2], host[2];
    nonblocking_pair(local);
    nonblocking_pair(host);
    *j = (struct joined){ .local.fd = local[0], .host.fd = host[0],
                          .host.may_send = 65536,
                          .inner = { local[1], host[1] } };
    relay_init(&j->relay, local[1], host[1]);
}

static void part(struct joined *j)
{
    relay_free(&j->relay);
    for (int i = 0; i < 2; i++)
        if (j->inner[i] >= 0)
            close(j->inner[i]);
    if (j->local.fd >= 0)
        close(j->local.fd);
    if (j->host.fd >= 0)
        close(j->host.fd);
}

static void step(struct joined *j)
{
    static char scratch[RELAY_SCRATCH];
    if (j->state == RELAY_OPEN)
        j->state = relay_step(&j->relay, scratch);
}

/* Random schedules of a client, the host and the relay, one thread, no
 * waiting. */
static void test_random_relay(void)
{
    static struct joined j;
    int one_way = 0;
    for (int round = 0; round < 300; round++) {
        join(&j);
        j.local.to_send = random_below(3) ? random_below(600000) : 0;
        j.host.to_send = random_below(3) ? random_below(200000) : 0;
        long steps = 0;
        while (j.state == RELAY_OPEN && !j.host.broken && steps++ < 5000000) {
            switch (random_below(6)) {
            case 0: end_send(&j.local); break;
            case 1: end_receive(&j.local, &j.host); break;
            case 2: host_send(&j.host); break;
            case 3: host_receive(&j.host); break;
            default: step(&j); break;
            }
            one_way += j.local.saw_end != j.host.got_end;
            /* All was said both ways, and the relay says that it knows. */
            if (j.host.fd >= 0 && j.host.saw_close) {
                CHECK(j.host.got_end && j.host.said_end && !j.host.got_reset);
                close(j.host.fd);
                j.host.fd = -1;
            }
        }
        CHECK(j.state == RELAY_FINISHED);
        while (!j.local.saw_end && steps++ < 5000000)
            end_receive(&j.local, &j.host);
        CHECK(j.local.received == j.host.to_send);
        CHECK(j.host.received == j.local.to_send);
        part(&j);
    }
    CHECK(one_way > 1000);
}

/* Lets the relay and the host exchange until nothing moves any more. */
static void settle(struct joined *j)
{
    for (int i = 0; i < 400; i++) {
        step(j);
        if (j->host.fd >= 0 && !j->host.saw_close)
            host_receive(&j->host);
    }
}

static void host_says(struct joined *j, int type, const char *text)
{
    size_t size = strlen(text);
    host_queue(&j->host, type, size);
    memcpy(j->host.out + 4, text, size);
    CHECK(write(j->host.fd, j->host.out, 4 + size) == (ssize_t)(4 + size));
    j->host.out_at = j->host.out_length = 0;
}

static int local_gets(const struct joined *j, const char *text)
{
    char bytes[64];
    ssize_t n = read(j->local.fd, bytes, sizeof(bytes));
    return n == (ssize_t)strlen(text) && memcmp(bytes, text, (size_t)n) == 0;
}

/* A peer that takes nothing stops only its own direction. */
static void test_blocked_directions(void)
{
    static struct joined j;
    char bytes[4096];
    join(&j);
    CHECK(relay_events(&j.relay, RELAY_LOCAL) == POLLIN &&
          relay_events(&j.relay, RELAY_HOST) == POLLIN);

    /* Bytes that came with the answer line reach the other side first, also
     * when they end within a frame. */
    CHECK(relay_feed(&j.relay, "\1\0\0\6ear", 7) == 0);
    CHECK(write(j.host.fd, "ly \1\0\0\4late", 11) == 11);
    step(&j);
    CHECK(local_gets(&j, "early late"));
    j.host.may_send -= 10;

    /* The local side reads nothing: the host may send its window, is read all
     * the same, and gets no credit. The other direction, END too, goes on. */
    j.host.to_send = 1000000;
    for (int i = 0; i < 100000 && j.host.may_send; i++) {
        host_send(&j.host);
        step(&j);
    }
    for (int i = 0; i < 100000 && j.host.out_at < j.host.out_length; i++) {
        host_send(&j.host);
        step(&j);
    }
    settle(&j);
    CHECK(j.state == RELAY_OPEN && j.host.may_send < 16384);
    CHECK(relay_events(&j.relay, RELAY_HOST) == POLLIN &&
          relay_events(&j.relay, RELAY_LOCAL) == (POLLIN | POLLOUT));
    CHECK(j.relay.input_length > 0 && j.relay.input_length <= 65536);
    j.local.to_send = 5000;
    for (int i = 0; i < 100000 && !j.local.finished; i++) {
        end_send(&j.local);
        settle(&j);
    }
    settle(&j);
    CHECK(j.host.received == 5000 && j.host.got_end && !j.host.saw_close);
    CHECK(relay_events(&j.relay, RELAY_LOCAL) == POLLOUT);
    /* It reads again: the kept bytes arrive, then credit for them. */
    j.host.to_send = j.host.sent;
    for (int i = 0; i < 100000 && j.local.received < j.host.sent; i++) {
        end_receive(&j.local, &j.host);
        step(&j);
    }
    settle(&j);
    CHECK(j.local.received == j.host.sent && j.host.may_send > 49152);
    CHECK(relay_events(&j.relay, RELAY_LOCAL) == 0); /* no memory kept */
    CHECK(!j.relay.input && !j.relay.output);
    part(&j);

    /* The host gives no credit: one window is read and no more, and what the
     * host sends still arrives, END included. */
    join(&j);
    memset(bytes, 0, sizeof(bytes));
    size_t taken = 0;
    ssize_t n;
    for (int idle = 0; idle < 50;) {
        n = write(j.local.fd, bytes, sizeof(bytes));
        taken += n > 0 ? (size_t)n : 0;
        idle = n > 0 ? 0 : idle + 1;
        step(&j);
        char drain[70000];
        while (read(j.host.fd, drain, sizeof(drain)) > 0)
            ;
    }
    CHECK(j.relay.writer.in_flight == 262144);
    CHECK(taken < 262144 + 65536);
    CHECK(relay_events(&j.relay, RELAY_LOCAL) == 0 &&
          relay_events(&j.relay, RELAY_HOST) == POLLIN);
    host_says(&j, 1, "still here");
    host_says(&j, 3, "");
    step(&j);
    CHECK(local_gets(&j, "still here") && read(j.local.fd, bytes, 1) == 0);
    part(&j);
}

/* What each side sees when the other one ends without an orderly end. */
static void test_relay_aborts(void)
{
    static struct joined j;
    char bytes[64];

    /* The host is gone before its END, or sends RESET, or no frame. */
    for (int i = 0; i < 3; i++) {
        join(&j);
        host_says(&j, 1, "part");
        if (i > 0)
            host_says(&j, i == 1 ? 4 : 9, "");
        close(j.host.fd);
        j.host.fd = -1;
        step(&j);
        CHECK(j.state == RELAY_FAILED);
        part(&j);
    }

    /* It closes after END, taking no more: all it said still arrives. */
    join(&j);
    j.host.to_send = 30000;
    for (int i = 0; i < 100000 && (!j.host.said_end ||
                                   j.host.out_at < j.host.out_length); i++) {
        host_send(&j.host);
        step(&j);
    }
    close(j.host.fd);
    j.host.fd = -1;
    CHECK(write(j.local.fd, "for nobody", 10) == 10);
    for (int i = 0; i < 100000 && !j.local.saw_end; i++) {
        step(&j);
        if (j.state != RELAY_OPEN)
            shutdown(j.inner[0], SHUT_RDWR);
        end_receive(&j.local, &j.host);
    }
    CHECK(j.local.saw_end && j.state == RELAY_FAILED);
    part(&j);

    /* The local side answers, ends and is gone, while the host still sends: a
     * whole answer, END, and then the news that nothing more is taken. */
    join(&j);
    j.host.any_bytes = 1;
    CHECK(write(j.local.fd, "too large", 9) == 9);
    close(j.local.fd);
    j.local.fd = -1;
    host_says(&j, 1, "more");
    settle(&j);
    CHECK(j.host.received == 9 && j.host.got_end && !j.host.got_reset);
    CHECK(j.host.saw_close && j.state == RELAY_OPEN);
    host_says(&j, 1, "and more");
    step(&j);
    CHECK(j.state == RELAY_OPEN);
    close(j.host.fd);
    j.host.fd = -1;
    step(&j);
    CHECK(j.state == RELAY_FINISHED);
    part(&j);

    /* The service's process ended; a client that keeps its side open does not
     * hold up the relay. */
    join(&j);
    j.host.any_bytes = 1;
    CHECK(write(j.local.fd, "last words", 10) == 10);
    shutdown(j.local.fd, SHUT_WR);
    settle(&j);
    CHECK(j.host.got_end && !j.host.saw_close);
    relay_local_gone(&j.relay);
    settle(&j);
    CHECK(j.host.saw_close && j.host.received == 10);
    CHECK(read(j.local.fd, bytes, 1) < 0); /* it was not told an end */
    part(&j);
}

/* The local side ended first, and the host closes as soon as it has said all.
 * It takes no CREDIT any more, but a write that fails then says nothing about
 * the connection: whether the host ended in order does. */
static void test_host_leaves_first(void)
{
    static struct joined j;
    for (int in_order = 0; in_order < 2; in_order++) {
        join(&j);
        shutdown(j.local.fd, SHUT_WR);
        settle(&j);
        CHECK(j.host.got_end && !j.host.saw_close);
        /* From here on a pipe, which the relay can read but not write: every
         * CREDIT fails before the relay can see the end. */
        int one_way[2];
        if (pipe(one_way) != 0)
            abort();
        close(j.host.fd);
        close(j.inner[1]);
        j.relay.host = j.inner[1] = one_way[0];
        j.host.fd = one_way[1];
        fcntl(one_way[0], F_SETFL, O_NONBLOCK);
        fcntl(one_way[1], F_SETFL, O_NONBLOCK);
        j.host.to_send = 1000000; /* it stops at the window */
        for (int i = 0; i < 1000000 && j.local.received < 65536; i++) {
            host_send(&j.host);
            step(&j);
            end_receive(&j.local, &j.host);
        }
        CHECK(j.local.received == 65536);
        CHECK(j.state == RELAY_OPEN && j.relay.host_deaf);
        j.host.to_send = j.host.sent;
        j.host.said_end = in_order;
        if (in_order)
            host_says(&j, 3, "");
        close(j.host.fd);
        j.host.fd = -1;
        step(&j);
        CHECK(j.state == (in_order ? RELAY_FINISHED : RELAY_FAILED));
        if (in_order)
            end_receive(&j.local, &j.host);
        CHECK(j.local.saw_end == in_order);
        part(&j);
    }
}

/* Two connected TCP sockets on 127.0.0.1, nonblocking. */
static void tcp_pair(int pair[2])
{
    struct sockaddr_in address = { .sin_family = AF_INET,
                                   .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t size = sizeof(address);
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    pair[0] = socket(AF_INET, SOCK_STREAM, 0);
    if (listener < 0 || pair[0] < 0 ||
        bind(listener, (struct sockaddr *)&address, size) != 0 ||
        listen(listener, 1) != 0 ||
        getsockname(listener, (struct sockaddr *)&address, &size) != 0 ||
        connect(pair[0], (struct sockaddr *)&address, size) != 0 ||
        (pair[1] = accept(listener, NULL, NULL)) < 0) {
        perror("a TCP connection on 127.0.0.1");
        exit(1);
    }
    close(listener);
    for (int i = 0; i < 2; i++)
        fcntl(pair[i], F_SETFL, O_NONBLOCK);
}

/* A service that resets its connection: reading tells it, or a write takes the
 * error and reading then ends as if in order. The host must hear RESET. */
static void test_local_reset(void)
{
    const struct linger now = { 1, 0 };
    for (int by_write = 0; by_write < 2; by_write++) {
        static struct joined j;
        int tcp[2];
        join(&j);
        tcp_pair(tcp);
        close(j.local.fd);
        close(j.inner[0]);
        j.local.fd = tcp[0];
        j.inner[0] = j.relay.local = tcp[1];
        setsockopt(tcp[0], SOL_SOCKET, SO_LINGER, &now, sizeof(now));
        close(tcp[0]);
        j.local.fd = -1;
        struct pollfd wait = { tcp[1], POLLIN, 0 };
        CHECK(poll(&wait, 1, 5000) == 1); /* the reset is here */
        if (by_write)
            host_says(&j, 1, "x");
        settle(&j);
        CHECK(j.host.got_reset && !j.host.got_end && j.host.saw_close);
        part(&j);
    }
}

/* ---- users ---- */

static const char passwd_file[] =
    "root:x:0:0:root:/root:/bin/sh\n"
    "# comment\n"
    "broken:x:notanumber:1::/x:\n"
    "short:x:5\n"
    "node:x:1000:1000:Linux User,,,:/home/node:/bin/sh\n"
    "1001:x:2000:2000::/home/odd:/bin/sh\n"
    "twin:x:1000:7::/home/twin:/bin/sh\n"
    "last:x:42:43::/home/last:/bin/sh";
static const char group_file[] =
    "root:x:0:root\nnode:x:1000:\nwheel:x:10:root,node\nvideo:x:27:node\n"
    "almost:x:28:nodes,anode\nlast:x:43:last";

static int resolve(const char *spec, struct service_user *user)
{
    const char *reason = NULL;
    int result = user_resolve(spec, passwd_file, strlen(passwd_file), group_file,
                              strlen(group_file), user, &reason);
    CHECK((result == 0) == (reason == NULL));
    return result;
}

static void test_users(void)
{
    struct service_user u;
    CHECK(resolve("", &u) == 0 && u.uid == 0 && u.gid == 0 &&
          strcmp(u.home, "/root") == 0);
    CHECK(u.group_count == 2 && u.groups[0] == 0 && u.groups[1] == 10);
    CHECK(resolve("node", &u) == 0 && u.uid == 1000 && u.gid == 1000 &&
          strcmp(u.home, "/home/node") == 0 && u.group_count == 2 &&
          u.groups[0] == 10 && u.groups[1] == 27);
    /* The first entry with the number wins; a name goes before a number. */
    CHECK(resolve("1000", &u) == 0 && u.gid == 1000 && u.group_count == 2);
    CHECK(resolve("1001", &u) == 0 && u.uid == 2000);
    CHECK(resolve("1000:1000", &u) == 0 && u.uid == 1000 && u.gid == 1000 &&
          u.group_count == 0);
    CHECK(resolve("node:video", &u) == 0 && u.gid == 27 && u.group_count == 0);
    CHECK(resolve("node:555", &u) == 0 && u.gid == 555);
    CHECK(resolve("node:", &u) == 0 && u.gid == 1000);
    CHECK(resolve(":10", &u) == 0 && u.uid == 0 && u.gid == 10);
    CHECK(resolve("777", &u) == 0 && u.uid == 777 && u.gid == 0 &&
          u.group_count == 0 && strcmp(u.home, "/") == 0);
    CHECK(resolve("last", &u) == 0 && u.uid == 42 && u.group_count == 1 &&
          u.groups[0] == 43);
    CHECK(resolve("2147483647", &u) == 0 && u.uid == 2147483647);
    static const char *const refused[] = {
        "nobody", "node:none", "2147483648", "-1", "broken", "short", "1:-1",
        "99999999999999999999999",
    };
    for (size_t i = 0; i < sizeof(refused) / sizeof(refused[0]); i++)
        CHECK(resolve(refused[i], &u) == -1);
    const char *reason;
    CHECK(user_resolve("", "", 0, "", 0, &u, &reason) == 0 && u.uid == 0 &&
          u.gid == 0 && strcmp(u.home, "/") == 0);

    char many[8192];
    for (int count = INIT_GROUPS_MAX; count <= INIT_GROUPS_MAX + 1; count++) {
        size_t used = 0;
        for (int i = 0; i < count; i++)
            used += (size_t)snprintf(many + used, sizeof(many) - used,
                                     "g%d:x:%d:node\n", i, 100 + i);
        CHECK((user_resolve("node", passwd_file, strlen(passwd_file), many, used,
                            &u, &reason) == 0) == (count == INIT_GROUPS_MAX));
    }
    for (int round = 0; round < 20000; round++) {
        size_t length = random_below(120);
        char *noise = malloc(length + 1);
        for (size_t i = 0; i < length; i++)
            noise[i] = "node:x10,\n#\0-"[random_below(13)];
        (void)user_resolve("node:10", noise, length, noise, length, &u, &reason);
        (void)user_resolve("1", noise, length, noise, length, &u, &reason);
        free(noise);
    }
}

/* ---- text files ---- */

static void test_netfiles(void)
{
    char text[INIT_HOSTS_CAP];
    const struct host_address targets[] = { { "db", { 169, 254, 77, 2 } },
                                            { "cache", { 169, 254, 77, 3 } } };
    CHECK(hosts_render(text, sizeof(text), "web", targets, 2) ==
          (int)strlen(text));
    CHECK(strcmp(text, "127.0.0.1 localhost\n"
                       "::1 localhost ip6-localhost ip6-loopback\n"
                       "127.0.0.1 web\n169.254.77.2 db\n169.254.77.3 cache\n") ==
          0);
    CHECK(hosts_render(text, 60, "web", targets, 2) == -1);
    char name[INIT_NAME_CAP];
    memset(name, 'n', sizeof(name) - 1);
    name[sizeof(name) - 1] = '\0';
    struct host_address full[INIT_TARGETS_MAX];
    for (size_t i = 0; i < INIT_TARGETS_MAX; i++)
        full[i] = (struct host_address){ name, { 255, 255, 255, 255 } };
    CHECK(hosts_render(text, sizeof(text), name, full, INIT_TARGETS_MAX) > 0);

    const uint8_t servers[3][4] = { { 192, 168, 64, 1 }, { 1, 1, 1, 1 },
                                    { 255, 255, 255, 255 } };
    char resolver[INIT_RESOLV_CAP];
    CHECK(resolv_render(resolver, sizeof(resolver), servers, 3) > 0 &&
          strcmp(resolver, "nameserver 192.168.64.1\nnameserver 1.1.1.1\n"
                           "nameserver 255.255.255.255\n") == 0);
    CHECK(resolv_render(resolver, sizeof(resolver), servers, 0) == 0 &&
          resolver[0] == '\0');
}

static void scan(struct port_set *set, const char *text)
{
    FILE *table = tmpfile();
    if (!table)
        abort();
    fputs(text, table);
    rewind(table);
    port_set_scan(set, table);
    fclose(table);
}

static void test_ports(void)
{
    struct port_set set = { 0 };
    scan(&set,
         "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when\n"
         "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000\n"
         "   1: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000\n"
         "   2: 0100007F:0BB8 0100007F:1F90 01 00000000:00000000 00:00000000\n");
    scan(&set,
         "  sl  local_address                         remote_address\n"
         "   0: 00000000000000000000000000000000:0BB9 "
         "00000000000000000000000000000000:0000 0A 00000000:00000000\n"
         "   1: 00000000000000000000000000000000:1F90 "
         "00000000000000000000000000000000:0000 0A 00000000:00000000\n");
    CHECK(set.count == 3 && set.ports[0] == 80 && set.ports[1] == 3001 &&
          set.ports[2] == 8080);

    /* More than fits: the lowest ports, in order, whatever their order was. */
    char text[8192];
    size_t used = 0;
    for (int i = 0; i < 60; i++)
        used += (size_t)snprintf(text + used, sizeof(text) - used,
                                 " %d: 00000000:%04X 00000000:0000 0A\n", i,
                                 1000 + (i * 37) % 60);
    memset(&set, 0, sizeof(set));
    scan(&set, text);
    CHECK(set.count == INIT_PORTS_MAX);
    for (size_t i = 0; i < set.count; i++)
        CHECK(set.ports[i] == 1000 + i);
    memset(&set, 0, sizeof(set));
    scan(&set, "garbage\n 0: x:y z\n\n 1: 00000000:FFFFF 0:0 0A\n");
    CHECK(set.count == 0);
}

/* ---- rights and exit ---- */

static int listed(const char *const *list, const char *path)
{
    for (; *list; list++)
        if (strcmp(*list, path) == 0)
            return 1;
    return 0;
}

static void test_policy(void)
{
    /* Docker's documented default set, by number, without NET_RAW (13). */
    CHECK(policy_capabilities() == UINT64_C(0xa80405fb));
    static const int never[] = { 12 /* NET_ADMIN */, 13 /* NET_RAW */,
                                 16 /* SYS_MODULE */, 17 /* SYS_RAWIO */,
                                 19 /* SYS_PTRACE */, 21 /* SYS_ADMIN */,
                                 22 /* SYS_BOOT */, 25 /* SYS_TIME */,
                                 39 /* BPF */ };
    for (size_t i = 0; i < sizeof(never) / sizeof(never[0]); i++)
        CHECK(!(policy_capabilities() >> never[i] & 1));
    CHECK(listed(policy_read_only_paths, "/proc/sys") &&
          listed(policy_read_only_paths, "/proc/sysrq-trigger") &&
          listed(policy_masked_paths, "/proc/kcore"));
    CHECK(listed(policy_devices, "null") && !listed(policy_devices, "kmsg") &&
          !listed(policy_devices, "console"));
}

static void test_outcome(void)
{
    /* Wait statuses as the kernel encodes them: code << 8, or the signal. */
    struct { int status; unsigned long long kills; int by_init;
             struct init_outcome want; } cases[] = {
        { 0, 0, 0, { 0, 0, 0 } },
        { 3 << 8, 0, 0, { 3, 0, 0 } },
        { 15, 0, 0, { 0, 15, 0 } },
        { 11 | 0x80, 0, 0, { 0, 11, 0 } },
        { 9, 0, 0, { 0, 9, 0 } },
        { 9, 1, 0, { 0, 9, 1 } },
        { 9, 0, 1, { 0, 9, 0 } },
        { 9, 1, 1, { 0, 9, 0 } },
        { 1 << 8, 2, 0, { 1, 0, 1 } },
        { 0, 2, 0, { 0, 0, 0 } },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        struct init_outcome got = outcome_from(cases[i].status, cases[i].kills,
                                               cases[i].by_init);
        CHECK(got.code == cases[i].want.code &&
              got.signal == cases[i].want.signal && got.oom == cases[i].want.oom);
    }
    CHECK(outcome_oom_kills("low 0\nhigh 0\nmax 5\noom 1\noom_kill 3\n"
                            "oom_group_kill 0\n") == 3);
    CHECK(outcome_oom_kills("oom_group_kill 4\n") == 0);
    CHECK(outcome_oom_kills("") == 0 && outcome_oom_kills(NULL) == 0);
}

/* ---- DHCP ---- */

static const uint8_t mac[6] = { 0x5a, 0x94, 0xef, 1, 2, 3 };
static const uint8_t server_address[4] = { 192, 168, 64, 1 };

struct reply {
    uint8_t bytes[400];
    size_t length;
};

static void reply_option(struct reply *reply, uint8_t option, const void *value,
                         uint8_t length)
{
    reply->bytes[reply->length++] = option;
    reply->bytes[reply->length++] = length;
    memcpy(reply->bytes + reply->length, value, length);
    reply->length += length;
}

/* A server's answer to REQUEST, laid out by RFC 2131 figure 1. */
static struct reply answer(const uint8_t *request, uint8_t type, uint8_t host,
                           uint32_t seconds)
{
    struct reply reply = { .length = 240 };
    const uint8_t mask[4] = { 255, 255, 255, 0 };
    const uint8_t time[4] = { (uint8_t)(seconds >> 24), (uint8_t)(seconds >> 16),
                              (uint8_t)(seconds >> 8), (uint8_t)seconds };
    memcpy(reply.bytes, request, 240);
    reply.bytes[0] = 2;
    memcpy(reply.bytes + 16, server_address, 3);
    reply.bytes[19] = host;
    reply_option(&reply, 53, &type, 1);
    reply_option(&reply, 54, server_address, 4);
    reply_option(&reply, 51, time, 4);
    reply_option(&reply, 1, mask, 4);
    reply.bytes[reply.length++] = 0; /* padding is allowed anywhere */
    reply_option(&reply, 3, server_address, 4);
    reply_option(&reply, 6, server_address, 4);
    reply.bytes[reply.length++] = 255;
    return reply;
}

/* The value of OPTION in a client packet, or NULL. */
static const uint8_t *sent_option(const uint8_t *packet, uint8_t option)
{
    for (size_t i = 240; i < DHCP_PACKET_BYTES && packet[i] != 255;
         i += 2 + (size_t)packet[i + 1])
        if (packet[i] == option)
            return packet + i + 2;
    return NULL;
}

/* Brings DHCP to a lease of SECONDS at NOW. */
static void bind_client(struct dhcp *dhcp, int64_t now, uint32_t seconds)
{
    struct dhcp_output out;
    dhcp_start(dhcp, mac, 77, now, &out);
    CHECK(out.send && !out.bound && out.server[0] == 255);
    CHECK(out.packet[0] == 1 && memcmp(out.packet + 28, mac, 6) == 0 &&
          memcmp(out.packet + 236, "\x63\x82\x53\x63", 4) == 0 &&
          out.packet[10] == 0x80 && *sent_option(out.packet, 53) == 1);
    struct reply reply = answer(out.packet, 2, 9, seconds);
    dhcp_receive(dhcp, reply.bytes, reply.length, now, &out);
    CHECK(out.send && !out.bound && *sent_option(out.packet, 53) == 3);
    CHECK(memcmp(sent_option(out.packet, 50), "\xc0\xa8\x40\x09", 4) == 0 &&
          memcmp(sent_option(out.packet, 54), server_address, 4) == 0);
    reply = answer(out.packet, 5, 9, seconds);
    dhcp_receive(dhcp, reply.bytes, reply.length, now, &out);
    CHECK(out.bound && !out.lost && !out.send && dhcp->state == DHCP_BOUND);
    CHECK(memcmp(dhcp->lease.address, "\xc0\xa8\x40\x09", 4) == 0 &&
          dhcp->lease.prefix == 24 && dhcp->lease.has_gateway &&
          dhcp->lease.dns_count == 1);
}

static void test_dhcp_lease(void)
{
    struct dhcp dhcp;
    struct dhcp_output out;
    struct reply reply;
    const int64_t start = 5000, day = 86400000;

    /* Renewed at half time by unicast, with the address in ciaddr. */
    bind_client(&dhcp, start, 86400);
    CHECK(dhcp.deadline == start + day / 2);
    dhcp_expire(&dhcp, start + day / 2 - 1, &out);
    CHECK(!out.send);
    dhcp_expire(&dhcp, start + day / 2, &out);
    CHECK(out.send && memcmp(out.server, server_address, 4) == 0 &&
          memcmp(out.packet + 12, "\xc0\xa8\x40\x09", 4) == 0 &&
          !sent_option(out.packet, 50) && !sent_option(out.packet, 54));
    reply = answer(out.packet, 5, 9, 86400);
    dhcp_receive(&dhcp, reply.bytes, reply.length, start + day / 2 + 5, &out);
    CHECK(out.bound && !out.lost &&
          dhcp.deadline == start + day / 2 + 5 + day / 2);

    /* Unanswered: broadcast from 7/8, and the address is given up at the end. */
    bind_client(&dhcp, start, 86400);
    int64_t now = start;
    int broadcasts = 0, unicasts = 0;
    do {
        CHECK(dhcp.deadline > now);
        now = dhcp.deadline;
        dhcp_expire(&dhcp, now, &out);
        CHECK(out.lost || (out.send && (out.server[0] == 255) ==
                                           (now >= start + day / 8 * 7)));
        broadcasts += !out.lost && out.server[0] == 255;
        unicasts += out.server[0] != 255;
    } while (!out.lost && now < start + 2 * day);
    CHECK(now == start + day && broadcasts > 0 && unicasts > 0);
    CHECK(out.send && dhcp.state == DHCP_SELECTING);

    /* A refusal ends the lease at once, but only a whole one. */
    bind_client(&dhcp, start, 86400);
    dhcp_expire(&dhcp, start + day / 2, &out);
    reply = answer(out.packet, 6, 0, 0);
    const struct dhcp before = dhcp;
    for (size_t length = 0; length < reply.length; length++) {
        dhcp_receive(&dhcp, reply.bytes, length, start + day / 2, &out);
        CHECK(!out.lost && !out.send && !out.bound &&
              dhcp.state == before.state && dhcp.deadline == before.deadline);
    }
    struct reply nameless = reply;
    memset(nameless.bytes + 240 + 3, 0, 6); /* padding for the server */
    dhcp_receive(&dhcp, nameless.bytes, nameless.length, start + day / 2, &out);
    CHECK(!out.lost && dhcp.state == before.state);
    dhcp_receive(&dhcp, reply.bytes, reply.length, start + day / 2, &out);
    CHECK(out.lost && out.send && dhcp.state == DHCP_SELECTING);

    /* Another address on renewal replaces the old one. */
    bind_client(&dhcp, start, 86400);
    dhcp_expire(&dhcp, start + day / 2, &out);
    reply = answer(out.packet, 5, 10, 86400);
    dhcp_receive(&dhcp, reply.bytes, reply.length, start + day / 2, &out);
    CHECK(out.lost && out.bound && dhcp.lease.address[3] == 10);

    /* Forever means no timer, and a sleeping Mac shortens a normal lease. */
    bind_client(&dhcp, start, UINT32_MAX);
    CHECK(dhcp.deadline == INT64_MAX);
    dhcp_skip(&dhcp, day);
    CHECK(dhcp.deadline == INT64_MAX);
    bind_client(&dhcp, start, 86400);
    dhcp_skip(&dhcp, day * 2);
    dhcp_expire(&dhcp, start + 1, &out);
    CHECK(out.lost && out.send);
    bind_client(&dhcp, start, 86400);
    dhcp_skip(&dhcp, -day);
    CHECK(dhcp.deadline == start + day / 2);
    dhcp_skip(&dhcp, INT64_MAX);
    dhcp_expire(&dhcp, start + 1, &out);
    CHECK(out.lost);
}

static void test_dhcp_refusals(void)
{
    struct dhcp dhcp;
    struct dhcp_output out;
    dhcp_start(&dhcp, mac, 77, 0, &out);
    const struct reply good = answer(out.packet, 2, 9, 3600);
    struct { size_t at; uint8_t value; } changes[] = {
        { 0, 1 }, { 1, 2 }, { 2, 8 }, { 4, 9 }, { 7, 9 }, { 28, 0 }, { 33, 9 },
        { 236, 0 }, { 16, 0 }, { 16, 127 }, { 16, 224 },
        { 242, 5 } /* an ACK nobody asked for */, { 242, 6 }, { 242, 0 },
        { 241, 200 } /* the option runs past the end */,
    };
    for (size_t i = 0; i < sizeof(changes) / sizeof(changes[0]); i++) {
        struct reply bad = good;
        bad.bytes[changes[i].at] = changes[i].value;
        dhcp_receive(&dhcp, bad.bytes, bad.length, 0, &out);
        CHECK(!out.send && !out.bound && !out.lost &&
              dhcp.state == DHCP_SELECTING);
    }
    /* Cut anywhere, it is no offer. */
    for (size_t length = 0; length < good.length; length++) {
        uint8_t *exact = malloc(length ? length : 1);
        memcpy(exact, good.bytes, length);
        dhcp_receive(&dhcp, exact, length, 0, &out);
        CHECK(dhcp.state == DHCP_SELECTING);
        free(exact);
    }
    struct reply mask = good;
    mask.bytes[240 + 3 + 6 + 6 + 3] = 0; /* 255.0.255.0 is no prefix */
    dhcp_receive(&dhcp, mask.bytes, mask.length, 0, &out);
    CHECK(dhcp.state == DHCP_SELECTING);
    dhcp_receive(&dhcp, good.bytes, good.length, 0, &out);
    CHECK(dhcp.state == DHCP_REQUESTING);
}

/* A network that loses, repeats, delays and damages packets. */
static void test_random_dhcp(void)
{
    int bound = 0;
    for (int round = 0; round < 400; round++) {
        struct dhcp dhcp;
        struct dhcp_output out;
        int64_t now = 0, lease_end = 0;
        int configured = 0;
        uint8_t request[DHCP_PACKET_BYTES] = { 0 };
        dhcp_start(&dhcp, mac, (uint32_t)random_next(), now, &out);
        for (int step = 0; step < 400; step++) {
            if (out.send)
                memcpy(request, out.packet, sizeof(request));
            if (out.lost) {
                CHECK(configured);
                configured = 0;
            }
            if (out.bound) {
                CHECK(memcmp(dhcp.lease.address, server_address, 3) == 0);
                configured = 1;
                bound++;
                lease_end = now + (int64_t)dhcp.lease.seconds * 1000;
            }
            /* Never without a next step, and never using an ended lease. */
            CHECK(dhcp.deadline > now);
            CHECK(configured == (dhcp.state >= DHCP_BOUND));
            CHECK(!configured || dhcp.deadline <= lease_end);
            if (random_below(3)) {
                now = dhcp.deadline;
                dhcp_expire(&dhcp, now, &out);
                continue;
            }
            const uint8_t *type = sent_option(request, 53);
            uint8_t kind = type && *type == 1 ? 2 : 5;
            if (random_below(12) == 0)
                kind = (uint8_t)random_below(9);
            struct reply reply = answer(request, kind,
                                        (uint8_t)(2 + random_below(3)),
                                        (uint32_t)(60 + random_below(7200)));
            if (random_below(4) == 0)
                reply.bytes[random_below(reply.length)] = (uint8_t)random_next();
            size_t length = random_below(6) ? reply.length
                                            : random_below(reply.length);
            uint8_t *exact = malloc(length ? length : 1);
            memcpy(exact, reply.bytes, length);
            dhcp_receive(&dhcp, exact, length, now, &out);
            if (out.bound && memcmp(dhcp.lease.address, server_address, 3)) {
                /* The damage hit the address itself; nothing can detect that. */
                free(exact);
                break;
            }
            free(exact);
        }
    }
    CHECK(bound > 400);
}

int main(int argc, char **argv)
{
    random_state = argc > 1 ? strtoull(argv[1], NULL, 0)
                            : (uint64_t)time(NULL) ^ (uint64_t)getpid() << 32;
    printf("test_init: seed 0x%llx\n", (unsigned long long)random_state);
    fflush(stdout);
    signal(SIGPIPE, SIG_IGN);
    test_config();
    test_config_refusals();
    test_other_messages();
    test_limits();
    test_random_messages();
    test_answers();
    test_writers();
    test_lines();
    test_random_lines();
    test_control();
    test_random_control();
    test_golden_frames();
    test_malformed_frames();
    test_frame_window();
    test_random_frames();
    test_random_relay();
    test_blocked_directions();
    test_relay_aborts();
    test_host_leaves_first();
    test_local_reset();
    test_users();
    test_netfiles();
    test_ports();
    test_policy();
    test_outcome();
    test_dhcp_lease();
    test_dhcp_refusals();
    test_random_dhcp();
    if (failures) {
        fprintf(stderr, "FAIL: %d hamn-init checks failed\n", failures);
        return 1;
    }
    printf("PASS: hamn-init messages, frames, relay, DHCP, users and policy\n");
    return 0;
}
