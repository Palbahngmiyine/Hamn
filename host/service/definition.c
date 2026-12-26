#include "service/definition.h"

#include <CommonCrypto/CommonDigest.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#include "core/lifecycle.h"
#include "core/log.h"
#include "service/definition_internal.h"
#include "util/fs.h"
#include "util/proc.h"

/* The symbols have a prefix because other files have a `fail` of their own. */
#define fail(...) service_fail(__VA_ARGS__)
#define no_memory(reason) service_no_memory(reason)

#define CONFIG_FILE "config.yaml"
#define LOCK_POLL_US (100 * 1000)

void service_text_version(const char *text, size_t length,
                          char version[SERVICE_VERSION_CAP])
{
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(text, (CC_LONG)length, digest);
    for (size_t index = 0; index < sizeof(digest); index++)
        snprintf(version + 2 * index, 3, "%02x", digest[index]);
}

int service_name_spelled(const char *name, const char *dir,
                         char reason[SERVICE_REASON_CAP])
{
    char path[PATH_MAX];
    int fd = open(dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    int found = fd >= 0 && fcntl(fd, F_GETPATH, path) == 0;
    int error = errno;
    if (fd >= 0)
        close(fd);
    if (!found && error == ENOENT)
        return 0;
    if (!found)
        return fail(reason, error, "cannot inspect profile %s: %s", name,
                    strerror(error));
    const char *slash = strrchr(path, '/');
    if (slash && strcmp(slash + 1, name) == 0)
        return 0;
    return fail(reason, EEXIST, "profile %s has the directory of profile %s, "
                "whose name differs only in case", name,
                slash ? slash + 1 : path);
}

int service_definition_read(const char *name,
                            struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP])
{
    memset(definition, 0, sizeof(*definition));
    if (version)
        version[0] = '\0';
    reason[0] = '\0';
    struct profile located = { .kind = PROFILE_KIND_SERVICE };
    if (!profile_name_valid(name))
        return fail(reason, EINVAL, "invalid profile name");
    snprintf(located.name, sizeof(located.name), "%s", name);
    if (profile_locate(&located) != 0)
        return errno == EINVAL ?
            fail(reason, EINVAL, "~/.hamn is not a directory that only this "
                 "user can write") :
            fail(reason, errno, "%s", strerror(errno));
    int private = profile_directory_private(&located);
    if (private < 0)
        return fail(reason, errno, "%s", strerror(errno));
    if (!private)
        return fail(reason, EINVAL, "the profile directory is not a directory "
                    "that only this user can write");
    if (service_name_spelled(name, located.dir, reason) != 0)
        return -1;
    char *text, why[PROFILE_REASON_CAP] = "";
    size_t length;
    if (profile_config_read(&located, &text, &length, why) != 0)
        return fail(reason, errno, "%s", why[0] ? why : strerror(errno));
    int rc = service_definition_parse_stored(name, text, length, definition,
                                             reason);
    int error = errno;
    if (rc == 0) {
        memcpy(definition->dir, located.dir, sizeof(definition->dir));
        if (version)
            service_text_version(text, length, version);
    }
    free(text);
    errno = error;
    return rc;
}

/* ---- The files of a build ---- */

/* Whether directory holds HOME or is it, whatever spelling led there. Also
 * when HOME cannot be found, which leaves the question open. */
static int holds_home(const struct stat *directory)
{
    char path[PATH_MAX];
    const char *home = getenv("HOME");
    if (!home || !realpath(home, path))
        return 1;
    for (;;) {
        struct stat status;
        if (stat(path, &status) == 0 && status.st_dev == directory->st_dev &&
            status.st_ino == directory->st_ino)
            return 1;
        char *slash = strrchr(path, '/');
        if (!slash || !path[1])
            return 0;
        slash[slash == path] = '\0';
    }
}

