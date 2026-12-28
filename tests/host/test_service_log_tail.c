/*
 * The end of what a service printed (host/service/log_tail.h). Every answer is
 * compared with one worked out here from the whole text, character by
 * character. And what hides secrets before that text is written.
 *
 *   test_service_log_tail [SEED]    SEED (decimal) repeats the random texts of
 *                                   an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "service/definition.h"
#include "service/log_tail.h"
#include "service/redact.h"
#include "vmrun/capped_log.h"

static char dir[128];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s\n", __FILE__, __LINE__,      \
                    #condition, strerror(errno));                             \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

static const char *at(const char *file)
{
    static char paths[4][256];
    static int next;
    next = (next + 1) % 4;
    snprintf(paths[next], sizeof(paths[next]), "%s/%s", dir, file);
    return paths[next];
}
#define CURRENT "logs/" SERVICE_LOG_FILE
#define PREVIOUS "logs/" SERVICE_LOG_PREVIOUS_FILE

static void put(const char *file, const void *bytes, size_t length)
{
    int fd = open(at(file), O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0 && write(fd, bytes, length) == (ssize_t)length &&
            close(fd) == 0);
}

static void clear(void)
{
    (void)unlink(at(CURRENT));
    (void)unlink(at(PREVIOUS));
}

static struct service_definition owner; /* of the secrets */

/* The answer as printed JSON, which must read back as what was printed. */
static char *tail(unsigned lines)
{
    cJSON *value = service_log_tail(dir, lines, &owner.secrets);
    REQUIRE(value);
    char *text = cJSON_PrintUnformatted(value);
    cJSON *again = cJSON_Parse(text);
    REQUIRE(cJSON_Compare(value, again, 1));
    cJSON_Delete(again);
    cJSON_Delete(value);
    return text;
}

static void expect(unsigned lines, const char *expected)
{
    char *text = tail(lines);
    if (strcmp(text, expected) != 0) {
        fprintf(stderr, "the last %u lines are %s, not %s\n", lines, text,
                expected);
        exit(1);
    }
    cJSON_free(text);
}

static void lines_run_on_from_one_file_to_the_other(void)
{
    clear();
    expect(5, "{\"lines\":[],\"truncated\":false}");
    put(CURRENT, "", 0);
    expect(5, "{\"lines\":[],\"truncated\":false}");
    put(CURRENT, "\n", 1);
    expect(5, "{\"lines\":[\"\"],\"truncated\":false}");
    put(CURRENT, "a\n\nb", 4);
    expect(5, "{\"lines\":[\"a\",\"\",\"b\"],\"truncated\":false}");
    expect(3, "{\"lines\":[\"a\",\"\",\"b\"],\"truncated\":false}");
    expect(2, "{\"lines\":[\"\",\"b\"],\"truncated\":false}");
    put(PREVIOUS, "old\nstart of ", 13);
    expect(4, "{\"lines\":[\"old\",\"start of a\",\"\",\"b\"],"
           "\"truncated\":false}");
    expect(3, "{\"lines\":[\"start of a\",\"\",\"b\"],\"truncated\":false}");
    REQUIRE(unlink(at(CURRENT)) == 0);
    expect(4, "{\"lines\":[\"old\",\"start of \"],\"truncated\":false}");
}

static void bytes_that_are_no_text_are_replaced(void)
{
    /* Each invalid byte by itself: a lone continuation, an overlong form, a
     * surrogate, one above U+10FFFF, a cut character, 0xff and a NUL. */
    static const char bytes[] = "\x80|\xc0\xaf|\xed\xa0\x80|\xf4\x90\x80\x80|"
        "\xe2\x82|\xff|\0|\xc3\xa9\xe2\x82\xac\xf0\x9f\x98\x80|\x1b[31m\r\n";
#define R "\xef\xbf\xbd"
    clear();
    put(CURRENT, bytes, sizeof(bytes) - 1);
    expect(1, "{\"lines\":[\"" R "|" R R "|" R R R "|" R R R R "|" R R "|" R
           "|" R "|\xc3\xa9\xe2\x82\xac\xf0\x9f\x98\x80|\\u001b[31m\\r\"],"
           "\"truncated\":false}");
}

