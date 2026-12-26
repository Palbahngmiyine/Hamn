/* service/launchd.h without launchd: this program is also the launchctl that
 * the cases run, when it is called by that name (fake_launchctl), and hands
 * out the sockets (fake_launch_activate_socket). It includes launchd.c, to put
 * that function and its own deadlines in place. What the real launchd does is
 * written down in service/launchd.h. */
#include <CoreFoundation/CoreFoundation.h>
#include <arpa/inet.h>
#include <assert.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include <launch.h>

/* Long enough for a slow machine. Only a case that expects one of them to pass
 * makes it short. */
static unsigned process_end_ms = 30 * 1000, mesh_socket_ms = 30 * 1000;
enum { SHORT_MS = 300 };

static int fake_launch_activate_socket(const char *name, int **fds,
                                       size_t *count);

/* The readdir call, from 1, that fails with EIO; 0: none does. */
static int failing_readdir;

static struct dirent *fake_readdir(DIR *directory)
{
    if (failing_readdir && --failing_readdir == 0) {
        errno = EIO;
        return NULL;
    }
    return readdir(directory);
}

#define PROCESS_END_MS process_end_ms
#define MESH_SOCKET_MS mesh_socket_ms
#define launch_activate_socket fake_launch_activate_socket
#define readdir fake_readdir
#include "../../host/service/launchd.c"
#undef readdir

static char root[PATH_MAX];

/* A file of the fake: its calls, what it is to answer and what it knows. */
static const char *fake(const char *name)
{
    static char path[4][PATH_MAX];
    static int next;
    next = (next + 1) % 4;
    snprintf(path[next], sizeof(path[next]), "%s/fake/%s",
             root[0] ? root : getenv("FAKE_ROOT"), name);
    return path[next];
}

static int exists(const char *path)
{
    struct stat sb;
    return lstat(path, &sb) == 0;
}

static void write_text(const char *path, const char *text)
{
    assert(fs_write_file_atomic(path, text, strlen(text), 0600) == 0);
}

/* The file's text, "" when it is not there. */
static char *read_text(const char *path)
{
    static char text[2][16384];
    static int next;
    next = !next;
    int fd = open(path, O_RDONLY);
    ssize_t length = fd < 0 ? 0 : read(fd, text[next], sizeof(text[0]) - 1);
    assert(length >= 0);
    if (fd >= 0)
        close(fd);
    text[next][length] = '\0';
    return text[next];
}

static int bind_unix(const char *path)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    assert(strlen(path) < sizeof(address.sun_path));
    strcpy(address.sun_path, path);
    assert(fd >= 0 && bind(fd, (struct sockaddr *)&address,
                           sizeof(address)) == 0 && listen(fd, 4) == 0);
    return fd;
}

/* ---- launchctl ---- */

/* An exit code that a case asked for, or 0. */
static int asked_code(const char *command)
{
    char name[64];
    snprintf(name, sizeof(name), "%s-rc", command);
    return atoi(read_text(fake(name)));
}

static int fake_launchctl(int argc, char **argv)
{
    FILE *calls = fopen(fake("calls"), "a");
    assert(calls);
    for (int i = 1; i < argc; i++)
        fprintf(calls, "%s%s", i == 1 ? "" : " ", argv[i]);
    fprintf(calls, "\n");
    fclose(calls);
    /* Must not reach anybody. */
    fprintf(stderr, "launchctl noise\n");
    int code = asked_code(argv[1]);
    if (strcmp(argv[1], "print") == 0) {
        if (code)
            return code;
        /* A process that ends slowly: so many more answers. */
        int ending = atoi(read_text(fake("ending")));
        if (ending > 0 && !exists(fake("registered"))) {
            char left[16];
            snprintf(left, sizeof(left), "%d", ending - 1);
            write_text(fake("ending"), left);
            return 0;
        }
        return exists(fake("registered")) ? 0 : 113;
    }
    if (strcmp(argv[1], "bootstrap") == 0) {
        /* A stop in another process. */
        if (exists(fake("list-goes")))
            assert(unlink(argv[3]) == 0);
        if (code)
            return code;
        write_text(fake("loaded"), read_text(argv[3]));
        write_text(fake("registered"), "");
        char *mode = read_text(fake("mesh"));
        /* launchd opens the socket after it has answered. */
        if (strcmp(mode, "none") != 0 && fork() == 0) {
            close(STDOUT_FILENO);
            close(STDERR_FILENO);
            usleep(150 * 1000);
            if (strcmp(mode, "file") == 0)
                write_text(getenv("FAKE_MESH"), "");
            else
                bind_unix(getenv("FAKE_MESH"));
            _exit(0);
        }
        return 0;
    }
    if (strcmp(argv[1], "bootout") == 0) {
        if (!exists(fake("stays")))
            (void)unlink(fake("registered"));
        return code;
    }
    assert(strcmp(argv[1], "kickstart") == 0);
    fputs(read_text(fake("kickstart-out")), stdout);
    return code;
}

