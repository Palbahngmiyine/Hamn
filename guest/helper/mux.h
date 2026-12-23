#ifndef HAMN_HELPER_MUX_H
#define HAMN_HELPER_MUX_H

/*
 * Many connections over one stream between the host and the connection helper
 * (design 17.3): the frames, the connection numbers and the windows. Pure: no
 * input or output, no memory of its own, no clock, no locks. PROTOCOL.md is
 * the contract with the host's half; change both together.
 *
 * A frame is a type byte, a length of three bytes, a connection number of four
 * bytes, both big endian, and as much content. Types 1 to 4, their content and
 * the windows are those of init/frame.h, which has no number because there
 * every connection has a stream of its own.
 *
 *   1 DATA     both            1 to 65536 bytes
 *   2 CREDIT   both            4 bytes, big endian, never 0
 *   3 END      both            empty
 *   4 RESET    both            empty
 *   5 OPEN     host to inner   empty
 *              outer to host   the target's name, 1 to 63 bytes
 *   6 OPENED   the answers     empty
 *   7 REFUSED    to OPEN       1 byte, enum mux_refusal
 *   8 READY    helper to host  empty; number 0
 *   9 PORTS    host to inner   empty; number 0
 *              inner to host   up to 32 ports of 2 bytes; number 0
 *
 * A number is closed after RESET in either direction, REFUSED, or END in both.
 * What still comes for it was under way and is dropped. Numbers start at 1,
 * grow by one with every OPEN and are never used again.
 *
 * What the helper says is not queued but owed: each connection remembers which
 * control frames are due, and mux_control() writes them when there is room. So
 * memory is bounded however long the host does not read.
 */

#include <stddef.h>
#include <stdint.h>

#include "init/frame.h"
#include "init/limits.h"
#include "init/netfiles.h"

#define MUX_HEADER 8
#define MUX_CONTENT_MAX 4               /* that is collected, not DATA */
#define MUX_CONTROL_MAX (MUX_HEADER + 2 * INIT_PORTS_MAX) /* one control frame */

/*
 * Connections the helper can hold. The host allows INIT_CONNECTIONS_MAX of a
 * service, open or unanswered, those of its inner and its outer helper
 * together. It counts one as over after END in both
 * directions, while the helper may still be writing the last bytes to a slow
 * socket; and it has to see one more than it allows in order to refuse and
 * count it. The rest is for those.
 */
#define MUX_PLACES 256
/* Closed numbers that the host was not told about. As many as there are places
 * may wait when another OPEN comes, and every place may add one. */
#define MUX_FAREWELLS (2 * MUX_PLACES)

enum mux_role {
    MUX_INNER, /* the host opens connections to the service */
    MUX_OUTER, /* the helper opens them, for the service's own connections */
};

/* The reasons of design 7.2.1, in its order. The inner helper gives only
 * FAILED, the service took no connection, and BUSY, no place is free. */
enum mux_refusal {
    MUX_NOT_ALLOWED = 1,
    MUX_STOPPED,
    MUX_REFUSED_BY_ADMISSION,
    MUX_FAILED,
    MUX_BUSY,
};

enum mux_stage {
    MUX_FREE = 0,
    MUX_ASKED,  /* OPEN came or is to be sent, and has no answer yet */
    MUX_OPEN,   /* OPENED was sent or came */
};

struct mux_connection {
    enum mux_stage stage;
    uint32_t number;      /* 0 while the outer helper's OPEN is not written */
    const char *target;   /* outer: the caller's, lives as long as the mux */
    size_t unconfirmed;   /* content received that no CREDIT covered yet */
    size_t delivered;     /* of these, passed on */
    size_t in_flight;     /* content sent that the host did not confirm */
    int host_ended;       /* END came */
    int opened_due;       /* OPENED is to be sent */
    int end_due;          /* END is to be sent */
    int end_sent;
};

/* A closed connection that the host was not told about yet. */
struct mux_farewell {
    uint32_t number;
    uint8_t refusal;      /* 0: RESET */
};

