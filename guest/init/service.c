#include "init/service.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <linux/capability.h>
#include <linux/close_range.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#include "init/outcome.h"
#include "init/policy.h"
#include "init/rootfs.h"
#include "init/user.h"

#define ACCOUNTS_MAX (4 * 1024 * 1024) /* /etc/passwd and /etc/group */

/* What the child reports when it cannot become the service. */
struct start_failure {
    char what[96];
    int error;              /* 0 when WHAT says everything */
};

static int write_text(const char *directory, const char *name, const char *text)
{
    char path[512];
    if (snprintf(path, sizeof(path), "%s/%s", directory, name) >=
        (int)sizeof(path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    int fd = open(path, O_WRONLY | O_CLOEXEC);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, text, strlen(text));
    int error = errno;
    close(fd);
    errno = error;
    return n == (ssize_t)strlen(text) ? 0 : -1;
}

int service_cgroup_create(const char *cgroup_root, char *path, size_t capacity)
{
    if (snprintf(path, capacity, "%s/service", cgroup_root) >= (int)capacity) {
        errno = ENAMETOOLONG;
        return -1;
    }
    if (write_text(cgroup_root, "cgroup.subtree_control", "+memory") != 0)
        return -1;
    return mkdir(path, 0755);
}

int service_kill(const char *cgroup)
{
    return write_text(cgroup, "cgroup.kill", "1");
}

unsigned long long service_oom_kills(const char *cgroup)
{
    char path[512], text[1024];
    snprintf(path, sizeof(path), "%s/memory.events", cgroup);
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return 0;
    ssize_t n = read(fd, text, sizeof(text) - 1);
    close(fd);
    text[n > 0 ? n : 0] = '\0';
    return outcome_oom_kills(text);
}

static int fail_as(struct start_failure *failure, const char *what)
{
    failure->error = errno;
    snprintf(failure->what, sizeof(failure->what), "%s", what);
    return -1;
}

static int fail_plain(struct start_failure *failure, const char *what)
{
    errno = 0;
    return fail_as(failure, what);
}

/* A file of the image; an absent one is empty. NULL with errno otherwise. */
static char *read_accounts(const char *path, size_t *length)
{
    *length = 0;
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
    if (fd < 0)
        return errno == ENOENT || errno == ENOTDIR ? calloc(1, 1) : NULL;
    struct stat info;
    char *text = NULL;
    if (fstat(fd, &info) != 0 || !S_ISREG(info.st_mode) ||
        info.st_size > ACCOUNTS_MAX) {
        errno = EFBIG;
    } else if ((text = malloc((size_t)info.st_size + 1)) != NULL) {
        while (*length < (size_t)info.st_size) {
            ssize_t n = read(fd, text + *length,
                             (size_t)info.st_size - *length);
            if (n < 0 && errno == EINTR)
                continue;
            if (n <= 0) {
                /* Not a shorter file: the service would run as another user. */
                if (n == 0)
                    errno = EIO;
                free(text);
                text = NULL;
                break;
            }
            *length += (size_t)n;
        }
    }
    close(fd);
    return text;
}

static int find_user(const char *spec, struct service_user *user,
                     struct start_failure *failure)
{
    size_t passwd_length, group_length;
    const char *reason;
    char *passwd = read_accounts("/etc/passwd", &passwd_length);
    char *group = read_accounts("/etc/group", &group_length);
    if (!passwd || !group)
        return fail_as(failure, "read the image's users");
    if (user_resolve(spec, passwd, passwd_length, group, group_length, user,
                     &reason) != 0)
        return fail_plain(failure, reason);
    free(passwd);
    free(group);
    return 0;
}

/* 1 when the directory FD holds nothing but lost+found, 0 when it holds more,
 * -1 with errno. */
static int is_unused(int fd)
{
    int again = openat(fd, ".", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    DIR *directory = again < 0 ? NULL : fdopendir(again);
    const struct dirent *entry;
    int unused = 1;
    if (!directory)
        return -1;
    while (errno = 0, unused && (entry = readdir(directory)))
        unused = strcmp(entry->d_name, ".") == 0 ||
                 strcmp(entry->d_name, "..") == 0 ||
                 strcmp(entry->d_name, "lost+found") == 0;
    int error = errno;
    closedir(directory);
    errno = error;
    return error ? -1 : unused;
}

/* DATA is the top directory of the data disk itself, or -1 without one. */
static int give_data(int data, const struct service_user *user)
{
    struct stat info;
    if (data < 0 || user->uid == 0)
        return 0;
    if (fstat(data, &info) != 0)
        return -1;
    int unused = info.st_uid == 0 ? is_unused(data) : 0;
    return unused <= 0 ? unused : fchown(data, user->uid, user->gid);
}

static const char *find_variable(char *const *env, const char *name)
{
    size_t length = strlen(name);
    for (; *env; env++)
        if (strncmp(*env, name, length) == 0 && (*env)[length] == '=')
            return *env + length + 1;
    return NULL;
}

/* The configured environment plus what Docker adds when it is missing. */
static char **complete_environment(const struct init_config *config,
                                   const char *home)
{
    static char path[] = "PATH=" POLICY_DEFAULT_PATH;
    static char hostname[sizeof("HOSTNAME=") + INIT_NAME_CAP];
    static char home_text[sizeof("HOME=") + sizeof(
        ((struct service_user *)0)->home)];
    size_t count = 0;
    while (config->env[count])
        count++;
    char **env = calloc(count + 4, sizeof(*env));
    if (!env)
        return NULL;
    memcpy(env, config->env, count * sizeof(*env));
    snprintf(hostname, sizeof(hostname), "HOSTNAME=%s", config->name);
    snprintf(home_text, sizeof(home_text), "HOME=%s", home);
    if (!find_variable(config->env, "PATH"))
        env[count++] = path;
    if (!find_variable(config->env, "HOSTNAME"))
        env[count++] = hostname;
    if (!find_variable(config->env, "HOME"))
        env[count++] = home_text;
    return env;
}

/* Returns only on failure, with errno of the most useful attempt. */
static void execute(char *const *argv, char *const *env)
{
    if (strchr(argv[0], '/')) {
        execve(argv[0], argv, env);
        return;
    }
    const char *path = find_variable(env, "PATH");
    char candidate[INIT_PATH_MAX + 1];
    int best = ENOENT;
    while (path) {
        size_t length = strcspn(path, ":");
        int n = snprintf(candidate, sizeof(candidate), "%.*s/%s", (int)length,
                         length ? path : ".", argv[0]);
        if (length == 0)
            n = snprintf(candidate, sizeof(candidate), "./%s", argv[0]);
        if (n > 0 && (size_t)n < sizeof(candidate)) {
            execve(candidate, argv, env);
            if (errno == EACCES)
                best = EACCES;
            else if (errno != ENOENT && errno != ENOTDIR)
                return;
        }
        path = path[length] ? path + length + 1 : NULL;
    }
    errno = best;
}

static int limit_capabilities(uint64_t allowed)
{
    for (int capability = 0;; capability++) {
        int held = prctl(PR_CAPBSET_READ, capability, 0, 0, 0);
        if (held < 0)
            break; /* past the kernel's last capability */
        if (held && !(allowed >> capability & 1) &&
            prctl(PR_CAPBSET_DROP, capability, 0, 0, 0) != 0)
            return -1;
    }
    return prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
}

static int set_capabilities(uint64_t capabilities)
{
    struct __user_cap_header_struct header = {
        .version = _LINUX_CAPABILITY_VERSION_3,
    };
    struct __user_cap_data_struct data[2] = {
        { .effective = (uint32_t)capabilities,
          .permitted = (uint32_t)capabilities },
        { .effective = (uint32_t)(capabilities >> 32),
          .permitted = (uint32_t)(capabilities >> 32) },
    };
    return (int)syscall(SYS_capset, &header, data);
}

static int become_user(const struct service_user *user)
{
    uint64_t allowed = policy_capabilities();
    if (limit_capabilities(allowed) != 0 ||
        setgroups(user->group_count, user->groups) != 0 ||
        setresgid(user->gid, user->gid, user->gid) != 0 ||
        setresuid(user->uid, user->uid, user->uid) != 0)
        return -1;
    return set_capabilities(user->uid == 0 ? allowed : 0);
}

static int reset_signals(void)
{
    sigset_t none;
    for (int signal = 1; signal < NSIG; signal++) {
        struct sigaction action = { .sa_handler = SIG_DFL };
        /* SIGKILL, SIGSTOP and the C library's own signals refuse. */
        (void)sigaction(signal, &action, NULL);
    }
    sigemptyset(&none);
    return sigprocmask(SIG_SETMASK, &none, NULL);
}

static int set_limits(void)
{
    /* init raised its own descriptor limit; these are the usual defaults. */
    const struct rlimit files = { .rlim_cur = 1024, .rlim_max = 524288 };
    const struct rlimit core = { .rlim_cur = 0, .rlim_max = RLIM_INFINITY };
    return setrlimit(RLIMIT_NOFILE, &files) == 0 &&
           setrlimit(RLIMIT_CORE, &core) == 0 ? 0 : -1;
}

static int change_directory(const char *workdir)
{
    if (chdir(workdir) == 0)
        return 0;
    if (errno != ENOENT)
        return -1;
    /* Docker creates a missing working directory too. */
    int root = open("/", O_PATH | O_DIRECTORY | O_CLOEXEC);
    int fd = root < 0 ? -1 : rootfs_directory(root, workdir);
    return fd < 0 ? -1 : fchdir(fd);
}

static int take_standard_files(int output)
{
    int input = open("/dev/null", O_RDONLY | O_CLOEXEC);
    if (input < 0 || dup2(input, 0) < 0 || dup2(output, 1) < 0 ||
        dup2(output, 2) < 0)
        return -1;
    return (int)syscall(SYS_close_range, 3U, ~0U, CLOSE_RANGE_CLOEXEC);
}

/* The child: returns only when it could not become the service. */
static void run_child(const struct service_start *start, int output,
                      struct start_failure *failure)
{
    const struct init_config *config = start->config;
    struct service_user user;
    char **env;
    int data = -1;
    if (write_text(start->cgroup, "cgroup.procs", "0") != 0)
        fail_as(failure, "enter the service cgroup");
    /* Opened where init mounted it, not through the image's own path. */
    else if (start->data &&
             (data = open(start->data, O_RDONLY | O_DIRECTORY | O_NOFOLLOW |
                                           O_CLOEXEC)) < 0)
        fail_as(failure, "open the data disk");
    else if (setsid() < 0 || unshare(CLONE_NEWNS) != 0 ||
             rootfs_enter(start->root) != 0)
        fail_as(failure, "enter the image");
    else if (take_standard_files(output) != 0)
        fail_as(failure, "open the service's standard files");
    else if (find_user(config->user, &user, failure) != 0)
        return;
    else if (give_data(data, &user) != 0)
        fail_as(failure, "give the data disk to the service's user");
    /* Images reopen /dev/stdout, which checks the pipe's owner again. */
    else if (fchown(1, user.uid, (gid_t)-1) != 0 || set_limits() != 0 ||
             reset_signals() != 0)
        fail_as(failure, "prepare the service process");
    else if (change_directory(config->workdir[0] ? config->workdir : "/") != 0)
        fail_as(failure, "enter the working directory");
    else if (!(env = complete_environment(config, user.home)))
        fail_as(failure, "prepare the environment");
    else if (umask(022), become_user(&user) != 0)
        fail_as(failure, "give up privileges");
    else {
        execute(config->argv, env);
        fail_as(failure, "run the command");
    }
}

/* An exec closes the report pipe unwritten, so no bytes means success. */
static int read_report(int fd, struct start_failure *failure)
{
    size_t got = 0;
    while (got < sizeof(*failure)) {
        ssize_t n = read(fd, (char *)failure + got, sizeof(*failure) - got);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            break;
        got += (size_t)n;
    }
    return got == 0 ? 0 : -1;
}

int service_start(const struct service_start *start,
                  struct service_process *process, char *reason,
                  size_t capacity)
{
    int report[2] = { -1, -1 }, output[2] = { -1, -1 };
    pid_t pid = -1;
    if (pipe2(report, O_CLOEXEC) == 0 && pipe2(output, O_CLOEXEC) == 0 &&
        fcntl(output[0], F_SETFL, O_NONBLOCK) == 0)
        pid = fork();
    if (pid < 0) {
        snprintf(reason, capacity, "create the service process: %s",
                 strerror(errno));
        for (int i = 0; i < 2; i++) {
            if (report[i] >= 0)
                close(report[i]);
            if (output[i] >= 0)
                close(output[i]);
        }
        return -1;
    }
    if (pid == 0) {
        struct start_failure failure;
        memset(&failure, 0, sizeof(failure));
        run_child(start, output[1], &failure);
        ssize_t n = write(report[1], &failure, sizeof(failure));
        _exit(n == (ssize_t)sizeof(failure) ? 127 : 126);
    }
    close(report[1]);
    close(output[1]);
    struct start_failure failure;
    memset(&failure, 0, sizeof(failure));
    int started = read_report(report[0], &failure);
    close(report[0]);
    if (started != 0) {
        while (waitpid(pid, NULL, 0) < 0 && errno == EINTR)
            ;
        close(output[0]);
        failure.what[sizeof(failure.what) - 1] = '\0';
        snprintf(reason, capacity, "%s%s%s", failure.what,
                 failure.error ? ": " : "",
                 failure.error ? strerror(failure.error) : "");
        return -1;
    }
    process->pid = pid;
    process->output = output[0];
    return 0;
}
