#ifndef HAMN_SERVICE_RUN_GUEST_H
#define HAMN_SERVICE_RUN_GUEST_H

#include <stddef.h>
#include <stdint.h>

#include "service/definition.h"
#include "service/image.h"
#include "service/relay.h"

/*
 * What service-run and the init of its VM say to each other on vsock port 1024
 * (design.md 7.2.1): one JSON object on each line.
 *
 *   guest: hello, then ready or failed or exited, ports when asked, and
 *          refused about once a second while there is something to tell
 *   host:  config after hello, then ports, time and stop
 *
 * The guest is not trusted. A line that is too long, no such object, has a
 * member too many, too few or twice, or comes when it means nothing ends the
 * conversation, which init takes for a stop.
 *
 * Threads: service_guest_parse and service_guest_config run anywhere. The rest
 * is called on the main queue, where the callbacks come too, and never waits
 * for the guest.
 */

/* Bytes before the newline; INIT_HOST_LINE_MAX and INIT_GUEST_LINE_MAX in
 * guest/init/limits.h. */
#define SERVICE_GUEST_CONFIG_MAX (256 * 1024)
#define SERVICE_GUEST_LINE_MAX (4 * 1024)
#define SERVICE_GUEST_DETAIL_MAX 200
#define SERVICE_GUEST_PORTS_MAX 32
/* INIT_TARGETS_MAX, as many as spec.connects may have, and INIT_REFUSED_MAX. */
#define SERVICE_GUEST_TARGETS_MAX 32
#define SERVICE_GUEST_REFUSED_MAX 1000000
/* How long init lets the service end by itself after "stop". */
#define SERVICE_GUEST_GRACE_MS 10000

enum service_guest_type {
    SERVICE_GUEST_HELLO,
    SERVICE_GUEST_READY,
    SERVICE_GUEST_FAILED,
    SERVICE_GUEST_PORTS,
    SERVICE_GUEST_EXITED,
    SERVICE_GUEST_REFUSED,
};

/* Connections to one target that init refused by itself. */
struct service_guest_refusal {
    size_t target;  /* its place in connects */
    unsigned count; /* 1 to SERVICE_GUEST_REFUSED_MAX */
    enum service_relay_reason reason; /* of the latest: BUSY or FAILED */
};

struct service_guest_message {
    enum service_guest_type type;
    /* FAILED: a constant, "config", "mount", "network" or "exec"; and
     * printable ASCII. */
    const char *stage;
    char detail[SERVICE_GUEST_DETAIL_MAX + 1];
    /* PORTS */
    uint16_t ports[SERVICE_GUEST_PORTS_MAX];
    size_t port_count;
    /* EXITED: 0 to 255, and 0 to 64 */
    int code, signal, oom;
    /* REFUSED: at least one, and at most one of each target */
    struct service_guest_refusal refused[SERVICE_GUEST_TARGETS_MAX];
    size_t refused_count;
};

/* Reads one line without its newline, of a service whose targets are connects.
 * 0, or -1 with *reason a constant. Pure. */
int service_guest_parse(const char *line, size_t length,
                        const struct service_list *connects,
                        struct service_guest_message *message,
                        const char **reason);

/*
 * The configuration for a VM of definition, whose converted image is image;
 * target_ports has the port of each of definition->connects. *text is the
 * line without its end: the time is added when it is sent. It holds secrets.
 * The environment is that of the image, over it env, and over that secretEnv,
 * each name once. Returns 0 with *text for the caller to free, or -1 with
 * errno and reason, which holds no value: EINVAL for an image that cannot run
 * or a STOPSIGNAL that Linux does not have, EMSGSIZE beyond
 * SERVICE_GUEST_CONFIG_MAX.
 */
int service_guest_config(const struct service_definition *definition,
                         const struct service_image *image,
                         const uint16_t *target_ports, char **text,
                         char reason[SERVICE_REASON_CAP]);

struct service_guest;

struct service_guest_events {
    /* A message that is right at this time: HELLO once and first; READY once,
     * after the configuration was sent; PORTS once for each question; REFUSED
     * at any time after the configuration, however often the guest likes;
     * FAILED or EXITED once, and then nothing more, ended included. */
    void (*said)(void *context, const struct service_guest_message *message);
    /* The guest closed the connection or broke the rules above, as reason
     * says. Nothing comes after it. */
    void (*ended)(void *context, const char *reason);
    void *context;
};

/* Takes over fd, the first connection to port 1024. NULL without memory, and
 * then fd is closed. connects, the targets of the service, must stay as they
 * are until service_guest_close. A callback may call every function here. Until
 * then guest stays valid, also after ended, and what is sent goes nowhere. */
struct service_guest *service_guest_open(
    int fd, const struct service_list *connects,
    const struct service_guest_events *events);

/* Sends config, the text of service_guest_config. Not before HELLO, and once.
 * What is sent waits in memory while the guest does not read. */
void service_guest_configure(struct service_guest *guest, const char *config);
void service_guest_ask_ports(struct service_guest *guest);
/* Sends the present time, unless the configuration was not sent yet. */
void service_guest_send_time(struct service_guest *guest);
void service_guest_stop(struct service_guest *guest);

/* Reads all that has arrived already: when the VM is off, whose report can
 * overtake the last line. A guest that runs could go on for ever. */
void service_guest_drain(struct service_guest *guest);

/* Ends the connection and frees guest: no callback comes any more, and bytes
 * that lie unread no longer hold up the VM. NULL is allowed. */
void service_guest_close(struct service_guest *guest);

#endif
