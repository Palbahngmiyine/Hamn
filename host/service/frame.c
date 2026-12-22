#include "service/frame.h"

#include <string.h>

enum { TYPE_DATA = 1, TYPE_CREDIT, TYPE_END, TYPE_RESET };

void service_frames_init(struct service_frames *frames)
{
    memset(frames, 0, sizeof(*frames));
    frames->receivable = SERVICE_FRAME_WINDOW_FROM_GUEST;
    frames->sendable = SERVICE_FRAME_WINDOW_TO_GUEST;
}

static void write_head(uint8_t *out, uint8_t type, size_t length)
{
    out[0] = type;
    out[1] = (uint8_t)(length >> 16);
    out[2] = (uint8_t)(length >> 8);
    out[3] = (uint8_t)length;
}

/* Collects the first size bytes of a frame. Returns 1 when it has them. */
static int take_head(struct service_frames *frames, size_t size,
                     const uint8_t **at, size_t *left)
{
    size_t part = size - frames->head_length;
    if (part > *left)
        part = *left;
    if (part > 0)
        memcpy(frames->head + frames->head_length, *at, part);
    frames->head_length += part;
    *at += part;
    *left -= part;
    return frames->head_length == size;
}

enum service_frame_event service_frames_next(struct service_frames *frames,
                                             const uint8_t **at, size_t *left,
                                             const uint8_t **data,
                                             size_t *length)
{
    const uint8_t *head = frames->head;
    while (*left > 0) {
        if (frames->data_left > 0) {
            *data = *at;
            *length = *left < frames->data_left ? *left : frames->data_left;
            frames->data_left -= *length;
            *at += *length;
            *left -= *length;
            return SERVICE_FRAME_DATA;
        }
        if (frames->head_length < SERVICE_FRAME_HEADER &&
            !take_head(frames, SERVICE_FRAME_HEADER, at, left))
            return SERVICE_FRAME_NONE;
        size_t size = (size_t)head[1] << 16 | (size_t)head[2] << 8 | head[3];
        if (head[0] == TYPE_CREDIT && size == 4) {
            if (!take_head(frames, SERVICE_FRAME_CREDIT_SIZE, at, left))
                return SERVICE_FRAME_NONE;
            size_t credit = (size_t)head[4] << 24 | (size_t)head[5] << 16 |
                            (size_t)head[6] << 8 | head[7];
            frames->head_length = 0;
            if (credit == 0 ||
                credit > SERVICE_FRAME_WINDOW_TO_GUEST - frames->sendable)
                return SERVICE_FRAME_ERROR;
            frames->sendable += credit;
            continue;
        }
        frames->head_length = 0;
        if (head[0] == TYPE_RESET && size == 0)
            return SERVICE_FRAME_RESET;
        if (frames->ended)
            return SERVICE_FRAME_ERROR;
        if (head[0] == TYPE_END && size == 0) {
            frames->ended = 1;
            return SERVICE_FRAME_END;
        }
        if (head[0] != TYPE_DATA || size == 0 ||
            size > SERVICE_FRAME_DATA_MAX || size > frames->receivable)
            return SERVICE_FRAME_ERROR;
        frames->receivable -= size;
        frames->data_left = size;
    }
    return SERVICE_FRAME_NONE;
}

void service_frames_passed_on(struct service_frames *frames, size_t length)
{
    frames->passed_on += length;
}

size_t service_frames_credit(struct service_frames *frames,
                             uint8_t out[SERVICE_FRAME_CREDIT_SIZE])
{
    size_t credit = frames->passed_on;
    if (frames->ended || credit < SERVICE_FRAME_WINDOW_FROM_GUEST / 4)
        return 0;
    write_head(out, TYPE_CREDIT, 4);
    out[4] = (uint8_t)(credit >> 24);
    out[5] = (uint8_t)(credit >> 16);
    out[6] = (uint8_t)(credit >> 8);
    out[7] = (uint8_t)credit;
    frames->passed_on = 0;
    frames->receivable += credit;
    return SERVICE_FRAME_CREDIT_SIZE;
}

size_t service_frames_sendable(const struct service_frames *frames)
{
    return frames->sendable < SERVICE_FRAME_DATA_MAX ? frames->sendable
                                                     : SERVICE_FRAME_DATA_MAX;
}

void service_frames_data(struct service_frames *frames, size_t length,
                         uint8_t out[SERVICE_FRAME_HEADER])
{
    frames->sendable -= length;
    write_head(out, TYPE_DATA, length);
}

void service_frames_end(uint8_t out[SERVICE_FRAME_HEADER])
{
    write_head(out, TYPE_END, 0);
}

void service_frames_reset(uint8_t out[SERVICE_FRAME_HEADER])
{
    write_head(out, TYPE_RESET, 0);
}
