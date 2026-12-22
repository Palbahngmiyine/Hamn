/*
 * Contract tests for the portable part of hamn-init (guest/init). Expected
 * values come from design 7.2.1, RFC 2131, Docker's documented USER rules and
 * the kernel's documented text formats, not from running this code.
 *
 *   test_init [SEED]   repeats the random parts of an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "init/dhcp.h"
#include "init/lines.h"
#include "init/message.h"
#include "init/netfiles.h"
#include "init/outcome.h"
#include "init/policy.h"
#include "init/relay.h"
#include "init/user.h"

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

static void end_send(struct end *end, int side)
{
    unsigned char bytes[3000];
    size_t part = random_below(sizeof(bytes)) + 1;
    if (part > end->to_send - end->sent)
        part = end->to_send - end->sent;
    for (size_t i = 0; i < part; i++)
        bytes[i] = pattern(side, end->sent + i);
    ssize_t n = part ? write(end->fd, bytes, part) : 0;
    if (n > 0)
        end->sent += (size_t)n;
    if (end->sent == end->to_send && !end->finished) {
        end->finished = 1;
        shutdown(end->fd, SHUT_WR);
    }
}

static void end_receive(struct end *end, const struct end *peer, int side)
{
    unsigned char bytes[2500];
    ssize_t n = read(end->fd, bytes, random_below(sizeof(bytes)) + 1);
    for (ssize_t i = 0; i < n; i++)
        if (bytes[i] != pattern(!side, end->received + (size_t)i)) {
            fprintf(stderr, "FAIL: relay changed byte %zu\n",
                    end->received + (size_t)i);
            failures++;
            return;
        }
    if (n > 0)
        end->received += (size_t)n;
    if (n == 0) {
        /* An end of input may only follow every byte, and only the peer's own. */
        CHECK(peer->finished && end->received == peer->to_send);
        end->saw_end = 1;
    }
}

/* Random schedules of two clients and the relay, one thread, no waiting. */
static void test_random_relay(void)
{
    static char scratch[RELAY_CHUNK];
    int one_way = 0;
    for (int round = 0; round < 300; round++) {
        int left[2], right[2];
        nonblocking_pair(left);
        nonblocking_pair(right);
        struct end ends[2] = {
            { .fd = left[0], .to_send = random_below(3) ? random_below(90000) : 0 },
            { .fd = right[0], .to_send = random_below(3) ? random_below(90000) : 0 },
        };
        struct relay relay;
        relay_init(&relay, left[1], right[1]);
        enum relay_state state = RELAY_OPEN;
        long steps = 0;
        while ((!ends[0].saw_end || !ends[1].saw_end) && steps++ < 2000000) {
            int side = (int)random_below(2);
            switch (random_below(3)) {
            case 0: end_send(&ends[side], side); break;
            case 1: end_receive(&ends[side], &ends[!side], side); break;
            default:
                if (state == RELAY_OPEN)
                    state = relay_step(&relay, scratch, NULL);
                break;
            }
            /* One side ended while the other still sends: the case a relay
             * that closes both ways at once would break. */
            one_way += ends[!side].saw_end && !ends[side].saw_end;
        }
        CHECK(ends[0].saw_end && ends[1].saw_end);
        CHECK(ends[0].received == ends[1].to_send &&
              ends[1].received == ends[0].to_send);
        while (state == RELAY_OPEN && steps++ < 2000100)
            state = relay_step(&relay, scratch, NULL);
        CHECK(state == RELAY_FINISHED);
        relay_free(&relay);
        for (int i = 0; i < 2; i++) {
            close(left[i]);
            close(right[i]);
        }
    }
    CHECK(one_way > 1000);
}

static void test_relay_events(void)
{
    static char scratch[RELAY_CHUNK];
    char bytes[RELAY_CHUNK] = "x";
    int left[2], right[2], progress = 0;
    struct relay relay;
    nonblocking_pair(left);
    nonblocking_pair(right);
    relay_init(&relay, left[1], right[1]);
    CHECK(relay_events(&relay, 0) == POLLIN && relay_events(&relay, 1) == POLLIN);
    CHECK(relay_step(&relay, scratch, &progress) == RELAY_OPEN && !progress);

    /* Bytes that came with the answer line reach the other side first. */
    CHECK(relay_preload(&relay, 1, "early ", 6) == 0);
    CHECK(relay_events(&relay, 0) == (POLLIN | POLLOUT) &&
          relay_events(&relay, 1) == 0);
    CHECK(write(right[0], "late", 4) == 4);
    CHECK(relay_step(&relay, scratch, &progress) == RELAY_OPEN && progress);
    CHECK(read(left[0], bytes, sizeof(bytes)) == 10 &&
          memcmp(bytes, "early late", 10) == 0);

    /* A receiver that does not read stops the sender, not the other way. */
    while (write(left[0], bytes, sizeof(bytes)) > 0)
        CHECK(relay_step(&relay, scratch, NULL) == RELAY_OPEN);
    CHECK(relay_events(&relay, 0) == 0 &&
          relay_events(&relay, 1) == (POLLIN | POLLOUT));
    CHECK(write(right[0], "back", 4) == 4 &&
          relay_step(&relay, scratch, NULL) == RELAY_OPEN &&
          read(left[0], bytes, sizeof(bytes)) == 4);

    /* A receiver that goes away fails the relay instead of losing bytes. */
    close(right[0]);
    CHECK(relay_step(&relay, scratch, NULL) == RELAY_FAILED);
    relay_free(&relay);
    close(left[0]);
    close(left[1]);
    close(right[1]);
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

    /* A refusal ends the lease at once. */
    bind_client(&dhcp, start, 86400);
    dhcp_expire(&dhcp, start + day / 2, &out);
    reply = answer(out.packet, 6, 0, 0);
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
    /* Cut anywhere before the last needed option, it is no offer. */
    for (size_t length = 0; length < 240 + 3 + 6 + 6 + 6; length++) {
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
    test_random_relay();
    test_relay_events();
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
    printf("PASS: hamn-init messages, relay, DHCP, users and policy\n");
    return 0;
}
