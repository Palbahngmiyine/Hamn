#ifndef HAMN_CTLSOCK_H
#define HAMN_CTLSOCK_H

#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>

/*
 * vmrun 제어 소켓 — JSON 한 줄 요청/응답 프로토콜.
 *   {"cmd":"status"} →
 *     {"state":"running","pid":123,"start_sec":1,"start_usec":2}
 *   {"cmd":"stop"}   → {"ok":true}  (graceful stop 시퀀스 개시)
 *   {"cmd":"service"} → one JSON object of the owner of a service VM
 *
 * Other Hamn processes decide from the "status" reply whether a VM exists
 * (core/lifecycle.h), so its form and size stay as they are. Everything a
 * service has to tell besides goes into the "service" reply, which nothing
 * depends on.
 */

/*
 * What a server asks its owner, on the main queue and with context. None may
 * wait: the process answers nobody meanwhile, and a process whose socket does
 * not answer in 300 ms is a VM that no other process dares to touch.
 */
struct ctlsock_handlers {
    /* Required. The "state" of the reply: a constant of at most 31 lowercase
     * letters. */
    const char *(*state)(void *context);
    /* Called after a stop request was acknowledged; may call ctlsock_close.
     * NULL: a stop is acknowledged and nothing happens. */
    void (*stop)(void *context);
    /* A malloc'd JSON object on one line without a newline, shorter than
     * CTLSOCK_OBSERVATION_CAP, that the server frees; anything else is
     * answered as an error. NULL: "service" is an unknown command. */
    char *(*observe)(void *context);
    void *context;
};

/* Bytes of the longest "service" reply, its newline included. */
#define CTLSOCK_OBSERVATION_CAP 65536

/* A served socket. The identity is that of the path ctlsock_serve made. */
struct ctlsock {
    struct ctl_server *server; /* NULL when nothing is served */
    dev_t dev;
    ino_t ino;
};

/* How many accepted connections may wait for their request at once. */
#define CTLSOCK_WAITING_MAX 16

/* How many connections one status query opens at most. */
#define CTLSOCK_STATUS_ATTEMPTS 3

enum ctlsock_query_result {
    CTLSOCK_QUERY_OK = 0,
    CTLSOCK_QUERY_UNAVAILABLE = -1,
    CTLSOCK_QUERY_UNCERTAIN = -2,
};

/*
 * vmrun 쪽: 수신 소켓 개설(0600). dispatch 메인 큐에서 서빙. 0=성공
 * path must not exist. *handlers is copied. On failure (-1 with errno)
 * *control is zero and nothing this call made is left at path. start_sec and
 * start_usec are the start time in the status reply.
 *
 * A connection is answered once, when its request is complete: at the first
 * newline, at the peer's end of input, or at 511 bytes. The request may
 * arrive any time after the connection is accepted and in any number of
 * pieces; the server waits for it without blocking the main queue and without
 * a deadline. A peer that closes without sending anything is forgotten. What
 * a peer sent before it closed is still carried out, without a reply. When
 * CTLSOCK_WAITING_MAX connections already wait, a further one closes the one
 * that has waited longest, so a peer that never sends holds one descriptor
 * at most until that many others have connected.
 */
int ctlsock_serve(const char *path, const struct ctlsock_handlers *handlers,
                  uint64_t start_sec, uint64_t start_usec,
                  struct ctlsock *control);

/*
 * Ends the server, from any thread and without waiting: its handlers are not
 * called any more, and every connection is closed without a reply, those that
 * were made before included. Called on the main queue that holds when it
 * returns; called elsewhere, a request that is being answered may still
 * finish. The path stays (ctlsock_unlink_owned). Closing again does nothing.
 */
void ctlsock_close(struct ctlsock *control);

/* bind 직후 캡처한 filesystem socket identity와 같을 때만 path 제거. */
int ctlsock_unlink_owned(const char *path, dev_t dev, ino_t ino);

/*
 * 클라이언트 쪽: status 요청 한 줄 전송 후 응답 한 줄 수신.
 * OK=resp 채움, UNAVAILABLE=연결 전 실패,
 * UNCERTAIN=연결된 제어 소켓의 IO 실패.
 *
 * resp receives at most cap - 1 bytes and a terminating NUL. timeout_ms (at
 * least 1) bounds each send and each receive. A supervisor of Hamn 0.2.1 or
 * earlier closes a connection it accepts before the request has arrived. A
 * status request changes nothing in the supervisor, so when the server
 * closes a connection without replying the request is sent again on a new
 * one, on at most CTLSOCK_STATUS_ATTEMPTS connections in all; UNCERTAIN if
 * none is answered. A timeout or any other failure is reported at once.
 */
int ctlsock_query_status(const char *path, char *resp, size_t cap,
                         int timeout_ms);

/*
 * ctlsock_query_status(), except that the whole query, every connection it
 * opens included, ends within budget_ms (at least 1) of the call: a send
 * waits at most what was left of budget_ms when its connection was opened,
 * a receive at most what the send left, and no connection is opened once
 * budget_ms is spent. UNCERTAIN if it is spent before a reply.
 */
int ctlsock_query_status_within(const char *path, char *resp, size_t cap,
                                int budget_ms);

/*
 * The reply of a "service" request without its newline, as a string; the
 * whole query ends within budget_ms (at least 1). UNAVAILABLE as above;
 * UNCERTAIN when no complete line that fits cap came in time, also from a
 * server that ended meanwhile. A process without observations answers with an
 * object whose only member is "error".
 */
int ctlsock_query_service(const char *path, char *resp, size_t cap,
                          int budget_ms);

#ifdef HAMN_TEST
void ctlsock_test_fail_nonblocking_once(int error);
/* Runs hook in every status attempt after it connects and before it sends. */
void ctlsock_test_before_send(void (*hook)(void));
#endif

#endif