/* ---- Cases ---- */

static struct service_job job;
static const struct service_address ADDRESS = { AF_INET, "127.0.0.1", 18080 };
static const struct service_job_settings ASLEEP = {
    .program = "/opt/bin/hamn", .listen = &ADDRESS,
};

/* HOME is <root>/<home>, with the profile directory of "web". */
static void begin(const char *home)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/%s", root, home);
    assert(fs_mkdirs(path, 0700) == 0);
    assert(setenv("HOME", path, 1) == 0);
    assert(service_job_init(&job, "web") == 0);
    *strrchr(strcpy(path, job.plist), '/') = '\0';
    assert(fs_mkdirs(path, 0700) == 0);
    assert(setenv("FAKE_MESH", job.mesh, 1) == 0);
    job.launchctl = "launchctl";
    strcpy(job.domain, "test/7");
}

/* %T stands for the job's target. */
static void expect_calls(const char *expected)
{
    char text[2048] = "";
    size_t used = 0;
    for (const char *c = expected; *c; c++) {
        if (c[0] != '%' || c[1] != 'T') {
            text[used++] = *c;
            continue;
        }
        used += (size_t)snprintf(text + used, sizeof(text) - used, "%s/%s",
                                 job.domain, job.label);
        c++;
    }
    char *calls = read_text(fake("calls"));
    if (strcmp(calls, text) != 0) {
        fprintf(stderr, "launchctl calls:\n%sexpected:\n%s", calls, text);
        abort();
    }
}

static void names_follow_the_real_home(void)
{
    begin("home");
    char other[SERVICE_HOME_HASH_CAP], linked[PATH_MAX], command[PATH_MAX * 2],
        expected[SERVICE_HOME_HASH_CAP] = "", label[128];
    snprintf(command, sizeof(command),
             "printf %%s '%s/home' | /usr/bin/shasum -a 256", root);
    FILE *sum = popen(command, "r");
    assert(sum && fread(expected, 1, 8, sum) == 8);
    pclose(sum);
    assert(strcmp(job.hash, expected) == 0);
    snprintf(label, sizeof(label), "dev.hamn.service.%s.web", expected);
    assert(strcmp(job.label, label) == 0);

    snprintf(linked, sizeof(linked), "%s/linked", root);
    assert(symlink("home", linked) == 0 && setenv("HOME", linked, 1) == 0);
    struct service_job through;
    assert(service_job_init(&through, "web") == 0 &&
           strcmp(through.label, job.label) == 0 &&
           strcmp(through.home, linked) == 0);
    assert(setenv("HOME", root, 1) == 0 && service_home_hash(other) == 0 &&
           strcmp(other, job.hash) != 0);
    assert(service_job_init(&through, "../web") == -1 && errno == EINVAL);
    assert(unsetenv("HOME") == 0 && service_home_hash(other) == -1);

    /* mesh.sock must fit a socket address. */
    snprintf(linked, sizeof(linked), "%s/%0*d", root, 90, 0);
    assert(mkdir(linked, 0700) == 0 && setenv("HOME", linked, 1) == 0);
    assert(service_job_init(&through, "web") == -1 && errno == ENAMETOOLONG);
    assert(rmdir(linked) == 0);
}

/* Nothing is wrong with the length of the path. */
static void expect_unusable_hamn_directory(void)
{
    struct service_job unusable;
    assert(service_job_init(&unusable, "web") == -1);
    int seen = errno;
    if (seen != EPERM || strstr(log_last_error(), "too long") ||
        !strstr(log_last_error(), "/.hamn")) {
        fprintf(stderr, "errno %d, expected %d: %s\n", seen, EPERM,
                log_last_error());
        abort();
    }
}

static void a_hamn_directory_that_others_can_write_is_named(void)
{
    begin("home");
    char dir[PATH_MAX], aside[PATH_MAX];
    snprintf(dir, sizeof(dir), "%s/home/.hamn", root);
    snprintf(aside, sizeof(aside), "%s/home/aside", root);
    assert(chmod(dir, 0775) == 0);
    expect_unusable_hamn_directory();
    assert(rename(dir, aside) == 0);
    write_text(dir, "a file");
    expect_unusable_hamn_directory();
}

