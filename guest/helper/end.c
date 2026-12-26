#include "helper/end.h"

#include <stdio.h>
#include <string.h>
#include <unistd.h>

_Noreturn void end(enum end_status status, const char *what, int error)
{
    char line[200];
    int n = error ? snprintf(line, sizeof(line), "hamn-helper: %s: %s\n", what,
                             strerror(error))
                  : snprintf(line, sizeof(line), "hamn-helper: %s\n", what);
    /* Nonblocking: a host that does not read must not keep the helper. */
    if (n > 0 && write(STDERR_FILENO, line, (size_t)n) < 0)
        _exit(status);
    _exit(status);
}
