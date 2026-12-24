#ifndef HAMN_HELPER_ROUTES_H
#define HAMN_HELPER_ROUTES_H

/*
 * Which IPv4 ranges the computer of the engine uses already (design 17.4), as
 * lines of text for the choice of a range of our own:
 *
 *   route 192.168.64.0/24
 *   route 192.168.64.9/32
 *   end
 *
 * One line for every prefix of every routing table, also a table that no rule
 * uses yet, as the one of a VPN; the kernel keeps the computer's own addresses
 * there too. A prefix can come more than once. `end` says that none is missing.
 */

#include <stdio.h>

/* More of them mean no answer: a computer that has so many is a router. */
#define ROUTES_MAX 4096
#define ROUTES_TEXT_CAP \
    (ROUTES_MAX * (sizeof("route 255.255.255.255/32\n") - 1) + sizeof("end\n"))

/*
 * Writes the text for the contents of /proc/net/fib_trie, NUL-terminated.
 * Returns its length, or -1 when the file has not the form the kernel gives it,
 * holds no route, or more than ROUTES_MAX: all of them or none, because a range
 * that is taken for free would cut the computer off from its own network.
 */
int routes_text(char out[ROUTES_TEXT_CAP], FILE *fib_trie);

/* The role `routes`, in the network of the computer: writes the text to
 * standard output and ends. */
_Noreturn void routes_run(void);

#endif