static size_t line_count(const char *printed)
{
    cJSON *value = cJSON_Parse(printed);
    size_t count = (size_t)cJSON_GetArraySize(cJSON_GetObjectItem(value,
                                                                  "lines"));
    cJSON_Delete(value);
    return count;
}

static void an_answer_has_a_largest_size(void)
{
    static char text[2 * SERVICE_LOG_TEXT_MAX];
    clear();
    /* One line of control characters, each of which JSON writes as six. */
    memset(text, 1, sizeof(text));
    put(CURRENT, text, sizeof(text));
    char *printed = tail(5);
    REQUIRE(strlen(printed) <= SERVICE_LOG_TEXT_MAX + 64 &&
            strlen(printed) > SERVICE_LOG_TEXT_MAX / 2 &&
            line_count(printed) == 1 && strstr(printed, "\"truncated\":true"));
    cJSON_free(printed);

    /* A cut line keeps its end, and is not cut within a character. */
    for (size_t offset = 0; offset < sizeof(text); offset += 3)
        memcpy(text + offset, "\xe2\x82\xac", offset + 3 <= sizeof(text) ? 3 :
               sizeof(text) - offset);
    for (size_t extra = 0; extra < 3; extra++) {
        char end[8] = "xyz";
        size_t length = sizeof(text) / 3 * 3;
        memcpy(text + length - 3, end, 3);
        put(CURRENT, text + extra, length - extra);
        printed = tail(1);
        REQUIRE(!strstr(printed, R) &&
                strstr(printed, "xyz\"],\"truncated\":true}"));
        cJSON_free(printed);
    }

    /* Whole lines, as many as fit: 100 bytes each, with quotes and comma. */
    memset(text, 'a', sizeof(text));
    for (size_t offset = 97; offset < sizeof(text); offset += 98)
        text[offset] = '\n';
    size_t length = sizeof(text) / 98 * 98;
    put(PREVIOUS, text, length);
    put(CURRENT, text, 98 * 10);
    printed = tail(SERVICE_LOG_LINES_MAX);
    size_t count = line_count(printed);
    REQUIRE(count <= SERVICE_LOG_TEXT_MAX / 100 &&
            count >= SERVICE_LOG_TEXT_MAX / 100 - 1 &&
            strstr(printed, "\"truncated\":true"));
    cJSON_free(printed);
    printed = tail(1000);
    REQUIRE(line_count(printed) == 1000 &&
            strstr(printed, "\"truncated\":false"));
    cJSON_free(printed);
}

static int turns;

static void replace_between(int stage)
{
    if (stage != 1 || turns == 0)
        return;
    turns--;
    REQUIRE(rename(at(CURRENT), at(PREVIOUS)) == 0);
    put(CURRENT, "new\n", 4);
}

static uint32_t state;
static uint32_t draw(uint32_t below)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state % below;
}

static void give_secret(const char *name, const char *value)
{
    REQUIRE(service_map_set(&owner.secrets, name, value) == 0);
}

