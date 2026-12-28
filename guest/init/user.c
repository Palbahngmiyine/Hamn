#include "init/user.h"

#include <stdio.h>
#include <string.h>

#define FIELDS_MAX 7
#define ID_MAX 2147483647UL  /* Docker's limit */

struct span {
    const char *text;
    size_t length;
};

static int span_is(struct span span, struct span other)
{
    return span.length == other.length &&
           memcmp(span.text, other.text, span.length) == 0;
}

static int span_number(struct span span, unsigned long *out)
{
    unsigned long value = 0;
    if (span.length == 0)
        return -1;
    for (size_t i = 0; i < span.length; i++) {
        if (span.text[i] < '0' || span.text[i] > '9')
            return -1;
        value = value * 10 + (unsigned long)(span.text[i] - '0');
        if (value > ID_MAX)
            return -1;
    }
    *out = value;
    return 0;
}

static struct span span_until(const char *text, size_t length, char stop)
{
    const char *end = length ? memchr(text, stop, length) : NULL;
    return (struct span){ text, end ? (size_t)(end - text) : length };
}

/* Splits the next line at ':'. Returns the number of fields, or -1 at the end. */
static int next_entry(const char **text, size_t *length,
                      struct span fields[FIELDS_MAX])
{
    if (*length == 0)
        return -1;
    struct span line = span_until(*text, *length, '\n');
    size_t used = line.length < *length ? line.length + 1 : line.length;
    *text += used;
    *length -= used;
    int count = 0;
    while (count < FIELDS_MAX) {
        struct span field = span_until(line.text, line.length, ':');
        fields[count++] = field;
        if (field.length == line.length)
            break;
        line.text += field.length + 1;
        line.length -= field.length + 1;
    }
    return count;
}

/* WANTED matches an entry's name, or its number when WANTED is one. */
static int entry_matches(struct span wanted, struct span name, unsigned long id)
{
    unsigned long number;
    return span_is(wanted, name) ||
           (span_number(wanted, &number) == 0 && number == id);
}

static int lists_member(struct span members, struct span name)
{
    for (;;) {
        struct span member = span_until(members.text, members.length, ',');
        if (span_is(member, name))
            return 1;
        if (member.length == members.length)
            return 0;
        members.text += member.length + 1;
        members.length -= member.length + 1;
    }
}

static int resolve_group(struct span wanted, const char *text, size_t length,
                         gid_t *gid)
{
    struct span f[FIELDS_MAX];
    unsigned long id;
    for (int n; (n = next_entry(&text, &length, f)) >= 0;) {
        if (n >= 3 && span_number(f[2], &id) == 0 &&
            entry_matches(wanted, f[0], id)) {
            *gid = (gid_t)id;
            return 0;
        }
    }
    if (span_number(wanted, &id) != 0)
        return -1;
    *gid = (gid_t)id;
    return 0;
}

int user_resolve(const char *spec, const char *passwd, size_t passwd_length,
                 const char *group, size_t group_length,
                 struct service_user *user, const char **reason)
{
    struct span wanted = span_until(spec, strlen(spec), ':');
    struct span wanted_group = { NULL, 0 };
    if (spec[wanted.length] == ':')
        wanted_group = (struct span){ spec + wanted.length + 1,
                                      strlen(spec + wanted.length + 1) };
    if (wanted.length == 0)
        wanted = (struct span){ "0", 1 };
    memset(user, 0, sizeof(*user));
    snprintf(user->home, sizeof(user->home), "/");

    struct span name = { NULL, 0 };
    struct span f[FIELDS_MAX];
    unsigned long uid, gid;
    for (int n; (n = next_entry(&passwd, &passwd_length, f)) >= 0;) {
        if (n < 6 || f[0].length == 0 || span_number(f[2], &uid) != 0 ||
            span_number(f[3], &gid) != 0 || !entry_matches(wanted, f[0], uid))
            continue;
        name = f[0];
        user->uid = (uid_t)uid;
        user->gid = (gid_t)gid;
        if (f[5].length && f[5].length < sizeof(user->home) &&
            !memchr(f[5].text, '\0', f[5].length)) {
            memcpy(user->home, f[5].text, f[5].length);
            user->home[f[5].length] = '\0';
        }
        break;
    }
    if (!name.text) {
        if (span_number(wanted, &uid) != 0) {
            *reason = "the image has no such user";
            return -1;
        }
        user->uid = (uid_t)uid;
    }
    if (wanted_group.length) {
        if (resolve_group(wanted_group, group, group_length, &user->gid) != 0) {
            *reason = "the image has no such group";
            return -1;
        }
        return 0;
    }
    if (!name.text)
        return 0;
    for (int n; (n = next_entry(&group, &group_length, f)) >= 0;) {
        if (n < 4 || span_number(f[2], &gid) != 0 || !lists_member(f[3], name))
            continue;
        if (user->group_count == INIT_GROUPS_MAX) {
            *reason = "the user is in too many groups";
            return -1;
        }
        user->groups[user->group_count++] = (gid_t)gid;
    }
    return 0;
}
