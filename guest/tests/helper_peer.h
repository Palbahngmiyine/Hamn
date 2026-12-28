#ifndef HAMN_TESTS_HELPER_PEER_H
#define HAMN_TESTS_HELPER_PEER_H

/*
 * Everything around the connection helper for its tests: the host, written
 * from PROTOCOL.md without a line of guest/helper, a service with a few habits,
 * and an app that connects through an outer helper. Every connection carries
 * bytes of its own, and both ends compare each byte with what it has to be.
 */

#include <netinet/in.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

int64_t now_ms(void);
void sleep_ms(int ms);
/* LENGTH bytes from OFFSET of the stream that SEED and SIDE stand for. */
void stream_bytes(uint64_t seed, int side, uint64_t offset, unsigned char *out,
                  size_t length);

/* ---- the service ---- */

enum habit {
    HABIT_DUPLEX,       /* sends while it reads; its report last */
    HABIT_AFTER_END,    /* sends only after the client's end */
    HABIT_END_FIRST,    /* ends its side first; service_heard() has the report */
    HABIT_EARLY,        /* answers, ends and closes without reading on */
    HABIT_ABORT,        /* sends and then resets */
    HABIT_ABORT_LATE,   /* the same, a second after the last byte */
    HABIT_REPORT,       /* only tells what became of SEED */
};
#define REQUEST_SIZE 32
#define REPORT_SIZE 16
struct request {
    enum habit habit;
    unsigned wait_ms;   /* before it reads on after the request */
    uint64_t seed;
    uint64_t up;        /* bytes to the service, after the request */
    uint64_t down;      /* and from it, before the report */
};
/* What the service has to tell about the bytes it got. */
struct report {
    uint32_t got_all;   /* as many as announced, all of them right */
    uint32_t ended;     /* 1: in order, 2: with a reset */
    uint64_t got;
};
/* Returns a socket that holds PORT of 127.0.0.1, any one for 0, or exits. */
int bind_loopback(uint16_t *port);
/* Serves LISTENER for ever, a thread for each connection. */
_Noreturn void serve(int listener);

/* ---- the host ---- */

enum flow_state { FLOW_NONE, FLOW_ASKED, FLOW_OPEN, FLOW_CLOSED };

struct flow {
    enum flow_state state;
    int refusal;             /* the reason, when it was refused */
    int reset;               /* by the helper */
    int sent_end, got_end;
    size_t may_send, may_get;
    size_t owed;             /* content passed on without CREDIT */
    int64_t closed_at;

    struct request request;  /* inner */
    uint64_t sent, got;
    int wrong;               /* a byte differs */
    unsigned char report[REPORT_SIZE];
    int hold;                /* the client takes nothing */
    int flip;                /* one byte goes out wrong: a control */

    char target[64];         /* outer: everything is sent back */
    unsigned char *echo;
    size_t echo_length;
};

#define FLOWS_MAX 600

struct peer {
    int outer;
    int to, from;            /* nonblocking; the same for a Docker stream */
    int errors;              /* the helper's standard error, or -1 */
    int wrapped;             /* Docker's eight bytes before each piece */
    int deaf;                /* the host reads nothing */
    size_t sip;              /* it reads at most so much at a time, or 0 */
    int refuse_from;         /* outer: numbers from here are refused, or 0 */
    int answer;              /* outer: 0 leaves every OPEN without answer */

    int ready;
    int port_answers;
    uint16_t ports[32];
    size_t port_count;
    int ended;               /* the stream is over */
    int broken;              /* the helper broke PROTOCOL.md */
    char error_text[600];
    size_t error_length;

    struct flow flows[FLOWS_MAX + 1]; /* by number */
    uint32_t last;
    uint32_t turn;

    unsigned char *out;
    size_t out_start, out_length, out_capacity;
    unsigned char *in;
    size_t in_length, in_capacity;
    unsigned char wrapper[8];
    size_t wrapper_length, wrapped_left;
};

/* ERRORS is -1 for a wrapped stream. */
void peer_init(struct peer *peer, int outer, int to, int from, int errors);
void peer_free(struct peer *peer);
/* One round of reading and writing, waiting up to TIMEOUT ms for it. */
void peer_step(struct peer *peer, int timeout);
/* Rounds until DONE is true, the stream is over or LIMIT ms went by. Returns
 * whether DONE is true. */
int peer_run(struct peer *peer, int (*done)(const struct peer *peer), int limit);
/* Opens the next connection of an inner helper and returns its number. */
uint32_t peer_open(struct peer *peer, const struct request *request);
void peer_reset(struct peer *peer, uint32_t number);
void peer_ask_ports(struct peer *peer);
void peer_send(struct peer *peer, const void *bytes, size_t length);
int peer_is_ready(const struct peer *peer);
int peer_all_closed(const struct peer *peer);
/* Everything arrived on both sides, unchanged, and both ends were in order. */
int flow_whole(const struct flow *flow);
struct report flow_report(const struct flow *flow);
int flow_holds_all(const struct flow *flow);

/* ---- the app ---- */

struct app_result {
    int whole;    /* got back what it sent, then the end */
    int reset;
    int other;
};
/* COUNT connections at once, BYTES each, sent and expected back. They read
 * nothing in the first WAIT ms. */
struct app_result run_app(struct in_addr address, uint16_t port, int count,
                          size_t bytes, int wait);

#endif
