#include "helper/end.h"

#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

_Noreturn void end(enum end_status status, const char *what, int error)
{
    char line[200];
    int n = error ? snprintf(line, sizeof(line), "hamn-helper: %s: %s\n", what,
                             strerror(error))
                  : snprintf(line, sizeof(line), "hamn-helper: %s\n", what);
    /* A host that does not read must not keep the helper, also not before main.c
     * made the streams nonblocking. A pipe with POLLOUT takes a whole line. */
    struct pollfd room = { STDERR_FILENO, POLLOUT, 0 };
    if (n > 0 && poll(&room, 1, 0) == 1 && room.revents & POLLOUT &&
        write(STDERR_FILENO, line, (size_t)n) < 0)
        _exit(status);
    _exit(status);
}