static CFPropertyListRef parsed(const char *text)
{
    CFDataRef data = CFDataCreate(NULL, (const UInt8 *)text,
                                  (CFIndex)strlen(text));
    CFPropertyListRef list = CFPropertyListCreateWithData(
        NULL, data, kCFPropertyListImmutable, NULL, NULL);
    CFRelease(data);
    assert(list && CFGetTypeID(list) == CFDictionaryGetTypeID());
    return list;
}

/* The value at a path such as "Sockets.mesh.SockPathMode", as text. */
static const char *value_at(CFPropertyListRef list, const char *path)
{
    static char text[4][PATH_MAX];
    static int next;
    next = (next + 1) % 4;
    char keys[256], *rest = keys;
    snprintf(keys, sizeof(keys), "%s", path);
    CFTypeRef value = list;
    for (char *key; value && (key = strsep(&rest, "."));) {
        CFStringRef name = CFStringCreateWithCString(NULL, key,
                                                     kCFStringEncodingUTF8);
        value = CFDictionaryGetValue(value, name);
        CFRelease(name);
    }
    int number = 0;
    if (!value)
        return NULL;
    if (value == kCFBooleanTrue)
        return "true";
    if (CFGetTypeID(value) == CFNumberGetTypeID() &&
        CFNumberGetValue(value, kCFNumberIntType, &number))
        snprintf(text[next], sizeof(text[0]), "%d", number);
    else
        assert(CFStringGetCString(value, text[next], sizeof(text[0]),
                                  kCFStringEncodingUTF8));
    return text[next];
}

static void expect_value(CFPropertyListRef list, const char *path,
                         const char *expected)
{
    const char *value = value_at(list, path);
    if (expected ? !value || strcmp(value, expected) != 0 : value != NULL) {
        fprintf(stderr, "%s is %s, expected %s\n", path,
                value ? value : "absent", expected ? expected : "absent");
        abort();
    }
}

static void the_property_list_says_what_was_meant(void)
{
    begin("a&b <c> \"d\" 'e' ]]> \xed\x95\xa8");
    assert(setenv("HAMN_ADMISSION_MEMORY_PRESSURE", "warn", 1) == 0);
    char *text = service_job_plist(&job, &ASLEEP);
    assert(text && !strstr(text, "ADMISSION"));
    CFDictionaryRef list = parsed(text);
    expect_value(list, "Label", job.label);
    CFArrayRef arguments =
        CFDictionaryGetValue(list, CFSTR("ProgramArguments"));
    const char *expected[] = { "/opt/bin/hamn", "service-run", "web",
                               job.hash };
    assert(CFArrayGetCount(arguments) == 4);
    for (CFIndex i = 0; i < 4; i++) {
        char argument[256];
        assert(CFStringGetCString(CFArrayGetValueAtIndex(arguments, i),
                                  argument, sizeof(argument),
                                  kCFStringEncodingUTF8) &&
               strcmp(argument, expected[i]) == 0);
    }
    expect_value(list, "EnvironmentVariables.HOME", getenv("HOME"));
    assert(CFDictionaryGetCount(CFDictionaryGetValue(
               list, CFSTR("EnvironmentVariables"))) == 1);
    expect_value(list, "ProcessType", "Interactive");
    expect_value(list, "ThrottleInterval", "1");
    expect_value(list, "ExitTimeOut", "30");
    expect_value(list, "StandardErrorPath", job.log);
    expect_value(list, "StandardOutPath", job.log);
    expect_value(list, "Sockets.mesh.SockPathName", job.mesh);
    expect_value(list, "Sockets.mesh.SockPathMode", "384"); /* 0600 */
    expect_value(list, "Sockets.listen.SockNodeName", "127.0.0.1");
    expect_value(list, "Sockets.listen.SockServiceName", "18080");
    expect_value(list, "Sockets.listen.SockFamily", "IPv4");
    /* RunAtLoad and KeepAlive are not there, nor anything else. */
    assert(CFDictionaryGetCount(list) == 9);
    CFRelease(list);
    free(text);

    struct service_job_settings settings = ASLEEP;
    settings.listen = &(struct service_address){ AF_INET6, "::1", 65535 };
    settings.always_on = 1;
    text = service_job_plist(&job, &settings);
    list = parsed(text);
    expect_value(list, "Sockets.listen.SockNodeName", "::1");
    expect_value(list, "Sockets.listen.SockServiceName", "65535");
    expect_value(list, "Sockets.listen.SockFamily", "IPv6");
    expect_value(list, "RunAtLoad", "true");
    expect_value(list, "KeepAlive", "true");
    CFRelease(list);
    free(text);

    settings.listen = NULL;
    text = service_job_plist(&job, &settings);
    list = parsed(text);
    expect_value(list, "Sockets.listen.SockNodeName", NULL);
    expect_value(list, "Sockets.mesh.SockPathName", job.mesh);
    CFRelease(list);
    free(text);

    settings.program = "hamn";
    assert(!service_job_plist(&job, &settings) && errno == EINVAL);
    static const char *const bad[] = { "/a\nb", "/a\x01", "/a\x7f",
                                       "/a\xff", "/a\xed\xa0\x80" };
    for (size_t i = 0; i < sizeof(bad) / sizeof(bad[0]); i++) {
        struct service_job wrong = job;
        strcpy(wrong.home, bad[i]);
        errno = 0;
        assert(!service_job_plist(&wrong, &ASLEEP) && errno == EINVAL);
    }
}

