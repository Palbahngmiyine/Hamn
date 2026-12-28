#ifndef HAMN_HELPER_FRAME_GOLDEN_H
#define HAMN_HELPER_FRAME_GOLDEN_H

/*
 * The frames of the connection helper byte by byte, written down from
 * PROTOCOL.md and not produced by any code. test_helper.c checks
 * guest/helper/mux.c against them; the host's half must be checked against the
 * same bytes, so the two ends cannot drift apart. No code here.
 */

#include <stddef.h>

/* type, length (3), number (4), content */
static const unsigned char GOLDEN_DATA_65536[8] = { 1, 1, 0, 0, 0, 0, 0, 1 };
static const unsigned char GOLDEN_DATA_2748[8] = { 1, 0, 0x0a, 0xbc,
                                                   0x01, 0x23, 0x45, 0x67 };
static const unsigned char GOLDEN_CREDIT_17185[12] = { 2, 0, 0, 4, 0, 0, 0, 1,
                                                       0, 0, 0x43, 0x21 };
static const unsigned char GOLDEN_END[8] = { 3, 0, 0, 0, 0, 0, 0, 1 };
static const unsigned char GOLDEN_RESET[8] = { 4, 0, 0, 0, 0, 0, 0, 1 };
static const unsigned char GOLDEN_OPEN[8] = { 5, 0, 0, 0, 0, 0, 0, 1 };
static const unsigned char GOLDEN_OPEN_DB[10] = { 5, 0, 0, 2, 0, 0, 0, 1,
                                                  'd', 'b' };
static const unsigned char GOLDEN_OPENED[8] = { 6, 0, 0, 0, 0, 0, 0, 1 };
static const unsigned char GOLDEN_REFUSED_FAILED[9] = { 7, 0, 0, 1, 0, 0, 0, 1,
                                                        4 };
static const unsigned char GOLDEN_REFUSED_BUSY[9] = { 7, 0, 0, 1, 0, 0, 0, 1,
                                                      5 };
static const unsigned char GOLDEN_READY[8] = { 8, 0, 0, 0, 0, 0, 0, 0 };
static const unsigned char GOLDEN_ASK_PORTS[8] = { 9, 0, 0, 0, 0, 0, 0, 0 };
static const unsigned char GOLDEN_PORTS_80_8080[12] = { 9, 0, 0, 4, 0, 0, 0, 0,
                                                        0, 80, 0x1f, 0x90 };

/*
 * What a host may send to an inner helper whose connection 1 is open and has
 * sent 65536 bytes, and connection 2 is open too: "hello, world" for 1 around
 * "db" for 2, all credit for 1, END of 1, OPEN of 3, RESET of 2, and DATA for
 * the closed 2, which is dropped.
 */
static const unsigned char GOLDEN_STREAM[] = {
    1, 0, 0, 5, 0, 0, 0, 1, 'h', 'e', 'l', 'l', 'o',
    2, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 1,
    1, 0, 0, 2, 0, 0, 0, 2, 'd', 'b',
    1, 0, 0, 7, 0, 0, 0, 1, ',', ' ', 'w', 'o', 'r', 'l', 'd',
    3, 0, 0, 0, 0, 0, 0, 1,
    2, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0xff, 0xff,
    5, 0, 0, 0, 0, 0, 0, 3,
    4, 0, 0, 0, 0, 0, 0, 2,
    1, 0, 0, 3, 0, 0, 0, 2, 'o', 'l', 'd',
    9, 0, 0, 0, 0, 0, 0, 0,
};

/* Errors that the last byte completes, and not an earlier one. */
struct golden_malformed {
    const char *what;
    size_t length;
    unsigned char bytes[24];
};

/* For an inner helper. Connection 1 was reset; 2 is open and the helper has
 * sent one byte on it; 3 was opened and has no answer yet. */
