#ifndef HAMN_INIT_FRAME_GOLDEN_H
#define HAMN_INIT_FRAME_GOLDEN_H

/*
 * The connection frames of design 7.2.1 byte by byte, written down from its
 * text. test_init.c checks guest/init/frame.c against them and
 * tests/host/test_service_relay.c checks host/service/frame.c, so the two ends
 * cannot drift apart. No code here.
 */

#include <stddef.h>

static const unsigned char GOLDEN_DATA_65536[4] = { 1, 1, 0, 0 };
static const unsigned char GOLDEN_DATA_2748[4] = { 1, 0, 0x0a, 0xbc };
static const unsigned char GOLDEN_CREDIT_74565[8] = { 2, 0, 0, 4,
                                                      0, 1, 0x23, 0x45 };
static const unsigned char GOLDEN_CREDIT_17185[8] = { 2, 0, 0, 4,
                                                      0, 0, 0x43, 0x21 };
static const unsigned char GOLDEN_END[4] = { 3, 0, 0, 0 };
static const unsigned char GOLDEN_RESET[4] = { 4, 0, 0, 0 };

/* For a receiver that has sent 65536 bytes itself: "hello, world" in two
 * frames, a credit of 1 and one of 65535, END, RESET. */
static const unsigned char GOLDEN_STREAM[] = {
    1, 0, 0, 5, 'h', 'e', 'l', 'l', 'o',
    2, 0, 0, 4, 0, 0, 0, 1,
    1, 0, 0, 7, ',', ' ', 'w', 'o', 'r', 'l', 'd',
    3, 0, 0, 0,
    2, 0, 0, 4, 0, 0, 0xff, 0xff,
    4, 0, 0, 0,
};

/* The last byte completes the error, and not an earlier one.
 * The receiver has sent one byte itself. */
static const struct {
    const char *what;
    size_t length;
    unsigned char bytes[20];
} GOLDEN_MALFORMED[] = {
    { "type 0", 4, { 0, 0, 0, 0 } },
    { "type 5", 4, { 5, 0, 0, 0 } },
    { "type 255", 4, { 255, 0, 0, 1 } },
    { "text", 4, { 'G', 'E', 'T', ' ' } },
    { "empty DATA", 4, { 1, 0, 0, 0 } },
    { "DATA of 65537", 4, { 1, 1, 0, 1 } },
    { "DATA of 16 MiB", 4, { 1, 255, 255, 255 } },
    { "CREDIT without content", 4, { 2, 0, 0, 0 } },
    { "CREDIT of three bytes", 4, { 2, 0, 0, 3 } },
    { "CREDIT of five bytes", 4, { 2, 0, 0, 5 } },
    { "CREDIT of a large size", 4, { 2, 1, 0, 4 } },
    { "CREDIT of 0", 8, { 2, 0, 0, 4, 0, 0, 0, 0 } },
    { "CREDIT of 2 for 1", 8, { 2, 0, 0, 4, 0, 0, 0, 2 } },
    { "CREDIT of 4 GiB - 1", 8, { 2, 0, 0, 4, 255, 255, 255, 255 } },
    { "CREDIT twice", 16, { 2, 0, 0, 4, 0, 0, 0, 1, 2, 0, 0, 4, 0, 0, 0, 1 } },
    { "END with content", 4, { 3, 0, 0, 1 } },
    { "RESET with content", 4, { 4, 0, 0, 1 } },
    { "END twice", 8, { 3, 0, 0, 0, 3, 0, 0, 0 } },
    { "DATA after END", 8, { 3, 0, 0, 0, 1, 0, 0, 1 } },
};

#endif