static void expect_only(const char *there, const char *gone)
{
    struct stat sb;
    assert(lstat(there, &sb) == 0 && (sb.st_mode & 07777) == 0600);
    assert(!exists(gone));
}

static void login_files_of_this_home_name_their_services(void)
{
    struct service_list names;
    char agents[PATH_MAX], path[PATH_MAX], hash[SERVICE_HOME_HASH_CAP];
    begin("home");
    assert(service_job_login_names(&names) == 0 && names.count == 0);
    *strrchr(strcpy(agents, job.login_plist), '/') = '\0';
    assert(!exists(agents) && fs_mkdirs(agents, 0700) == 0);
    assert(service_home_hash(hash) == 0);
    static const char *const others[] = {
        "dev.hamn.service.00000000.web.plist", "com.example.plist",
        "dev.hamn.service.%s.web", "dev.hamn.service.%s..plist",
        "dev.hamn.service.%s.a b.plist",
    };
    for (size_t i = 0; i < sizeof(others) / sizeof(others[0]); i++) {
        const char *mark = strstr(others[i], "%s");
        snprintf(path, sizeof(path), "%s/%.*s%s%s", agents,
                 (int)(mark ? mark - others[i] : 0), others[i],
                 mark ? hash : "", mark ? mark + 2 : others[i]);
        write_text(path, "");
    }
    assert(service_job_login_names(&names) == 0 && names.count == 0);
    write_text(job.login_plist, "");
    assert(service_job_login_names(&names) == 0 && names.count == 1 &&
           strcmp(names.items[0], job.name) == 0);
    service_list_free(&names);
    /* A folder that cannot be read to its end is not one without services. */
    for (int call = 1; call <= 9; call++) {
        failing_readdir = call;
        errno = 0;
        assert(service_job_login_names(&names) == -1 && errno == EIO);
        assert(names.count <= 1);
        service_list_free(&names);
    }
    failing_readdir = 0;
    expect_calls("");
}

/* A profile folder that is a link is no profile, and what it leads to is not
 * the service's: only the registration ends. */
static void an_unregistration_removes_nothing_behind_a_link(void)
{
    begin("home");
    char dir[PATH_MAX], elsewhere[PATH_MAX], list[PATH_MAX + 16];
    *strrchr(strcpy(dir, job.plist), '/') = '\0';
    snprintf(elsewhere, sizeof(elsewhere), "%s/elsewhere", root);
    snprintf(list, sizeof(list), "%s/service.plist", elsewhere);
    assert(rename(dir, elsewhere) == 0 && symlink(elsewhere, dir) == 0);
    write_text(list, "of somebody else");
    assert(fs_mkdirs(fake(""), 0700) == 0);
    write_text(fake("registered"), "");
    assert(service_job_unregister(&job) == 0);
    assert(!exists(fake("registered")) && exists(list));
    /* Nor does a file in its place keep the registration alive. */
    assert(unlink(dir) == 0);
    write_text(dir, "");
    write_text(fake("registered"), "");
    assert(service_job_unregister(&job) == 0);
    assert(!exists(fake("registered")) && exists(dir));
}