static const struct golden_malformed GOLDEN_MALFORMED_INNER[] = {
    { "type 0", 8, { 0, 0, 0, 0, 0, 0, 0, 2 } },
    { "type 10", 8, { 10, 0, 0, 0, 0, 0, 0, 2 } },
    { "type 255", 8, { 255, 0, 0, 1, 0, 0, 0, 2 } },
    { "text", 8, { 'G', 'E', 'T', ' ', '/', ' ', 'H', 'T' } },
    { "empty DATA", 8, { 1, 0, 0, 0, 0, 0, 0, 2 } },
    { "DATA of 65537", 8, { 1, 1, 0, 1, 0, 0, 0, 2 } },
    { "DATA of 16 MiB", 8, { 1, 255, 255, 255, 0, 0, 0, 2 } },
    { "DATA of 65537 for a closed number", 8, { 1, 1, 0, 1, 0, 0, 0, 1 } },
    { "CREDIT without content", 8, { 2, 0, 0, 0, 0, 0, 0, 2 } },
    { "CREDIT of three bytes", 8, { 2, 0, 0, 3, 0, 0, 0, 2 } },
    { "CREDIT of five bytes", 8, { 2, 0, 0, 5, 0, 0, 0, 2 } },
    { "CREDIT of a large size", 8, { 2, 1, 0, 4, 0, 0, 0, 2 } },
    { "CREDIT of 0", 12, { 2, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 0 } },
    { "CREDIT of 0 for a closed number", 12,
      { 2, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 0 } },
    { "CREDIT of 2 for 1", 12, { 2, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 2 } },
    { "CREDIT of 4 GiB - 1", 12,
      { 2, 0, 0, 4, 0, 0, 0, 2, 255, 255, 255, 255 } },
    { "CREDIT twice", 24, { 2, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 1,
                            2, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 1 } },
    { "END with content", 8, { 3, 0, 0, 1, 0, 0, 0, 2 } },
    { "RESET with content", 8, { 4, 0, 0, 1, 0, 0, 0, 2 } },
    { "OPEN with content", 8, { 5, 0, 0, 1, 0, 0, 0, 4 } },
    { "END twice", 16, { 3, 0, 0, 0, 0, 0, 0, 2, 3, 0, 0, 0, 0, 0, 0, 2 } },
    { "DATA after END", 16, { 3, 0, 0, 0, 0, 0, 0, 2,
                              1, 0, 0, 1, 0, 0, 0, 2 } },
    { "DATA before OPENED", 8, { 1, 0, 0, 1, 0, 0, 0, 3 } },
    { "END before OPENED", 8, { 3, 0, 0, 0, 0, 0, 0, 3 } },
    { "CREDIT before OPENED", 12, { 2, 0, 0, 4, 0, 0, 0, 3, 0, 0, 0, 1 } },
    { "DATA for number 0", 8, { 1, 0, 0, 1, 0, 0, 0, 0 } },
    { "RESET for number 0", 8, { 4, 0, 0, 0, 0, 0, 0, 0 } },
    { "DATA for a number never opened", 8, { 1, 0, 0, 1, 0, 0, 0, 4 } },
    { "END for a number never opened", 8, { 3, 0, 0, 0, 0, 0, 0, 4 } },
    { "RESET for a number never opened", 8,
      { 4, 0, 0, 0, 255, 255, 255, 255 } },
    { "OPEN of number 0", 8, { 5, 0, 0, 0, 0, 0, 0, 0 } },
    { "OPEN of an open number", 8, { 5, 0, 0, 0, 0, 0, 0, 2 } },
    { "OPEN of a closed number", 8, { 5, 0, 0, 0, 0, 0, 0, 1 } },
    { "OPEN that leaves a number out", 8, { 5, 0, 0, 0, 0, 0, 0, 5 } },
    { "OPENED for an inner helper", 8, { 6, 0, 0, 0, 0, 0, 0, 3 } },
    { "REFUSED for an inner helper", 8, { 7, 0, 0, 1, 0, 0, 0, 3 } },
    { "READY from the host", 8, { 8, 0, 0, 0, 0, 0, 0, 0 } },
    { "PORTS with content", 8, { 9, 0, 0, 2, 0, 0, 0, 0 } },
    { "PORTS with a number", 8, { 9, 0, 0, 0, 0, 0, 0, 2 } },
};

/* For an outer helper. It has reset connection 1; 2 is open; 3 was asked for
 * and has no answer yet. */
static const struct golden_malformed GOLDEN_MALFORMED_OUTER[] = {
    { "OPEN from the host", 8, { 5, 0, 0, 0, 0, 0, 0, 4 } },
    { "PORTS for an outer helper", 8, { 9, 0, 0, 0, 0, 0, 0, 0 } },
    { "OPENED with content", 8, { 6, 0, 0, 1, 0, 0, 0, 3 } },
    { "OPENED twice", 8, { 6, 0, 0, 0, 0, 0, 0, 2 } },
    { "OPENED for a number never opened", 8, { 6, 0, 0, 0, 0, 0, 0, 4 } },
    { "REFUSED without a reason", 8, { 7, 0, 0, 0, 0, 0, 0, 3 } },
    { "REFUSED with two bytes", 8, { 7, 0, 0, 2, 0, 0, 0, 3 } },
    { "REFUSED with reason 0", 9, { 7, 0, 0, 1, 0, 0, 0, 3, 0 } },
    { "REFUSED with reason 6", 9, { 7, 0, 0, 1, 0, 0, 0, 3, 6 } },
    { "REFUSED with reason 6 for a closed number", 9,
      { 7, 0, 0, 1, 0, 0, 0, 1, 6 } },
    { "REFUSED after OPENED", 9, { 7, 0, 0, 1, 0, 0, 0, 2, 5 } },
    { "DATA before OPENED", 8, { 1, 0, 0, 1, 0, 0, 0, 3 } },
    { "RESET before OPENED", 8, { 4, 0, 0, 0, 0, 0, 0, 3 } },
};

#endif
