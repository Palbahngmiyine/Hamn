#include "service/redact.h"

#include <stdlib.h>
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

/* Calls visit with each text to look for to hide value, none of them empty. */
static void each_pattern(const char *value,
                         void (*visit)(void *context, const char *pattern,
                                       size_t length),
                         void *context)
{
    const char *bare = value;
    size_t length = strlen(value), bare_length = trim(&bare, length);
    if (length > 0)
        visit(context, value, length);
    if (bare_length > 0 && bare_length < length)
        visit(context, bare, bare_length);
    if (!value[strcspn(value, "\r\n")])
        return;
    for (const char *line = value;; line++) {
        const char *start = line;
        line += strcspn(line, "\r\n");
        length = trim(&start, (size_t)(line - start));
        if (strspn(start, "{}[](),") < length)
            visit(context, start, length);
        if (!*line)
            return;
    }
}

struct marking {
    const char *text;
    size_t length;
    char *marks;
};

static void mark_pattern(void *context, const char *pattern, size_t length)
{
    const struct marking *marking = context;
    mark(marking->text, marking->length, marking->marks, pattern, length);
}

size_t service_redact_mark(const char *text, size_t length,
                           const struct service_map *const secrets[],
                           size_t count, char *marks)
{
    struct marking marking = { text, length, marks };
    size_t longest = 0;
    for (size_t map = 0; map < count; map++) {
        for (size_t i = 0; i < secrets[map]->count; i++) {
            const char *secret = secrets[map]->items[i].value;
            if (strlen(secret) > longest)
                longest = strlen(secret);
            each_pattern(secret, mark_pattern, &marking);
        }
    }
    return longest;
}

/* ---- A text in pieces ---- */

/* The bytes of a piece that are looked at together. */
#define STEP 4096

struct pattern {
    size_t length;
    const char *bytes; /* in the copies of the redactor */
};

struct service_redactor {
    struct pattern *patterns;
    size_t count;
    char *copies;    /* of the patterns, one after the other */
    size_t copied;
    size_t longest;
    /* The end of what came, from where a value can begin that has not come to
     * its end, and which of these bytes belong to another one. Both have room
     * for longest + STEP. */
    char *rest, *marks;
    size_t used;
    int within;      /* the byte before rest was hidden, and is told already */
};

static void measure(void *context, const char *pattern, size_t length)
{
    struct service_redactor *redactor = context;
    (void)pattern;
    redactor->count++;
    redactor->copied += length;
    if (length > redactor->longest)
        redactor->longest = length;
}

static void copy(void *context, const char *pattern, size_t length)
{
    struct service_redactor *redactor = context;
    char *to = redactor->copies + redactor->copied;
    memcpy(to, pattern, length);
    redactor->patterns[redactor->count++] = (struct pattern){ length, to };
    redactor->copied += length;
}

static void each_secret(const struct service_map *const secrets[],
                        size_t count,
                        void (*visit)(void *context, const char *pattern,
                                      size_t length),
                        void *context)
{
    for (size_t map = 0; map < count; map++)
        for (size_t i = 0; i < secrets[map]->count; i++)
            each_pattern(secrets[map]->items[i].value, visit, context);
}

struct service_redactor *service_redactor_create(
    const struct service_map *const secrets[], size_t count)
{
    struct service_redactor *redactor = calloc(1, sizeof(*redactor));
    if (!redactor)
        return NULL;
    each_secret(secrets, count, measure, redactor);
    redactor->patterns = calloc(redactor->count + 1,
                                sizeof(*redactor->patterns));
    redactor->copies = malloc(redactor->copied + 1);
    redactor->rest = malloc(redactor->longest + STEP);
    redactor->marks = malloc(redactor->longest + STEP);
    if (!redactor->patterns || !redactor->copies || !redactor->rest ||
        !redactor->marks) {
        service_redactor_free(redactor);
        return NULL;
    }
    redactor->count = redactor->copied = 0;
    each_secret(secrets, count, copy, redactor);
    return redactor;
}