/* Replaces *text with the path it names from base, links followed. */
static int resolve_path(const char *base, char **text, const char *key,
                        struct stat *status, char *reason)
{
    char joined[2 * PATH_MAX], resolved[PATH_MAX];
    snprintf(joined, sizeof(joined), "%s%s%s", (*text)[0] == '/' ? "" : base,
             (*text)[0] == '/' ? "" : "/", *text);
    if (!realpath(joined, resolved) || stat(resolved, status) != 0)
        return fail(reason, EINVAL, "spec.image.build.%s: %s: %s", key, *text,
                    strerror(errno));
    char *copy = strdup(resolved);
    if (!copy)
        return no_memory(reason);
    free(*text);
    *text = copy;
    return 0;
}

int service_definition_resolve(struct service_definition *definition,
                               const char *path,
                               char reason[SERVICE_REASON_CAP])
{
    reason[0] = '\0';
    if (!definition->build_context)
        return 0;
    /* The folder that holds the name path, not one that a link leads to. */
    char parent[PATH_MAX], folder[PATH_MAX];
    const char *slash = strrchr(path, '/');
    int length = slash ? (int)(slash - path) : 0;
    if (slash == path)
        length = 1;
    if (length >= (int)sizeof(parent))
        return fail(reason, EINVAL, "the path of the definition is too long");
    snprintf(parent, sizeof(parent), "%.*s", length ? length : 1,
             length ? path : ".");
    if (!realpath(parent, folder))
        return fail(reason, EINVAL, "cannot resolve the folder of the "
                    "definition: %s", strerror(errno));
    struct stat status;
    if (resolve_path(folder, &definition->build_context, "context", &status,
                     reason) != 0)
        return -1;
    if (!S_ISDIR(status.st_mode))
        return fail(reason, EINVAL, "spec.image.build.context is not a folder");
    if (holds_home(&status))
        return fail(reason, EINVAL, "spec.image.build.context must not be the "
                    "home folder or a folder above it: a build would get all "
                    "of its files");
    if (!profile_path_within(folder, definition->build_context))
        return fail(reason, EINVAL, "spec.image.build.context must be in the "
                    "folder of the definition file");
    if (!definition->build_dockerfile &&
        !(definition->build_dockerfile = strdup("Dockerfile")))
        return no_memory(reason);
    if (resolve_path(definition->build_context, &definition->build_dockerfile,
                     "dockerfile", &status, reason) != 0)
        return -1;
    if (!S_ISREG(status.st_mode))
        return fail(reason, EINVAL, "spec.image.build.dockerfile is not a "
                    "file");
    /* A build can ask for every file beside the Dockerfile as well. */
    snprintf(parent, sizeof(parent), "%s", definition->build_dockerfile);
    char *name = strrchr(parent, '/');
    name[name == parent] = '\0';
    if (stat(parent, &status) != 0)
        return fail(reason, errno, "spec.image.build.dockerfile: %s",
                    strerror(errno));
    if (holds_home(&status))
        return fail(reason, EINVAL, "spec.image.build.dockerfile must not be "
                    "directly in the home folder or a folder above it: a "
                    "build could get all files beside it");
    if (!profile_path_within(folder, definition->build_dockerfile))
        return fail(reason, EINVAL, "spec.image.build.dockerfile must be in "
                    "the folder of the definition file");
    return 0;
}

/* ---- Writing the file ---- */

int service_definition_save(const struct service_definition *definition,
                            char version[SERVICE_VERSION_CAP],
                            char reason[SERVICE_REASON_CAP])
{
    char *text;
    size_t length;
    version[0] = '\0';
    if (service_definition_text(definition, &text, &length, reason) != 0)
        return -1;
    char path[PROFILE_PATH_CAP + sizeof("/" CONFIG_FILE)];
    snprintf(path, sizeof(path), "%s/" CONFIG_FILE, definition->dir);
    int rc = fs_write_file_atomic(path, text, length, 0600);
    if (rc == 0)
        service_text_version(text, length, version);
    else
        fail(reason, errno, "%s", strerror(errno));
    int error = errno;
    free(text);
    errno = error;
    return rc;
}

