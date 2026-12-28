/*
 * Contract tests for the parts of the connection helper (guest/helper) that
 * need no second process: frames, numbers, windows, probing, the list of open
 * ports and the sockets. Expected values come from PROTOCOL.md and design
 * 17.3, not from running this code.
 *
 *   test_helper [SEED]   repeats the random parts of an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#include "helper/mux.h"
#include "helper/probe.h"
#include "tests/helper_frame_golden.h"

/* local.c itself, so that its calls can be watched. */
static int watched_connect(int fd, const struct sockaddr *address,
                           socklen_t size);
static int watched_listen(int fd, int backlog);
static int watched_setsockopt(int fd, int level, int option, const void *value,
                              socklen_t size);
#define connect watched_connect
#define listen watched_listen
#define setsockopt watched_setsockopt
#include "helper/local.c"
#undef connect
#undef listen
#undef setsockopt

static int failures;
static uint64_t random_state;

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d: %s\n", __FILE__, __LINE__,          \
                    #condition);                                             \
            failures++;                                                      \
        }                                                                    \
    } while (0)

/* splitmix64: small, seedable and the same on every platform. */
static uint64_t random_next(void)
{
    uint64_t z = random_state += UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ z >> 30) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ z >> 27) * UINT64_C(0x94d049bb133111eb);
    return z ^ z >> 31;
}

static size_t random_below(size_t limit)
{
    return (size_t)(random_next() % limit);
}

/* ---- frames ---- */

/* The first event of LENGTH bytes; *LEFT says how many it did not need. */
static enum mux_event feed(struct mux *mux, const void *bytes, size_t length,
                           struct mux_piece *piece, size_t *left)
{
    const char *input = bytes;
    size_t rest = length;
    enum mux_event event = mux_read(mux, &input, &rest, piece);
    if (left)
        *left = rest;
    return event;
}

static enum mux_event host_says(struct mux *mux, int type, uint32_t number,
                                size_t length, uint32_t value,
                                struct mux_piece *piece)
{
    unsigned char frame[12] = {
        (unsigned char)type, (unsigned char)(length >> 16),
        (unsigned char)(length >> 8), (unsigned char)length,
        (unsigned char)(number >> 24), (unsigned char)(number >> 16),
        (unsigned char)(number >> 8), (unsigned char)number };
    size_t content = type == 1 ? 0 : length;
    if (type == 7)
        frame[8] = (unsigned char)value;
    if (type == 2)
        for (int i = 0; i < 4; i++)
            frame[8 + i] = (unsigned char)(value >> (24 - 8 * i));
    return feed(mux, frame, 8 + content, piece, NULL);
}

/* What the mux has to say now is exactly BYTES. */
static int says(struct mux *mux, const unsigned char *bytes, size_t length)
{
    static unsigned char out[64 * 1024];
    size_t size = mux_control(mux, out, sizeof(out));
    return size == length && memcmp(out, bytes, length) == 0;
}
#define SAYS(mux, golden) says(mux, golden, sizeof(golden))
#define SAYS_NOTHING(mux) says(mux, NULL, 0)

/* An inner mux whose connection NUMBER, the next one, is open. */
static int open_inner(struct mux *mux, uint32_t number)
{
    struct mux_piece piece = { .place = -1 };
    unsigned char out[MUX_CONTROL_MAX];
    while (mux_control(mux, out, sizeof(out)) > 0)
        ; /* what is due from before */
    CHECK(host_says(mux, 5, number, 0, 0, &piece) == MUX_GOT_OPEN);
    mux_opened(mux, piece.place);
    CHECK(mux_control(mux, out, sizeof(out)) == 8 && out[0] == 6);
    return piece.place;
}

static int ask_outer(struct mux *mux, const char *name)
{
    unsigned char out[MUX_CONTROL_MAX];
    int place = mux_ask(mux, name);
    CHECK(mux_control(mux, out, sizeof(out)) == 8 + strlen(name) &&
          out[0] == 5);
    return place;
}

static void test_golden_output(void)
{
    static struct mux mux;
    struct mux_piece piece;
    unsigned char out[MUX_HEADER];
    CHECK(FRAME_WINDOW_IN == 65536 && FRAME_WINDOW_OUT == 262144);

    mux_init(&mux, MUX_INNER);
    CHECK(SAYS_NOTHING(&mux));
    mux_ready(&mux);
    CHECK(SAYS(&mux, GOLDEN_READY));
    CHECK(feed(&mux, GOLDEN_OPEN, 8, &piece, NULL) == MUX_GOT_OPEN);
    CHECK(SAYS_NOTHING(&mux) && mux_room(&mux, piece.place) == 0);
    mux_opened(&mux, piece.place);
    CHECK(mux_room(&mux, piece.place) == 0); /* not before OPENED is out */
    CHECK(SAYS(&mux, GOLDEN_OPENED));
    CHECK(mux_room(&mux, piece.place) == 65536);
    mux_data(&mux, piece.place, 65536, out);
    CHECK(memcmp(out, GOLDEN_DATA_65536, 8) == 0);
    mux_end(&mux, piece.place);
    CHECK(mux_room(&mux, piece.place) == 0);
    CHECK(SAYS(&mux, GOLDEN_END) && SAYS_NOTHING(&mux));

    mux_init(&mux, MUX_INNER);
    mux_reset(&mux, open_inner(&mux, 1));
    CHECK(SAYS(&mux, GOLDEN_RESET) && SAYS_NOTHING(&mux));

    mux_init(&mux, MUX_INNER);
    CHECK(feed(&mux, GOLDEN_OPEN, 8, &piece, NULL) == MUX_GOT_OPEN);
    mux_refuse(&mux, piece.place, MUX_FAILED);
    CHECK(SAYS(&mux, GOLDEN_REFUSED_FAILED) && SAYS_NOTHING(&mux));

    mux_init(&mux, MUX_INNER);
    struct port_set ports = { .ports = { 80, 8080 }, .count = 2 };
    CHECK(feed(&mux, GOLDEN_ASK_PORTS, 8, &piece, NULL) == MUX_GOT_PORTS);
    mux_ports(&mux, &ports);
    CHECK(SAYS(&mux, GOLDEN_PORTS_80_8080) && SAYS_NOTHING(&mux));
    /* Again, and nothing is open. */
    CHECK(feed(&mux, GOLDEN_ASK_PORTS, 8, &piece, NULL) == MUX_GOT_PORTS);
    ports.count = 0;
    mux_ports(&mux, &ports);
    CHECK(SAYS(&mux, GOLDEN_ASK_PORTS)); /* the same eight bytes */

    mux_init(&mux, MUX_OUTER);
    int place = mux_ask(&mux, "db");
    CHECK(SAYS(&mux, GOLDEN_OPEN_DB) && mux_room(&mux, place) == 0);
    CHECK(feed(&mux, GOLDEN_OPENED, 8, &piece, NULL) == MUX_GOT_OPENED);
    CHECK(piece.place == place && mux_room(&mux, place) == 65536);

    /* A number of four bytes, and a length of two. */
    mux_init(&mux, MUX_INNER);
    mux.last_number = 0x01234566;
    mux_data(&mux, open_inner(&mux, 0x01234567), 2748, out);
    CHECK(memcmp(out, GOLDEN_DATA_2748, 8) == 0);
}

