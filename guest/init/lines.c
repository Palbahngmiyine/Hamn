#include "init/lines.h"

#include <stdlib.h>
#include <string.h>

int line_reader_feed(struct line_reader *reader, const char *bytes,
                     size_t length)
{
    if (reader->start > 0) {
        memmove(reader->data, reader->data + reader->start,
                reader->length - reader->start);
        reader->length -= reader->start;
        reader->scanned -= reader->start;
        reader->start = 0;
    }
    if (length > reader->capacity - reader->length) {
        size_t capacity = reader->capacity ? reader->capacity : 256;
        while (capacity - reader->length < length)
            capacity *= 2;
        char *grown = realloc(reader->data, capacity);
        if (!grown)
            return -1;
        reader->data = grown;
        reader->capacity = capacity;
    }
    if (length)
        memcpy(reader->data + reader->length, bytes, length);
    reader->length += length;
    return 0;
}

int line_reader_next(struct line_reader *reader, const char **line,
                     size_t *length)
{
    const char *newline = NULL;
    if (reader->length > reader->scanned)
        newline = memchr(reader->data + reader->scanned, '\n',
                         reader->length - reader->scanned);
    size_t end = newline ? (size_t)(newline - reader->data) : reader->length;
    if (end - reader->start > reader->limit)
        return -1;
    if (!newline) {
        reader->scanned = end;
        return 0;
    }
    *line = reader->data + reader->start;
    *length = end - reader->start;
    reader->start = reader->scanned = end + 1;
    return 1;
}

size_t line_reader_rest(const struct line_reader *reader, const char **bytes)
{
    *bytes = reader->data ? reader->data + reader->start : "";
    return reader->length - reader->start;
}

void line_reader_free(struct line_reader *reader)
{
    free(reader->data);
    *reader = (struct line_reader){ .limit = reader->limit };
}