static void a_registration_replaces_what_is_left(void)
{
    begin("home");
    /* From an earlier registration with atLogin, and an old socket. */
    assert(fs_mkdirs(fake(""), 0700) == 0);
    char agents[PATH_MAX];
    *strrchr(strcpy(agents, job.login_plist), '/') = '\0';
    assert(fs_mkdirs(agents, 0700) == 0);
    write_text(job.login_plist, "old");
    close(bind_unix(job.mesh));
    struct stat old, new;
    char aside[PATH_MAX];
    snprintf(aside, sizeof(aside), "%s.old", job.mesh);
    /* A second name keeps the inode number from being used again. */
    assert(lstat(job.mesh, &old) == 0 && link(job.mesh, aside) == 0);

    assert(service_job_register(&job, &ASLEEP) == 0);
    char expected[PATH_MAX + 256];
    snprintf(expected, sizeof(expected), "print %%T\nbootstrap test/7 %s\n",
             job.plist);
    expect_calls(expected);
    expect_only(job.plist, job.login_plist);
    assert(strcmp(read_text(fake("loaded")), read_text(job.plist)) == 0);
    assert(lstat(job.mesh, &new) == 0 && S_ISSOCK(new.st_mode) &&
           new.st_ino != old.st_ino);
    assert(lstat(job.logs, &new) == 0 && S_ISDIR(new.st_mode));

    /* Not twice; and the lists of the one there is stay. */
    assert(service_job_register(&job, &ASLEEP) == -1 && errno == EEXIST);
    assert(exists(job.plist) && exists(job.mesh));

    assert(unlink(fake("registered")) == 0);
    struct service_job_settings settings = ASLEEP;
    settings.at_login = 1;
    assert(service_job_register(&job, &settings) == 0);
    expect_only(job.login_plist, job.plist);
}

static void nothing_but_a_socket_is_replaced(void)
{
    begin("home");
    write_text(job.mesh, "a file");
    assert(service_job_register(&job, &ASLEEP) == -1 && errno == EEXIST);
    expect_calls("print %T\n");
    assert(strcmp(read_text(job.mesh), "a file") == 0 && !exists(job.plist));
}

/* Each way in which a registration can fail after launchd was asked leaves no
 * registration and no list, and keeps its own reason. */
static void expect_undone(int error, const char *reason)
{
    assert(service_job_register(&job, &ASLEEP) == -1);
    int seen = errno;
    if (seen != error || !strstr(log_last_error(), reason)) {
        fprintf(stderr, "errno %d, expected %d: %s\n", seen, error,
                log_last_error());
        abort();
    }
    assert(!exists(fake("registered")) && !exists(job.plist) &&
           !exists(job.login_plist));
}

static void a_refused_registration_is_undone(void)
{
    begin("home");
    write_text(fake("bootstrap-rc"), "5");
    expect_undone(EIO, "exit 5");
}

static void a_registration_without_a_socket_is_undone(void)
{
    begin("home");
    write_text(fake("mesh"), "none");
    mesh_socket_ms = SHORT_MS;
    expect_undone(ETIMEDOUT, "mesh.sock");
}

static void a_file_in_the_sockets_place_undoes_the_registration(void)
{
    begin("home");
    write_text(fake("mesh"), "file");
    expect_undone(EEXIST, "not a socket");
}

/* Whether launchd misses the list or has read it before the stop: the caller
 * learns that nothing was wrong with the registration. */
static void a_registration_that_a_stop_ends_says_so(void)
{
    begin("home");
    write_text(fake("list-goes"), "");
    write_text(fake("bootstrap-rc"), "5");
    expect_undone(EIDRM, "was stopped");
    assert(unlink(fake("bootstrap-rc")) == 0);
    write_text(fake("mesh"), "none");
    mesh_socket_ms = SHORT_MS;
    expect_undone(EIDRM, "was stopped");
}

static void cancel(int signal)
{
    (void)signal;
    proc_request_cancel();
}

/* The cancellation comes while the socket is waited for. */
static void a_cancelled_registration_is_undone(void)
{
    begin("home");
    write_text(fake("mesh"), "none");
    assert(signal(SIGUSR1, cancel) != SIG_ERR);
    pid_t test = getpid(), canceller = fork();
    assert(canceller >= 0);
    if (canceller == 0) {
        for (int i = 0; i < 1000 && !exists(fake("registered")); i++)
            usleep(10 * 1000);
        /* launchctl has answered by then: its call is being reaped. */
        usleep(100 * 1000);
        _exit(kill(test, SIGUSR1));
    }
    expect_undone(ECANCELED, "");
    /* And it does not start again without being asked to. */
    assert(service_job_register(&job, &ASLEEP) == -1 && errno == ECANCELED);
}

static void a_rollback_that_fails_is_told(void)
{
    begin("home");
    write_text(fake("mesh"), "none");
    write_text(fake("stays"), "");
    mesh_socket_ms = process_end_ms = SHORT_MS;
    assert(service_job_register(&job, &ASLEEP) == -1 && errno == ETIMEDOUT);
    assert(strstr(log_last_error(), "may still be registered") &&
           strstr(log_last_error(), job.label));
}

