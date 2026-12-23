/*
 * The output of the connection helper's loop (guest/helper/main.c), with a
 * host that takes as many bytes as a test says and at the moment it says. In a
 * running helper those moments depend on two processes and a pipe.
 */
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static ssize_t host_takes(int fd, const void *bytes, size_t length);
#define write host_takes
#define main helper_main
#include "helper/main.c"
#undef main
#undef write

static int failures;

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d: %s\n", __FILE__, __LINE__,          \
                    #condition);                                             \
            failures++;                                                      \
        }                                                                    \
    } while (0)

static unsigned char heard[4 * OUTPUT_CAPACITY];
static size_t heard_length, may_take, at_once;

static ssize_t host_takes(int fd, const void *bytes, size_t length)
{
    if (fd != STDOUT_FILENO)
        return write(fd, bytes, length);
    if (length > may_take)
        length = may_take;
    if (length > at_once)
        length = at_once;
    if (length == 0) {
        errno = EAGAIN;
        return -1;
    }
    memcpy(heard + heard_length, bytes, length);
    heard_length += length;
    may_take -= length;
    return (ssize_t)length;
}

static size_t length_at(size_t at)
{
    return (size_t)heard[at + 1] << 16 | (size_t)heard[at + 2] << 8 |
           heard[at + 3];
}

/* How many frames of TYPE the host has; the stream has to be whole frames. */
static int frames_heard(int type)
{
    int count = 0;
    size_t at = 0;
    for (; at + 8 <= heard_length; at += 8 + length_at(at))
        count += heard[at] == type;
    CHECK(at == heard_length);
    return count;
}

static void begin(void)
{
    memset(&app, 0, sizeof(app));
    mux_init(&app.mux, MUX_INNER);
    app.probe_fd = -1;
    heard_length = 0;
    may_take = 0;
    at_once = sizeof(heard);
}

/* COUNT connections whose OPENED is due. */
static void open_connections(int count)
{
    for (int i = 1; i <= count; i++) {
        const char frame[8] = { 5, 0, 0, 0, 0, 0, (char)(i >> 8), (char)i };
        const char *input = frame;
        size_t left = sizeof(frame);
        struct mux_piece piece;
        CHECK(mux_read(&app.mux, &input, &left, &piece) == MUX_GOT_OPEN);
        mux_opened(&app.mux, piece.place);
    }
}

/* Fills the output with DATA of the first connection to LEFT free bytes. */
static void fill_output(size_t left)
{
    while (output_space() > left) {
        size_t length = output_space() - left - MUX_HEADER;
        if (length > 65536)
            length = output_space() - left - 65536 - 2 * MUX_HEADER > 0
                         ? 65536 : 32768;
        app.mux.connections[0].in_flight = 0; /* the host confirmed it */
        mux_data(&app.mux, 0, length, output_end());
        memset(output_end() + MUX_HEADER, 'x', length);
        app.output_length += MUX_HEADER + length;
    }
    CHECK(output_space() == left);
}

/*
 * The loop waits for the host only while something is in the output. So when
 * the host takes everything at once, what found no room before has to follow in
 * the same call: nothing else may ever wake the helper.
 */
static void test_nothing_is_left_behind(void)
{
    static const size_t pieces[] = { 1, 7, 4096, 65536, sizeof(heard) };
    for (size_t left = 0; left <= 4 * MUX_CONTROL_MAX; left++) {
        begin();
        open_connections(200);
        at_once = pieces[left % 5];
        fill_output(left);
        may_take = sizeof(heard);
        say_control();
        CHECK(app.output_length == 0);
        CHECK(frames_heard(6) == 200);
    }
    /* A host that takes a part: the rest waits in the output for it. */
    begin();
    open_connections(200);
    fill_output(10);
    may_take = 100000;
    say_control();
    CHECK(app.output_length > 0);
    may_take = sizeof(heard);
    say_control();
    CHECK(app.output_length == 0 && frames_heard(6) == 200);
}

/* However much the connections send, every connection can still say all that it
 * may owe at one time while the host takes nothing. */
static void test_room_for_control(void)
{
    int pairs[MUX_PLACES][2];
    static char bytes[PIECE];
    begin();
    open_connections(MUX_PLACES);
    may_take = sizeof(heard);
    say_control();
    CHECK(frames_heard(6) == MUX_PLACES);
    may_take = heard_length = 0;
    for (int i = 0; i < MUX_PLACES; i++) {
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, pairs[i]) != 0)
            abort();
        fcntl(pairs[i][0], F_SETFL, O_NONBLOCK);
        fcntl(pairs[i][1], F_SETFL, O_NONBLOCK);
        app.locals[i] = (struct local){ .fd = pairs[i][0] };
        CHECK(write(pairs[i][1], bytes, sizeof(bytes)) > 0);
    }
    for (int round = 0; round < 40; round++)
        for (int i = 0; i < MUX_PLACES; i++) {
            read_connection(i);
            (void)!write(pairs[i][1], bytes, sizeof(bytes));
        }
    CHECK(!takes_data() && app.output_length > OUTPUT_CAPACITY / 2);
    size_t data = app.output_length;
    app.mux.ready_due = 1;
    mux_ports(&app.mux, &(struct port_set){ .count = INIT_PORTS_MAX });
    for (int i = 0; i < MUX_PLACES; i++) {
        app.mux.connections[i].unconfirmed = 65536;
        mux_delivered(&app.mux, i, 65536);
        mux_end(&app.mux, i);
    }
    say_control();
    CHECK(app.output_length == data + 8 + 72 + MUX_PLACES * (12 + 8));
    for (int i = 0; i < MUX_PLACES; i++) {
        close(pairs[i][0]);
        close(pairs[i][1]);
    }
}

int main(void)
{
    test_nothing_is_left_behind();
    test_room_for_control();
    if (failures) {
        fprintf(stderr, "FAIL: %d checks of the helper's output failed\n",
                failures);
        return 1;
    }
    printf("PASS: the connection helper's output\n");
    return 0;
}
