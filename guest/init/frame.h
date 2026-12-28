#ifndef HAMN_INIT_FRAME_H
#define HAMN_INIT_FRAME_H

/*
 * Frames on a vsock connection between hamn-init and the host (design 7.2.1);
 * host/service/frame.h is the host's half and says why there are frames.
 * Portable and free of I/O, memory and clocks.
 *
 * A frame is a type byte, a three-byte big-endian length, and its content:
 * DATA (1 to 65536 bytes), CREDIT (4 bytes, big endian, never 0: how much DATA
 * the receiver passed on), END (empty: this direction is over) and RESET
 * (empty: the connection is aborted). Without credit a direction carries at
 * most its window of DATA content. After END only CREDIT and RESET follow.
 */

#include <stddef.h>
#include <stdint.h>

#define FRAME_HEADER 4
#define FRAME_CREDIT_SIZE (FRAME_HEADER + 4)
#define FRAME_DATA_MAX (64 * 1024)
#define FRAME_WINDOW_IN (64 * 1024)    /* from the host */
#define FRAME_WINDOW_OUT (256 * 1024)  /* to the host */

/* Zeroed is ready to use. */
struct frame_reader {
    unsigned char head[FRAME_CREDIT_SIZE]; /* of an incomplete frame */
    size_t head_length;
    size_t data_left;    /* content still to come of a DATA frame */
    size_t unconfirmed;  /* content received that no CREDIT covered yet */
    size_t delivered;    /* of these, passed on */
    int ended;           /* the host sent END */
};

struct frame_writer {
    size_t in_flight;    /* content sent that the host did not confirm */
};

enum frame_event {
    FRAME_ERROR = -1,  /* no valid frame, or beyond the window: abort */
    FRAME_NONE = 0,    /* all input was used */
    FRAME_DATA,        /* DATA and LENGTH name a part of the input */
    FRAME_END,
    FRAME_RESET,
};

/*
 * Takes the next event from the LEFT bytes at INPUT, however the stream was
 * cut, and advances both. CREDIT is booked on WRITER and not reported. Call
 * it until FRAME_NONE; not again after FRAME_ERROR or FRAME_RESET.
 */
enum frame_event frame_read(struct frame_reader *reader,
                            struct frame_writer *writer, const char **input,
                            size_t *left, const char **data, size_t *length);

/* LENGTH bytes of received content were passed on or dropped. */
void frame_delivered(struct frame_reader *reader, size_t length);
/*
 * Writes the CREDIT that is due into OUT and returns its size, or 0. One is due
 * for every quarter of the window, not for every small write, and none after
 * the host's END.
 */
size_t frame_credit(struct frame_reader *reader,
                    unsigned char out[FRAME_CREDIT_SIZE]);

/* Content the next DATA frame may have; 0 while the window is used up. */
size_t frame_room(const struct frame_writer *writer);
/* Headers. LENGTH is 1 to frame_room(). */
void frame_data(struct frame_writer *writer, size_t length,
                unsigned char out[FRAME_HEADER]);
void frame_end(unsigned char out[FRAME_HEADER]);
void frame_reset(unsigned char out[FRAME_HEADER]);

#endif
