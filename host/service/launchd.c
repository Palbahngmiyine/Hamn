#include "service/launchd.h"

#include <CommonCrypto/CommonDigest.h>
#include <CoreFoundation/CoreFoundation.h>
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <launch.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include "core/log.h"
#include "util/fs.h"
#include "util/proc.h"

/* Then the hash of the HOME, a dot and the name of the service. */
#define LABEL_PREFIX "dev.hamn.service."

#define SOCKET_LISTEN "listen"
#define SOCKET_MESH "mesh"

/* What launchctl print answers for any job of a domain that does not exist, as
 * gui/<uid> without a graphical login session, and for a job that the domain
 * does not have. */
#define LAUNCHCTL_NO_DOMAIN 112
#define LAUNCHCTL_NOT_FOUND 113
/* Any launchctl call but the ones that wait for a process. */
#define LAUNCHCTL_MS 10000
/* Until the end of a process that gets SERVICE_JOB_EXIT_SEC. This and the next
 * one are the test's own in the test of this file. */
#ifndef PROCESS_END_MS
#define PROCESS_END_MS ((SERVICE_JOB_EXIT_SEC + 10) * 1000)
#endif
#ifndef MESH_SOCKET_MS
#define MESH_SOCKET_MS 10000
#endif
#define POLL_MS 100

/* Logs what failed with errno's text and keeps errno. */
static int fail(const char *what, const char *subject)
{
    int saved = errno;
    logerr("%s %s: %s", what, subject, strerror(saved));
    errno = saved;
    return -1;
}

/* ---- Names and paths ---- */

static int home_and_hash(char home[PROFILE_PATH_CAP],
                         char hash[SERVICE_HOME_HASH_CAP])
{
    const char *set = getenv("HOME");
    char real[PATH_MAX];
    if (!set || set[0] != '/' || strlen(set) >= PROFILE_PATH_CAP) {
        errno = EINVAL;
        return fail("cannot use", "HOME");
    }
    if (!realpath(set, real))
        return fail("cannot resolve HOME", set);
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(real, (CC_LONG)strlen(real), digest);
    snprintf(hash, SERVICE_HOME_HASH_CAP, "%02x%02x%02x%02x", digest[0],
             digest[1], digest[2], digest[3]);
    strcpy(home, set);
    return 0;
}

int service_home_hash(char hash[SERVICE_HOME_HASH_CAP])
{
    char home[PROFILE_PATH_CAP];
    return home_and_hash(home, hash);
}

int service_job_init(struct service_job *job, const char *name)
{
    memset(job, 0, sizeof(*job));
    job->launchctl = "launchctl";
    snprintf(job->domain, sizeof(job->domain), "gui/%u", (unsigned)getuid());
    if (!name[0] || strchr(name, '/') || strlen(name) >= sizeof(job->name)) {
        errno = EINVAL;
        return fail("cannot use the service name", name);
    }
    strcpy(job->name, name);
    char root[PROFILE_PATH_CAP], dir[PROFILE_PATH_CAP];
    if (home_and_hash(job->home, job->hash) != 0)
        return -1;
    snprintf(job->label, sizeof(job->label), LABEL_PREFIX "%s.%s",
             job->hash, name);
    struct {
        char *path;
        const char *parent, *middle, *last, *suffix;
    } paths[] = {
        { dir, root, "", name, "" },
        { job->plist, dir, "", "service.plist", "" },
        { job->login_plist, job->home, "Library/LaunchAgents/", job->label,
          ".plist" },
        { job->logs, dir, "", "logs", "" },
        { job->log, dir, "logs/", "service-run.log", "" },
        { job->mesh, dir, "", "mesh.sock", "" },
    };
    /* Without an errno the path did not fit. */
    errno = 0;
    int fits = hamn_home(root, sizeof(root)) != NULL;
    if (!fits && errno != 0) {
        int saved = errno;
        logerr("cannot use %s/.hamn, which must be a directory that only this "
               "user can write: %s", job->home, strerror(saved));
        errno = saved;
        return -1;
    }
    for (size_t i = 0; fits && i < sizeof(paths) / sizeof(paths[0]); i++)
        fits = snprintf(paths[i].path, PROFILE_PATH_CAP, "%s/%s%s%s",
                        paths[i].parent, paths[i].middle, paths[i].last,
                        paths[i].suffix) < PROFILE_PATH_CAP;
    if (!fits || strlen(job->mesh) >=
                     sizeof(((struct sockaddr_un *)0)->sun_path)) {
        errno = ENAMETOOLONG;
        return fail("the home directory's path is too long for service", name);
    }
    return 0;
}