static void the_values_of_secrets_are_hidden(void)
{
    static char text[SERVICE_LOG_TEXT_MAX];
    clear();
    give_secret("KEY", "hunter2");
    give_secret("LINES", "one\ntwo");
    give_secret("NONE", "");
    /* Across the two files, and every other byte as it was. */
    put(PREVIOUS, "\tkey=hun", 8);
    static const char ends[] = "ter2\x1b[0m\0\nhunter\none\ntwo\n1 two\n";
    put(CURRENT, ends, sizeof(ends) - 1);
    expect(9, "{\"lines\":[\"\\tkey=[redacted]\\u001b[0m" R "\",\"hunter\","
           "\"[redacted]\",\"1 [redacted]\"],\"truncated\":false}");
    /* What is shown for a value can be longer than the value. */
    give_secret("KEY", "x");
    for (size_t offset = 0; offset < sizeof(text); offset++)
        text[offset] = "x \n"[offset % 3];
    put(CURRENT, text, sizeof(text));
    char *printed = tail(SERVICE_LOG_LINES_MAX);
    REQUIRE(strlen(printed) <= SERVICE_LOG_TEXT_MAX + 64 &&
            line_count(printed) == SERVICE_LOG_LINES_MAX &&
            !strstr(printed, "x"));
    cJSON_free(printed);
    service_definition_free(&owner);
}

/* Capital letters are in the value only, so none may be in an answer. */
static void no_part_of_a_secret_is_left_by_a_cut(uint32_t seed)
{
    static char text[SERVICE_LOG_TEXT_MAX + PROFILE_DEFINITION_CAP];
    static char secret[PROFILE_DEFINITION_CAP];
    state = seed;
    for (int round = 0; round < 100; round++) {
        clear();
        int lines = (int)draw(2), breaks = (int)draw(2);
        size_t length = 1 + draw(round % 2 ? 40 : lines ? 4000 :
                                 sizeof(secret) - 1);
        for (size_t index = 0; index < length; index++)
            secret[index] = lines && draw(20) == 0 ? '\n' :
                (char)('A' + draw(26));
        secret[length] = '\0';
        give_secret("KEY", secret);
        for (size_t index = 0; index < sizeof(text); index++)
            text[index] = breaks && draw(80) == 0 ? '\n' :
                (char)('a' + draw(26));
        /* What is read begins in the first one. When there is nothing between
         * them, what is shown is much shorter than what was read. */
        size_t begin = sizeof(text) - SERVICE_LOG_TEXT_MAX -
            draw((uint32_t)length);
        size_t copies = draw(2) ? 2 : sizeof(text), next = begin;
        while (copies-- > 0 && next + length <= sizeof(text)) {
            memcpy(text + next, secret, length);
            next += length + (copies > 1 ? 0 : draw(1000));
        }
        int ends_with_it = next + length <= sizeof(text);
        if (ends_with_it)
            memcpy(text + sizeof(text) - length, secret, length);
        size_t older = draw(sizeof(text));
        put(PREVIOUS, text, older);
        put(CURRENT, text + older, sizeof(text) - older);
        char *printed = tail(1 + draw(SERVICE_LOG_LINES_MAX));
        REQUIRE(!printed[strcspn(printed, "ABCDEFGHIJKLMNOPQRSTUVWXYZ")]);
        REQUIRE(!ends_with_it || strstr(printed, "[redacted]"));
        cJSON_free(printed);
    }
    service_definition_free(&owner);
}

static char written[256];
static void write_down(void *context, const void *bytes, size_t length)
{
    size_t used = strlen(written);
    REQUIRE(context == &owner && length > 0 &&
            used + length < sizeof(written));
    memcpy(written + used, bytes, length);
    written[used + length] = '\0';
}

/* The cases of control/build_text.rs, which has the same rule. */
static struct service_redactor *redactor_of(
    const struct service_definition *definition)
{
    const struct service_map *secrets = &definition->secrets;
    return service_redactor_create(&secrets, 1);
}