void service_redactor_free(struct service_redactor *redactor)
{
    if (!redactor)
        return;
    free(redactor->patterns);
    free(redactor->copies);
    free(redactor->rest);
    free(redactor->marks);
    free(redactor);
}

/* Hands on the first count bytes of the rest, without what is hidden. */
static void take(struct service_redactor *redactor, size_t count,
                 service_redacted_fn write, void *context)
{
    const char *marks = redactor->marks;
    for (size_t from = 0, to; from < count; from = to) {
        for (to = from + 1; to < count && !marks[to] == !marks[from]; to++)
            ;
        if (!marks[from])
            write(context, redactor->rest + from, to - from);
        else if (!redactor->within)
            write(context, SERVICE_REDACTED, strlen(SERVICE_REDACTED));
        redactor->within = marks[from];
    }
    redactor->used -= count;
    memmove(redactor->rest, redactor->rest + count, redactor->used);
    memmove(redactor->marks, redactor->marks + count, redactor->used);
}

/* Where in the rest the first pattern begins that has not come to its end, or
 * the length of the rest. */
static size_t begun(const struct service_redactor *redactor)
{
    const char *rest = redactor->rest, *end = rest + redactor->used;
    const char *first = end;
    for (size_t i = 0; i < redactor->count; i++) {
        const struct pattern *pattern = &redactor->patterns[i];
        const char *at = pattern->length - 1 < redactor->used ?
            end - (pattern->length - 1) : rest;
        while (at < first &&
               (at = memchr(at, pattern->bytes[0], (size_t)(first - at)))) {
            if (memcmp(at, pattern->bytes, (size_t)(end - at)) == 0) {
                first = at;
                break;
            }
            at++;
        }
    }
    return (size_t)(first - rest);
}

void service_redactor_next(struct service_redactor *redactor,
                           const void *bytes, size_t length,
                           service_redacted_fn write, void *context)
{
    const char *next = bytes;
    while (length > 0) {
        size_t step = length < STEP ? length : STEP;
        memcpy(redactor->rest + redactor->used, next, step);
        memset(redactor->marks + redactor->used, 0, step);
        redactor->used += step;
        next += step;
        length -= step;
        for (size_t i = 0; i < redactor->count; i++)
            mark(redactor->rest, redactor->used, redactor->marks,
                 redactor->patterns[i].bytes, redactor->patterns[i].length);
        take(redactor, begun(redactor), write, context);
    }
}

void service_redactor_end(struct service_redactor *redactor,
                          service_redacted_fn write, void *context)
{
    take(redactor, redactor->used, write, context);
}

void service_redactor_end_cut(struct service_redactor *redactor,
                              service_redacted_fn write, void *context)
{
    memset(redactor->marks, 1, redactor->used);
    service_redactor_end(redactor, write, context);
}

void service_redactor_ascii(struct service_redactor *redactor)
{
    for (size_t i = 0; i < redactor->copied; i++)
        if (redactor->copies[i] < 0x20 || redactor->copies[i] > 0x7e)
            redactor->copies[i] = '?';
}

struct shown {
    char *text;
    size_t length, cap;
};

static void show(void *context, const void *bytes, size_t length)
{
    struct shown *shown = context;
    size_t room = shown->cap - 1 - shown->length;
    if (length > room)
        length = room;
    memcpy(shown->text + shown->length, bytes, length);
    shown->length += length;
}

void service_redactor_text(struct service_redactor *redactor, const char *text,
                           int was_cut, char *out, size_t cap)
{
    struct shown shown = { out, 0, cap };
    service_redactor_next(redactor, text, strlen(text), show, &shown);
    (was_cut ? service_redactor_end_cut : service_redactor_end)(redactor, show,
                                                                &shown);
    redactor->within = 0;
    out[shown.length] = '\0';
}
