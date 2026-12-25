#ifndef HAMN_SERVICE_REDACT_H
#define HAMN_SERVICE_REDACT_H

#include <stddef.h>

#include "service/definition.h"

/*
 * Hides the values of secrets in what a service printed, before a result shows
 * it.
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

#endif