static void an_unregistration_waits_for_the_process(void)
{
    begin("home");
    char agents[PATH_MAX];
    *strrchr(strcpy(agents, job.login_plist), '/') = '\0';
    assert(fs_mkdirs(agents, 0700) == 0);
    write_text(job.plist, "");
    write_text(job.login_plist, "");
    write_text(fake("registered"), "");
    write_text(fake("ending"), "2");
    /* Its answer does not count. */
    write_text(fake("bootout-rc"), "36");
    assert(service_job_unregister(&job) == 0);
    expect_calls("print %T\nbootout %T\nprint %T\nprint %T\nprint %T\n");
    assert(!exists(job.plist) && !exists(job.login_plist));
    assert(service_job_registered(&job) == 0);

    /* Without a registration, launchd is only asked. */
    assert(unlink(fake("calls")) == 0);
    write_text(job.login_plist, "");
    assert(service_job_unregister(&job) == 0);
    expect_calls("print %T\n");
    assert(!exists(job.login_plist));

    write_text(fake("registered"), "");
    write_text(fake("stays"), "");
    assert(service_job_registered(&job) == 1);
    process_end_ms = SHORT_MS;
    assert(service_job_unregister(&job) == -1 && errno == ETIMEDOUT);
}

/* No login session, no domain, no job: nothing keeps a stop or a deletion from
 * its end, and a registration says what is missing. */
static void a_missing_login_session_has_no_registration(void)
{
    begin("home");
    char agents[PATH_MAX];
    *strrchr(strcpy(agents, job.login_plist), '/') = '\0';
    assert(fs_mkdirs(agents, 0700) == 0);
    write_text(job.plist, "");
    write_text(job.login_plist, "");
    write_text(fake("print-rc"), "112");
    write_text(fake("bootstrap-rc"), "112");
    assert(service_job_registered(&job) == 0);
    assert(unlink(fake("calls")) == 0);
    assert(service_job_unregister(&job) == 0);
    expect_calls("print %T\n");
    assert(!exists(job.plist) && !exists(job.login_plist));
    expect_undone(EIO, "graphical login session");
    assert(!strstr(log_last_error(), "may still be registered"));
}

static void a_program_that_is_gone_is_named(void)
{
    begin("home");
    char program[PATH_MAX], hamn[PATH_MAX], *text;
    snprintf(hamn, sizeof(hamn), "%s", fake("hamn a&b"));
    struct service_job_settings settings = ASLEEP;
    settings.program = hamn;
    assert(service_job_program_gone(&job, program) == 0);
    for (int at_login = 0; at_login < 2; at_login++) {
        const char *list = at_login ? job.login_plist : job.plist;
        settings.at_login = at_login;
        assert(service_job_register(&job, &settings) == 0);
        assert(service_job_program_gone(&job, program) == 1 &&
               strcmp(program, hamn) == 0);
        write_text(hamn, "");
        assert(service_job_program_gone(&job, program) == 0);
        assert(unlink(hamn) == 0);
        /* A list that cannot be read is no reason to blame the program. */
        assert((text = service_job_plist(&job, &settings)));
        text[strlen(text) / 2] = '\0';
        const char *const damaged[] = { "", "not a list", text,
            "<plist version=\"1.0\"><array/></plist>",
            "<plist version=\"1.0\"><dict/></plist>",
            "<plist version=\"1.0\"><dict><key>ProgramArguments</key>"
            "<array/></dict></plist>",
            "<plist version=\"1.0\"><dict><key>ProgramArguments</key>"
            "<array><integer>1</integer></array></dict></plist>" };
        for (size_t i = 0; i < sizeof(damaged) / sizeof(damaged[0]); i++) {
            write_text(list, damaged[i]);
            assert(service_job_program_gone(&job, program) == 0);
        }
        free(text);
        assert(service_job_unregister(&job) == 0);
    }
}

/* Only these answers of launchctl say whether a service is registered. */
static void an_unknown_answer_is_not_taken_for_unregistered(void)
{
    begin("home");
    write_text(fake("print-rc"), "1");
    assert(service_job_registered(&job) == -1 && errno == EIO);
    assert(service_job_unregister(&job) == -1);
    assert(service_job_register(&job, &ASLEEP) == -1 && !exists(job.plist));
    job.launchctl = "/nonexistent/launchctl";
    assert(service_job_registered(&job) == -1 && errno == ENOENT);
}