/* The golden stream cut in two at every place, and one byte at a time. */
static void test_golden_stream(void)
{
    static struct mux mux;
    for (size_t cut = 0; cut <= sizeof(GOLDEN_STREAM); cut++) {
        char text[2][32] = { "", "" }, order[32] = "";
        unsigned char out[MUX_HEADER];
        mux_init(&mux, MUX_INNER);
        int one = open_inner(&mux, 1), two = open_inner(&mux, 2);
        mux_data(&mux, one, 65536, out);
        for (size_t at = 0, size; at < sizeof(GOLDEN_STREAM); at += size) {
            size = cut == 0 ? 1 : at == 0 ? cut : sizeof(GOLDEN_STREAM) - cut;
            const char *input = (const char *)GOLDEN_STREAM + at;
            size_t left = size;
            struct mux_piece piece;
            enum mux_event event;
            while ((event = mux_read(&mux, &input, &left, &piece)) !=
                   MUX_NONE) {
                if (event == MUX_GOT_DATA) {
                    CHECK(piece.place == one || piece.place == two);
                    strncat(text[piece.place == two], piece.data, piece.length);
                    continue;
                }
                strcat(order, event == MUX_GOT_END && piece.place == one ? "E"
                              : event == MUX_GOT_OPEN                    ? "O"
                              : event == MUX_GOT_RESET &&
                                        piece.place == two               ? "R"
                              : event == MUX_GOT_PORTS                   ? "P"
                                                                         : "?");
                if (event == MUX_ERROR)
                    break;
            }
        }
        CHECK(strcmp(text[0], "hello, world") == 0 &&
              strcmp(text[1], "db") == 0);
        CHECK(strcmp(order, "EORP") == 0);
        CHECK(mux.connections[one].in_flight == 0);
    }
}

static void check_malformed(enum mux_role role,
                            const struct golden_malformed *cases, size_t count)
{
    static struct mux ready, mux;
    unsigned char out[256];
    struct mux_piece piece;
    mux_init(&ready, role);
    if (role == MUX_INNER) {
        mux_reset(&ready, open_inner(&ready, 1));
        mux_data(&ready, open_inner(&ready, 2), 1, out);
        CHECK(host_says(&ready, 5, 3, 0, 0, &piece) == MUX_GOT_OPEN);
    } else {
        mux_reset(&ready, ask_outer(&ready, "db"));
        (void)mux_control(&ready, out, sizeof(out));
        ask_outer(&ready, "db");
        CHECK(host_says(&ready, 6, 2, 0, 0, &piece) == MUX_GOT_OPENED);
        ask_outer(&ready, "db");
    }
    for (size_t i = 0; i < count; i++) {
        size_t at = 0;
        mux = ready;
        for (; at < cases[i].length; at++) {
            const char *input = (const char *)cases[i].bytes + at;
            size_t left = 1;
            enum mux_event event;
            while ((event = mux_read(&mux, &input, &left, &piece)) > MUX_NONE)
                ;
            if (event == MUX_ERROR)
                break;
        }
        if (at != cases[i].length - 1) {
            fprintf(stderr, "FAIL: %s: error at byte %zu\n", cases[i].what, at);
            failures++;
        }
    }
}

static void test_malformed_frames(void)
{
    check_malformed(MUX_INNER, GOLDEN_MALFORMED_INNER,
                    sizeof(GOLDEN_MALFORMED_INNER) /
                        sizeof(GOLDEN_MALFORMED_INNER[0]));
    check_malformed(MUX_OUTER, GOLDEN_MALFORMED_OUTER,
                    sizeof(GOLDEN_MALFORMED_OUTER) /
                        sizeof(GOLDEN_MALFORMED_OUTER[0]));
}

/* The windows to the byte, for each connection by itself, and when a credit is
 * due. */
static void test_windows(void)
{
    static struct mux mux, full;
    static const char zeros[65536];
    struct mux_piece piece;
    unsigned char out[MUX_HEADER];
    mux_init(&mux, MUX_INNER);
    int one = open_inner(&mux, 1), two = open_inner(&mux, 2);
    for (int i = 0; i < 2; i++) {
        CHECK(host_says(&mux, 1, 1, 32768, 0, &piece) == MUX_NONE);
        CHECK(feed(&mux, zeros, 32768, &piece, NULL) == MUX_GOT_DATA &&
              piece.place == one && piece.length == 32768);
    }
    full = mux;
    CHECK(host_says(&full, 1, 1, 1, 0, &piece) == MUX_ERROR);
    CHECK(host_says(&mux, 1, 2, 65536, 0, &piece) == MUX_NONE);
    CHECK(feed(&mux, zeros, 65536, &piece, NULL) == MUX_GOT_DATA &&
          piece.place == two);
    mux_delivered(&mux, one, 16383);
    CHECK(SAYS_NOTHING(&mux));
    mux_delivered(&mux, one, 802);
    CHECK(SAYS(&mux, GOLDEN_CREDIT_17185) && SAYS_NOTHING(&mux));
    full = mux;
    CHECK(host_says(&full, 1, 1, 17186, 0, &piece) == MUX_ERROR);
    CHECK(host_says(&mux, 1, 1, 17185, 0, &piece) == MUX_NONE);
    CHECK(feed(&mux, zeros, 17185, &piece, NULL) == MUX_GOT_DATA);

    for (int i = 0; i < 4; i++) {
        CHECK(mux_room(&mux, one) == 65536);
        mux_data(&mux, one, 65536, out);
    }
    CHECK(mux_room(&mux, one) == 0 && mux_room(&mux, two) == 65536);
    CHECK(host_says(&mux, 2, 1, 4, 1, &piece) == MUX_NONE);
    CHECK(mux_room(&mux, one) == 1);

    /* No CREDIT after the host's END, however much is passed on. */
    CHECK(host_says(&mux, 3, 1, 0, 0, &piece) == MUX_GOT_END);
    mux_delivered(&mux, one, 65536);
    CHECK(SAYS_NOTHING(&mux));
}