/* ---- The property list ---- */

/* Adds value, which it takes over, to a dictionary under key, or to an array.
 * 0, or -1 without a value. */
static int add(CFTypeRef container, CFStringRef key, CFTypeRef value)
{
    if (!value)
        return -1;
    if (key)
        CFDictionarySetValue((CFMutableDictionaryRef)container, key, value);
    else
        CFArrayAppendValue((CFMutableArrayRef)container, value);
    CFRelease(value);
    return 0;
}

/* NULL when text is not UTF-8 or has a control character, which XML 1.0 cannot
 * hold. The writer escapes the characters that mean something in XML. */
static CFStringRef text_value(const char *text)
{
    for (const char *c = text; *c; c++)
        if ((unsigned char)*c < 0x20 || *c == 0x7f)
            return NULL;
    return CFStringCreateWithCString(NULL, text, kCFStringEncodingUTF8);
}

static CFNumberRef number_value(int number)
{
    return CFNumberCreate(NULL, kCFNumberIntType, &number);
}

static CFMutableDictionaryRef dictionary(void)
{
    return CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                     &kCFTypeDictionaryValueCallBacks);
}

static CFTypeRef arguments_value(const struct service_job *job,
                                 const char *program)
{
    CFMutableArrayRef arguments =
        CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks);
    if (arguments && (add(arguments, NULL, text_value(program)) != 0 ||
                      add(arguments, NULL, text_value("service-run")) != 0 ||
                      add(arguments, NULL, text_value(job->name)) != 0 ||
                      add(arguments, NULL, text_value(job->hash)) != 0)) {
        CFRelease(arguments);
        return NULL;
    }
    return arguments;
}

static CFTypeRef environment_value(const struct service_job *job)
{
    CFMutableDictionaryRef environment = dictionary();
    if (environment &&
        add(environment, CFSTR("HOME"), text_value(job->home)) != 0) {
        CFRelease(environment);
        return NULL;
    }
    return environment;
}

static CFTypeRef listen_value(const struct service_address *address)
{
    char port[8];
    snprintf(port, sizeof(port), "%u", address->port);
    CFMutableDictionaryRef socket = dictionary();
    if (socket &&
        (add(socket, CFSTR("SockNodeName"), text_value(address->host)) != 0 ||
         add(socket, CFSTR("SockServiceName"), text_value(port)) != 0 ||
         add(socket, CFSTR("SockFamily"),
             text_value(address->family == AF_INET6 ? "IPv6" : "IPv4")) !=
             0)) {
        CFRelease(socket);
        return NULL;
    }
    return socket;
}

static CFTypeRef mesh_value(const struct service_job *job)
{
    CFMutableDictionaryRef socket = dictionary();
    if (socket &&
        (add(socket, CFSTR("SockPathName"), text_value(job->mesh)) != 0 ||
         add(socket, CFSTR("SockPathMode"), number_value(0600)) != 0)) {
        CFRelease(socket);
        return NULL;
    }
    return socket;
}

static CFTypeRef sockets_value(const struct service_job *job,
                               const struct service_address *listen)
{
    CFMutableDictionaryRef sockets = dictionary();
    if (sockets &&
        (add(sockets, CFSTR(SOCKET_MESH), mesh_value(job)) != 0 ||
         (listen &&
          add(sockets, CFSTR(SOCKET_LISTEN), listen_value(listen)) != 0))) {
        CFRelease(sockets);
        return NULL;
    }
    return sockets;
}