static void a_secret_that_comes_in_pieces_is_hidden(void)
{
    static const struct {
        const char *text, *shown;
    } cases[] = {
        { "key=hunter2;\n", "key=[redacted];\n" },
        { "ababab hunter2! hunt", "[redacted] [redacted] hunt" },
        { "xxhunhunter2", "[redacted]hun[redacted]" },
        { "aba", "aba" },
        { "", "" },
    };
    give_secret("A", "hunter2");
    give_secret("B", "abab");
    give_secret("C", "ter2!");
    give_secret("D", "x");
    give_secret("NONE", "");
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        size_t length = strlen(cases[i].text);
        for (size_t piece = 1; piece <= length + 1; piece++) {
            struct service_redactor *redactor =
                redactor_of(&owner);
            REQUIRE(redactor);
            written[0] = '\0';
            for (size_t at = 0; at < length; at += piece) {
                size_t count = length - at < piece ? length - at : piece;
                service_redactor_next(redactor, cases[i].text + at, count,
                                      write_down, &owner);
            }
            service_redactor_end(redactor, write_down, &owner);
            service_redactor_free(redactor);
            REQUIRE(strcmp(written, cases[i].shown) == 0);
        }
    }
    /* Nothing waits that cannot be the beginning of a value. */
    struct service_redactor *redactor = redactor_of(&owner);
    REQUIRE(redactor);
    static const char *const steps[][2] = {
        { "listening", "listening" }, { " hunte", " " }, { "d", "hunted" },
        { "h", "" }, { "i\n", "hi\n" }, { "hunter2", "[redacted]" },
    };
    for (size_t i = 0; i < sizeof(steps) / sizeof(steps[0]); i++) {
        written[0] = '\0';
        service_redactor_next(redactor, steps[i][0], strlen(steps[i][0]),
                              write_down, &owner);
        REQUIRE(strcmp(written, steps[i][1]) == 0);
    }
    service_redactor_free(redactor);
    service_definition_free(&owner);
}

static void a_text_that_became_ascii_hides_secrets(void)
{
    static const struct {
        const char *text;
        int was_cut;
        const char *shown;
    } cases[] = {
        { "no pa??wort here", 0, "no [redacted] here" },
        { "no pa??wor", 0, "no pa??wor" },
        { "no pa??wor", 1, "no [redacted]" },
        { "one?two", 0, "[redacted]" },
        { "nothing", 1, "nothing" },
        { "", 1, "" },
        /* What is longer than the room for it is cut. */
        { "0123456789012345678901234567890123456789", 0,
          "0123456789012345678901234567890" },
    };
    char shown[32];
    give_secret("WORD", "pa\xc3\x9fwort");
    give_secret("LINES", "one\ntwo");
    struct service_redactor *redactor = redactor_of(&owner);
    REQUIRE(redactor);
    service_redactor_ascii(redactor);
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        service_redactor_text(redactor, cases[i].text, cases[i].was_cut, shown,
                              sizeof(shown));
        REQUIRE(strcmp(shown, cases[i].shown) == 0);
    }
    service_redactor_free(redactor);
    service_definition_free(&owner);
}

struct text {
    char *bytes;
    size_t length;
};
static void collect(void *context, const void *bytes, size_t length)
{
    struct text *text = context;
    memcpy(text->bytes + text->length, bytes, length);
    text->length += length;
}