/* What was under way when a number was closed. */
static void test_late_frames(void)
{
    static struct mux mux;
    struct mux_piece piece;
    unsigned char out[256];
    size_t left;
    mux_init(&mux, MUX_INNER);
    int place = open_inner(&mux, 1);

    /* Reset in the middle of a DATA frame, and the place given away at once:
     * the rest of the frame does not reach the new connection. */
    CHECK(host_says(&mux, 1, 1, 10, 0, &piece) == MUX_NONE);
    CHECK(feed(&mux, "abcde", 5, &piece, NULL) == MUX_GOT_DATA);
    mux_reset(&mux, place);
    CHECK(feed(&mux, "fghij", 5, &piece, &left) == MUX_NONE && left == 0);
    CHECK(open_inner(&mux, 2) == place);

    CHECK(host_says(&mux, 1, 1, 4, 0, &piece) == MUX_NONE);
    CHECK(feed(&mux, "late", 4, &piece, &left) == MUX_NONE && left == 0);
    CHECK(host_says(&mux, 2, 1, 4, 77, &piece) == MUX_NONE);
    CHECK(host_says(&mux, 3, 1, 0, 0, &piece) == MUX_NONE);
    CHECK(host_says(&mux, 4, 1, 0, 0, &piece) == MUX_NONE);
    CHECK(SAYS_NOTHING(&mux));
    CHECK(host_says(&mux, 4, 2, 0, 0, &piece) == MUX_GOT_RESET &&
          piece.place == place);
    CHECK(host_says(&mux, 4, 2, 0, 0, &piece) == MUX_NONE);

    /* The host gives up before it is told: nothing more is said. */
    CHECK(host_says(&mux, 5, 3, 0, 0, &piece) == MUX_GOT_OPEN);
    mux_refuse(&mux, piece.place, MUX_FAILED);
    CHECK(host_says(&mux, 4, 3, 0, 0, &piece) == MUX_NONE);
    CHECK(SAYS_NOTHING(&mux));
    CHECK(host_says(&mux, 5, 4, 0, 0, &piece) == MUX_GOT_OPEN);
    CHECK(host_says(&mux, 4, 4, 0, 0, &piece) == MUX_GOT_RESET);
    CHECK(SAYS_NOTHING(&mux));

    /* The app gives up; the host's answer, either one, crosses the RESET. */
    mux_init(&mux, MUX_OUTER);
    for (uint32_t number = 1; number <= 2; number++) {
        mux_reset(&mux, ask_outer(&mux, "db"));
        CHECK(mux_control(&mux, out, sizeof(out)) == 8 && out[0] == 4);
        CHECK(host_says(&mux, number == 1 ? 6 : 7, number, number == 1 ? 0 : 1,
                        MUX_BUSY, &piece) == MUX_NONE);
    }
    /* It gives up before OPEN was written: the number is not spent. */
    mux_reset(&mux, mux_ask(&mux, "db"));
    CHECK(SAYS_NOTHING(&mux) && mux.last_number == 2);
}

/* When a number is closed, and when its place is free. */
static void test_ends(void)
{
    static struct mux mux;
    struct mux_piece piece;
    unsigned char out[256];
    static const char zeros[65536];
    for (int host_first = 0; host_first < 2; host_first++) {
        mux_init(&mux, MUX_INNER);
        int place = open_inner(&mux, 1);
        CHECK(host_says(&mux, 1, 1, 20000, 0, &piece) == MUX_NONE);
        CHECK(feed(&mux, zeros, 20000, &piece, NULL) == MUX_GOT_DATA);
        if (host_first)
            CHECK(host_says(&mux, 3, 1, 0, 0, &piece) == MUX_GOT_END);
        CHECK(!mux_over(&mux, place));
        if (host_first) { /* the other direction keeps flowing */
            CHECK(mux_room(&mux, place) == 65536);
            mux_data(&mux, place, 65536, out);
            CHECK(host_says(&mux, 2, 1, 4, 65536, &piece) == MUX_NONE);
        }
        mux_end(&mux, place);
        CHECK(SAYS(&mux, GOLDEN_END));
        if (!host_first) { /* and so does this one, with its credit */
            mux_delivered(&mux, place, 20000);
            CHECK(mux_control(&mux, out, sizeof(out)) == 12 && out[0] == 2);
            CHECK(host_says(&mux, 3, 1, 0, 0, &piece) == MUX_GOT_END);
        }
        CHECK(mux_over(&mux, place));
        /* Closed for the host, whose frames would be late now, while the place
         * is still held for the last bytes. */
        CHECK(host_says(&mux, 4, 1, 0, 0, &piece) == MUX_NONE);
        CHECK(mux.connections[place].stage == MUX_OPEN);
        CHECK(open_inner(&mux, 2) != place);
        mux_release(&mux, place);
        CHECK(open_inner(&mux, 3) == place);
        CHECK(SAYS_NOTHING(&mux));
    }
    /* RESET may follow END while the host still sends. */
    mux_init(&mux, MUX_INNER);
    int place = open_inner(&mux, 1);
    mux_end(&mux, place);
    CHECK(SAYS(&mux, GOLDEN_END));
    mux_reset(&mux, place);
    CHECK(SAYS(&mux, GOLDEN_RESET));
}