struct mux {
    enum mux_role role;
    uint32_t last_number;
    int worn_out;         /* the outer helper has no number left for an OPEN */
    struct mux_connection connections[MUX_PLACES];
    struct mux_farewell farewells[MUX_FAREWELLS];
    size_t farewell_count;

    unsigned char head[MUX_HEADER + MUX_CONTENT_MAX]; /* of an unfinished frame */
    size_t head_length;
    size_t data_left;     /* content still to come of a DATA frame */
    int data_place;       /* whose; -1: closed, to be dropped */

    int ready_due;
    int ports_due;
    struct port_set ports;
};

enum mux_event {
    MUX_ERROR = -1,  /* no valid frame, or against the rules: the host cannot
                      * be trusted, end the helper */
    MUX_NONE = 0,    /* all input was used */
    MUX_GOT_OPEN,    /* inner: connect, then mux_opened() or mux_refuse() */
    MUX_GOT_OPENED,  /* outer: data may flow */
    MUX_GOT_REFUSED, /* outer: the place is free, close the socket */
    MUX_GOT_DATA,
    MUX_GOT_END,     /* pass it on after every byte before it */
    MUX_GOT_RESET,   /* the place is free, close the socket abruptly */
    MUX_GOT_PORTS,   /* inner: probe no more and call mux_ports() once */
};

struct mux_piece {
    int place;           /* 0 to MUX_PLACES - 1; meaningless with GOT_PORTS */
    const char *data;    /* GOT_DATA: a part of the input, 1 byte at least */
    size_t length;
};

void mux_init(struct mux *mux, enum mux_role role);

/*
 * Takes the next event from the LEFT bytes at INPUT, however the stream was
 * cut, and advances both. CREDIT is booked, and frames of closed numbers are
 * dropped, without an event. Act on each event before the next call: a free
 * place is given away again. Call it until MUX_NONE; not after MUX_ERROR.
 */
enum mux_event mux_read(struct mux *mux, const char **input, size_t *left,
                        struct mux_piece *piece);

/* The inner helper's answers to MUX_GOT_OPEN; refusing frees PLACE. */
void mux_opened(struct mux *mux, int place);
void mux_refuse(struct mux *mux, int place, enum mux_refusal reason);
/* The outer helper asks the host for TARGET, a valid name. Returns the place,
 * or -1 when none is free: then accept nothing more until one is. */
int mux_ask(struct mux *mux, const char *target);
int mux_full(const struct mux *mux);

/* LENGTH bytes of received content were passed on or dropped. */
void mux_delivered(struct mux *mux, int place, size_t length);

/* Content the next DATA frame of PLACE may have; 0 while it may have none. */
size_t mux_room(const struct mux *mux, int place);
/* Writes the header of DATA. LENGTH is 1 to mux_room(). */
void mux_data(struct mux *mux, int place, size_t length,
              unsigned char out[MUX_HEADER]);
/* The local side sends no more; call it once, after the last mux_data(). */
void mux_end(struct mux *mux, int place);
/* The connection is aborted. Frees PLACE; valid in every stage. */
void mux_reset(struct mux *mux, int place);
/* END went both ways: the host has closed the number. The place stays taken
 * until mux_release(), for bytes that the local side did not take yet. */
int mux_over(const struct mux *mux, int place);
void mux_release(struct mux *mux, int place);

/* About the helper itself. READY goes out once, before any OPEN. */
void mux_ready(struct mux *mux);
void mux_ports(struct mux *mux, const struct port_set *ports);

/*
 * Writes the control frames that are due into OUT, whole ones only, and returns
 * their size. As many as fit CAPACITY: some always do when it is at least
 * MUX_CONTROL_MAX. Frames of one stream go out in the order they were written
 * here and by mux_data(), so an END never overtakes data.
 */
size_t mux_control(struct mux *mux, unsigned char *out, size_t capacity);

#endif
