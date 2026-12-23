/* service_field_matches against the pattern that a schema prints for the same
 * field, as regcomp reads it. Every short string fails a rule such as "71
 * bytes with a prefix" on both sides, which shows nothing, so the strings also
 * start from valid values, and every field must accept some of them. */
#include <assert.h>
#include <regex.h>
#include <stdio.h>
#include <string.h>

#include "service/definition.h"
#include "service/definition_internal.h"

#define TEXT_CAP 192

static regex_t patterns[SERVICE_FIELDS];
static size_t accepted[SERVICE_FIELDS], refused[SERVICE_FIELDS];

static void compare(const char *text)
{
    for (size_t field = 0; field < SERVICE_FIELDS; field++) {
        int matches = service_field_matches(field, text);
        if (!service_fields[field].pattern) {
            assert(matches);
            continue;
        }
        int expected = regexec(&patterns[field], text, 0, NULL, 0) == 0;
        if (!matches != !expected) {
            fprintf(stderr, "%s: pattern %d, matcher %d for",
                    service_fields[field].key, expected, matches);
            for (const char *byte = text; *byte; byte++)
                fprintf(stderr, " %02x", (unsigned char)*byte);
            fputc('\n', stderr);
            assert(0);
        }
        (expected ? accepted : refused)[field]++;
    }
}

/* before, then every string of 0 to longest of the count bytes in alphabet,
 * then after. */
static void compare_all(const char *before, const char *alphabet, size_t count,
                        size_t longest, const char *after)
{
    char text[TEXT_CAP];
    size_t start = strlen(before);
    assert(longest <= 8 && start + longest + strlen(after) < sizeof(text));
    memcpy(text, before, start);
    for (size_t length = 0; length <= longest; length++) {
        size_t digits[8] = { 0 }, carry;
        do {
            for (size_t at = 0; at < length; at++)
                text[start + at] = alphabet[digits[at]];
            strcpy(text + start + length, after);
            compare(text);
            carry = 0;
            while (carry < length && ++digits[carry] == count)
                digits[carry++] = 0;
        } while (carry < length);
    }
}

/* Everything that one replaced, added or missing byte makes of valid. */
static void compare_neighbours(const char *valid)
{
    size_t length = strlen(valid);
    char text[TEXT_CAP];
    assert(length + 2 <= sizeof(text));
    compare(valid);
    for (size_t at = 0; at <= length; at++) {
        for (int byte = 1; byte < 256; byte++) {
            memcpy(text, valid, at);
            text[at] = (char)byte;
            strcpy(text + at + 1, valid + at);
            compare(text);
            if (at < length) {
                strcpy(text + at + 1, valid + at + 1);
                compare(text);
            }
        }
        if (at < length) {
            strcpy(text + at, valid + at + 1);
            compare(text);
        }
    }
}

/* before, 0 to longest times byte, then after. */
static void compare_lengths(const char *before, char byte, size_t longest,
                            const char *after)
{
    char text[TEXT_CAP];
    size_t start = strlen(before);
    assert(start + longest + strlen(after) < sizeof(text));
    strcpy(text, before);
    for (size_t length = 0; length <= longest; length++) {
        memset(text + start, byte, length);
        strcpy(text + start + length, after);
        compare(text);
    }
}

int main(void)
{
    static const char *const valid[] = {
        "127.0.0.1:20080", "127.0.0.1:1", "[::1]:65535", "root-0a-Z.img",
        ("sha256:0123456789abcdef0123456789abcdef"
         "0123456789abcdef0123456789abcdef"),
        "ghcr.io/a/b:1@sha256", "discovery.type", "_NAME_9", "my-profile_1",
        "/data",
    };
    /* The first and last byte of each range, those beside them, and what
     * stands in a set by itself. */
    static const char edges[] = "@AZ[`az{/09:_-. \n=^g";
    static const char port[] = "0159 a:\n";
    char bytes[255];
    for (int byte = 1; byte < 256; byte++)
        bytes[byte - 1] = (char)byte;
    for (size_t field = 0; field < SERVICE_FIELDS; field++) {
        const char *pattern = service_fields[field].pattern;
        assert(!pattern || regcomp(&patterns[field], pattern,
                                   REG_EXTENDED | REG_NOSUB) == 0);
    }

    compare_all("", bytes, sizeof(bytes), 2, "");
    compare_all("", edges, sizeof(edges) - 1, 4, "");
    compare_all("127.0.0.1:", port, sizeof(port) - 1, 6, "");
    compare_all("[::1]:", port, sizeof(port) - 1, 6, "");
    compare_all("root-", edges, sizeof(edges) - 1, 3, ".img");
    compare_all("root-a.im", bytes, sizeof(bytes), 2, "");
    for (size_t index = 0; index < sizeof(valid) / sizeof(valid[0]); index++)
        compare_neighbours(valid[index]);
    compare_lengths("root-", 'a', 70, ".img");
    compare_lengths("sha256:", '0', 70, "");
    compare_lengths("127.0.0.1:", '9', 8, "");

    for (size_t field = 0; field < SERVICE_FIELDS; field++) {
        if (!service_fields[field].pattern)
            continue;
        assert(accepted[field] > 0 && refused[field] > 0);
        regfree(&patterns[field]);
    }
    puts("service patterns: ok");
    return 0;
}