char *service_job_plist(const struct service_job *job,
                        const struct service_job_settings *settings)
{
    CFMutableDictionaryRef list = dictionary();
    CFDataRef data = NULL;
    char *text = NULL;
    /* An unset ProcessType limits CPU and disk use, and the default interval
     * between two starts is 10 s, which a client would wait for. What the
     * process prints with logmsg goes to stdout. */
    if (settings->program[0] == '/' && list &&
        add(list, CFSTR("Label"), text_value(job->label)) == 0 &&
        add(list, CFSTR("ProgramArguments"),
            arguments_value(job, settings->program)) == 0 &&
        add(list, CFSTR("EnvironmentVariables"), environment_value(job)) ==
            0 &&
        add(list, CFSTR("ProcessType"), text_value("Interactive")) == 0 &&
        add(list, CFSTR("ThrottleInterval"), number_value(1)) == 0 &&
        add(list, CFSTR("ExitTimeOut"), number_value(SERVICE_JOB_EXIT_SEC)) ==
            0 &&
        add(list, CFSTR("StandardOutPath"), text_value(job->log)) == 0 &&
        add(list, CFSTR("StandardErrorPath"), text_value(job->log)) == 0 &&
        add(list, CFSTR("Sockets"), sockets_value(job, settings->listen)) ==
            0) {
        if (settings->always_on) {
            CFDictionarySetValue(list, CFSTR("RunAtLoad"), kCFBooleanTrue);
            CFDictionarySetValue(list, CFSTR("KeepAlive"), kCFBooleanTrue);
        }
        data = CFPropertyListCreateData(NULL, list,
                                        kCFPropertyListXMLFormat_v1_0, 0,
                                        NULL);
    }
    if (data) {
        size_t length = (size_t)CFDataGetLength(data);
        text = malloc(length + 1);
        if (text) {
            memcpy(text, CFDataGetBytePtr(data), length);
            text[length] = '\0';
        }
        CFRelease(data);
    }
    if (list)
        CFRelease(list);
    if (!text)
        errno = data ? ENOMEM : EINVAL;
    return text;
}

/* The first of ProgramArguments in the property list at path, or -1. */
static int listed_program(const char *path, char program[PATH_MAX])
{
    /* A list of Hamn has some 2 KiB. */
    UInt8 data[16384];
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0)
        return -1;
    ssize_t length = read(fd, data, sizeof(data));
    close(fd);
    if (length <= 0)
        return -1;
    CFDataRef text = CFDataCreate(NULL, data, length);
    CFPropertyListRef list = text ? CFPropertyListCreateWithData(NULL, text,
        kCFPropertyListImmutable, NULL, NULL) : NULL;
    int rc = -1;
    if (list && CFGetTypeID(list) == CFDictionaryGetTypeID()) {
        CFTypeRef arguments =
            CFDictionaryGetValue(list, CFSTR("ProgramArguments"));
        CFTypeRef first = arguments &&
            CFGetTypeID(arguments) == CFArrayGetTypeID() &&
            CFArrayGetCount(arguments) > 0 ?
            CFArrayGetValueAtIndex(arguments, 0) : NULL;
        if (first && CFGetTypeID(first) == CFStringGetTypeID() &&
            CFStringGetFileSystemRepresentation(first, program, PATH_MAX))
            rc = 0;
    }
    if (list)
        CFRelease(list);
    if (text)
        CFRelease(text);
    return rc;
}

int service_job_program_gone(const struct service_job *job,
                             char program[PATH_MAX])
{
    struct stat status;
    return (listed_program(job->plist, program) == 0 ||
            listed_program(job->login_plist, program) == 0) &&
        stat(program, &status) != 0 && (errno == ENOENT || errno == ENOTDIR);
}

