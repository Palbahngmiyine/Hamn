#ifndef HAMN_HELPER_END_H
#define HAMN_HELPER_END_H

/* How every role of the helper ends. The statuses are a contract with the
 * host (PROTOCOL.md). */
enum end_status {
    STATUS_ENDED = 0,     /* the end of standard input, or SIGTERM; a role that
                           * answers once has answered */
    STATUS_FAILED = 1,    /* the system refused something, as an address */
    STATUS_USAGE = 2,
    STATUS_PROTOCOL = 3,  /* the host sent no frames, or broke the rules */
};

/*
 * Writes "hamn-helper: WHAT" and, unless ERROR is 0, its text as one line to
 * standard error, and ends the process without running anything else. WHAT never
 * holds bytes that came from the host or a connection. With a nonblocking
 * standard error the line is lost rather than waited for.
 */
_Noreturn void end(enum end_status status, const char *what, int error);

#endif