/* ---- Beside the rest of Hamn ---- */

int service_address_parse(const char *text, struct service_address *address)
{
    struct service_address parsed;
    int is_ipv6;
    memset(&parsed, 0, sizeof(parsed));
    if (service_address_split(text, parsed.host, &parsed.port, &is_ipv6) != 0) {
        errno = EINVAL;
        return -1;
    }
    parsed.family = is_ipv6 ? AF_INET6 : AF_INET;
    *address = parsed;
    return 0;
}

void service_definition_profile(const struct service_definition *definition,
                                struct profile *profile)
{
    memset(profile, 0, sizeof(*profile));
    memcpy(profile->name, definition->name, sizeof(profile->name));
    memcpy(profile->dir, definition->dir, sizeof(profile->dir));
    profile->kind = PROFILE_KIND_SERVICE;
    profile->cpus = definition->cpus;
    profile->mem_mib = definition->mem_mib;
}

int service_socket_paths_fit(const char *dir)
{
    return strlen(dir) + strlen("/vmrun.sock") <
           sizeof(((struct sockaddr_un *)0)->sun_path);
}

/* ---- Several services ---- */

static int has_prefix(const char *text, const char *prefix)
{
    return strncmp(text, prefix, strlen(prefix)) == 0;
}

int service_file_name(const char *file)
{
    return has_prefix(file, SERVICE_ROOT_DISK_PREFIX) ||
        has_prefix(file, SERVICE_DATA_DISK) || has_prefix(file, "service-") ||
        has_prefix(file, "service.plist");
}

int service_kind_lost(const char *name, char reason[SERVICE_REASON_CAP])
{
    struct profile profile;
    enum profile_kind kind;
    if (profile_kind_read(name, &kind, reason) == 0 ?
            kind == PROFILE_KIND_SERVICE : errno == ENOENT)
        return 0;
    if (profile_read_existing_reason(&profile, name, reason) == 0)
        return 0;
    memset(&profile, 0, sizeof(profile));
    snprintf(profile.name, sizeof(profile.name), "%s", name);
    /* Every reader refuses a profile behind a link; what is there is not of
     * Hamn. */
    int fd = profile_locate(&profile) == 0 ?
        open(profile.dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC) : -1;
    DIR *directory = fd < 0 ? NULL : fdopendir(fd);
    if (!directory) {
        if (fd >= 0)
            close(fd);
        return 0;
    }
    int found = 0;
    for (struct dirent *entry; !found && (entry = readdir(directory));)
        found = service_file_name(entry->d_name);
    closedir(directory);
    return found;
}

