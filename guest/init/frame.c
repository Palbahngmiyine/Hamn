#include "init/frame.h"

#include <string.h>

enum { DATA = 1, CREDIT = 2, END = 3, RESET = 4 };

static void put_header(unsigned char *out, int type, size_t length)
{
    out[0] = (unsigned char)type;
    out[1] = (unsigned char)(length >> 16);
    out[2] = (unsigned char)(length >> 8);
    out[3] = (unsigned char)length;
}

/* Completes the first SIZE bytes of the current frame. Returns 1 when done. */
static int collect(struct frame_reader *reader, size_t size, const char **input,
                   size_t *left)
{
    while (reader->head_length < size && *left > 0) {
        reader->head[reader->head_length++] = (unsigned char)*(*input)++;
        (*left)--;
    }
    return reader->head_length >= size;
}

/* A complete frame except for the content of DATA. */
static enum frame_event accept_frame(struct frame_reader *reader,
                                     struct frame_writer *writer, size_t length)
{
    const unsigned char *head = reader->head;
    size_t credit;
    reader->head_length = 0;
    switch (head[0]) {
    case DATA:
        if (reader->ended || length == 0 || length > FRAME_DATA_MAX ||
            length > FRAME_WINDOW_IN - reader->unconfirmed)
            return FRAME_ERROR;
        reader->unconfirmed += length;
        reader->data_left = length;
        return FRAME_NONE;
    case CREDIT:
        credit = (size_t)head[4] << 24 | (size_t)head[5] << 16 |
                 (size_t)head[6] << 8 | head[7];
        if (credit == 0 || credit > writer->in_flight)
            return FRAME_ERROR;
        writer->in_flight -= credit;
        return FRAME_NONE;
    case END:
        if (reader->ended || length != 0)
            return FRAME_ERROR;
        reader->ended = 1;
        return FRAME_END;
    case RESET:
        return length == 0 ? FRAME_RESET : FRAME_ERROR;
    }
    return FRAME_ERROR;
}

enum frame_event frame_read(struct frame_reader *reader,
                            struct frame_writer *writer, const char **input,
                            size_t *left, const char **data, size_t *length)
{
    while (*left > 0) {
        if (reader->data_left > 0) {
            *length = *left < reader->data_left ? *left : reader->data_left;
            *data = *input;
            *input += *length;
            *left -= *length;
            reader->data_left -= *length;
            return FRAME_DATA;
        }
        if (!collect(reader, FRAME_HEADER, input, left))
            return FRAME_NONE;
        size_t size = (size_t)reader->head[1] << 16 |
                      (size_t)reader->head[2] << 8 | reader->head[3];
        if (reader->head[0] == CREDIT) {
            if (size != 4)
                return FRAME_ERROR;
            if (!collect(reader, FRAME_CREDIT_SIZE, input, left))
                return FRAME_NONE;
        }
        enum frame_event event = accept_frame(reader, writer, size);
        if (event != FRAME_NONE)
            return event;
    }
    return FRAME_NONE;
}

void frame_delivered(struct frame_reader *reader, size_t length)
{
    reader->delivered += length;
}

size_t frame_credit(struct frame_reader *reader,
                    unsigned char out[FRAME_CREDIT_SIZE])
{
    size_t credit = reader->delivered;
    if (reader->ended || credit < FRAME_WINDOW_IN / 4)
        return 0;
    put_header(out, CREDIT, 4);
    out[4] = (unsigned char)(credit >> 24);
    out[5] = (unsigned char)(credit >> 16);
    out[6] = (unsigned char)(credit >> 8);
    out[7] = (unsigned char)credit;
    reader->delivered = 0;
    reader->unconfirmed -= credit;
    return FRAME_CREDIT_SIZE;
}

size_t frame_room(const struct frame_writer *writer)
{
    size_t room = FRAME_WINDOW_OUT - writer->in_flight;
    return room < FRAME_DATA_MAX ? room : FRAME_DATA_MAX;
}

void frame_data(struct frame_writer *writer, size_t length,
                unsigned char out[FRAME_HEADER])
{
    writer->in_flight += length;
    put_header(out, DATA, length);
}

void frame_end(unsigned char out[FRAME_HEADER])
{
    put_header(out, END, 0);
}

void frame_reset(unsigned char out[FRAME_HEADER])
{
    put_header(out, RESET, 0);
}
