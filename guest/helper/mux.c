#include "helper/mux.h"

#include <string.h>

enum {
    DATA = 1, CREDIT, END, RESET, OPEN, OPENED, REFUSED, READY, PORTS,
};

/* ---- the table ---- */

void mux_init(struct mux *mux, enum mux_role role)
{
    memset(mux, 0, sizeof(*mux));
    mux->role = role;
    mux->data_place = -1;
}

static int take_place(struct mux *mux)
{
    for (int i = 0; i < MUX_PLACES; i++)
        if (mux->connections[i].stage == MUX_FREE) {
            mux->connections[i] = (struct mux_connection){ .stage = MUX_ASKED };
            return i;
        }
    return -1;
}

int mux_full(const struct mux *mux)
{
    for (int i = 0; i < MUX_PLACES; i++)
        if (mux->connections[i].stage == MUX_FREE)
            return 0;
    return 1;
}

void mux_release(struct mux *mux, int place)
{
    if (mux->data_place == place)
        mux->data_place = -1; /* the rest of its frame is dropped */
    mux->connections[place] = (struct mux_connection){ .stage = MUX_FREE };
}

int mux_over(const struct mux *mux, int place)
{
    const struct mux_connection *c = &mux->connections[place];
    return c->host_ended && c->end_sent;
}

/* The place of a number that is not closed, or -1. */
static int find(const struct mux *mux, uint32_t number)
{
    for (int i = 0; i < MUX_PLACES; i++)
        if (mux->connections[i].stage != MUX_FREE &&
            mux->connections[i].number == number)
            return mux_over(mux, i) ? -1 : i;
    return -1;
}

/* Always fits: accept_open() keeps the room, and the outer helper writes the
 * whole list before it uses another number. */
static void say_farewell(struct mux *mux, uint32_t number, uint8_t refusal)
{
    mux->farewells[mux->farewell_count++] =
        (struct mux_farewell){ .number = number, .refusal = refusal };
}

static void forget_farewell(struct mux *mux, uint32_t number)
{
    for (size_t i = 0; i < mux->farewell_count; i++)
        if (mux->farewells[i].number == number) {
            mux->farewell_count--;
            memmove(&mux->farewells[i], &mux->farewells[i + 1],
                    (mux->farewell_count - i) * sizeof(mux->farewells[0]));
            return;
        }
}

/* ---- from the host ---- */

static uint32_t get32(const unsigned char *bytes)
{
    return (uint32_t)bytes[0] << 24 | (uint32_t)bytes[1] << 16 |
           (uint32_t)bytes[2] << 8 | bytes[3];
}

static int well_formed(const struct mux *mux, int type, size_t length)
{
    switch (type) {
    case DATA:
        return length > 0 && length <= FRAME_DATA_MAX;
    case CREDIT:
        return length == 4;
    case END:
    case RESET:
        return length == 0;
    case OPEN:
    case PORTS:
        return mux->role == MUX_INNER && length == 0;
    case OPENED:
        return mux->role == MUX_OUTER && length == 0;
    case REFUSED:
        return mux->role == MUX_OUTER && length == 1;
    }
    return 0;
}

static enum mux_event accept_open(struct mux *mux, uint32_t number,
                                  struct mux_piece *piece)
{
    if (number == 0 || number != mux->last_number + 1)
        return MUX_ERROR;
    /* A host within its limit never has as many unread answers. */
    if (mux->farewell_count >= MUX_PLACES)
        return MUX_ERROR;
    mux->last_number = number;
    piece->place = take_place(mux);
    if (piece->place < 0) {
        say_farewell(mux, number, MUX_BUSY);
        return MUX_NONE;
    }
    mux->connections[piece->place].number = number;
    return MUX_GOT_OPEN;
}

static enum mux_event accept_data(struct mux *mux, int place, size_t length)
{
    if (place >= 0) {
        struct mux_connection *c = &mux->connections[place];
        if (c->stage != MUX_OPEN || c->host_ended ||
            length > FRAME_WINDOW_IN - c->unconfirmed)
            return MUX_ERROR;
        c->unconfirmed += length;
    }
    mux->data_left = length;
    mux->data_place = place;
    return MUX_NONE;
}

