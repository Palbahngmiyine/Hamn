#include "service/redact.h"

#include <string.h>

/* Marks every byte that belongs to an occurrence of a pattern. */
static void mark(const char *text, size_t size, char *marks,
                 const char *pattern, size_t length)
{
    const char *at = text, *end = text + size;
    while (length > 0 &&
           (at = memmem(at, (size_t)(end - at), pattern, length))) {
        memset(marks + (at - text), 1, length);
        at++;
    }
}

/* The blanks of trim_ascii in control/build_text.rs. */
static int is_blank(char byte)
{
    return byte == ' ' || byte == '\t' || byte == '\n' || byte == '\f' ||
        byte == '\r';
}

/* The same without the blanks around it; returns the new length. */
static size_t trim(const char **bytes, size_t length)
{
    while (length > 0 && is_blank((*bytes)[length - 1]))
        length--;
    while (length > 0 && is_blank(**bytes)) {
        (*bytes)++;
        length--;
    }
    return length;
}

static void mark_value(const char *text, size_t size, char *marks,
                       const char *value)
{
    const char *bare = value;
    size_t bare_length = trim(&bare, strlen(value));
    mark(text, size, marks, value, strlen(value));
    mark(text, size, marks, bare, bare_length);
    if (!value[strcspn(value, "\r\n")])
        return;
    for (const char *line = value;; line++) {
        const char *start = line;
        line += strcspn(line, "\r\n");
        size_t length = trim(&start, (size_t)(line - start));
        if (strspn(start, "{}[](),") < length)
            mark(text, size, marks, start, length);
        if (!*line)
            return;
    }
}

size_t service_redact_mark(const char *text, size_t length,
                           const struct service_map *const secrets[],
                           size_t count, char *marks)
{
    size_t longest = 0;
    for (size_t map = 0; map < count; map++) {
        for (size_t i = 0; i < secrets[map]->count; i++) {
            const char *secret = secrets[map]->items[i].value;
            if (strlen(secret) > longest)
                longest = strlen(secret);
            mark_value(text, length, marks, secret);
        }
    }
    return longest;
}
