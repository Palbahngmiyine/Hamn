#ifndef HAMN_SERVICE_FRAME_H
#define HAMN_SERVICE_FRAME_H

#include <stddef.h>
#include <stdint.h>

/*
 * The host's half of the frames on a vsock connection between the host and
 * hamn-init (design.md 7.2.1; guest/init/frame.h is the other half). Pure:
 * no input or output, no memory of its own, no clock, no locks; one thread at
 * a time uses one struct.
 *
 * Why frames: Virtualization stops moving anything for a VM while the host
 * leaves about 8 KiB unread in one of the VM's descriptors. So both ends always
 * read their vsock descriptor to the end, and tell the other how much more it
 * may send.
 *
 * A frame is a type byte, a length of three bytes, big endian, and as much
 * content:
 *   DATA    1 to 65536 bytes of the stream
 *   CREDIT  4 bytes, big endian: so many bytes of DATA were passed on, and so
 *           many more may be sent; never 0
 *   END     empty: this direction is over, all of it was sent
 *   RESET   empty: the connection is aborted
 * Each direction has a window, the content of DATA that may be sent before the
 * first CREDIT; no CREDIT may open it wider than it was at first. After END
 * come no DATA and no second END, but CREDIT does.
 */

#define SERVICE_FRAME_HEADER 4
#define SERVICE_FRAME_CREDIT_SIZE (SERVICE_FRAME_HEADER + 4)
#define SERVICE_FRAME_DATA_MAX 65536
#define SERVICE_FRAME_WINDOW_FROM_GUEST (256 * 1024)
#define SERVICE_FRAME_WINDOW_TO_GUEST (64 * 1024)

/* One connection, both directions. */
struct service_frames {
    /* What the guest sent. */
    uint8_t head[SERVICE_FRAME_CREDIT_SIZE]; /* of an unfinished frame */
    size_t head_length;
    size_t data_left;   /* content still to come of a DATA frame */
    size_t receivable;  /* what the guest may still send */
    size_t passed_on;   /* and was not told in a CREDIT yet */
    int ended;          /* END came */

    /* What the host sends. */
    size_t sendable;
};

void service_frames_init(struct service_frames *frames);

enum service_frame_event {
    SERVICE_FRAME_NONE,  /* everything given was taken */
    SERVICE_FRAME_DATA,  /* *data and *length: a piece of the stream, inside
                          * the bytes given; at least one byte */
    SERVICE_FRAME_END,
    SERVICE_FRAME_RESET, /* the last event; nothing after it counts */
    SERVICE_FRAME_ERROR, /* not a frame, or more than was allowed: the other
                          * end cannot be trusted, abort */
};

/*
 * The next event in the *left bytes at *at, which any fragmentation of the
 * stream may have produced; both advance over what was taken. CREDIT is
 * booked and not reported. Call it until it returns NONE; after RESET and
 * ERROR no more.
 */
enum service_frame_event service_frames_next(struct service_frames *frames,
                                             const uint8_t **at, size_t *left,
                                             const uint8_t **data,
                                             size_t *length);

/* length bytes of received DATA were passed on or thrown away. */
void service_frames_passed_on(struct service_frames *frames, size_t length);

/*
 * Writes the CREDIT frame that is due into out, and returns its size, or 0
 * when none is. A credit is due once a quarter of the window was passed on: a
 * frame for every small write would cost more than it moves, and the guest
 * still has the other three quarters. None is due after the guest's END.
 */
size_t service_frames_credit(struct service_frames *frames,
                             uint8_t out[SERVICE_FRAME_CREDIT_SIZE]);

/* How much one DATA frame may hold now; 0 until the guest gives credit. */
size_t service_frames_sendable(const struct service_frames *frames);
/* Writes the header for length bytes, 1 to service_frames_sendable(). */
void service_frames_data(struct service_frames *frames, size_t length,
                         uint8_t out[SERVICE_FRAME_HEADER]);
void service_frames_end(uint8_t out[SERVICE_FRAME_HEADER]);
void service_frames_reset(uint8_t out[SERVICE_FRAME_HEADER]);

#endif