/* Every place taken, and a host that does not listen. */
static void test_places(void)
{
    static struct mux mux, copy;
    static unsigned char out[64 * 1024];
    struct mux_piece piece;
    mux_init(&mux, MUX_INNER);
    CHECK(MUX_PLACES > INIT_CONNECTIONS_MAX);
    uint32_t number = 1;
    for (; number <= MUX_PLACES; number++)
        CHECK(host_says(&mux, 5, number, 0, 0, &piece) == MUX_GOT_OPEN);
    CHECK(mux_full(&mux));
    copy = mux;
    for (; number <= 2 * MUX_PLACES; number++)
        CHECK(host_says(&copy, 5, number, 0, 0, &piece) == MUX_NONE);
    CHECK(host_says(&copy, 5, number, 0, 0, &piece) == MUX_ERROR);
    /* The worst case fits: every place refused on top of that. */
    for (int i = 0; i < MUX_PLACES; i++)
        mux_refuse(&copy, i, MUX_FAILED);
    size_t busy = 0, failed = 0, length;
    unsigned char *seen = calloc(1, 2 * MUX_PLACES + 1);
    while ((length = mux_control(&copy, out, 100)) > 0) { /* a little room */
        CHECK(length <= 100 && length % 9 == 0);
        for (size_t at = 0; at < length; at += 9) {
            size_t n = (size_t)out[at + 6] << 8 | out[at + 7];
            CHECK(out[at] == 7 && n >= 1 && n <= 2 * MUX_PLACES && !seen[n]);
            seen[n] = 1;
            busy += out[at + 8] == MUX_BUSY;
            failed += out[at + 8] == MUX_FAILED;
        }
    }
    free(seen);
    CHECK(busy == MUX_PLACES && failed == MUX_PLACES);
    CHECK(!mux_full(&copy) &&
          host_says(&copy, 5, number, 0, 0, &piece) == MUX_GOT_OPEN);
    /* Too little room for any frame: nothing is lost. */
    mux_opened(&mux, 0);
    CHECK(mux_control(&mux, out, MUX_CONTROL_MAX - 1) == 0);
    CHECK(SAYS(&mux, GOLDEN_OPENED));

    static const unsigned char refused[9] = { 7, 0, 0, 1, 0, 0, 1, 1, 5 };
    CHECK(host_says(&mux, 5, MUX_PLACES + 1, 0, 0, &piece) == MUX_NONE);
    CHECK(SAYS(&mux, refused));

    mux_init(&mux, MUX_OUTER);
    for (int i = 0; i < MUX_PLACES; i++)
        CHECK(mux_ask(&mux, "db") == i);
    CHECK(mux_full(&mux) && mux_ask(&mux, "db") == -1);
}

/* The host may count on it: without an answer from it there are never more
 * numbers than places, however fast apps come and give up. */
static void test_unanswered_numbers(void)
{
    static struct mux mux;
    static unsigned char out[MUX_CONTROL_MAX + 40];
    int unanswered = 0, most = 0, asked = 0;
    mux_init(&mux, MUX_OUTER);
    for (int step = 0; asked < 5000; step++) {
        for (int i = 0; i < 40; i++)
            if (random_below(3) && !mux_full(&mux))
                asked += mux_ask(&mux, "db") >= 0;
        if (step % 100 == 99)
            for (int i = 0; i < MUX_PLACES; i++)
                if (mux.connections[i].stage != MUX_FREE)
                    mux_reset(&mux, i);
        size_t length = mux_control(&mux, out, sizeof(out));
        for (size_t at = 0; at < length; at += 8 + (size_t)out[at + 3]) {
            unanswered += out[at] == 5 ? 1 : -1;
            CHECK(out[at] == 5 || out[at] == 4);
            most = unanswered > most ? unanswered : most;
        }
    }
    CHECK(most == MUX_PLACES);
}

static void test_last_number(void)
{
    static struct mux mux;
    struct mux_piece piece;
    unsigned char out[MUX_CONTROL_MAX];
    mux_init(&mux, MUX_INNER);
    mux.last_number = UINT32_MAX - 1;
    CHECK(host_says(&mux, 5, UINT32_MAX, 0, 0, &piece) == MUX_GOT_OPEN);
    CHECK(host_says(&mux, 5, 0, 0, 0, &piece) == MUX_ERROR);
    mux_init(&mux, MUX_OUTER);
    mux.last_number = UINT32_MAX - 1;
    ask_outer(&mux, "db");
    CHECK(!mux.worn_out);
    mux_ask(&mux, "db");
    CHECK(mux_control(&mux, out, sizeof(out)) == 0 && mux.worn_out);
}

/* Any bytes at all: never more content than the window, never a wild pointer,
 * and an answer to every call. Mostly frames, some of them damaged. */
static void test_random_frames(void)
{
    static unsigned char bytes[200000];
    static struct mux mux;
    int errors = 0, clean = 0;
    for (int round = 0; round < 2000; round++) {
        enum mux_role role = random_below(2) ? MUX_INNER : MUX_OUTER;
        size_t used = 0, content[MUX_PLACES] = { 0 }, at = 0;
        uint32_t opened = 1 + (uint32_t)random_below(4);
        unsigned char out[512];
        struct mux_piece piece;
        mux_init(&mux, role);
        for (uint32_t i = 1; i <= opened; i++) {
            if (role == MUX_INNER)
                open_inner(&mux, i);
            else
                ask_outer(&mux, "db");
            if (role == MUX_OUTER && random_below(4))
                CHECK(host_says(&mux, 6, i, 0, 0, &piece) == MUX_GOT_OPENED);
        }
        while (used < 60000 && random_below(12)) {
            size_t type = random_below(9) ? 1 + random_below(2)
                                          : random_below(11);
            size_t size = type == 1 ? 1 + random_below(9000)
                                    : type == 2 ? 4 : type == 7 ? 1 : 0;
            uint32_t number = type == 5 ? opened + 1 + !random_below(8)
                                        : 1 + (uint32_t)random_below(opened);
            if (type == 9)
                number = 0;
            if (!random_below(40))
                size = random_below(70000);
            if (!random_below(60))
                number = (uint32_t)random_next();
            const unsigned char head[8] = { (unsigned char)type,
                (unsigned char)(size >> 16), (unsigned char)(size >> 8),
                (unsigned char)size, (unsigned char)(number >> 24),
                (unsigned char)(number >> 16), (unsigned char)(number >> 8),
                (unsigned char)number };
            memcpy(bytes + used, head, 8);
            memset(bytes + used + 8, 0, size);
            if (type == 7)
                bytes[used + 8] = (unsigned char)random_below(7);
            if (type == 2)
                bytes[used + 11] = (unsigned char)random_below(3);
            opened += type == 5 && role == MUX_INNER;
            used += 8 + size;
        }
        for (int i = 0; i < MUX_PLACES; i++)
            if (mux_room(&mux, i) > 0)
                mux_data(&mux, i, 1 + random_below(200), out);
        enum mux_event event = MUX_NONE;
        while (at < used && event != MUX_ERROR) {
            size_t part = 1 + random_below(random_below(2) ? 5 : 9000);
            size_t left = part < used - at ? part : used - at;
            char *exact = malloc(left); /* for the sanitizer */
            memcpy(exact, bytes + at, left);
            at += left;
            const char *input = exact, *end = exact + left;
            while ((event = mux_read(&mux, &input, &left, &piece)) >
                   MUX_NONE) {
                if (event != MUX_GOT_PORTS)
                    CHECK(piece.place >= 0 && piece.place < MUX_PLACES);
                if (event == MUX_GOT_OPEN)
                    content[piece.place] = 0;
                if (event != MUX_GOT_DATA)
                    continue;
                CHECK(piece.length > 0 && piece.data >= exact &&
                      piece.data + piece.length <= end);
                content[piece.place] += piece.length;
                CHECK(content[piece.place] <= 65536);
            }
            CHECK(event == MUX_ERROR || left == 0);
            free(exact);
        }
        errors += event == MUX_ERROR;
        clean += event != MUX_ERROR;
        for (int i = 0; i < MUX_PLACES; i++)
            CHECK(mux.connections[i].in_flight <= 262144);
    }
    CHECK(errors > 300 && clean > 300);
}