/* Random pieces give what the reader makes of the whole text. */
static void pieces_give_what_the_whole_text_gives(uint32_t seed)
{
    static char text[20000], marks[sizeof(text)];
    static char whole[10 * sizeof(text)], pieces[10 * sizeof(text)];
    static const char letters[] = "ab\n {";
    state = seed;
    for (int round = 0; round < 300; round++) {
        static const char *const names[] = { "A", "B", "C" };
        for (size_t i = 0; i < 1 + (size_t)draw(3); i++) {
            char secret[6001];
            size_t length = draw(round % 10 ? 8 : 6000);
            for (size_t index = 0; index < length; index++)
                secret[index] = letters[draw(sizeof(letters) - 1)];
            secret[length] = '\0';
            give_secret(names[i], secret);
        }
        size_t length = draw(round % 10 ? 100 : sizeof(text));
        for (size_t index = 0; index < length; index++)
            text[index] = letters[draw(sizeof(letters) - 1)];
        const char *known = owner.secrets.items[0].value;
        if (strlen(known) < length)
            memcpy(text + draw((uint32_t)(length - strlen(known))), known,
                   strlen(known));
        memset(marks, 0, sizeof(marks));
        const struct service_map *secrets = &owner.secrets;
        (void)service_redact_mark(text, length, &secrets, 1, marks);
        struct text expected = { whole, 0 }, got = { pieces, 0 };
        for (size_t index = 0; index < length; index++) {
            if (!marks[index])
                collect(&expected, text + index, 1);
            else if (index == 0 || !marks[index - 1])
                collect(&expected, SERVICE_REDACTED, strlen(SERVICE_REDACTED));
        }
        struct service_redactor *redactor =
            redactor_of(&owner);
        REQUIRE(redactor);
        size_t most = 1 + draw(round % 10 ? 9 : 9000);
        for (size_t at = 0, count; at < length; at += count) {
            count = 1 + draw((uint32_t)most);
            if (count > length - at)
                count = length - at;
            service_redactor_next(redactor, text + at, count, collect, &got);
        }
        service_redactor_end(redactor, collect, &got);
        service_redactor_free(redactor);
        REQUIRE(got.length == expected.length &&
                memcmp(pieces, whole, got.length) == 0);
        service_definition_free(&owner);
    }
}

static void a_replacement_leaves_no_gap_and_no_repetition(void)
{
    clear();
    put(PREVIOUS, "one\n", 4);
    put(CURRENT, "two\n", 4);
    service_log_tail_test_hook(replace_between);
    turns = 1;
    expect(9, "{\"lines\":[\"two\",\"new\"],\"truncated\":false}");
    turns = 1000;
    errno = 0;
    REQUIRE(!service_log_tail(dir, 9, &owner.secrets) && errno == EAGAIN);
    service_log_tail_test_hook(NULL);
}

static void what_is_not_a_log_is_refused(void)
{
    errno = 0;
    REQUIRE(!service_log_tail(dir, 0, &owner.secrets) && errno == EINVAL);
    errno = 0;
    REQUIRE(!service_log_tail(dir, SERVICE_LOG_LINES_MAX + 1, &owner.secrets) &&
            errno == EINVAL);
    clear();
    put("elsewhere", "private\n", 8);
    REQUIRE(symlink(at("elsewhere"), at(CURRENT)) == 0);
    REQUIRE(!service_log_tail(dir, 1, &owner.secrets) && errno == ELOOP);
    REQUIRE(unlink(at(CURRENT)) == 0 && mkfifo(at(CURRENT), 0600) == 0);
    REQUIRE(!service_log_tail(dir, 1, &owner.secrets) && errno == EINVAL);
    clear();
    REQUIRE(rename(at("logs"), at("real")) == 0 &&
            symlink("real", at("logs")) == 0);
    REQUIRE(!service_log_tail(dir, 1, &owner.secrets) && errno == ENOTDIR);
    REQUIRE(unlink(at("logs")) == 0);
    expect(1, "{\"lines\":[],\"truncated\":false}");
    REQUIRE(rename(at("real"), at("logs")) == 0);
}

/* A piece is at most this many times the cap, or a round with a small cap
 * makes hundreds of files, and the test waits for the disk at each. */
#define PIECES_MAX 7
#define PIECE_CAPS 3