static void a_start_names_its_process(void)
{
    begin("home");
    pid_t pid = 0;
    write_text(fake("kickstart-out"), "4242\n");
    assert(service_job_start(&job, 0, &pid) == 0 && pid == 4242);
    write_text(fake("kickstart-out"), "service spawned with pid: 77\n");
    assert(service_job_start(&job, 1, &pid) == 0 && pid == 77);
    expect_calls("kickstart -p %T\nkickstart -k -p %T\n");
    static const char *const wrong[] = { "", "0", "1", "-5", "+7", "12x",
                                         "started", "99999999999" };
    for (size_t i = 0; i < sizeof(wrong) / sizeof(wrong[0]); i++) {
        write_text(fake("kickstart-out"), wrong[i]);
        assert(service_job_start(&job, 0, &pid) == -1 && errno == EPROTO &&
               pid == -1);
    }
    write_text(fake("kickstart-rc"), "113");
    write_text(fake("kickstart-out"), "4242\n");
    assert(service_job_start(&job, 0, &pid) == -1 && errno == EIO &&
           pid == -1);
}

/* ---- Sockets ---- */

static struct handed_out {
    int rc;
    int fds[2];
    size_t count;
} handed_mesh, handed_listen;

static int fake_launch_activate_socket(const char *name, int **fds,
                                       size_t *count)
{
    struct handed_out *out = strcmp(name, "mesh") == 0 ? &handed_mesh :
                             strcmp(name, "listen") == 0 ? &handed_listen :
                             NULL;
    assert(out);
    if (out->rc != 0)
        return out->rc;
    *fds = malloc(sizeof(out->fds));
    assert(*fds);
    memcpy(*fds, out->fds, sizeof(out->fds));
    *count = out->count;
    return 0;
}

