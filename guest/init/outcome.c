#include "init/outcome.h"

#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>

struct init_outcome outcome_from(int status, unsigned long long oom_kills,
                                 int killed_by_init)
{
    struct init_outcome outcome = { 0 };
    if (WIFSIGNALED(status))
        outcome.signal = WTERMSIG(status);
    else
        outcome.code = WEXITSTATUS(status);
    int failed = outcome.signal != 0 || outcome.code != 0;
    int ours = killed_by_init && outcome.signal == SIGKILL;
    outcome.oom = oom_kills > 0 && failed && !ours;
    return outcome;
}

unsigned long long outcome_oom_kills(const char *text)
{
    static const char key[] = "oom_kill ";
    while (text && *text) {
        if (strncmp(text, key, sizeof(key) - 1) == 0)
            return strtoull(text + sizeof(key) - 1, NULL, 10);
        text = strchr(text, '\n');
        if (text)
            text++;
    }
    return 0;
}