/* A frame for a connection that is not closed. */
static enum mux_event accept_for(struct mux *mux, int type, uint32_t value,
                                 struct mux_connection *c)
{
    int asked = c->stage == MUX_ASKED;
    switch (type) {
    case CREDIT:
        if (asked || value > c->in_flight)
            return MUX_ERROR;
        c->in_flight -= value;
        return MUX_NONE;
    case END:
        if (asked || c->host_ended)
            return MUX_ERROR;
        c->host_ended = 1;
        return MUX_GOT_END;
    case RESET:
        /* Only the side that asks may give up before the answer. */
        if (asked && mux->role == MUX_OUTER)
            return MUX_ERROR;
        return MUX_GOT_RESET;
    case OPENED:
        if (!asked)
            return MUX_ERROR;
        c->stage = MUX_OPEN;
        return MUX_GOT_OPENED;
    case REFUSED:
        return asked ? MUX_GOT_REFUSED : MUX_ERROR;
    }
    return MUX_ERROR;
}

/* A complete frame except for the content of DATA. */
static enum mux_event accept_frame(struct mux *mux, size_t length,
                                   struct mux_piece *piece)
{
    int type = mux->head[0];
    uint32_t number = get32(mux->head + 4), value = 0;
    mux->head_length = 0;
    if (type == OPEN)
        return accept_open(mux, number, piece);
    if (type == PORTS)
        return number == 0 && !mux->ports_due ? MUX_GOT_PORTS : MUX_ERROR;
    if (number == 0 || number > mux->last_number)
        return MUX_ERROR;
    if (type == CREDIT && (value = get32(mux->head + MUX_HEADER)) == 0)
        return MUX_ERROR;
    if (type == REFUSED && (mux->head[MUX_HEADER] < MUX_NOT_ALLOWED ||
                            mux->head[MUX_HEADER] > MUX_BUSY))
        return MUX_ERROR;

    int place = find(mux, number);
    if (type == DATA)
        return accept_data(mux, place, length);
    if (place < 0) {
        if (type == RESET)
            forget_farewell(mux, number);
        return MUX_NONE;
    }
    enum mux_event event = accept_for(mux, type, value,
                                      &mux->connections[place]);
    piece->place = place;
    if (event == MUX_GOT_RESET || event == MUX_GOT_REFUSED)
        mux_release(mux, place);
    return event;
}

/* Completes the first SIZE bytes of the current frame. Returns 1 when done. */
static int collect(struct mux *mux, size_t size, const char **input,
                   size_t *left)
{
    while (mux->head_length < size && *left > 0) {
        mux->head[mux->head_length++] = (unsigned char)*(*input)++;
        (*left)--;
    }
    return mux->head_length >= size;
}

enum mux_event mux_read(struct mux *mux, const char **input, size_t *left,
                        struct mux_piece *piece)
{
    while (*left > 0) {
        if (mux->data_left > 0) {
            piece->place = mux->data_place;
            piece->data = *input;
            piece->length = *left < mux->data_left ? *left : mux->data_left;
            *input += piece->length;
            *left -= piece->length;
            mux->data_left -= piece->length;
            if (piece->place >= 0)
                return MUX_GOT_DATA;
            continue;
        }
        if (!collect(mux, MUX_HEADER, input, left))
            return MUX_NONE;
        size_t length = get32(mux->head) & 0xffffff;
        if (!well_formed(mux, mux->head[0], length))
            return MUX_ERROR;
        if (mux->head[0] != DATA &&
            !collect(mux, MUX_HEADER + length, input, left))
            return MUX_NONE;
        enum mux_event event = accept_frame(mux, length, piece);
        if (event != MUX_NONE)
            return event;
    }
    return MUX_NONE;
}

/* ---- from the local side ---- */

void mux_opened(struct mux *mux, int place)
{
    mux->connections[place].opened_due = 1;
}

void mux_refuse(struct mux *mux, int place, enum mux_refusal reason)
{
    say_farewell(mux, mux->connections[place].number, (uint8_t)reason);
    mux_release(mux, place);
}

int mux_ask(struct mux *mux, const char *target)
{
    int place = take_place(mux);
    if (place >= 0)
        mux->connections[place].target = target;
    return place;
}

void mux_delivered(struct mux *mux, int place, size_t length)
{
    mux->connections[place].delivered += length;
}

size_t mux_room(const struct mux *mux, int place)
{
    const struct mux_connection *c = &mux->connections[place];
    if (c->stage != MUX_OPEN || c->end_due || c->end_sent)
        return 0;
    size_t room = FRAME_WINDOW_OUT - c->in_flight;
    return room < FRAME_DATA_MAX ? room : FRAME_DATA_MAX;
}

