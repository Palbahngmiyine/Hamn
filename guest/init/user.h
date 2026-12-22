#ifndef HAMN_INIT_USER_H
#define HAMN_INIT_USER_H

/*
 * Resolves an image's USER against its /etc/passwd and /etc/group with the
 * rules Docker uses, so an image runs as the same user in both:
 *
 * - "name", "uid", "name:group" and "uid:gid"; "" is uid 0. The first entry in
 *   file order whose name or number matches wins.
 * - Without a group: the entry's primary group plus every group that lists the
 *   user as a member. With a group: that group alone.
 * - A number without an entry is used as it is (gid 0 when no group is given).
 *   A name without an entry is an error.
 *
 * Portable, no I/O. PASSWD and GROUP are untrusted file contents, may be empty
 * and need no final newline. Malformed lines are skipped.
 */

#include <stddef.h>
#include <sys/types.h>

#define INIT_GROUPS_MAX 64

struct service_user {
    uid_t uid;
    gid_t gid;
    gid_t groups[INIT_GROUPS_MAX]; /* supplementary */
    size_t group_count;
    char home[256];                /* "/" when unknown */
};

/* Returns 0, or -1 with a fixed phrase in REASON. */
int user_resolve(const char *spec, const char *passwd, size_t passwd_length,
                 const char *group, size_t group_length,
                 struct service_user *user, const char **reason);

#endif