/* ---- a conversation ---- */

/*
 * Both ends at random: the mux as an inner or an outer helper, and a host that
 * is written here from PROTOCOL.md. Bytes cross in pieces of any size and with any delay,
 * so ends, resets and answers cross each other in every order. Checked: every
 * connection delivers exactly the bytes that were sent before its end or
 * reset, and both ends agree on what is closed.
 */
#define LINE_CAPACITY (4 * 1024 * 1024)
#define TALKS 400

struct line {              /* one direction of the stream */
    unsigned char *bytes;
    size_t written, read;
};

struct talk {              /* one number, as the host sees it */
    int state;             /* 0 not opened, 1 asked, 2 open, 3 closed */
    int refused, reset;    /* by either side */
    int sent_end, got_end;
    size_t sent, got;      /* content */
    size_t may_send, may_get, owed;
    /* and what the helper's local side saw and did */
    int place;             /* -1: gone, or outer: OPEN is not written yet */
    size_t local_got, local_sent;
    int local_got_end, local_ended;
};

static struct line to_helper, to_host;
static struct talk talks[TALKS + 1];
static int outer;          /* the role of the mux in this round */

static unsigned char pattern(uint32_t number, int side, size_t at)
{
    return (unsigned char)(at * 131 + at / 257 + number * 29 +
                           (size_t)side * 77);
}

static void put_frame(int type, uint32_t number, size_t length)
{
    unsigned char *out = to_helper.bytes + to_helper.written;
    if (to_helper.written + 8 + length > LINE_CAPACITY)
        abort();
    out[0] = (unsigned char)type;
    out[1] = (unsigned char)(length >> 16);
    out[2] = (unsigned char)(length >> 8);
    out[3] = (unsigned char)length;
    out[4] = out[5] = 0;
    out[6] = (unsigned char)(number >> 8);
    out[7] = (unsigned char)number;
    to_helper.written += 8 + length;
}

static void host_acts(uint32_t number)
{
    struct talk *t = &talks[number];
    unsigned char *content = to_helper.bytes + to_helper.written + 8;
    if (t->state == 1 && outer && !random_below(6)) {
        t->refused = !random_below(8);
        content[0] = (unsigned char)(1 + random_below(5));
        put_frame(t->refused ? 7 : 6, number, (size_t)t->refused);
        t->state = t->refused ? 3 : 2;
        return;
    } else if (t->state == 1 && !outer && !random_below(30)) {
        put_frame(4, number, 0);
        t->state = 3;
        t->reset = 1;
    }
    if (t->state != 2)
        return;
    size_t size = 1 + random_below(random_below(3) ? 300 : 20000);
    switch (random_below(12)) {
    case 0:
        if (!t->sent_end && t->sent > 40000) {
            put_frame(3, number, 0);
            t->sent_end = 1;
        }
        break;
    case 1:
        if (!random_below(100)) {
            put_frame(4, number, 0);
            t->state = 3;
            t->reset = 1;
        }
        break;
    case 2:
        if (t->owed > 0 && !t->got_end) {
            for (int i = 0; i < 4; i++)
                content[i] = (unsigned char)(t->owed >> (24 - 8 * i));
            put_frame(2, number, 4);
            t->may_get += t->owed;
            t->owed = 0;
        }
        break;
    default:
        if (size > t->may_send)
            size = t->may_send;
        if (t->sent_end || size == 0)
            break;
        for (size_t i = 0; i < size; i++)
            content[i] = pattern(number, 0, t->sent + i);
        put_frame(1, number, size);
        t->sent += size;
        t->may_send -= size;
    }
    if (t->sent_end && t->got_end)
        t->state = 3;
}

/* Takes the whole frames that arrived at the host up to UNTIL. */
static void host_hears(size_t until)
{
    while (until - to_host.read >= 8) {
        const unsigned char *in = to_host.bytes + to_host.read;
        size_t length = (size_t)in[1] << 16 | (size_t)in[2] << 8 | in[3];
        uint32_t number = (uint32_t)in[6] << 8 | in[7];
        if (until - to_host.read < 8 + length)
            return;
        to_host.read += 8 + length;
        CHECK(number >= 1 && number <= TALKS &&
              (talks[number].state != 0) != (outer && in[0] == 5));
        struct talk *t = &talks[number];
        if (outer && in[0] == 5) {
            CHECK(length == 2 && memcmp(in + 8, "db", 2) == 0 &&
                  (number == 1 || talks[number - 1].state != 0));
            t->state = 1;
            continue;
        }
        if (t->state == 3)
            continue; /* late */
        size_t credit = 0;
        switch (in[0]) {
        case 1:
            CHECK(t->state == 2 && !t->got_end && length <= t->may_get);
            for (size_t i = 0; i < length; i++)
                if (in[8 + i] != pattern(number, 1, t->got + i)) {
                    CHECK(!"the helper's bytes arrive unchanged");
                    break;
                }
            t->got += length;
            t->may_get -= length;
            t->owed += length;
            break;
        case 2:
            for (int i = 0; i < 4; i++)
                credit = credit << 8 | in[8 + i];
            t->may_send += credit;
            /* It may cross the END that this host sent. */
            CHECK(t->state == 2 && credit > 0 && t->may_send <= 65536);
            break;
        case 3:
            CHECK(t->state == 2 && !t->got_end);
            t->got_end = 1;
            break;
        case 4:
            CHECK(t->state == 2 || outer);
            t->reset = 1;
            t->state = 3;
            break;
        case 6:
            CHECK(t->state == 1 && !outer);
            t->state = 2;
            break;
        case 7:
            CHECK(t->state == 1 && !outer && length == 1 &&
                  in[8] == MUX_FAILED);
            t->refused = 1;
            t->state = 3;
            break;
        default:
            CHECK(!"a type that this helper sends");
        }
        if (t->sent_end && t->got_end)
            t->state = 3;
    }
}