static int bind_tcp(int family, uint16_t *port)
{
    int fd = socket(family, SOCK_STREAM, 0);
    struct sockaddr_in in = { .sin_family = AF_INET,
                              .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    struct sockaddr_in6 in6 = { .sin6_family = AF_INET6,
                                .sin6_addr = IN6ADDR_LOOPBACK_INIT };
    struct sockaddr *address = family == AF_INET ? (struct sockaddr *)&in
                                                 : (struct sockaddr *)&in6;
    socklen_t length = family == AF_INET ? sizeof(in) : sizeof(in6);
    assert(fd >= 0 && bind(fd, address, length) == 0 && listen(fd, 4) == 0 &&
           getsockname(fd, address, &length) == 0);
    *port = ntohs(family == AF_INET ? in.sin_port : in6.sin6_port);
    return fd;
}

static int is_open(int fd)
{
    return fcntl(fd, F_GETFD) >= 0;
}

static void both_sockets_are_taken(void)
{
    begin("home");
    static const int families[] = { AF_INET, AF_INET6 };
    for (int i = 0; i < 2; i++) {
        uint16_t port;
        (void)unlink(job.mesh);
        handed_mesh = (struct handed_out){ 0, { bind_unix(job.mesh) }, 1 };
        handed_listen = (struct handed_out){ 0, { bind_tcp(families[i],
                                                           &port) }, 1 };
        struct service_sockets sockets;
        assert(service_sockets_take(&sockets) == 0);
        assert(sockets.mesh == handed_mesh.fds[0] &&
               sockets.listen == handed_listen.fds[0]);
        assert(sockets.listen_address.family == families[i] &&
               sockets.listen_address.port == port &&
               strcmp(sockets.listen_address.host,
                      i == 0 ? "127.0.0.1" : "::1") == 0);
        int fds[] = { sockets.mesh, sockets.listen };
        for (int j = 0; j < 2; j++) {
            assert((fcntl(fds[j], F_GETFD) & FD_CLOEXEC) &&
                   (fcntl(fds[j], F_GETFL) & O_NONBLOCK));
            close(fds[j]);
        }
    }
    /* A service that only other services use: the manual has ENOENT for the
     * name that is missing, and macOS 27.2.1 returned ESRCH. */
    static const int missing[] = { ENOENT, ESRCH };
    for (int i = 0; i < 2; i++) {
        (void)unlink(job.mesh);
        handed_mesh = (struct handed_out){ 0, { bind_unix(job.mesh) }, 1 };
        handed_listen = (struct handed_out){ .rc = missing[i] };
        struct service_sockets sockets;
        assert(service_sockets_take(&sockets) == 0 && sockets.listen == -1 &&
               sockets.listen_address.family == 0);
        close(sockets.mesh);
    }
}

static void expect_not_taken(int error)
{
    struct service_sockets sockets;
    assert(service_sockets_take(&sockets) == -1);
    if (errno != error) {
        fprintf(stderr, "errno %d, expected %d\n", errno, error);
        abort();
    }
    assert(sockets.mesh == -1 && sockets.listen == -1);
    for (int i = 0; i < 2; i++) {
        assert(!handed_mesh.fds[i] || !is_open(handed_mesh.fds[i]));
        /* A mesh socket that fails is the end, before the other is asked
         * for. */
        if (handed_mesh.rc == 0 && handed_mesh.count == 1)
            assert(!handed_listen.fds[i] || !is_open(handed_listen.fds[i]));
    }
}

static void a_wrong_socket_is_refused_and_nothing_stays_open(void)
{
    begin("home");
    uint16_t port;
    /* What launchd hands out for a port that was taken: not bound. */
    handed_mesh = (struct handed_out){ 0, { bind_unix(job.mesh) }, 1 };
    handed_listen = (struct handed_out){ 0, { socket(AF_INET, SOCK_STREAM,
                                                     0) }, 1 };
    expect_not_taken(EADDRINUSE);

    handed_mesh = (struct handed_out){ 0, { bind_tcp(AF_INET, &port) }, 1 };
    handed_listen = (struct handed_out){ 0, { bind_tcp(AF_INET, &port) }, 1 };
    expect_not_taken(EPROTO);

    assert(unlink(job.mesh) == 0);
    handed_mesh = (struct handed_out){ 0, { bind_unix(job.mesh) }, 1 };
    handed_listen = (struct handed_out){
        0, { bind_tcp(AF_INET, &port), bind_tcp(AF_INET6, &port) }, 2 };
    expect_not_taken(EPROTO);

    assert(unlink(job.mesh) == 0);
    handed_mesh = (struct handed_out){ 0, { bind_unix(job.mesh) }, 1 };
    handed_listen = (struct handed_out){ .rc = EALREADY };
    expect_not_taken(EALREADY);

    handed_mesh = (struct handed_out){ .rc = ENOENT };
    expect_not_taken(ENOENT);
    handed_mesh = (struct handed_out){ .rc = ESRCH };
    expect_not_taken(ESRCH);
}

static const struct {
    const char *name;
    void (*run)(void);
} cases[] = {
#define CASE(name) { #name, name }
    CASE(names_follow_the_real_home),
    CASE(a_hamn_directory_that_others_can_write_is_named),
    CASE(the_property_list_says_what_was_meant),
    CASE(login_files_of_this_home_name_their_services),
    CASE(an_unregistration_removes_nothing_behind_a_link),
    CASE(a_registration_replaces_what_is_left),
    CASE(nothing_but_a_socket_is_replaced),
    CASE(a_refused_registration_is_undone),
    CASE(a_registration_without_a_socket_is_undone),
    CASE(a_file_in_the_sockets_place_undoes_the_registration),
    CASE(a_registration_that_a_stop_ends_says_so),
    CASE(a_cancelled_registration_is_undone),
    CASE(a_rollback_that_fails_is_told),
    CASE(an_unregistration_waits_for_the_process),
    CASE(a_missing_login_session_has_no_registration),
    CASE(an_unknown_answer_is_not_taken_for_unregistered),
    CASE(a_program_that_is_gone_is_named),
    CASE(a_start_names_its_process),
    CASE(both_sockets_are_taken),
    CASE(a_wrong_socket_is_refused_and_nothing_stays_open),
};

/* In a child with its own directory and the fake first in PATH. */
static int run_case(size_t index, const char *self)
{
    char temporary[] = "/tmp/hamn-launchd-XXXXXX";
    assert(mkdtemp(temporary) && realpath(temporary, root));
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        alarm(60);
        char path[PATH_MAX + 64], home[PATH_MAX];
        snprintf(home, sizeof(home), "%s/home", root);
        assert(mkdir(home, 0700) == 0 && mkdir(fake(""), 0700) == 0 &&
               symlink(self, fake("launchctl")) == 0);
        snprintf(path, sizeof(path), "%s/fake:/usr/bin:/bin", root);
        assert(setenv("PATH", path, 1) == 0 &&
               setenv("FAKE_ROOT", root, 1) == 0);
        cases[index].run();
        _exit(0);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0)
        assert(errno == EINTR);
    char command[sizeof(temporary) + 32];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", temporary);
    assert(system(command) == 0);
    if (WIFEXITED(status) && WEXITSTATUS(status) == 0)
        return 0;
    fprintf(stderr, "FAIL: %s ended with status %d\n", cases[index].name,
            status);
    return 1;
}

int main(int argc, char **argv)
{
    const char *base = strrchr(argv[0], '/');
    if (strcmp(base ? base + 1 : argv[0], "launchctl") == 0)
        return fake_launchctl(argc, argv);
    char self[PATH_MAX];
    assert(proc_self_path(self, sizeof(self)));
    int failed = 0;
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++)
        failed += run_case(i, self);
    if (!failed)
        puts("service launchd: all cases passed");
    return failed != 0;
}