int service_job_login_names(struct service_list *names)
{
    char hash[SERVICE_HOME_HASH_CAP], prefix[64], path[PROFILE_PATH_CAP];
    const char *home = getenv("HOME");
    *names = (struct service_list){ 0 };
    if (service_home_hash(hash) != 0)
        return -1;
    snprintf(prefix, sizeof(prefix), LABEL_PREFIX "%s.", hash);
    if (snprintf(path, sizeof(path), "%s/Library/LaunchAgents", home) >=
        (int)sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    DIR *directory = opendir(path);
    if (!directory)
        return errno == ENOENT ? 0 : -1;
    int error = 0;
    while (!error) {
        errno = 0;
        struct dirent *entry = readdir(directory);
        if (!entry) {
            error = errno;
            break;
        }
        size_t length = strlen(entry->d_name), start = strlen(prefix),
               end = strlen(".plist");
        char name[PROFILE_NAME_CAP];
        if (strncmp(entry->d_name, prefix, start) != 0 ||
            length <= start + end || length - start - end >= sizeof(name) ||
            strcmp(entry->d_name + length - end, ".plist") != 0)
            continue;
        memcpy(name, entry->d_name + start, length - start - end);
        name[length - start - end] = '\0';
        if (!profile_name_valid(name))
            continue;
        char **items = realloc(names->items,
                               (names->count + 1) * sizeof(*items));
        if (items)
            names->items = items;
        if (!items || !(items[names->count] = strdup(name))) {
            error = ENOMEM;
        } else {
            names->count++;
        }
    }
    closedir(directory);
    errno = error;
    return error ? -1 : 0;
}

/* Both property lists are gone. A link or a file in place of the profile folder
 * is no profile: what is behind a link stays, and in a file is nothing. */
static int remove_plists(const struct service_job *job)
{
    char dir[PROFILE_PATH_CAP];
    struct stat status;
    if (fs_unlink_if_exists(job->login_plist) != 0)
        return fail("cannot remove", job->login_plist);
    strcpy(dir, job->plist);
    *strrchr(dir, '/') = '\0';
    if (lstat(dir, &status) == 0 && !S_ISDIR(status.st_mode))
        return 0;
    if (fs_unlink_if_exists(job->plist) != 0)
        return fail("cannot remove", job->plist);
    return 0;
}

static int write_plist(const struct service_job *job,
                       const struct service_job_settings *settings)
{
    const char *path = settings->at_login ? job->login_plist : job->plist;
    if (remove_plists(job) != 0)
        return -1;
    if (fs_mkdirs(job->logs, 0700) != 0)
        return fail("cannot create", job->logs);
    if (settings->at_login) {
        char agents[PROFILE_PATH_CAP];
        strcpy(agents, job->login_plist);
        *strrchr(agents, '/') = '\0';
        if (fs_mkdirs(agents, 0700) != 0)
            return fail("cannot create", agents);
    }
    char *text = service_job_plist(job, settings);
    if (!text)
        return fail("cannot describe to launchd the service", job->name);
    int rc = fs_write_file_atomic(path, text, strlen(text), 0600);
    int saved = errno;
    free(text);
    errno = saved;
    return rc == 0 ? 0 : fail("cannot write", path);
}

/* ---- launchctl ---- */

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

/* 0 after sleeping until the next look; -1 with errno when the wait is over. */
static int wait_until(uint64_t deadline_ms)
{
    if (proc_cancelled()) {
        errno = ECANCELED;
        return -1;
    }
    if (awake_ms() >= deadline_ms) {
        errno = ETIMEDOUT;
        return -1;
    }
    usleep(POLL_MS * 1000);
    return 0;
}

/* The exit code, or -1 with errno when launchctl did not run to its end. Its
 * output goes to out, or nowhere. */
static int launchctl(const char *const argv[], unsigned timeout_ms, char *out,
                     size_t cap)
{
    char ignored[256];
    int truncated;
    int rc = proc_run_bounded_checked(argv, out ? out : ignored,
                                      out ? cap : sizeof(ignored), &truncated,
                                      timeout_ms);
    if (proc_cancelled())
        errno = ECANCELED;
    else if (rc == PROC_RUN_TIMEOUT)
        errno = ETIMEDOUT;
    else if (rc >= 0 && rc != 127)
        return rc;
    else if (rc == 127)
        errno = ENOENT;
    return -1;
}

static void job_target(const struct service_job *job, char target[192])
{
    snprintf(target, 192, "%s/%s", job->domain, job->label);
}

int service_job_registered(const struct service_job *job)
{
    char target[192];
    job_target(job, target);
    int rc = launchctl((const char *const[]){ job->launchctl, "print", target,
                                              NULL },
                       LAUNCHCTL_MS, NULL, 0);
    if (rc == 0)
        return 1;
    if (rc == LAUNCHCTL_NOT_FOUND || rc == LAUNCHCTL_NO_DOMAIN)
        return 0;
    if (rc > 0) {
        logerr("launchctl cannot tell whether service %s is registered (exit "
               "%d)", job->name, rc);
        errno = EIO;
        return -1;
    }
    return fail("cannot ask launchctl about service", job->name);
}

/* Ends the registration and waits for its end. */
static int bootout(const struct service_job *job)
{
    uint64_t deadline_ms = awake_ms() + PROCESS_END_MS;
    int registered = service_job_registered(job);
    if (registered <= 0)
        return registered;
    char target[192];
    job_target(job, target);
    /* Whatever it answers: only the end counts, and it also fails when the
     * job is ending already. */
    (void)launchctl((const char *const[]){ job->launchctl, "bootout", target,
                                           NULL },
                    PROCESS_END_MS, NULL, 0);
    while ((registered = service_job_registered(job)) == 1)
        if (wait_until(deadline_ms) != 0)
            return fail("launchd still has the service", job->name);
    return registered;
}

int service_job_unregister(const struct service_job *job)
{
    int removed = remove_plists(job);
    int saved = errno;
    if (bootout(job) != 0)
        return -1;
    errno = saved;
    return removed;
}

/* ---- Registration ---- */

/* 1 a socket is at mesh, 0 nothing is, -1 with errno EEXIST for anything
 * else, which launchd would register the service beside without a socket. */
static int mesh_socket_exists(const struct service_job *job)
{
    struct stat sb;
    if (lstat(job->mesh, &sb) != 0)
        return errno == ENOENT ? 0 : fail("cannot look at", job->mesh);
    if (S_ISSOCK(sb.st_mode))
        return 1;
    errno = EEXIST;
    return fail("something that is not a socket is at", job->mesh);
}

static int bootstrap(const struct service_job *job, const char *plist)
{
    int rc = launchctl((const char *const[]){ job->launchctl, "bootstrap",
                                              job->domain, plist, NULL },
                       LAUNCHCTL_MS, NULL, 0);
    if (rc < 0)
        return fail("launchctl did not register the service", job->name);
    if (rc > 0) {
        logerr("launchd refused to register service %s (launchctl bootstrap "
               "%s: exit %d); it needs a graphical login session of this user",
               job->name, job->domain, rc);
        errno = EIO;
        return -1;
    }
    uint64_t deadline_ms = awake_ms() + MESH_SOCKET_MS;
    int there;
    while ((there = mesh_socket_exists(job)) == 0)
        if (wait_until(deadline_ms) != 0)
            return fail("launchd did not open", job->mesh);
    return there < 0 ? -1 : 0;
}

int service_job_register(const struct service_job *job,
                         const struct service_job_settings *settings)
{
    int registered = service_job_registered(job);
    if (registered != 0) {
        if (registered > 0) {
            errno = EEXIST;
            (void)fail("launchd has already the service", job->name);
        }
        return -1;
    }
    /* An old socket would look like the new one. */
    int there = mesh_socket_exists(job);
    if (there < 0)
        return -1;
    if (there && fs_unlink_if_exists(job->mesh) != 0)
        return fail("cannot remove", job->mesh);
    const char *plist = settings->at_login ? job->login_plist : job->plist;
    int written = write_plist(job, settings) == 0;
    if (written && bootstrap(job, plist) == 0)
        return 0;

    int saved = errno;
    char reason[1024];
    struct stat status;
    /* Without its list the registration was ended by a stop, and what launchctl
     * or the wait for the socket says of that is no reason. */
    if (written && lstat(plist, &status) != 0 && errno == ENOENT) {
        saved = EIDRM;
        logerr("service %s was stopped while it was being registered",
               job->name);
    }
    snprintf(reason, sizeof(reason), "%s", log_last_error());
    /* Also after a cancellation: nobody else would end it. */
    proc_cleanup_begin();
    int undone = service_job_unregister(job);
    proc_cleanup_end();
    if (undone != 0)
        logerr("%s; it may still be registered with launchd as %s", reason,
               job->label);
    else
        logerr("%s", reason);
    errno = saved;
    return -1;
}

/* The last word of kickstart's output, which is the PID alone on macOS 27. */
static pid_t printed_pid(const char *output)
{
    size_t length = strlen(output), start = length;
    while (start > 0 && !strchr(" \t\n", output[start - 1]))
        start--;
    const char *word = output + start;
    char *end = NULL;
    errno = 0;
    long value = strtol(word, &end, 10);
    return word[0] >= '1' && word[0] <= '9' && !*end && !errno && value > 1 &&
                   value <= INT_MAX ? (pid_t)value : -1;
}

int service_job_start(const struct service_job *job, int restart, pid_t *pid)
{
    char target[192], output[256];
    job_target(job, target);
    const char *argv[6] = { job->launchctl, "kickstart" };
    int argc = 2;
    if (restart)
        argv[argc++] = "-k";
    argv[argc++] = "-p";
    argv[argc] = target;
    *pid = -1;
    int rc = launchctl(argv, LAUNCHCTL_MS + (restart ? PROCESS_END_MS : 0),
                       output, sizeof(output));
    if (rc < 0)
        return fail("launchctl did not start the service", job->name);
    if (rc > 0) {
        logerr("launchd did not start service %s (launchctl kickstart: exit "
               "%d)", job->name, rc);
        errno = EIO;
        return -1;
    }
    *pid = printed_pid(output);
    if (*pid < 0) {
        logerr("launchctl started service %s without naming its process",
               job->name);
        errno = EPROTO;
        return -1;
    }
    return 0;
}

/* ---- Sockets ---- */

/* The one descriptor of the socket called name: 1 with *fd set, 0 when the
 * property list has none of that name, -1 with errno and nothing open. The
 * manual has ENOENT for a missing name and ESRCH for a process that launchd did
 * not start; macOS 27.2.1 says ESRCH for both. So is_job tells whether another
 * socket has shown that launchd did start this one. */
static int activate(const char *name, int is_job, int *fd)
{
    int *fds = NULL;
    size_t count = 0;
    int rc = launch_activate_socket(name, &fds, &count);
    if (rc == ENOENT || (rc == ESRCH && is_job))
        return 0;
    if (rc != 0) {
        errno = rc;
        return fail("launchd does not hand over the socket", name);
    }
    int flags = count == 1 ? fcntl(fds[0], F_GETFL) : -1;
    if (count == 1 && flags >= 0 &&
        fcntl(fds[0], F_SETFL, flags | O_NONBLOCK) == 0 &&
        fcntl(fds[0], F_SETFD, FD_CLOEXEC) == 0) {
        *fd = fds[0];
        free(fds);
        return 1;
    }
    for (size_t i = 0; i < count; i++)
        close(fds[i]);
    free(fds);
    errno = EPROTO;
    return fail("launchd did not hand over exactly one socket", name);
}

static int listen_address(int fd, struct service_address *address)
{
    union {
        struct sockaddr any;
        struct sockaddr_in in;
        struct sockaddr_in6 in6;
    } bound = { 0 };
    socklen_t length = sizeof(bound);
    if (getsockname(fd, &bound.any, &length) != 0)
        return fail("cannot read the address of the socket", SOCKET_LISTEN);
    address->family = bound.any.sa_family;
    int is_v6 = address->family == AF_INET6;
    address->port = ntohs(is_v6 ? bound.in6.sin6_port : bound.in.sin_port);
    if (address->port == 0) {
        errno = EADDRINUSE;
        return fail("another program had the listen address when launchd "
                    "opened the socket", SOCKET_LISTEN);
    }
    const void *host = is_v6 ? (const void *)&bound.in6.sin6_addr
                             : (const void *)&bound.in.sin_addr;
    if ((!is_v6 && address->family != AF_INET) ||
        !inet_ntop(address->family, host, address->host,
                   sizeof(address->host))) {
        errno = EPROTO;
        return fail("launchd handed over a wrong socket", SOCKET_LISTEN);
    }
    return 0;
}

/* Its address says nothing: launchd binds a name of its own and then moves the
 * file to the path of the property list. */
static int is_mesh_socket(int fd)
{
    struct sockaddr_un bound = { 0 };
    socklen_t length = sizeof(bound);
    if (getsockname(fd, (struct sockaddr *)&bound, &length) == 0 &&
        bound.sun_family == AF_UNIX)
        return 0;
    errno = EPROTO;
    return fail("launchd handed over a wrong socket", SOCKET_MESH);
}

int service_sockets_take(struct service_sockets *sockets)
{
    *sockets = (struct service_sockets){ .listen = -1, .mesh = -1 };
    int mesh = activate(SOCKET_MESH, 0, &sockets->mesh);
    if (mesh == 0) {
        errno = ENOENT;
        (void)fail("the service was registered without the socket",
                   SOCKET_MESH);
    }
    int listen = mesh == 1 ? activate(SOCKET_LISTEN, 1, &sockets->listen) : -1;
    if (mesh == 1 && listen >= 0 && is_mesh_socket(sockets->mesh) == 0 &&
        (listen == 0 ||
         listen_address(sockets->listen, &sockets->listen_address) == 0))
        return 0;
    int saved = errno;
    if (sockets->mesh >= 0)
        close(sockets->mesh);
    if (sockets->listen >= 0)
        close(sockets->listen);
    *sockets = (struct service_sockets){ .listen = -1, .mesh = -1 };
    errno = saved;
    return -1;
}
