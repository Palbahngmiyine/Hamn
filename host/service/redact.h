#ifndef HAMN_SERVICE_REDACT_H
#define HAMN_SERVICE_REDACT_H

#include <stddef.h>

#include "service/definition.h"

/*
 * Hides the values of secrets in what a service printed, before its log is
 * written and before a result shows it.
 *
 * Looked for are the value, the value without the blanks around it, and when it
 * has several lines each line without the blanks around it, since a program can
 * put text of its own before every line, or end them with CR LF. How short a
 * line is does not matter; only one of nothing but brackets and commas tells
 * nothing, and is in most output. A value that the service printed in another
 * form, or in smaller pieces, is not found. patterns() in control/build_text.rs
 * has the same rules, for the output of a build and for the services of the
 * other systems.
 *
 * No global state; every function may run on any thread.
 */
#define SERVICE_REDACTED "[redacted]"

/* Sets marks[i] to 1 for each byte of text that belongs to an occurrence, also
 * to one that overlaps another, and leaves the others. text and marks have
 * length bytes. Returns the length of the longest value. */
size_t service_redact_mark(const char *text, size_t length,
                           const struct service_map *const secrets[],
                           size_t count, char *marks);

/*
 * The same for a text that comes in pieces, whose bounds can be within a value:
 * what a service prints, before it is written. The text that comes out has
 * SERVICE_REDACTED for each run of hidden bytes and every other byte as it was,
 * wherever the pieces were cut. Hiding in control/build_text.rs has the same
 * rule for the other systems.
 *
 * Only the end of what came is held back, from where a value can have begun
 * that has not come to its end: fewer bytes than the longest value has. It is
 * handed on with the next piece that decides it, or by service_redactor_end.
 * There is no time limit, since what is held can be the beginning of a value.
 *
 * Every function but the first runs without a memory allocation. One thread at
 * a time.
 */
struct service_redactor;
/* The next length (at least 1) bytes that can be shown; valid during the call. */
typedef void (*service_redacted_fn)(void *context, const void *bytes,
                                    size_t length);

/* Copies what it needs of the count maps of secrets. NULL when memory runs
 * out. */
struct service_redactor *service_redactor_create(
    const struct service_map *const secrets[], size_t count);
void service_redactor_next(struct service_redactor *redactor,
                           const void *bytes, size_t length,
                           service_redacted_fn write, void *context);
/* No more comes: hands on what was held back, which is no whole value. */
void service_redactor_end(struct service_redactor *redactor,
                          service_redacted_fn write, void *context);
/* The same for a text that can have lost its end: an end that can begin a value
 * is hidden. */
void service_redactor_end_cut(struct service_redactor *redactor,
                              service_redacted_fn write, void *context);
/* From now on for texts in which every byte that is not printable ASCII became
 * '?', and which are looked through for values that went the same way. */
void service_redactor_ascii(struct service_redactor *redactor);
/* A text that is there as a whole goes into out, cut to cap bytes with its NUL.
 * With was_cut, for a text that lost its end before, an end that can begin a
 * value is hidden as well. Not between the pieces of another text; the redactor
 * can be used again afterwards. */
void service_redactor_text(struct service_redactor *redactor, const char *text,
                           int was_cut, char *out, size_t cap);
/* NULL is allowed. */
void service_redactor_free(struct service_redactor *redactor);

#endif