/* What the product's writer leaves, against the text that was given to it. */
static void random_texts_end_as_they_were_printed(uint32_t seed)
{
    static const char alphabet[] = "ab\n\n\"\\\t\x01";
    static char all[4096], expected[8 * sizeof(all)];
    /* What was drawn, so that a bound cannot take a boundary away unseen. */
    size_t changes = 0, most = 0, empty = 0, below = 0, equal = 0, above = 0,
           cut = 0;
    state = seed;
    for (int round = 0; round < 2000; round++) {
        clear();
        uint64_t cap = 1 + draw(200);
        struct capped_log *log = capped_log_open(at(CURRENT), at(PREVIOUS),
                                                 cap, "test");
        REQUIRE(log);
        size_t length = 0, pieces = draw(PIECES_MAX + 1);
        empty += pieces == 0;
        for (size_t piece = 0; piece < pieces; piece++) {
            size_t size = draw(cap < 40 ? PIECE_CAPS * (uint32_t)cap + 1 : 120);
            below += size < cap;
            equal += size == cap;
            above += size >= 2 * cap;
            for (size_t index = 0; index < size; index++)
                all[length + index] = alphabet[draw(sizeof(alphabet) - 1)];
            capped_log_write(log, all + length, size);
            length += size;
        }
        capped_log_close(log);
        struct stat first, second = { .st_size = 0 };
        REQUIRE(stat(at(CURRENT), &first) == 0);
        (void)stat(at(PREVIOUS), &second);
        size_t kept = (size_t)(first.st_size + second.st_size);
        REQUIRE(kept <= length);
        size_t files = length ? (length - 1) / cap : 0;
        changes += files;
        most = files > most ? files : most;
        const char *text = all + length - kept;
        cut += second.st_size > 0 && text[second.st_size - 1] != '\n';
        /* From the front: the lines, of which the last `wanted` count. */
        cJSON *lines = cJSON_CreateArray();
        for (size_t start = 0; start < kept;) {
            const char *end = memchr(text + start, '\n', kept - start);
            size_t size = end ? (size_t)(end - text) - start : kept - start;
            char line[sizeof(all)];
            memcpy(line, text + start, size);
            line[size] = '\0';
            REQUIRE(cJSON_AddItemToArray(lines, cJSON_CreateString(line)));
            start += size + 1;
        }
        unsigned wanted = 1 + draw(40);
        while (cJSON_GetArraySize(lines) > (int)wanted)
            cJSON_DeleteItemFromArray(lines, 0);
        char *printed = cJSON_PrintUnformatted(lines);
        snprintf(expected, sizeof(expected),
                 "{\"lines\":%s,\"truncated\":false}", printed);
        expect(wanted, expected);
        cJSON_free(printed);
        cJSON_Delete(lines);
    }
    printf("%zu changes of file, at most %zu in a round; pieces below the cap "
           "%zu, of it %zu, of twice and more %zu; without a piece %zu; lines "
           "cut %zu\n", changes, most, below, equal, above, empty, cut);
    REQUIRE(most <= PIECES_MAX * PIECE_CAPS);
    REQUIRE(empty && below && equal && above && cut);
}

int main(int argc, char **argv)
{
    uint32_t seed = argc > 1 ? (uint32_t)strtoul(argv[1], NULL, 10) :
        (uint32_t)time(NULL) ^ (uint32_t)getpid();
    if (seed == 0)
        seed = 1;
    printf("service log tail: seed %u\n", seed);
    fflush(stdout);
    const char *temporary = getenv("TMPDIR");
    snprintf(dir, sizeof(dir), "%s/hamn-log-tail-XXXXXX",
             temporary ? temporary : "/tmp");
    REQUIRE(mkdtemp(dir) && mkdir(at("logs"), 0700) == 0);
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        alarm(120);
        lines_run_on_from_one_file_to_the_other();
        bytes_that_are_no_text_are_replaced();
        an_answer_has_a_largest_size();
        a_replacement_leaves_no_gap_and_no_repetition();
        what_is_not_a_log_is_refused();
        the_values_of_secrets_are_hidden();
        no_part_of_a_secret_is_left_by_a_cut(seed);
        a_secret_that_comes_in_pieces_is_hidden();
        a_text_that_became_ascii_hides_secrets();
        pieces_give_what_the_whole_text_gives(seed);
        random_texts_end_as_they_were_printed(seed);
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner);
    char command[192];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", dir);
    int removed = system(command) == 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service log tail (wait status %d, seed %u)\n",
                status, seed);
        return 1;
    }
    REQUIRE(removed);
    puts("PASS: the last lines of a service are what it printed");
    return 0;
}