void mux_end(struct mux *mux, int place)
{
    mux->connections[place].end_due = 1;
}

void mux_reset(struct mux *mux, int place)
{
    uint32_t number = mux->connections[place].number;
    if (number != 0 && !mux_over(mux, place))
        say_farewell(mux, number, 0);
    mux_release(mux, place);
}

void mux_ready(struct mux *mux)
{
    mux->ready_due = 1;
}

void mux_ports(struct mux *mux, const struct port_set *ports)
{
    mux->ports = *ports;
    mux->ports_due = 1;
}

/* ---- to the host ---- */

static void put32(unsigned char *out, uint32_t value)
{
    out[0] = (unsigned char)(value >> 24);
    out[1] = (unsigned char)(value >> 16);
    out[2] = (unsigned char)(value >> 8);
    out[3] = (unsigned char)value;
}

static size_t put_header(unsigned char *out, int type, size_t length,
                         uint32_t number)
{
    put32(out, (uint32_t)length);
    out[0] = (unsigned char)type;
    put32(out + 4, number);
    return MUX_HEADER;
}

void mux_data(struct mux *mux, int place, size_t length,
              unsigned char out[MUX_HEADER])
{
    struct mux_connection *c = &mux->connections[place];
    c->in_flight += length;
    put_header(out, DATA, length, c->number);
}

static size_t put_farewell(unsigned char *out, const struct mux_farewell *f)
{
    if (f->refusal == 0)
        return put_header(out, RESET, 0, f->number);
    out[MUX_HEADER] = f->refusal;
    return put_header(out, REFUSED, 1, f->number) + 1;
}

static size_t put_ports(struct mux *mux, unsigned char *out)
{
    size_t size = put_header(out, PORTS, 2 * mux->ports.count, 0);
    for (size_t i = 0; i < mux->ports.count; i++) {
        out[size++] = (unsigned char)(mux->ports.ports[i] >> 8);
        out[size++] = (unsigned char)mux->ports.ports[i];
    }
    return size;
}

/* The next frame that C owes, at most MUX_CONTROL_MAX bytes, or 0. */
static size_t put_owed(struct mux *mux, struct mux_connection *c,
                       unsigned char *out)
{
    if (c->stage == MUX_ASKED && mux->role == MUX_OUTER && c->number == 0) {
        if (mux->last_number == UINT32_MAX) {
            mux->worn_out = 1;
            return 0;
        }
        c->number = ++mux->last_number;
        size_t length = strlen(c->target);
        memcpy(out + MUX_HEADER, c->target, length);
        return put_header(out, OPEN, length, c->number) + length;
    }
    if (c->opened_due) {
        c->opened_due = 0;
        c->stage = MUX_OPEN;
        return put_header(out, OPENED, 0, c->number);
    }
    /* One for every quarter of the window, not for every small write. */
    if (!c->host_ended && c->delivered >= FRAME_WINDOW_IN / 4) {
        put32(out + MUX_HEADER, (uint32_t)c->delivered);
        c->unconfirmed -= c->delivered;
        c->delivered = 0;
        return put_header(out, CREDIT, 4, c->number) + 4;
    }
    if (c->end_due) {
        c->end_due = 0;
        c->end_sent = 1;
        return put_header(out, END, 0, c->number);
    }
    return 0;
}

size_t mux_control(struct mux *mux, unsigned char *out, size_t capacity)
{
    size_t used = 0, gone = 0;
#define FITS (capacity - used >= MUX_CONTROL_MAX)
    if (mux->ready_due && FITS) {
        mux->ready_due = 0;
        used += put_header(out + used, READY, 0, 0);
    }
    if (mux->ports_due && FITS) {
        mux->ports_due = 0;
        used += put_ports(mux, out + used);
    }
    while (gone < mux->farewell_count && FITS)
        used += put_farewell(out + used, &mux->farewells[gone++]);
    mux->farewell_count -= gone;
    memmove(mux->farewells, mux->farewells + gone,
            mux->farewell_count * sizeof(mux->farewells[0]));
    if (mux->farewell_count > 0)
        return used; /* a new number has to wait for them */
    for (int i = 0; i < MUX_PLACES; i++) {
        size_t size = 1;
        while (size > 0 && FITS) {
            size = put_owed(mux, &mux->connections[i], out + used);
            used += size;
        }
    }
#undef FITS
    return used;
}