static uint32_t talk_at(const uint32_t *numbers, const struct mux_piece *piece)
{
    uint32_t number = numbers[piece->place];
    CHECK(number > 0 && talks[number].place == piece->place);
    return number;
}

static void helper_hears(struct mux *mux, uint32_t *numbers, size_t length)
{
    const char *input = (const char *)to_helper.bytes + to_helper.read;
    static uint32_t last;
    struct mux_piece piece;
    enum mux_event event;
    uint32_t number;
    if (to_helper.read == 0)
        last = 0;
    to_helper.read += length;
    while ((event = mux_read(mux, &input, &length, &piece)) != MUX_NONE) {
        switch (event) {
        case MUX_GOT_OPEN:
            number = numbers[piece.place] = ++last;
            talks[number].place = piece.place;
            if (random_below(20)) {
                mux_opened(mux, piece.place);
            } else {
                mux_refuse(mux, piece.place, MUX_FAILED);
                talks[number].place = -1;
            }
            break;
        case MUX_GOT_DATA:
            number = talk_at(numbers, &piece);
            CHECK(!talks[number].local_got_end);
            for (size_t i = 0; i < piece.length; i++)
                if ((unsigned char)piece.data[i] !=
                    pattern(number, 0, talks[number].local_got + i)) {
                    CHECK(!"the host's bytes arrive unchanged");
                    break;
                }
            talks[number].local_got += piece.length;
            break;
        case MUX_GOT_END:
            talks[talk_at(numbers, &piece)].local_got_end = 1;
            break;
        case MUX_GOT_OPENED:
            CHECK(outer && talk_at(numbers, &piece));
            break;
        case MUX_GOT_REFUSED:
            CHECK(outer);
            talks[talk_at(numbers, &piece)].place = -1;
            break;
        case MUX_GOT_RESET:
            talks[talk_at(numbers, &piece)].place = -1;
            break;
        default:
            CHECK(!"an event that this host causes");
            return;
        }
    }
}

static void helper_acts(struct mux *mux, uint32_t number, size_t *undelivered)
{
    struct talk *t = &talks[number];
    if (outer && t->place >= 0 &&
        mux->connections[t->place].stage == MUX_ASKED && !random_below(100)) {
        mux_reset(mux, t->place); /* the app does not wait for the answer */
        t->place = -1;
        t->reset = 1;
    }
    if (t->place < 0 || mux->connections[t->place].stage != MUX_OPEN)
        return;
    size_t pending = t->local_got - undelivered[number];
    if (pending > 0 && random_below(2)) { /* here: what was passed on so far */
        size_t part = 1 + random_below(pending);
        mux_delivered(mux, t->place, part);
        undelivered[number] += part;
    }
    size_t size = mux_room(mux, t->place);
    if (size > 0 && random_below(3)) {
        size = 1 + random_below(size < 9000 ? size : 9000);
        unsigned char *out = to_host.bytes + to_host.written;
        if (to_host.written + 8 + size > LINE_CAPACITY)
            abort();
        mux_data(mux, t->place, size, out);
        for (size_t i = 0; i < size; i++)
            out[8 + i] = pattern(number, 1, t->local_sent + i);
        t->local_sent += size;
        to_host.written += 8 + size;
    }
    if (!t->local_ended && t->local_sent > 60000 && !random_below(6)) {
        mux_end(mux, t->place);
        t->local_ended = 1;
    } else if (!random_below(800)) {
        /* The host may have closed the number by then, and never know. */
        mux_reset(mux, t->place);
        t->place = -1;
        t->reset = 1;
    }
}

/* An app connects, and sometimes gives up before OPEN is written: then the
 * host never hears of it. */
static void app_comes(struct mux *mux)
{
    int place = mux_ask(mux, "db");
    CHECK(place >= 0);
    if (!random_below(4))
        mux_reset(mux, place);
}

/* Which places got a number with the OPEN that was just written. */
static uint32_t numbers_given(const struct mux *mux, uint32_t *numbers)
{
    for (int i = 0; i < MUX_PLACES; i++) {
        uint32_t number = mux->connections[i].number;
        if (mux->connections[i].stage == MUX_ASKED && number != 0 &&
            numbers[i] != number) {
            numbers[i] = number;
            talks[number].place = i;
        }
    }
    return mux->last_number;
}

