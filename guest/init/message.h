#ifndef HAMN_INIT_MESSAGE_H
#define HAMN_INIT_MESSAGE_H

/*
 * Messages between the host and hamn-init (design 7.2.1). One JSON object per
 * line. Portable: no I/O, no global state, no Linux dependency.
 *
 * Parsing is strict: unknown types, unknown or duplicate keys, missing keys,
 * wrong value types, NUL characters and lone surrogates are errors. REASON
 * always receives a fixed English phrase that never contains input bytes, so
 * it can be logged and sent to the host without exposing an env value.
 *
 * Every pointer in a parsed message is owned by it: call host_message_clear
 * once, also after a failed parse (it then does nothing).
 */

#include <stddef.h>
#include <stdint.h>

#include "init/limits.h"

struct init_target {
    char name[INIT_NAME_CAP];
    uint16_t port;
};

struct init_config {
    char name[INIT_NAME_CAP];
    char **argv;              /* at least one entry, NULL-terminated */
    char **env;               /* "KEY=value", NULL-terminated, may be empty */
    char *user;               /* the image's USER; "" is root */
    char *workdir;            /* absolute, or "" for "/" */
    char *data_mount;         /* absolute without . or .. parts; NULL if absent */
    uint16_t port;            /* the service's own port, 1 to 65535 */
    struct init_target targets[INIT_TARGETS_MAX];
    size_t target_count;
    unsigned stop_grace_ms;   /* 0 to INIT_GRACE_MAX_MS */
    int stop_signal;          /* Linux number, 1 to 64; SIGTERM if absent */
    int64_t time_ms;          /* wall clock, milliseconds since 1970 */
};

enum host_message_type {
    HOST_CONFIG = 1,
    HOST_PORTS,
    HOST_TIME,
    HOST_STOP,
};

struct host_message {
    enum host_message_type type;
    struct init_config config; /* HOST_CONFIG */
    int64_t time_ms;           /* HOST_TIME */
};

/* LINE excludes the newline. Returns 0, or -1 with REASON set. */
int host_message_parse(const char *line, size_t length,
                       struct host_message *message, const char **reason);
void host_message_clear(struct host_message *message);

/* The host's answer to a connect request. */
enum connect_answer {
    CONNECT_MALFORMED = -1,
    CONNECT_REFUSED = 0,      /* any valid {"ok":false,"reason":...} */
    CONNECT_OK = 1,
};
enum connect_answer connect_answer_parse(const char *line, size_t length);

/*
 * Writers. Each writes one line including the newline, NUL-terminated, into
 * OUT of CAPACITY bytes and returns its length, or -1 when it does not fit.
 * INIT_GUEST_LINE_MAX + 2 bytes always suffice for guest messages and
 * INIT_CONNECT_LINE_MAX + 2 for message_connect.
 */
enum failure_stage {
    FAILED_CONFIG,
    FAILED_MOUNT,
    FAILED_NETWORK,
    FAILED_EXEC,
};
int message_hello(char *out, size_t capacity);
int message_ready(char *out, size_t capacity);
/* DETAIL is cut to INIT_DETAIL_MAX bytes; non-printable bytes become '?'. */
int message_failed(char *out, size_t capacity, enum failure_stage stage,
                   const char *detail);
/* COUNT is at most INIT_PORTS_MAX. */
int message_listening(char *out, size_t capacity, const uint16_t *ports,
                      size_t count);
int message_exited(char *out, size_t capacity, int code, int signal, int oom);

/* Connections to one target that init refused by itself. */
enum refusal_reason {
    REFUSAL_BUSY,   /* INIT_CONNECTIONS_MAX were open */
    REFUSAL_FAILED, /* the host could not be reached or asked */
};
struct refusal {
    const char *name;           /* a valid target name */
    unsigned count;             /* 1 to INIT_REFUSED_MAX, for either reason */
    enum refusal_reason reason; /* of the latest */
};
/* COUNT is 1 to INIT_TARGETS_MAX: as many always fit one line. */
int message_refused(char *out, size_t capacity, const struct refusal *refusals,
                    size_t count);
/* NAME must be a valid target name. */
int message_connect(char *out, size_t capacity, const char *name);

#endif