/* One directory entry of ~/.hamn. *found says whether it is a profile. */
static int read_entry(const char *name, struct service_entry *entry,
                      int *found, char *reason)
{
    memset(entry, 0, sizeof(*entry));
    *found = 0;
    struct profile located;
    memset(&located, 0, sizeof(located));
    snprintf(located.name, sizeof(located.name), "%s", name);
    if (profile_locate(&located) != 0)
        return fail(reason, errno, "%s", strerror(errno));
    struct stat status;
    int unseen = lstat(located.dir, &status) != 0 ? errno : 0;
    /* Every reader refuses a profile behind a link, and a file is none. What
     * cannot be looked at now may well be a service. */
    if (unseen == ENOENT || (!unseen && !S_ISDIR(status.st_mode)))
        return 0;
    snprintf(entry->name, sizeof(entry->name), "%s", name);
    char marker[PROFILE_PATH_CAP + sizeof("/deleted")];
    snprintf(marker, sizeof(marker), "%s/deleted", located.dir);
    if (!unseen && lstat(marker, &status) == 0) {
        entry->state = SERVICE_ENTRY_DELETED;
        *found = 1;
        return 0;
    }
    if (unseen)
        errno = unseen;
    enum profile_kind kind;
    char why[SERVICE_REASON_CAP] = "";
    int rc = -1;
    if (errno == ENOENT) {
        /* Before the readers, which refuse a directory that others can write
         * to: without this file it is no profile, and theirs to use. */
        char config[PROFILE_PATH_CAP + sizeof("/" CONFIG_FILE)];
        snprintf(config, sizeof(config), "%s/" CONFIG_FILE, located.dir);
        if (lstat(config, &status) != 0 && errno == ENOENT)
            return 0;
        rc = profile_kind_read(name, &kind, why);
    }
    if (rc == 0 && kind == PROFILE_KIND_DOCKER) {
        if (!service_kind_lost(name, why)) {
            entry->state = SERVICE_ENTRY_DOCKER;
            *found = 1;
            return 0;
        }
        errno = EINVAL;
        rc = -1;
    }
    if (rc == 0)
        rc = service_definition_read(name, &entry->definition, NULL, why);
    if (rc == 0) {
        entry->state = SERVICE_ENTRY_SERVICE;
        *found = 1;
        return 0;
    }
    int error = errno;
    if (error == ENOENT)
        return 0;
    /* These say nothing about this profile, and the next would fare the
     * same. */
    if (error == ENOMEM || error == EMFILE || error == ENFILE)
        return fail(reason, error, "%s", strerror(error));
    entry->state = SERVICE_ENTRY_UNREADABLE;
    entry->reason = strdup(why[0] ? why : strerror(error));
    if (!entry->reason)
        return no_memory(reason);
    *found = 1;
    return 0;
}

int service_set_read(struct service_set *set, char reason[SERVICE_REASON_CAP])
{
    char root[PROFILE_PATH_CAP];
    memset(set, 0, sizeof(*set));
    reason[0] = '\0';
    if (!hamn_home(root, sizeof(root)))
        return fail(reason, EPERM, "~/.hamn is not a directory that only this "
                    "user can write");
    DIR *directory = opendir(root);
    if (!directory)
        return errno == ENOENT ? 0 :
            fail(reason, errno, "cannot list ~/.hamn: %s", strerror(errno));
    int rc = 0;
    while (rc == 0) {
        errno = 0;
        struct dirent *item = readdir(directory);
        if (!item) {
            if (errno)
                rc = fail(reason, errno, "cannot list ~/.hamn: %s",
                          strerror(errno));
            break;
        }
        if (!profile_name_valid(item->d_name))
            continue;
        struct service_entry entry;
        int found;
        rc = read_entry(item->d_name, &entry, &found, reason);
        if (rc != 0 || !found)
            continue;
        struct service_entry *entries =
            realloc(set->entries, (set->count + 1) * sizeof(*entries));
        if (!entries) {
            service_definition_free(&entry.definition);
            free(entry.reason);
            rc = no_memory(reason);
            break;
        }
        entries[set->count++] = entry;
        set->entries = entries;
    }
    int error = errno;
    closedir(directory);
    if (rc != 0)
        service_set_free(set);
    errno = error;
    return rc;
}

/* ---- The registration lock ---- */

int service_registration_lock_acquire(struct service_registration_lock *lock)
{
    lock->fd = -1;
    int fd = vm_lock_file_open(".services.lock");
    if (fd < 0)
        return -1;
    for (int waited = 0;; waited = 1) {
        if (flock(fd, LOCK_EX | LOCK_NB) == 0) {
            lock->fd = fd;
            return 0;
        }
        if (errno != EWOULDBLOCK && errno != EINTR)
            break;
        if (!waited)
            logmsg("waiting for another change of a service to finish ...");
        /* A blocking flock would miss a cancellation signal that arrives
         * just before it; polling sees the flag on the next pass. */
        if (proc_cancelled()) {
            errno = ECANCELED;
            break;
        }
        usleep(LOCK_POLL_US);
    }
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

void service_registration_lock_release(struct service_registration_lock *lock)
{
    if (lock->fd >= 0)
        close(lock->fd);
    lock->fd = -1;
}