static void test_random_conversation(void)
{
    static struct mux mux;
    size_t refused = 0, reset = 0, whole = 0;
    to_helper.bytes = malloc(LINE_CAPACITY);
    to_host.bytes = malloc(LINE_CAPACITY);
    for (int round = 0; round < 120; round++) {
        outer = round % 2;
        static size_t undelivered[TALKS + 1];
        uint32_t numbers[MUX_PLACES] = { 0 }, opened = 0;
        const uint32_t limit = 20;
        memset(talks, 0, sizeof(talks));
        memset(undelivered, 0, sizeof(undelivered));
        for (uint32_t i = 0; i <= TALKS; i++) {
            talks[i].place = -1;
            talks[i].may_send = 65536;
            talks[i].may_get = 262144;
        }
        to_helper.read = to_helper.written = 0;
        to_host.read = to_host.written = 0;
        mux_init(&mux, outer ? MUX_OUTER : MUX_INNER);
        int open = 1;
        for (int step = 0; open && step < 200000; step++) {
            open = opened < limit || to_helper.read < to_helper.written ||
                   to_host.read < to_host.written;
            if (outer) {
                size_t waiting = 0;
                for (int i = 0; i < MUX_PLACES; i++)
                    waiting += mux.connections[i].stage == MUX_ASKED &&
                               mux.connections[i].number == 0;
                open |= waiting > 0;
                if (opened + waiting < limit && !random_below(20))
                    app_comes(&mux);
            } else if (opened < limit && !random_below(20)) {
                put_frame(5, ++opened, 0);
                talks[opened].state = 1;
            }
            for (uint32_t n = 1; n <= opened; n++) {
                host_acts(n);
                helper_acts(&mux, n, undelivered);
                open |= talks[n].state != 3 || talks[n].place >= 0;
            }
            for (int i = 0; i < MUX_PLACES; i++) {
                uint32_t n = numbers[i];
                if (n && talks[n].place == i && mux_over(&mux, i)) {
                    mux_release(&mux, i);
                    talks[n].place = -1;
                }
            }
            if (random_below(3))
                to_host.written += mux_control(
                    &mux, to_host.bytes + to_host.written,
                    MUX_CONTROL_MAX +
                        random_below(random_below(2) ? 100
                                     : LINE_CAPACITY - to_host.written - 100));
            if (outer)
                opened = numbers_given(&mux, numbers);
            size_t waits = to_helper.written - to_helper.read;
            if (waits > 0 && random_below(2))
                helper_hears(&mux, numbers, 1 + random_below(waits));
            waits = to_host.written - to_host.read;
            if (waits > 0 && random_below(2))
                host_hears(to_host.read + 1 + random_below(waits));
        }
        CHECK(!open);
        for (uint32_t n = 1; n <= opened; n++) {
            const struct talk *t = &talks[n];
            refused += (size_t)t->refused;
            reset += (size_t)t->reset;
            if (t->refused || t->reset) {
                CHECK(t->local_got <= t->sent && t->got <= t->local_sent);
                continue;
            }
            whole++;
            CHECK(t->local_got == t->sent && t->got == t->local_sent &&
                  t->local_got_end && t->got_end);
        }
        while (mux_control(&mux, to_host.bytes, LINE_CAPACITY) > 0)
            ;
        CHECK(mux.farewell_count == 0 && mux.last_number == opened);
    }
    free(to_helper.bytes);
    free(to_host.bytes);
    CHECK(refused > 3 && reset > 10 && whole > 100);
}

/* ---- probing ---- */

static void test_probe(void)
{
    static const int pauses[] = { 20, 40, 80, 160, 200, 200, 200 };
    struct probe probe = { 0 };
    int64_t now = 1000;
    CHECK(probe_timeout(&probe, now) == -1 && !probe_due(&probe, now));
    probe_start(&probe, now);
    CHECK(probe_timeout(&probe, now) == 0 && probe_due(&probe, now));
    /* One attempt at a time, however long it takes. */
    CHECK(!probe_due(&probe, now + 5000) &&
          probe_timeout(&probe, now + 5000) == -1);
    for (size_t i = 0; i < sizeof(pauses) / sizeof(pauses[0]); i++) {
        now += 7;
        probe_failed(&probe, now);
        CHECK(probe_timeout(&probe, now) == pauses[i]);
        CHECK(!probe_due(&probe, now + pauses[i] - 1));
        CHECK(probe_timeout(&probe, now + pauses[i] + 9) == 0);
        now += pauses[i];
        CHECK(probe_due(&probe, now) && !probe_due(&probe, now));
    }
    /* It succeeded: no other attempt follows. Called off while it waits. */
    CHECK(probe_timeout(&probe, now + 1000000) == -1);
    probe_failed(&probe, now);
    probe_stop(&probe);
    CHECK(probe_timeout(&probe, now) == -1 && !probe_due(&probe, now + 1000));
}

/* ---- open ports ---- */

static void scan(struct port_set *set, const char *text)
{
    FILE *table = tmpfile();
    if (!table)
        abort();
    fputs(text, table);
    rewind(table);
    port_set_scan(set, table);
    fclose(table);
}

/* Docker's name server is left out by its address, not by its port. */
static void test_ports(void)
{
    static const char table[] =
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when\n"
        "   0: 0B00007F:8D3D 00000000:0000 0A 00000000:00000000 00:00000000\n"
        "   1: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000\n"
        "   2: 0B00007F:0050 00000000:0000 0A 00000000:00000000 00:00000000\n"
        "   3: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000\n"
        "   4: 0100007F:9C40 0B00007F:8D3D 01 00000000:00000000 00:00000000\n";
    struct port_set set = { .hidden = "0B00007F" };
    scan(&set, table);
    CHECK(set.count == 2 && set.ports[0] == 80 && set.ports[1] == 3000);
    scan(&set, "   0: 0000000000000000FFFF00000B00007F:1F90 "
               "00000000000000000000000000000000:0000 0A 0:0 0:0\n");
    CHECK(set.count == 3 && set.ports[2] == 8080);
    /* As hamn-init uses it: nothing is left out. */
    struct port_set all = { 0 };
    scan(&all, table);
    CHECK(all.count == 3 && all.ports[2] == 0x8d3d);

    /* It takes no room among the 32 either. */
    char text[4096];
    size_t used = 0;
    for (int i = 0; i < 2 * INIT_PORTS_MAX; i++)
        used += (size_t)snprintf(text + used, sizeof(text) - used,
                                 " %d: %s:%04X 00000000:0000 0A\n", i,
                                 i % 2 ? "00000000" : "0B00007F", 100 + i);
    struct port_set odd = { .hidden = "0B00007F" };
    scan(&odd, text);
    CHECK(odd.count == INIT_PORTS_MAX);
    for (size_t i = 0; i < odd.count; i++)
        CHECK(odd.ports[i] == 101 + 2 * i);
}

/* ---- sockets ---- */

static int watched_fd = -1, send_size, receive_size, prepared;

static int watched_setsockopt(int fd, int level, int option, const void *value,
                              socklen_t size)
{
    if (fd != watched_fd)
        send_size = receive_size = 0;
    watched_fd = fd;
    if (level == SOL_SOCKET && option == SO_SNDBUF)
        send_size = *(const int *)value;
    if (level == SOL_SOCKET && option == SO_RCVBUF)
        receive_size = *(const int *)value;
    return setsockopt(fd, level, option, value, size);
}

static int buffers(int fd, int option)
{
    int value = 0;
    socklen_t size = sizeof(value);
    if (getsockopt(fd, SOL_SOCKET, option, &value, &size) != 0)
        return -1;
#ifdef __linux__
    value /= 2; /* it doubles what it is given, socket(7) */
#endif
    return value;
}

static int has_buffers(int fd)
{
    return fd == watched_fd && send_size == 65536 && receive_size == 65536 &&
           buffers(fd, SO_SNDBUF) == 65536 && buffers(fd, SO_RCVBUF) == 65536;
}

