#ifndef HAMN_INIT_LINES_H
#define HAMN_INIT_LINES_H

/*
 * Splits a byte stream into newline-terminated lines with a length limit.
 * Portable, no I/O. A zeroed reader with LIMIT set is ready to use; memory
 * grows only as far as the limit and is released by line_reader_free.
 */

#include <stddef.h>

struct line_reader {
    size_t limit;     /* longest line in bytes, without its newline */
    char *data;
    size_t length;    /* buffered bytes */
    size_t capacity;
    size_t start;     /* first byte not yet returned */
    size_t scanned;   /* bytes before this hold no newline since start */
};

/* Appends BYTES. Returns 0, or -1 when memory is exhausted. */
int line_reader_feed(struct line_reader *reader, const char *bytes,
                     size_t length);
/*
 * Returns 1 with the next complete line (valid until the next feed), 0 when
 * more bytes are needed, or -1 when the line exceeds the limit. After -1 the
 * reader stays unusable.
 */
int line_reader_next(struct line_reader *reader, const char **line,
                     size_t *length);
/* The buffered bytes after the last returned line; valid until the next feed. */
size_t line_reader_rest(const struct line_reader *reader, const char **bytes);
void line_reader_free(struct line_reader *reader);

#endif
