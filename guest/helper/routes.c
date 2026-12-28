#include "helper/routes.h"

#include <arpa/inet.h>
#include <errno.h>
#include <string.h>
#include <unistd.h>

#include "helper/end.h"

#define FIB_TRIE "/proc/net/fib_trie"

/* The length of "/24 " at the start of TEXT, or -1. */
static int read_prefix(const char *text)
{
    size_t digits = strspn(text + 1, "0123456789");
    int prefix = 0;
    if (text[0] != '/' || digits < 1 || digits > 2 || text[1 + digits] != ' ')
        return -1;
    for (size_t i = 1; i <= digits; i++)
        prefix = prefix * 10 + (text[i] - '0');
    return prefix <= 32 ? prefix : -1;
}

/*
 * A table is a tree, indented by depth:
 *
 *   Main:
 *     +-- 192.168.64.0/24 2 0 2        a branch, no route
 *        |-- 192.168.64.0              an address, and below it
 *           /24 link UNICAST           each prefix that begins there
 */
int routes_text(char out[ROUTES_TEXT_CAP], FILE *fib_trie)
{
    char line[256], address[INET_ADDRSTRLEN] = "";
    struct in_addr parsed;
    int length = 0, count = 0;
    while (fgets(line, sizeof(line), fib_trie)) {
        char *newline = strchr(line, '\n');
        const char *text = line + strspn(line, " ");
        if (!newline)
            return -1;
        *newline = '\0';
        if (text[0] == '/') {
            int prefix = read_prefix(text);
            if (!address[0] || prefix < 0 || count++ == ROUTES_MAX)
                return -1;
            length += snprintf(out + length, ROUTES_TEXT_CAP - (size_t)length,
                               "route %s/%d\n", address, prefix);
            continue;
        }
        address[0] = '\0';
        if (strncmp(text, "|-- ", 4) == 0) {
            if (inet_pton(AF_INET, text + 4, &parsed) != 1)
                return -1;
            strcpy(address, text + 4);
        } else if (strncmp(text, "+-- ", 4) != 0 &&
                   !(text == line && newline > line && newline[-1] == ':')) {
            return -1;
        }
    }
    if (ferror(fib_trie) || count == 0)
        return -1;
    return length + snprintf(out + length, ROUTES_TEXT_CAP - (size_t)length,
                             "end\n");
}

_Noreturn void routes_run(void)
{
    static char text[ROUTES_TEXT_CAP];
    FILE *file = fopen(FIB_TRIE, "r");
    if (!file)
        end(STATUS_FAILED, FIB_TRIE, errno);
    int length = routes_text(text, file);
    if (length < 0)
        end(STATUS_FAILED, "the kernel's routes have another form or are too many", 0);
    for (int sent = 0; sent < length;) {
        ssize_t n = write(STDOUT_FILENO, text + sent, (size_t)(length - sent));
        if (n < 0)
            end(STATUS_FAILED, "write to the host", errno);
        sent += (int)n;
    }
    _exit(STATUS_ENDED);
}