static int watched_connect(int fd, const struct sockaddr *address,
                           socklen_t size)
{
    prepared += has_buffers(fd);
    return connect(fd, address, size);
}

static int watched_listen(int fd, int backlog)
{
    prepared += has_buffers(fd);
    return listen(fd, backlog);
}

static uint16_t port_of(int fd)
{
    struct sockaddr_in address;
    socklen_t size = sizeof(address);
    if (getsockname(fd, (struct sockaddr *)&address, &size) != 0)
        abort();
    return ntohs(address.sin_port);
}

static int writable(int fd)
{
    struct pollfd wait = { .fd = fd, .events = POLLOUT };
    return poll(&wait, 1, 5000) == 1;
}

/* The kernel is asked for the buffers before there is a connection, and a
 * connection that is accepted has them too. */
static void test_buffers(void)
{
    struct in_addr loopback = { .s_addr = htonl(INADDR_LOOPBACK) };
    prepared = 0;
    int listener = local_listen(loopback, 0);
    CHECK(listener >= 0 && prepared == 1);
    int fd = local_connect(port_of(listener));
    CHECK(fd >= 0 && prepared == 2 && writable(fd) &&
          local_connect_result(fd) == 0);
    struct pollfd wait = { .fd = listener, .events = POLLIN };
    CHECK(poll(&wait, 1, 5000) == 1);
    int accepted = local_accept(listener);
    CHECK(accepted >= 0);
#ifdef __linux__ /* macOS sizes accepted connections by itself */
    CHECK(buffers(accepted, SO_SNDBUF) == 65536 &&
          buffers(accepted, SO_RCVBUF) == 65536);
#endif
    CHECK(local_accept(listener) == -1 && errno == EAGAIN);
    close(accepted);
    close(fd);

    /* The address is taken, and nobody listens. */
    CHECK(local_listen(loopback, port_of(listener)) == -1 &&
          errno == EADDRINUSE);
    int bound = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in address = { .sin_family = AF_INET, .sin_addr = loopback };
    CHECK(bind(bound, (struct sockaddr *)&address, sizeof(address)) == 0);
    uint16_t port = port_of(bound);
#ifndef __linux__ /* where a socket that only holds the port answers nothing */
    close(bound);
#endif
    fd = local_connect(port);
    CHECK(fd >= 0 && writable(fd) && local_connect_result(fd) == ECONNREFUSED);
    close(fd);
#ifdef __linux__
    close(bound);
#endif
    close(listener);
}

/* A socket whose source port became the port it connects to is connected to
 * itself, with nobody listening. */
static void test_connected_to_itself(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in address = {
        .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    socklen_t size = sizeof(address);
    CHECK(bind(fd, (struct sockaddr *)&address, size) == 0 &&
          getsockname(fd, (struct sockaddr *)&address, &size) == 0);
    if (connect(fd, (struct sockaddr *)&address, size) != 0)
        printf("test_helper: NOT_RUN: this kernel connects no socket to "
               "itself: %s\n", strerror(errno));
    else
        CHECK(local_connect_result(fd) == ECONNREFUSED);
    close(fd);
}

/* What the socket does not take is kept, in order, and the end comes last. */
static void test_random_local(void)
{
    for (int round = 0; round < 30; round++) {
        int pair[2];
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) != 0)
            abort();
        fcntl(pair[0], F_SETFL, O_NONBLOCK);
        fcntl(pair[1], F_SETFL, O_NONBLOCK);
        struct local local = { .fd = pair[0] };
        size_t sent = 0, off = 0, got = 0, total = 200000 + random_below(200000);
        int ended = 0, wrong = 0;
        for (int step = 0; !ended && step < 1000000; step++) {
            char bytes[20000], *exact;
            size_t size = random_below(random_below(3) ? 700 : sizeof(bytes));
            if (size > total - sent)
                size = total - sent;
            if (size > 65536 - (sent - off))
                size = 65536 - (sent - off);
            if (size > 0) {
                exact = malloc(size);
                for (size_t i = 0; i < size; i++)
                    exact[i] = (char)pattern(9, round, sent + i);
                ssize_t done = local_take(&local, exact, size);
                free(exact);
                CHECK(done >= 0 && (size_t)done <= size);
                sent += size;
                off += (size_t)done;
                if (sent == total)
                    local_take_end(&local);
            }
            if (random_below(2))
                off += local_flush(&local);
            CHECK(sent - off == local.length);
            if (random_below(3))
                continue;
            ssize_t n = read(pair[1], bytes, 1 + random_below(sizeof(bytes)));
            for (ssize_t i = 0; i < n; i++)
                wrong += (unsigned char)bytes[i] !=
                         pattern(9, round, got + (size_t)i);
            got += n > 0 ? (size_t)n : 0;
            ended = n == 0;
        }
        CHECK(ended && !wrong && got == total && off == total &&
              local_done(&local));
        CHECK(!local.input); /* memory only while something waits */
        local_close(&local);
        close(pair[1]);
    }
    /* The peer is gone: everything is dropped, and says so. */
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) != 0)
        abort();
    fcntl(pair[0], F_SETFL, O_NONBLOCK);
    struct local local = { .fd = pair[0] };
    static char many[65536];
    ssize_t done = local_take(&local, many, sizeof(many));
    CHECK(done >= 0);
    close(pair[1]);
    size_t dropped = local_flush(&local);
    CHECK((size_t)done + dropped == sizeof(many));
    CHECK(local_take(&local, many, 100) == 100 && local.deaf &&
          local_done(&local));
    local_abort(&local);
}

int main(int argc, char **argv)
{
    random_state = argc > 1 ? strtoull(argv[1], NULL, 0)
                            : (uint64_t)time(NULL) ^ (uint64_t)getpid() << 32;
    printf("test_helper: seed 0x%llx\n", (unsigned long long)random_state);
    fflush(stdout);
    signal(SIGPIPE, SIG_IGN);
    test_golden_output();
    test_golden_stream();
    test_malformed_frames();
    test_windows();
    test_late_frames();
    test_ends();
    test_places();
    test_unanswered_numbers();
    test_last_number();
    test_random_frames();
    test_random_conversation();
    test_probe();
    test_ports();
    test_buffers();
    test_connected_to_itself();
    test_random_local();
    if (failures) {
        fprintf(stderr, "FAIL: %d connection helper checks failed\n", failures);
        return 1;
    }
    printf("PASS: connection helper frames, numbers, windows, probing, ports "
           "and sockets\n");
    return 0;
}
