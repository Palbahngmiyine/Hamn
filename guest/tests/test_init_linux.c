/*
 * Runs hamn-init as process 1 of new namespaces and plays the host, the
 * router and the image. Checks what design 7.2, 7.2.1 and 7.4 promise from
 * the outside: the messages, the packets that get through, and what the
 * service can reach.
 *
 *   test_init_linux HAMN_INIT SERVICE_FIXTURE
 *
 * Needs root, cgroup v2, `ip`, `nft` and `ping`. Its cgroup is at the top of the
 * hierarchy that it sees, and not below its own: systemd stops a unit when the
 * kernel ends a process below it for want of memory, which is a case here. In a
 * container the top has processes; they are in a child group while it runs, when
 * the memory controller is not yet available. Everything it makes is below one
 * fresh temporary directory and one cgroup, removed at the end; the processes
 * it starts die with it.
 */
#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <linux/sched.h>
#include <linux/sockios.h>
#include <net/if.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define WAIT_MS 15000          /* a bound, never an expected duration */
#define READY "{\"type\":\"ready\"}"

static int failures, failures_before; /* before this guest */
static const char *scenario = "";
static const char *init_path, *fixture_path;
static char work[128];
static char cgroup_base[300];
static int moved;              /* the processes at the top are in LEAF */

static void fail_at(int line, const char *text)
{
    fprintf(stderr, "FAIL: %s:%d (%s): %s\n", __FILE__, line, scenario, text);
    failures++;
}

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition))                                                    \
            fail_at(__LINE__, #condition);                                   \
    } while (0)

static void must(int condition, const char *what)
{
    if (condition)
        return;
    fprintf(stderr, "test_init_linux: %s: %s\n", what, strerror(errno));
    exit(2);
}

static int64_t now_ms(void)
{
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    return (int64_t)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static int wait_for(int fd, short events, int64_t deadline)
{
    struct pollfd wait = { .fd = fd, .events = events };
    for (;;) {
        int64_t left = deadline - now_ms();
        int n = poll(&wait, 1, left > 0 ? (int)left : 0);
        if (n >= 0 || errno != EINTR)
            return n > 0;
    }
}

static __attribute__((format(printf, 1, 2))) int run(const char *format, ...)
{
    char command[1024];
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(command, sizeof(command), format, arguments);
    va_end(arguments);
    int status = system(command);
    if (status != 0)
        fprintf(stderr, "test_init_linux: failed: %s\n", command);
    return status;
}

static int write_text(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_CLOEXEC, 0644);
    if (fd < 0)
        return -1;
    ssize_t n = write(fd, text, strlen(text));
    close(fd);
    return n == (ssize_t)strlen(text) ? 0 : -1;
}

static char *read_text(const char *path)
{
    static char text[1 << 20];
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    size_t used = 0;
    ssize_t n;
    while (fd >= 0 && used < sizeof(text) - 1 &&
           (n = read(fd, text + used, sizeof(text) - 1 - used)) > 0)
        used += (size_t)n;
    if (fd >= 0)
        close(fd);
    text[used] = '\0';
    return text;
}

static void copy_file(const char *from, const char *to)
{
    char buffer[65536];
    ssize_t n;
    int in = open(from, O_RDONLY | O_CLOEXEC);
    int out = open(to, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0755);
    must(in >= 0 && out >= 0, to);
    while ((n = read(in, buffer, sizeof(buffer))) > 0)
        must(write(out, buffer, (size_t)n) == n, to);
    close(in);
    close(out);
}

/* ---- the router ---- */

enum router_mode {
    ROUTER_NORMAL,
    ROUTER_SILENT,        /* until told otherwise */
    ROUTER_MOVES,         /* no answer to renewals; then another address */
};

/* Shared with the router's process. */
struct router {
    volatile int mode;
    volatile int discovers, requests, renewals;
    volatile int sourced;      /* first requests that claimed an address */
    volatile uint32_t seconds;
    volatile uint8_t host;
    volatile uint8_t dns;      /* 0: the same as host */
    volatile uint8_t gateway;  /* network 10.GATEWAY.0.0 has it; 0: none */
};

static size_t option(uint8_t *at, uint8_t code, const void *value, uint8_t size)
{
    at[0] = code;
    at[1] = size;
    memcpy(at + 2, value, size);
    return 2 + (size_t)size;
}

static void route(struct router *router)
{
    const uint8_t mask[4] = { 255, 255, 255, 0 }, self[4] = { 10, 77, 0, 1 };
    const int on = 1;
    struct sockaddr_in local = { .sin_family = AF_INET, .sin_port = htons(67) };
    struct sockaddr_in all = { .sin_family = AF_INET, .sin_port = htons(68),
                               .sin_addr.s_addr = INADDR_BROADCAST };
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    prctl(PR_SET_PDEATHSIG, SIGKILL);
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on));
    setsockopt(fd, SOL_SOCKET, SO_BROADCAST, &on, sizeof(on));
    setsockopt(fd, SOL_SOCKET, SO_BINDTODEVICE, "out0", 5);
    if (bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0)
        _exit(2);
    for (;;) {
        uint8_t packet[600];
        struct sockaddr_in from = { 0 };
        socklen_t size = sizeof(from);
        ssize_t n = recvfrom(fd, packet, sizeof(packet), 0,
                             (struct sockaddr *)&from, &size);
        if (n < 244 || packet[0] != 1)
            continue;
        uint8_t kind = 0;
        for (ssize_t i = 240; i + 2 < n && packet[i] != 255;
             i += packet[i] ? 2 + packet[i + 1] : 1)
            if (packet[i] == 53)
                kind = packet[i + 2];
        int renewal = kind == 3 && packet[12] != 0;
        if (kind == 1)
            router->discovers++;
        else if (renewal)
            router->renewals++;
        else if (kind == 3)
            router->requests++;
        router->sourced += !renewal && from.sin_addr.s_addr != 0;
        if (router->mode == ROUTER_SILENT ||
            (router->mode == ROUTER_MOVES && renewal))
            continue;
        uint32_t seconds = htonl(router->seconds);
        uint8_t type = kind == 1 ? 2 : 5;
        uint8_t dns[4] = { 10, 77, 0, router->dns ? router->dns
                                                  : router->host };
        const uint8_t gateway[4] = { 10, router->gateway, 0, 1 };
        size_t at = 240;
        packet[0] = 2;
        memcpy(packet + 16, self, 3);
        packet[19] = router->host;
        at += option(packet + at, 53, &type, 1);
        at += option(packet + at, 54, self, 4);
        at += option(packet + at, 51, &seconds, 4);
        at += option(packet + at, 1, mask, 4);
        if (router->gateway)
            at += option(packet + at, 3, gateway, 4);
        at += option(packet + at, 6, dns, 4);
        packet[at++] = 255;
        sendto(fd, packet, at, 0, (struct sockaddr *)&all, sizeof(all));
    }
}

/* ---- one guest ---- */

struct guest {
    char directory[192];
    char cgroup[400];
    pid_t pid, router_pid;
    struct router *router;
    int go;                    /* write end: lets the guest start init */
    int control_listener, connect_listener, control;
    char line[8192];
    size_t used;
    /* With counting, "refused" lines are added up here; otherwise they are
     * lines like the others, which no scenario expects. */
    int counting;
    int refused_lines, refused_busy, refused_failed;
    char refused_names[4096];  /* "a b a " */
};

static int listen_unix(const char *directory, const char *name)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    snprintf(address.sun_path, sizeof(address.sun_path), "%.80s/host/%s",
             directory, name);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    must(fd >= 0 && bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0 &&
             listen(fd, 300) == 0, address.sun_path);
    return fd;
}

static void become_init(const struct guest *guest, int go)
{
    static const char *const directories[] = { "dev", "proc", "cgroup", "root",
                                               "data", "files" };
    char byte;
    if (read(go, &byte, 1) != 1 ||
        mount(NULL, "/", NULL, MS_REC | MS_PRIVATE, NULL) != 0 ||
        mount(guest->directory, guest->directory, NULL, MS_BIND, NULL) != 0 ||
        chdir(guest->directory) != 0)
        _exit(120);
    for (size_t i = 0; i < 6; i++)
        if (mkdir(directories[i], 0755) != 0)
            _exit(121);
    if (mount("/dev", "dev", NULL, MS_BIND, NULL) != 0 ||
        mount(guest->cgroup, "cgroup", NULL, MS_BIND, NULL) != 0 ||
        mount("proc", "proc", "proc", 0, NULL) != 0 ||
        syscall(SYS_pivot_root, ".", ".") != 0 ||
        umount2(".", MNT_DETACH) != 0 || chdir("/") != 0)
        _exit(122);
    syscall(SYS_close_range, 3U, ~0U, 0U);
    execl("/init", "/init", (char *)NULL);
    _exit(123);
}

static const char *in_guest_network(const struct guest *guest,
                                    const char *command);

/* Everything up to the moment before init runs; the caller may then change
 * the directory and the router. */
static void guest_prepare(struct guest *guest, const char *name)
{
    static int number;
    char path[512];
    int go[2];
    scenario = name;
    failures_before = failures;
    printf("test_init_linux: %s\n", name);
    fflush(stdout);
    memset(guest, 0, sizeof(*guest));
    guest->control = -1;
    snprintf(guest->directory, sizeof(guest->directory), "%s/%d", work, ++number);
    must(mkdir(guest->directory, 0755) == 0, guest->directory);
    const char *const parts[] = { "host", "host/image", "host/data" };
    for (size_t i = 0; i < 3; i++) {
        snprintf(path, sizeof(path), "%s/%s", guest->directory, parts[i]);
        must(mkdir(path, 0755) == 0, path);
    }
    snprintf(path, sizeof(path), "%s/init", guest->directory);
    copy_file(init_path, path);
    snprintf(path, sizeof(path), "%s/host/image/svc", guest->directory);
    copy_file(fixture_path, path);
    guest->control_listener = listen_unix(guest->directory, "control");
    guest->connect_listener = listen_unix(guest->directory, "connect");
    snprintf(guest->cgroup, sizeof(guest->cgroup), "%s/%d", cgroup_base, number);
    must(mkdir(guest->cgroup, 0755) == 0, guest->cgroup);

    guest->router = mmap(NULL, sizeof(*guest->router), PROT_READ | PROT_WRITE,
                         MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    must(guest->router != MAP_FAILED && pipe2(go, O_CLOEXEC) == 0, "guest");
    guest->router->seconds = 3600;
    guest->router->host = 9;
    guest->router->gateway = 77;
    guest->go = go[1];
    fflush(NULL);
    guest->pid = (pid_t)syscall(SYS_clone,
                                CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET |
                                    CLONE_NEWUTS | CLONE_NEWIPC | SIGCHLD,
                                0, 0, 0, 0);
    must(guest->pid >= 0, "clone");
    if (guest->pid == 0) {
        prctl(PR_SET_PDEATHSIG, SIGKILL);
        close(go[1]);
        become_init(guest, go[0]);
    }
    close(go[0]);
    must(run("ip link add out0 type veth peer name eth0 netns %d && "
             "ip addr add 10.77.0.1/24 dev out0 && ip link set out0 up",
             (int)guest->pid) == 0, "veth");
    /* A new namespace copies these from the machine; a VM's kernel starts
     * with 0. The reverse path check would drop every DHCP answer. */
    in_guest_network(guest, "for d in all default eth0; do echo 0 "
                            ">/proc/sys/net/ipv4/conf/$d/rp_filter; done");
    guest->router_pid = fork();
    must(guest->router_pid >= 0, "fork");
    if (guest->router_pid == 0)
        route(guest->router);
}

static const char *next_line(struct guest *guest, int64_t milliseconds);

static void guest_go(struct guest *guest)
{
    must(write(guest->go, "x", 1) == 1, "start init");
    close(guest->go);
    if (!wait_for(guest->control_listener, POLLIN, now_ms() + WAIT_MS)) {
        fail_at(__LINE__, "init did not connect");
        kill(guest->pid, SIGKILL);
        return;
    }
    guest->control = accept4(guest->control_listener, NULL, NULL, SOCK_CLOEXEC);
    const char *line;
    while (!*(line = next_line(guest, WAIT_MS)))
        ; /* what filled the connection before */
    CHECK(strcmp(line, "{\"type\":\"hello\",\"protocol\":1}") == 0);
}

/* Adds one "refused" line up. Returns 0 for any other line. */
static int count_refused(struct guest *guest, const char *line)
{
    static const char before[] = "{\"type\":\"refused\",\"connects\":[";
    if (strncmp(line, before, sizeof(before) - 1) != 0)
        return 0;
    const char *at = line + sizeof(before) - 1;
    guest->refused_lines++;
    int used;
    do {
        char name[64] = "", reason[8] = "";
        int count = 0;
        used = 0;
        sscanf(at, "{\"name\":\"%63[a-z0-9]\",\"count\":%d,"
                   "\"reason\":\"%7[a-z]\"}%n", name, &count, reason, &used);
        CHECK(used > 0 && count >= 1);
        if (strcmp(reason, "busy") == 0)
            guest->refused_busy += count;
        else if (strcmp(reason, "failed") == 0)
            guest->refused_failed += count;
        else
            fail_at(__LINE__, reason);
        size_t length = strlen(guest->refused_names);
        snprintf(guest->refused_names + length,
                 sizeof(guest->refused_names) - length, "%s ", name);
        at += used;
    } while (used > 0 && *at++ == ',');
    CHECK(used > 0 && strcmp(at - 1, "]}") == 0);
    return 1;
}

/* The next line from init, "<end>" after its last, "<nothing>" in time. */
static const char *next_line(struct guest *guest, int64_t milliseconds)
{
    static char line[8192];
    int64_t deadline = now_ms() + milliseconds;
    for (;;) {
        char *end = memchr(guest->line, '\n', guest->used);
        if (end) {
            size_t length = (size_t)(end - guest->line);
            memcpy(line, guest->line, length);
            line[length] = '\0';
            guest->used -= length + 1;
            memmove(guest->line, end + 1, guest->used);
            if (guest->counting && count_refused(guest, line))
                continue;
            return line;
        }
        if (guest->control < 0)
            return "<end>";
        if (!wait_for(guest->control, POLLIN, deadline))
            return "<nothing>";
        ssize_t n = read(guest->control, guest->line + guest->used,
                         sizeof(guest->line) - guest->used);
        if (n <= 0)
            return "<end>";
        guest->used += (size_t)n;
    }
}

static int expect_line(struct guest *guest, const char *want, int line)
{
    const char *got = next_line(guest, WAIT_MS);
    if (strcmp(got, want) == 0)
        return 1;
    fprintf(stderr, "FAIL: %s:%d (%s): expected %s, got %s\n", __FILE__, line,
            scenario, want, got);
    failures++;
    return 0;
}
#define EXPECT(guest, want) expect_line(guest, want, __LINE__)

static void say(struct guest *guest, const char *line)
{
    size_t length = strlen(line);
    must(write(guest->control, line, length) == (ssize_t)length &&
             write(guest->control, "\n", 1) == 1, "write to init");
}

/* ARGV and EXTRA are JSON; EXTRA starts with a comma or is empty. */
static void configure(struct guest *guest, const char *argv, const char *user,
                      const char *connects, int grace, const char *extra)
{
    char line[8192];
    snprintf(line, sizeof(line),
             "{\"type\":\"config\",\"name\":\"web\",\"argv\":%s,"
             "\"env\":[\"MARK=do-not-print\"],\"user\":\"%s\",\"workdir\":\"\","
             "\"port\":8080,\"connects\":%s,\"stopGraceMs\":%d,"
             "\"timeMs\":1797900000000%s}",
             argv, user, connects, grace, extra);
    say(guest, line);
}

static const char *guest_file(const struct guest *guest, const char *name)
{
    char path[512];
    snprintf(path, sizeof(path), "%s/%s", guest->directory, name);
    return read_text(path);
}

static void make_file(const struct guest *guest, const char *name)
{
    char path[512];
    snprintf(path, sizeof(path), "%s/host/%s", guest->directory, name);
    must(write_text(path, "") == 0, path);
}

static int console_has(const struct guest *guest, const char *text)
{
    const char *console = guest_file(guest, "host/console");
    if (strstr(console, text))
        return 1;
    fprintf(stderr, "--- console without \"%s\":\n%s---\n", text, console);
    return 0;
}

/* Lets init finish and checks that process 1 ended by its own decision. */
static void guest_end(struct guest *guest)
{
    int status = 0;
    if (guest->control >= 0)
        close(guest->control);
    int64_t deadline = now_ms() + WAIT_MS;
    pid_t pid;
    int fd = (int)syscall(SYS_pidfd_open, guest->pid, 0);
    must(fd >= 0, "pidfd");
    if (!wait_for(fd, POLLIN, deadline)) {
        fail_at(__LINE__, "init did not power off");
        kill(guest->pid, SIGKILL);
    }
    close(fd);
    pid = waitpid(guest->pid, &status, 0);
    CHECK(pid == guest->pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    CHECK(!strstr(guest_file(guest, "host/kernel"), "do-not-print"));
    CHECK(guest->router->sourced == 0); /* RFC 2131, 4.1 */
    kill(guest->router_pid, SIGKILL);
    waitpid(guest->router_pid, NULL, 0);
    close(guest->control_listener);
    close(guest->connect_listener);
    munmap(guest->router, sizeof(*guest->router));
    /* The cable usually went with the guest's namespace already. */
    int gone = system("ip link delete out0 2>/dev/null");
    (void)gone;
    if (failures != failures_before)
        fprintf(stderr, "--- kernel console:\n%s", guest_file(guest,
                                                              "host/kernel"));
}

static void guest_run(struct guest *guest, const char *name, const char *argv)
{
    guest_prepare(guest, name);
    guest_go(guest);
    configure(guest, argv, "", "[]", 3000, "");
}

static void stop(struct guest *guest, const char *exited)
{
    say(guest, "{\"type\":\"stop\"}");
    EXPECT(guest, exited);
    EXPECT(guest, "<end>");
}
#define ENDED "{\"type\":\"exited\",\"code\":0,\"signal\":15,\"oom\":false}"

/* Runs COMMAND in init's network namespace; its output, errors included. */
static const char *in_guest_network(const struct guest *guest,
                                    const char *command)
{
    static char output[65536];
    int out[2];
    size_t used = 0;
    ssize_t n;
    must(pipe(out) == 0, "pipe");
    fflush(NULL);
    pid_t pid = fork();
    if (pid == 0) {
        char path[64];
        snprintf(path, sizeof(path), "/proc/%d/ns/net", (int)guest->pid);
        int fd = open(path, O_RDONLY);
        if (fd < 0 || setns(fd, CLONE_NEWNET) != 0 || dup2(out[1], 1) < 0 ||
            dup2(out[1], 2) < 0)
            _exit(126);
        close(out[0]);
        execl("/bin/sh", "sh", "-c", command, (char *)NULL);
        _exit(127);
    }
    close(out[1]);
    while (used < sizeof(output) - 1 &&
           (n = read(out[0], output + used, sizeof(output) - 1 - used)) > 0)
        used += (size_t)n;
    output[used] = '\0';
    close(out[0]);
    waitpid(pid, NULL, 0);
    return output;
}

/* ---- connections ---- */

static int dial(const struct guest *guest)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    snprintf(address.sun_path, sizeof(address.sun_path), "%.80s/host/service",
             guest->directory);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0)
        return fd;
    close(fd);
    return -1;
}

/* The host's end of a connection, in the frames of design 7.2.1. Zeroed but
 * for fd. */
struct wire {
    int fd;
    int keeps_credit;          /* a client that does not read */
    size_t sent, may_send;     /* the first 65536 need no CREDIT */
    size_t uncredited;         /* what init sent and we gave no CREDIT for */
    unsigned char frame[4 + 65536];
    size_t size;               /* of the frame's content */
};

enum { NO_FRAME = -1, CLOSED = 0, DATA = 1, CREDIT = 2, END = 3, RESET = 4 };

static int write_all(int fd, const void *bytes, size_t length)
{
    size_t done = 0;
    while (done < length) {
        ssize_t n = wait_for(fd, POLLOUT, now_ms() + WAIT_MS)
                        ? write(fd, (const char *)bytes + done, length - done)
                        : -1;
        if (n <= 0)
            return 0;
        done += (size_t)n;
    }
    return 1;
}

static int send_frame(int fd, int type, const void *content, size_t size)
{
    unsigned char frame[4 + 65536] = { (unsigned char)type,
        (unsigned char)(size >> 16), (unsigned char)(size >> 8),
        (unsigned char)size };
    memcpy(frame + 4, content, size);
    return write_all(fd, frame, 4 + size);
}

static int read_exactly(int fd, void *bytes, size_t length, int64_t deadline)
{
    size_t done = 0;
    while (done < length) {
        if (!wait_for(fd, POLLIN, deadline))
            return NO_FRAME;
        ssize_t n = read(fd, (char *)bytes + done, length - done);
        if (n <= 0)
            return CLOSED;
        done += (size_t)n;
    }
    return 1;
}

/* The next frame's type, CLOSED, or NO_FRAME in MILLISECONDS. Anything that
 * breaks the contract fails the test. */
static int next_frame(struct wire *wire, int64_t milliseconds)
{
    int64_t deadline = now_ms() + milliseconds;
    unsigned char *frame = wire->frame;
    int got = read_exactly(wire->fd, frame, 4, deadline);
    if (got != 1)
        return got;
    wire->size = (size_t)frame[1] << 16 | (size_t)frame[2] << 8 | frame[3];
    int sound = frame[0] == DATA     ? wire->size > 0 && wire->size <= 65536
                : frame[0] == CREDIT ? wire->size == 4
                                     : (frame[0] == END || frame[0] == RESET) &&
                                           wire->size == 0;
    if (sound && read_exactly(wire->fd, frame + 4, wire->size,
                              now_ms() + WAIT_MS) != 1)
        return CLOSED;
    if (frame[0] == DATA) {
        wire->uncredited += wire->size;
        sound = sound && wire->uncredited <= 262144;
        if (!wire->keeps_credit) {
            uint32_t credit = htonl((uint32_t)wire->uncredited);
            (void)send_frame(wire->fd, CREDIT, &credit, 4);
            wire->uncredited = 0;
        }
    } else if (sound && frame[0] == CREDIT) {
        uint32_t credit;
        memcpy(&credit, frame + 4, 4);
        wire->may_send += ntohl(credit);
        sound = credit != 0 && wire->may_send <= wire->sent;
    }
    CHECK(sound);
    return sound ? frame[0] : CLOSED;
}

/* What init sends to its END. "<cut>" stands for a close without one,
 * "<reset>" for RESET and "<nothing>" for silence. */
static const char *read_end(int fd)
{
    static char text[1 << 16];
    static struct wire wire;
    size_t used = 0;
    memset(&wire, 0, sizeof(wire));
    wire.fd = fd;
    wire.sent = 65536; /* the caller may have sent that much */
    for (;;) {
        const char *ending = "";
        switch (next_frame(&wire, WAIT_MS)) {
        case DATA:
            must(used + wire.size < sizeof(text) - 16, "a short answer");
            memcpy(text + used, wire.frame + 4, wire.size);
            used += wire.size;
            continue;
        case CREDIT:
            continue;
        case END:
            break;
        case RESET:
            ending = "<reset>";
            break;
        case CLOSED:
            ending = "<cut>";
            break;
        default:
            ending = "<nothing>";
        }
        strcpy(text + used, ending);
        return text;
    }
}

/* The echo service answers only after the client ended its half. */
static int echo_works(const struct guest *guest)
{
    int fd = dial(guest);
    if (fd < 0)
        return 0;
    int sent = send_frame(fd, DATA, "abc", 3) && send_frame(fd, END, "", 0);
    /* ((97 * 31) + 98) * 31 + 99 */
    int same = sent && strcmp(read_end(fd), "3 96354\nabc") == 0;
    close(fd);
    return same;
}

/* connect(2) through the wire: 0, an errno, or ETIMEDOUT after a second. */
static int knock(int family, const char *address, int port)
{
    struct sockaddr_in6 six = { .sin6_family = AF_INET6,
                                .sin6_port = htons((uint16_t)port),
                                .sin6_scope_id = if_nametoindex("out0") };
    struct sockaddr_in four = { .sin_family = AF_INET,
                                .sin_port = htons((uint16_t)port) };
    int error = 0;
    socklen_t size = sizeof(error);
    int fd = socket(family, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (family == AF_INET6) {
        inet_pton(family, address, &six.sin6_addr);
        connect(fd, (struct sockaddr *)&six, sizeof(six));
    } else {
        inet_pton(family, address, &four.sin_addr);
        connect(fd, (struct sockaddr *)&four, sizeof(four));
    }
    if (!wait_for(fd, POLLOUT, now_ms() + 1000))
        error = ETIMEDOUT;
    else
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size);
    close(fd);
    return error;
}

/* ---- scenarios ---- */

static void test_life(void)
{
    struct guest g;
    guest_run(&g, "start, relay and stop", "[\"/svc\",\"echo\",\"8080\"]");
    EXPECT(&g, READY);
    CHECK(echo_works(&g) && echo_works(&g));
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[8080]}");
    say(&g, "{\"type\":\"time\",\"timeMs\":1797900005000}");
    stop(&g, ENDED);
    CHECK(strcmp(guest_file(&g, "host/clock"),
                 "1797900000000\n1797900005000\n") == 0);
    guest_end(&g);
}

static void test_ends(void)
{
    static const struct { const char *argv, *exited; } cases[] = {
        { "[\"/svc\",\"exit\",\"0\"]",
          "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":false}" },
        { "[\"/svc\",\"exit\",\"42\"]",
          "{\"type\":\"exited\",\"code\":42,\"signal\":0,\"oom\":false}" },
        { "[\"/svc\",\"signal\",\"11\"]",
          "{\"type\":\"exited\",\"code\":0,\"signal\":11,\"oom\":false}" },
        { "[\"/svc\",\"signal\",\"9\"]",
          "{\"type\":\"exited\",\"code\":0,\"signal\":9,\"oom\":false}" },
        { "[\"/svc\",\"oom\"]",
          "{\"type\":\"exited\",\"code\":0,\"signal\":9,\"oom\":true}" },
        { "[\"/svc\",\"oom-child\"]",
          "{\"type\":\"exited\",\"code\":3,\"signal\":0,\"oom\":true}" },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        struct guest g;
        char path[512];
        guest_prepare(&g, cases[i].argv);
        snprintf(path, sizeof(path), "%s/memory.max", g.cgroup);
        must(write_text(path, "50331648") == 0, path);
        snprintf(path, sizeof(path), "%s/memory.swap.max", g.cgroup);
        (void)write_text(path, "0"); /* absent without swap */
        guest_go(&g);
        configure(&g, cases[i].argv, "", "[]", 1000, "");
        EXPECT(&g, cases[i].exited);
        EXPECT(&g, "<end>");
        guest_end(&g);
    }
}

static void test_stop(void)
{
    struct guest g;
    guest_prepare(&g, "a service that ignores the request to end");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"stubborn\",\"8080\"]", "", "[]", 700, "");
    EXPECT(&g, READY);
    int64_t start = now_ms();
    say(&g, "{\"type\":\"stop\"}");
    say(&g, "{\"type\":\"ports\"}"); /* still answers while it waits */
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[8080]}");
    EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":9,\"oom\":false}");
    CHECK(now_ms() - start >= 700);
    guest_end(&g);

    guest_run(&g, "a service that ends in order", "[\"/svc\",\"polite\",\"8080\"]");
    EXPECT(&g, READY);
    stop(&g, "{\"type\":\"exited\",\"code\":7,\"signal\":0,\"oom\":false}");
    CHECK(console_has(&g, "ending\n"));
    guest_end(&g);

    /* Like nginx, which ends at once at SIGTERM and in order at SIGQUIT. */
    guest_prepare(&g, "a service with its own signal to end");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"polite\",\"8080\",\"3\"]", "", "[]", 3000,
              ",\"stopSignal\":3");
    EXPECT(&g, READY);
    stop(&g, "{\"type\":\"exited\",\"code\":7,\"signal\":0,\"oom\":false}");
    CHECK(console_has(&g, "ending\n"));
    guest_end(&g);

    guest_run(&g, "the host goes away", "[\"/svc\",\"echo\",\"8080\"]");
    EXPECT(&g, READY);
    guest_end(&g);

    guest_prepare(&g, "no room for the first message");
    make_file(&g, "small-control");
    make_file(&g, "full-control");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"echo\",\"8080\"]", "", "[]", 1000, "");
    EXPECT(&g, READY);
    stop(&g, ENDED);
    guest_end(&g);

    guest_prepare(&g, "stop before the configuration");
    guest_go(&g);
    say(&g, "{\"type\":\"stop\"}");
    EXPECT(&g, "<end>");
    guest_end(&g);
}

static void test_failures(void)
{
    static const struct {
        const char *name, *argv, *user, *extra, *want;
    } cases[] = {
        { "a missing command", "[\"/none\"]", "", "", "exec" },
        { "a missing command on PATH", "[\"none\"]", "", "", "exec" },
        { "a directory as command", "[\"/etc\"]", "", "", "exec" },
        { "an unknown user", "[\"/svc\"]", "nobody-here", "", "exec" },
        { "an unknown field", "[\"/svc\"]", "", ",\"more\":1", "config" },
    };
    struct guest g;
    char want[96];
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        guest_prepare(&g, cases[i].name);
        guest_go(&g);
        configure(&g, cases[i].argv, cases[i].user, "[]", 1000, cases[i].extra);
        snprintf(want, sizeof(want),
                 "{\"type\":\"failed\",\"stage\":\"%s\",\"detail\":\"",
                 cases[i].want);
        const char *got = next_line(&g, WAIT_MS);
        CHECK(strncmp(got, want, strlen(want)) == 0);
        CHECK(!strstr(got, "do-not-print"));
        EXPECT(&g, "<end>");
        guest_end(&g);
    }

    /* A service whose output nobody reads would stand still one day. */
    guest_prepare(&g, "the service's output cannot be watched");
    make_file(&g, "unwatched-pipes");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"echo\",\"8080\"]", "", "[]", 1000, "");
    const char *said = next_line(&g, WAIT_MS);
    CHECK(strstr(said, "\"failed\",\"stage\":\"exec\"") &&
          strstr(said, "watch the service output"));
    EXPECT(&g, "<end>");
    guest_end(&g);

    guest_run(&g, "a malformed line while the service runs",
              "[\"/svc\",\"echo\",\"8080\"]");
    EXPECT(&g, READY);
    say(&g, "{\"type\":\"nonsense\"}");
    EXPECT(&g, ENDED);
    guest_end(&g);
}

static void test_ready(void)
{
    struct guest g;
    guest_run(&g, "only another port listens", "[\"/svc\",\"echo\",\"9090\"]");
    CHECK(strcmp(next_line(&g, 1000), "<nothing>") == 0);
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[9090]}");
    CHECK(!echo_works(&g));
    stop(&g, ENDED);
    guest_end(&g);

    guest_run(&g, "an address the host cannot use comes first",
              "[\"/svc\",\"late\",\"8080\"]");
    EXPECT(&g, READY);
    CHECK(console_has(&g, "other address"));
    CHECK(echo_works(&g));
    stop(&g, ENDED);
    guest_end(&g);

    /* It listens once, so nothing but init itself can lead to another look. */
    guest_prepare(&g, "the first looks at a service that listens fail");
    make_file(&g, "failing-probes");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"shy\",\"8080\"]", "", "[]", 1000, "");
    EXPECT(&g, READY);
    CHECK(echo_works(&g));
    stop(&g, ENDED);
    guest_end(&g);

    guest_run(&g, "both address families", "[\"/svc\",\"dual\",\"8080\"]");
    EXPECT(&g, READY);
    CHECK(echo_works(&g));
    stop(&g, ENDED);
    guest_end(&g);
}

/* The rule text nft itself decodes from the kernel, not our messages. */
static void check_rules(const char *rules)
{
    static const char *const wanted[] = {
        "table inet hamn", "type filter hook input priority filter; policy drop;",
        "iifname \"lo\" accept", "ct state established,related accept",
        "iifname \"eth0\"", "udp sport 67", "udp dport 68",
        "iifname \"hamn0\" accept",
        "hook output priority raw; policy accept;",
        "hook prerouting priority raw; policy accept;",
        "oifname \"lo\" notrack", "oifname \"hamn0\" notrack",
        "iifname \"hamn0\" notrack",
    };
    for (size_t i = 0; i < sizeof(wanted) / sizeof(wanted[0]); i++)
        if (!strstr(rules, wanted[i])) {
            fprintf(stderr, "FAIL: (%s) no \"%s\" in\n%s", scenario, wanted[i],
                    rules);
            failures++;
        }
}

static void test_filter(void)
{
    struct guest g;
    char address[64] = "", command[256];
    guest_prepare(&g, "the filter precedes the network");
    g.router->mode = ROUTER_SILENT;
    guest_go(&g);
    int64_t deadline = now_ms() + WAIT_MS;
    while (g.router->discovers == 0 && now_ms() < deadline)
        poll(NULL, 0, 5);
    CHECK(g.router->discovers > 0);
    check_rules(in_guest_network(&g, "nft list ruleset"));
    /* No address yet, so no service; the configuration alone starts none. */
    configure(&g, "[\"/svc\",\"dual\",\"8080\"]", "", "[]", 1000, "");
    CHECK(strcmp(next_line(&g, 300), "<nothing>") == 0);
    g.router->mode = ROUTER_NORMAL;
    EXPECT(&g, READY);

    CHECK(knock(AF_INET, "10.77.0.9", 8080) == ETIMEDOUT);
    CHECK(knock(AF_INET, "10.77.0.9", 81) == ETIMEDOUT);
    deadline = now_ms() + WAIT_MS;
    const char *found = NULL;
    while (!found && now_ms() < deadline) {
        const char *text = in_guest_network(
            &g, "ip -6 addr show dev eth0 scope link -tentative");
        found = strstr(text, "fe80:");
        if (found)
            snprintf(address, sizeof(address), "%.*s",
                     (int)strcspn(found, "/ "), found);
        else
            poll(NULL, 0, 50);
    }
    CHECK(address[0]);
    CHECK(knock(AF_INET6, address, 8080) == ETIMEDOUT);
    CHECK(system("ping -c 1 -W 1 10.77.0.9 >/dev/null 2>&1") != 0);
    CHECK(echo_works(&g));
    /* Without the filter the same attempts succeed: it is what stops them. */
    in_guest_network(&g, "nft flush ruleset");
    CHECK(knock(AF_INET, "10.77.0.9", 8080) == 0);
    CHECK(knock(AF_INET, "10.77.0.9", 81) == ECONNREFUSED);
    CHECK(knock(AF_INET6, address, 8080) == 0);
    snprintf(command, sizeof(command), "ping -c 1 -W 1 10.77.0.9 >/dev/null 2>&1");
    CHECK(system(command) == 0);
    stop(&g, ENDED);
    guest_end(&g);

    guest_prepare(&g, "no filter, no network");
    char path[512];
    snprintf(path, sizeof(path), "%s/host/no-filter", g.directory);
    must(write_text(path, "") == 0, path);
    guest_go(&g);
    const char *got = next_line(&g, WAIT_MS);
    CHECK(strstr(got, "\"failed\",\"stage\":\"network\""));
    CHECK(strstr(in_guest_network(&g, "ip link show eth0"), "state DOWN"));
    CHECK(g.router->discovers == 0);
    guest_end(&g);
}

static void answer_once(int listener, const char *text)
{
    if (!wait_for(listener, POLLIN, now_ms() + WAIT_MS))
        return;
    int fd = accept(listener, NULL, NULL);
    char asked[4] = "";
    CHECK(read_exactly(fd, asked, 3, now_ms() + WAIT_MS) == 1 &&
          strcmp(asked, "out") == 0);
    CHECK(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    close(fd);
}

static void test_outgoing(void)
{
    struct sockaddr_in local = { .sin_family = AF_INET, .sin_port = htons(7000) };
    struct guest g;
    guest_prepare(&g, "the service reaches the network");
    int listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0), on = 1;
    setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on));
    must(bind(listener, (struct sockaddr *)&local, sizeof(local)) == 0 &&
             listen(listener, 4) == 0, "listen");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"client\",\"10.77.0.1\",\"7000\",\"out\",\"8080\"]",
              "", "[]", 1000, "");
    answer_once(listener, "and back");
    EXPECT(&g, READY);
    CHECK(strcmp(in_guest_network(&g, "cat /proc/sys/net/netfilter/"
                                      "nf_conntrack_tcp_timeout_time_wait"),
                 "10\n") == 0);
    CHECK(console_has(&g, "client 10.77.0.1: 8 bytes: and back"));
    stop(&g, ENDED);
    guest_end(&g);
    close(listener);
}

static void test_rights(void)
{
    struct guest g;
    guest_run(&g, "what a root service cannot do", "[\"/svc\",\"attack\"]");
    EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":false}");
    static const char *const refused[] = {
        "raw socket", "packet socket", "change filter", "write /proc/sys",
        "write core pattern", "write sysrq", "write /sys", "remount /proc/sys",
        "unmount /proc/sys", "network namespace", "init root",
        "init root entry", "init descriptors", "init memory", "kernel memory",
        "made device", "made device in /dev", "kernel console",
    };
    char text[128];
    for (size_t i = 0; i < sizeof(refused) / sizeof(refused[0]); i++) {
        snprintf(text, sizeof(text), "%s: ALLOWED", refused[i]);
        CHECK(!strstr(guest_file(&g, "host/console"), text));
        snprintf(text, sizeof(text), "%s: ", refused[i]);
        CHECK(console_has(&g, text));
    }
    CHECK(console_has(&g, "null device: opens\n"));
    CHECK(console_has(&g, "initial files: hidden\n"));
    guest_end(&g);

    guest_prepare(&g, "an ordinary user");
    char path[512];
    snprintf(path, sizeof(path), "%s/host/image/etc", g.directory);
    must(mkdir(path, 0755) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc/passwd", g.directory);
    must(write_text(path, "app:x:1234:55::/home/app:/bin/sh\n") == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc/group", g.directory);
    must(write_text(path, "app:x:55:\nmore:x:77:app\n") == 0, path);
    guest_go(&g);
    configure(&g, "[\"/svc\",\"identity\",\"two words\",\"\"]", "app",
              "[{\"name\":\"db\",\"port\":5432}]", 1000, "");
    EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":false}");
    static const char *const wanted[] = {
        "uid 1234 gid 55 groups 77\n", "directory /\n", "argument two words\n",
        "argument \n", "HOME=/home/app\n", "HOSTNAME=web\n",
        "MARK=do-not-print\n", "terminal no\n", "reopen stdout: opens\n",
        "CapEff:\t0000000000000000\n", "CapBnd:\t00000000a80405fb\n",
        "SigBlk:\t0000000000000000\n", "SigIgn:\t0000000000000000\n",
        "/etc/hosts: 127.0.0.1 web\n", "/etc/hosts: 169.254.77.2 db\n",
        "/etc/hostname: web\n", "/etc/resolv.conf: nameserver 10.77.0.9\n",
    };
    for (size_t i = 0; i < sizeof(wanted) / sizeof(wanted[0]); i++)
        CHECK(console_has(&g, wanted[i]));
    CHECK(!strstr(guest_file(&g, "host/console"), "descriptor 3"));
    guest_end(&g);
}

/* A number without an entry would run with group 0, and own the disk so. */
static void test_unreadable_users(void)
{
    struct guest g;
    char path[512];
    struct stat info;
    guest_prepare(&g, "the image's users cannot be read");
    make_file(&g, "unreadable-files");
    snprintf(path, sizeof(path), "%s/host/image/etc", g.directory);
    must(mkdir(path, 0755) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc/passwd", g.directory);
    must(write_text(path, "app:x:1234:55::/home/app:/bin/sh\n") == 0, path);
    guest_go(&g);
    configure(&g, "[\"/svc\",\"keep\",\"/store\"]", "1234", "[]", 1000,
              ",\"dataMount\":\"/store\"");
    const char *got = next_line(&g, WAIT_MS);
    CHECK(strstr(got, "\"failed\",\"stage\":\"exec\"") &&
          strstr(got, "read the image's users"));
    EXPECT(&g, "<end>");
    snprintf(path, sizeof(path), "%s/host/data", g.directory);
    CHECK(stat(path, &info) == 0 && info.st_uid == 0);
    guest_end(&g);
}

/* Children of init now, and how many of them only wait to be collected. */
static int count_children(const struct guest *guest, int *dead)
{
    char path[128], *next;
    int count = 0;
    *dead = 0;
    snprintf(path, sizeof(path), "/proc/%d/task/%d/children", (int)guest->pid,
             (int)guest->pid);
    char children[65536];
    snprintf(children, sizeof(children), "%.65000s", read_text(path));
    for (char *at = children; *at; at = next) {
        long pid = strtol(at, &next, 10);
        if (next == at)
            break;
        snprintf(path, sizeof(path), "/proc/%ld/stat", pid);
        const char *state = strrchr(read_text(path), ')');
        count++;
        *dead += state && state[1] && state[2] == 'Z';
        next += strspn(next, " ");
    }
    return count;
}

static void test_orphans(void)
{
    struct guest g;
    int dead, count = 0;
    guest_run(&g, "orphans are collected",
              "[\"/svc\",\"orphans\",\"500\",\"8080\"]");
    EXPECT(&g, READY);
    int64_t deadline = now_ms() + WAIT_MS;
    while ((count = count_children(&g, &dead)) != 1 && now_ms() < deadline)
        poll(NULL, 0, 10);
    CHECK(count == 1 && dead == 0);
    CHECK(echo_works(&g));
    stop(&g, ENDED);
    guest_end(&g);
}

static void test_lease(void)
{
    struct guest g;
    guest_prepare(&g, "the address is renewed, lost and found again");
    g.router->seconds = 4;
    guest_go(&g);
    configure(&g, "[\"/svc\",\"echo\",\"8080\"]", "", "[]", 1000, "");
    EXPECT(&g, READY);
    int64_t deadline = now_ms() + WAIT_MS;
    /* The kernel drops what the router sends before its end of the cable has
     * seen that the guest's is up. A lost first offer is asked for again, so
     * only what follows the first lease can be counted. */
    int discovers = g.router->discovers;
    while (g.router->renewals < 2 && now_ms() < deadline)
        poll(NULL, 0, 20);
    CHECK(g.router->renewals >= 2 && g.router->discovers == discovers);
    CHECK(strstr(in_guest_network(&g, "ip -4 addr show dev eth0"),
                 "10.77.0.9/24"));
    g.router->host = 23;
    g.router->mode = ROUTER_MOVES;
    deadline = now_ms() + WAIT_MS;
    const char *addresses = "";
    while (now_ms() < deadline) {
        addresses = in_guest_network(&g, "ip -4 addr show dev eth0");
        if (strstr(addresses, "10.77.0.23/24"))
            break;
        poll(NULL, 0, 50);
    }
    CHECK(strstr(addresses, "10.77.0.23/24") && !strstr(addresses, "10.77.0.9/"));
    CHECK(strcmp(guest_file(&g, "files/resolv.conf"),
                 "nameserver 10.77.0.23\n") == 0);
    CHECK(strstr(in_guest_network(&g, "ip route show default"),
                 "default via 10.77.0.1 dev eth0"));
    CHECK(echo_works(&g)); /* the relay never used that address */
    stop(&g, ENDED);
    guest_end(&g);
}

/* COMMAND in the guest's network until it says WANT, or in vain. */
static int comes_to_say(const struct guest *guest, const char *command,
                        const char *want)
{
    int64_t deadline = now_ms() + WAIT_MS;
    while (now_ms() < deadline) {
        if (strstr(in_guest_network(guest, command), want))
            return 1;
        poll(NULL, 0, 20);
    }
    return 0;
}

static int resolver_comes_to_say(const struct guest *guest, const char *want)
{
    int64_t deadline = now_ms() + WAIT_MS;
    while (now_ms() < deadline) {
        if (strcmp(guest_file(guest, "files/resolv.conf"), want) == 0)
            return 1;
        poll(NULL, 0, 5);
    }
    return 0;
}

/* A renewal that brings something new, which cannot be set at that moment. */
static void test_failed_renewal(void)
{
    struct guest g;
    guest_prepare(&g, "a route or name server that cannot be set at once");
    g.router->seconds = 4;
    guest_go(&g);
    configure(&g, "[\"/svc\",\"echo\",\"8080\"]", "", "[]", 1000, "");
    EXPECT(&g, READY);
    /* The kernel refuses a gateway that no address of the device reaches. */
    g.router->gateway = 88;
    int64_t deadline = now_ms() + WAIT_MS;
    while (!strstr(guest_file(&g, "host/kernel"), "set the network address") &&
           now_ms() < deadline)
        poll(NULL, 0, 20);
    CHECK(strstr(guest_file(&g, "host/kernel"), "set the network address"));
    in_guest_network(&g, "ip addr add 10.88.0.9/24 dev eth0");
    CHECK(comes_to_say(&g, "ip route show default",
                       "default via 10.88.0.1 dev eth0"));
    /* A lease without a gateway takes the old route away. */
    g.router->gateway = 0;
    CHECK(comes_to_say(&g, "ip route show default | grep -q . || echo none",
                       "none\n"));
    CHECK(strstr(in_guest_network(&g, "ip -4 addr show dev eth0"),
                 "10.77.0.9/24"));
    /* A file system without room does not take the servers. */
    struct rlimit none = { 0, RLIM_INFINITY }, before;
    must(prlimit(g.pid, RLIMIT_FSIZE, &none, &before) == 0, "prlimit");
    g.router->dns = 53;
    CHECK(resolver_comes_to_say(&g, ""));
    must(prlimit(g.pid, RLIMIT_FSIZE, &before, NULL) == 0, "prlimit");
    CHECK(resolver_comes_to_say(&g, "nameserver 10.77.0.53\n"));
    stop(&g, ENDED);
    guest_end(&g);
}

static void test_data(void)
{
    static const struct {
        const char *name, *user;
        const char *entry;       /* on the disk besides lost+found, or NULL */
        int owner;               /* of the disk before */
        const char *shown, *kept;
    } cases[] = {
        { "a new data disk becomes the user's", "1234:55", NULL, 0,
          "/store: uid 1234 gid 55 mode 755\n", "keep: ALLOWED\n" },
        { "a root service leaves a new data disk", "", NULL, 0,
          "/store: uid 0 gid 0 mode 755\n", "keep: ALLOWED\n" },
        { "a used data disk stays root's", "1234:55", ".old", 0,
          "/store: uid 0 gid 0 mode 755\n", "keep: Permission denied\n" },
        { "an empty data disk stays another user's", "1234:55", NULL, 77,
          "/store: uid 77 gid 77 mode 755\n", "keep: Permission denied\n" },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        struct guest g;
        char path[512];
        struct stat info;
        guest_prepare(&g, cases[i].name);
        snprintf(path, sizeof(path), "%s/host/data/lost+found", g.directory);
        must(mkdir(path, 0700) == 0, path);
        if (cases[i].entry) {
            snprintf(path, sizeof(path), "%s/host/data/%s", g.directory,
                     cases[i].entry);
            must(write_text(path, "") == 0, path);
        }
        snprintf(path, sizeof(path), "%s/host/data", g.directory);
        must(chown(path, (uid_t)cases[i].owner, (gid_t)cases[i].owner) == 0,
             path);
        /* The image's own path to the disk is a link; its target, a directory
         * of the image that the disk then covers, keeps its owner. */
        snprintf(path, sizeof(path), "%s/host/image/real", g.directory);
        must(mkdir(path, 0755) == 0, path);
        snprintf(path, sizeof(path), "%s/host/image/store", g.directory);
        must(symlink("/real", path) == 0, path);
        guest_go(&g);
        configure(&g, "[\"/svc\",\"keep\",\"/store\"]", cases[i].user, "[]",
                  1000, ",\"dataMount\":\"/store\"");
        EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":0,"
                   "\"oom\":false}");
        CHECK(console_has(&g, cases[i].shown));
        CHECK(console_has(&g, cases[i].kept));
        snprintf(path, sizeof(path), "%s/host/image/real", g.directory);
        CHECK(stat(path, &info) == 0 && info.st_uid == 0);
        snprintf(path, sizeof(path), "%s/host/data/lost+found", g.directory);
        CHECK(stat(path, &info) == 0 && info.st_uid == 0);
        guest_end(&g);
    }
}

/* Links in the image must lead nowhere outside it. */
static void test_hostile_image(void)
{
    struct guest g;
    char path[512];
    guest_prepare(&g, "links out of the image");
    snprintf(path, sizeof(path), "%s/host/secret", g.directory);
    must(write_text(path, "outside\n") == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc", g.directory);
    must(mkdir(path, 0755) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc/hosts", g.directory);
    must(symlink("../../../../host/secret", path) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/etc/resolv.conf", g.directory);
    must(symlink("/run/none/resolv.conf", path) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/store", g.directory);
    must(symlink("/../../host", path) == 0, path);
    snprintf(path, sizeof(path), "%s/host/image/host", g.directory);
    must(mkdir(path, 0755) == 0, path);
    guest_go(&g);
    configure(&g, "[\"/svc\",\"identity\"]", "", "[]", 1000,
              ",\"dataMount\":\"/store/deep\"");
    EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":false}");
    CHECK(console_has(&g, "/etc/hosts: 127.0.0.1 web\n"));
    CHECK(console_has(&g, "/etc/resolv.conf: nameserver 10.77.0.9\n"));
    CHECK(strcmp(guest_file(&g, "host/secret"), "outside\n") == 0);
    snprintf(path, sizeof(path), "%s/host/deep", g.directory);
    CHECK(access(path, F_OK) != 0);
    snprintf(path, sizeof(path), "%s/host/image/host/deep", g.directory);
    CHECK(access(path, F_OK) == 0); /* "/host" of the image, not of init */
    guest_end(&g);

    guest_prepare(&g, "a data directory behind a link to nowhere");
    snprintf(path, sizeof(path), "%s/host/image/store", g.directory);
    must(symlink("/../../host", path) == 0, path);
    guest_go(&g);
    configure(&g, "[\"/svc\",\"identity\"]", "", "[]", 1000,
              ",\"dataMount\":\"/store/deep\"");
    CHECK(strstr(next_line(&g, WAIT_MS), "\"failed\",\"stage\":\"mount\""));
    guest_end(&g);

    /* The disk would be there, but below the /dev that the service sees: what
     * it writes would be gone with the VM. */
    static const char *const covered[] = { "/dev/shm", "/dev", "/proc/data",
                                           "/sys" };
    for (size_t i = 0; i < sizeof(covered) / sizeof(covered[0]); i++) {
        guest_prepare(&g, "a data directory behind a link into /dev or the like");
        snprintf(path, sizeof(path), "%s/host/image/store", g.directory);
        must(symlink(covered[i], path) == 0, path);
        /* As in an image: a link to nowhere is refused earlier. */
        must(run("mkdir -p %s/host/image%s", g.directory, covered[i]) == 0,
             "mkdir");
        guest_go(&g);
        configure(&g, "[\"/svc\",\"keep\",\"/store\"]", "", "[]", 1000,
                  ",\"dataMount\":\"/store\"");
        CHECK(strstr(next_line(&g, WAIT_MS),
                     "\"failed\",\"stage\":\"mount\""));
        snprintf(path, sizeof(path), "%s/host/data/kept", g.directory);
        CHECK(access(path, F_OK) != 0);
        guest_end(&g);
    }

    guest_prepare(&g, "a link in place of /proc");
    snprintf(path, sizeof(path), "%s/host/image/proc", g.directory);
    must(symlink("/etc", path) == 0, path);
    guest_go(&g);
    configure(&g, "[\"/svc\",\"echo\",\"8080\"]", "", "[]", 1000, "");
    CHECK(strstr(next_line(&g, WAIT_MS), "\"failed\",\"stage\":\"mount\""));
    guest_end(&g);
}

/* Takes one request of init's on the connect port, checking the name. */
static int take_request(const struct guest *guest, const char *want)
{
    char line[600];
    size_t used = 0;
    int64_t deadline = now_ms() + WAIT_MS;
    if (!wait_for(guest->connect_listener, POLLIN, deadline))
        return -1;
    int fd = accept4(guest->connect_listener, NULL, NULL, SOCK_CLOEXEC);
    while (used < sizeof(line) - 1 && wait_for(fd, POLLIN, deadline) &&
           read(fd, line + used, 1) == 1 && line[used] != '\n')
        used++;
    line[used] = '\0';
    if (strcmp(line, want) != 0) {
        fprintf(stderr, "FAIL: (%s) request %s\n", scenario, line);
        failures++;
    }
    return fd;
}

static void test_targets(void)
{
    struct guest g;
    guest_prepare(&g, "connections to targets");
    g.router->mode = ROUTER_SILENT;
    guest_go(&g);
    /* db has the service's own port. */
    configure(&g, "[\"/svc\",\"client\",\"db\",\"8080\",\"question\","
                  "\"cache\",\"6379\",\"x\",\"cache\",\"6379\",\"y\","
                  "\"cache\",\"6379\",\"z\",\"8080\"]", "",
              "[{\"name\":\"db\",\"port\":8080},{\"name\":\"cache\",\"port\":6379}]",
              1000, "");
    /* The cable is there before the address, the harder order for DHCP. */
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[]}");
    CHECK(strstr(in_guest_network(&g, "ip addr"), "169.254.77.1/24"));
    int before = g.router->discovers;
    int64_t deadline = now_ms() + WAIT_MS;
    while (g.router->discovers == before && now_ms() < deadline)
        poll(NULL, 0, 5);
    g.router->mode = ROUTER_NORMAL;
    int fd = take_request(&g, "{\"connect\":\"db\"}");
    /* The answer in pieces, with the target's first bytes behind it. */
    static const struct { const char *bytes; size_t length; } pieces[] = {
        { "{\"ok\"", 5 }, { ":true}", 6 }, { "\n\1\0", 3 },
        { "\0\10wel", 5 }, { "come ", 5 },
    };
    for (size_t i = 0; i < 5; i++) {
        CHECK(write_all(fd, pieces[i].bytes, pieces[i].length));
        poll(NULL, 0, 20);
    }
    /* The client's end of input arrives while the other half is open. */
    CHECK(strcmp(read_end(fd), "question") == 0);
    CHECK(send_frame(fd, DATA, "answer", 6) && send_frame(fd, END, "", 0));
    close(fd);
    static const char *const refusals[] = {
        "{\"ok\":false,\"reason\":\"stopped\"}\n", "nonsense\n", "",
    };
    for (size_t i = 0; i < 3; i++) {
        fd = take_request(&g, "{\"connect\":\"cache\"}");
        CHECK(write(fd, refusals[i], strlen(refusals[i])) >= 0);
        char byte;
        if (refusals[i][0])
            CHECK(read_exactly(fd, &byte, 1, now_ms() + WAIT_MS) == CLOSED);
        close(fd);
    }
    EXPECT(&g, READY);
    CHECK(console_has(&g, "client db: 14 bytes: welcome answer\n"));
    CHECK(!strstr(guest_file(&g, "host/console"), "nonsense"));
    CHECK(echo_works(&g));
    /* The targets' addresses are not the service's own: not in "ports". */
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[8080]}");
    stop(&g, ENDED);
    guest_end(&g);
}

/* Lets in the first MOST that ask until READY arrives, as the host does for one
 * target, and refuses the others. Returns how many it let in, with how many
 * asked in *ASKED and the first line that is not about refusals in *LINE. */
static int admit(struct guest *guest, int *held, int most, int *asked,
                 const char **line)
{
    static const char busy[] = "{\"ok\":false,\"reason\":\"busy\"}\n";
    int count = 0;
    *asked = 0;
    *line = "<nothing>";
    int64_t deadline = now_ms() + WAIT_MS;
    while (now_ms() < deadline) {
        struct pollfd wait[2] = { { guest->connect_listener, POLLIN, 0 },
                                  { guest->control, POLLIN, 0 } };
        if (poll(wait, 2, 1000) <= 0)
            continue;
        if (!wait[0].revents) {
            *line = next_line(guest, 0);
            if (strcmp(*line, "<nothing>") != 0)
                break;
            continue;
        }
        int fd = accept4(guest->connect_listener, NULL, NULL, SOCK_CLOEXEC);
        if (fd < 0)
            break;
        ++*asked;
        char byte = 0;
        while (wait_for(fd, POLLIN, deadline) && read(fd, &byte, 1) == 1 &&
               byte != '\n')
            ;
        if (count == most) {
            CHECK(write_all(fd, busy, sizeof(busy) - 1));
            close(fd);
            continue;
        }
        held[count++] = fd;
        CHECK(write_all(fd, "{\"ok\":true}\n\1\0\0\1.", 17));
    }
    return count;
}

/* Connections the kernel remembers in the guest's network. */
static int tracked(const struct guest *guest)
{
    int count = -1;
    sscanf(in_guest_network(guest,
                            "cat /proc/sys/net/netfilter/nf_conntrack_count"),
           "%d", &count);
    return count;
}

/* The host counts the connections that it learns of; init tells the number of
 * the others. */
static void test_refused(void)
{
    static const char crowd[] =
        "[\"/svc\",\"crowd\",\"5\",\"a\",\"1\",\"b\",\"2\",\"8080\"]";
    static const char targets[] =
        "[{\"name\":\"a\",\"port\":1},{\"name\":\"b\",\"port\":2}]";
    char path[512];
    struct guest g;
    for (int later = 0; later < 2; later++) {
        guest_prepare(&g, later ? "a connection to the host fails"
                                : "nobody listens for connections");
        if (later) {
            make_file(&g, "connect-fails");
        } else {
            snprintf(path, sizeof(path), "%s/host/connect", g.directory);
            must(unlink(path) == 0, path);
        }
        guest_go(&g);
        g.counting = 1;
        configure(&g, crowd, "", targets, 1000, "");
        EXPECT(&g, READY);
        CHECK(console_has(&g, "crowd a: 0 of 5\n") &&
              console_has(&g, "crowd b: 0 of 5\n"));
        CHECK(echo_works(&g));
        stop(&g, ENDED);
        CHECK(g.refused_failed == 10 && g.refused_busy == 0);
        CHECK(strchr(g.refused_names, 'a') && strchr(g.refused_names, 'b'));
        guest_end(&g);
    }

    /* A host that does not read for a while loses nothing, gets no line in
     * pieces, and keeps its service. */
    guest_prepare(&g, "refusals while the host does not read");
    make_file(&g, "connect-fails");
    make_file(&g, "small-control");
    guest_go(&g);
    for (int i = 0; i < 40; i++)
        say(&g, "{\"type\":\"ports\"}");
    char argv[4096] = "[\"/svc\",\"crowd\",\"3\"", list[4096] = "[";
    for (int i = 0; i < 32; i++) {
        size_t a = strlen(argv), l = strlen(list);
        snprintf(argv + a, sizeof(argv) - a, ",\"t%062d\",\"%d\"", i, i + 1);
        snprintf(list + l, sizeof(list) - l,
                 "%s{\"name\":\"t%062d\",\"port\":%d}", i ? "," : "", i,
                 i + 1);
    }
    strcat(argv, ",\"8080\"]");
    strcat(list, "]");
    configure(&g, argv, "", list, 1000, "");
    char last[96];
    snprintf(last, sizeof(last), "crowd t%062d: 0 of 3\n", 31);
    int64_t deadline = now_ms() + WAIT_MS;
    while (!strstr(guest_file(&g, "host/console"), last) && now_ms() < deadline)
        poll(NULL, 0, 20);
    CHECK(console_has(&g, last) && echo_works(&g));
    g.counting = 1;
    for (int i = 0; i < 40; i++)
        CHECK(strncmp(next_line(&g, WAIT_MS), "{\"type\":\"ports\",", 16) == 0);
    EXPECT(&g, READY);
    stop(&g, ENDED);
    CHECK(g.refused_failed == 96 && g.refused_busy == 0);
    guest_end(&g);
}

static void test_limits(void)
{
    static int held[400];
    struct guest g;
    int asked;
    const char *line;
    /* The host counts what it refuses, so init must not refuse for it. */
    guest_prepare(&g, "the host decides how many go to one target");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"crowd\",\"100\",\"a\",\"1\",\"8080\"]", "",
              "[{\"name\":\"a\",\"port\":1}]", 1000, "");
    int count = admit(&g, held, 64, &asked, &line);
    if (count != 64 || asked != 100)
        printf("%d of %d were let in\n", count, asked);
    CHECK(count == 64 && asked == 100 && strcmp(line, READY) == 0);
    CHECK(console_has(&g, "crowd a: 64 of 100\n"));
    /* Neither these nor short ones from the host, one after another, take room
     * in the kernel's table of connections, where they would stay for minutes.
     * What is left is the DHCP exchange and the like. */
    for (int i = 0; i < 40; i++)
        CHECK(echo_works(&g));
    int remembered = tracked(&g);
    CHECK(remembered >= 0 && remembered < 20);
    stop(&g, ENDED);
    guest_end(&g);
    for (int i = 0; i < count; i++)
        close(held[i]);

    guest_prepare(&g, "no more than 200 to one target either");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"crowd\",\"230\",\"a\",\"1\",\"8080\"]", "",
              "[{\"name\":\"a\",\"port\":1}]", 1000, "");
    g.counting = 1;
    int64_t began = now_ms();
    count = admit(&g, held, 400, &asked, &line);
    CHECK(count == 200 && asked == 200 && strcmp(line, READY) == 0);
    CHECK(console_has(&g, "crowd a: 200 of 230\n"));
    /* The host never saw the others, and hears of each once. */
    stop(&g, ENDED);
    CHECK(g.refused_busy == 30 && g.refused_failed == 0);
    CHECK(strspn(g.refused_names, "a ") == strlen(g.refused_names));
    /* One each second, and one before the end. */
    CHECK(g.refused_lines <= 2 + (now_ms() - began) / 1000);
    guest_end(&g);
    for (int i = 0; i < count; i++)
        close(held[i]);

    guest_prepare(&g, "200 connections in all");
    guest_go(&g);
    configure(&g, "[\"/svc\",\"crowd\",\"60\",\"a\",\"1\",\"b\",\"2\",\"c\","
                  "\"3\",\"8080\"]", "",
              "[{\"name\":\"a\",\"port\":1},{\"name\":\"b\",\"port\":2},"
              "{\"name\":\"c\",\"port\":3}]", 1000, "");
    count = admit(&g, held, 400, &asked, &line);
    CHECK(count == 180 && strcmp(line, READY) == 0);
    int before = count;
    while (count < before + 20 && (held[count] = dial(&g)) >= 0)
        count++;
    CHECK(count == 200);
    /* Whoever is let in stays; init closes one more at once. */
    int extra = dial(&g);
    CHECK(extra >= 0);
    CHECK(strcmp(read_end(extra), "<cut>") == 0);
    close(extra);
    int ended = 0;
    for (int i = 0; i < count; i++)
        ended += wait_for(held[i], POLLIN, 0);
    CHECK(ended == 0);
    /* A place that becomes free is used again. */
    close(held[--count]);
    int again = 0;
    int64_t deadline = now_ms() + WAIT_MS;
    while (!again && now_ms() < deadline)
        again = echo_works(&g);
    CHECK(again);
    stop(&g, ENDED);
    guest_end(&g);
    for (int i = 0; i < count; i++)
        close(held[i]);
}

static void test_reset(void)
{
    struct guest g;
    guest_run(&g, "a reset is not an orderly end", "[\"/svc\",\"reset\",\"8080\"]");
    EXPECT(&g, READY);
    for (int i = 0; i < 20; i++) {
        int fd = dial(&g);
        const char *got = read_end(fd);
        /* The bytes before a reset may be lost. One that comes before init saw
         * its own connection open gets no frame, only the close. Both are an
         * abort; an END would not be. */
        CHECK(strcmp(got, "partial<reset>") == 0 ||
              strcmp(got, "<reset>") == 0 || strcmp(got, "<cut>") == 0);
        close(fd);
    }
    stop(&g, ENDED);
    guest_end(&g);
}

/* Sends SIZE bytes 'd' as init lets it. Returns SENT, or what came in
 * MILLISECONDS in place of the CREDIT it needed. */
enum { SENT = 100 };

static int upload(struct wire *wire, size_t size, int64_t milliseconds)
{
    static char data[65536];
    memset(data, 'd', sizeof(data));
    if (!wire->sent)
        wire->may_send = 65536;
    while (size > 0) {
        size_t part = size < wire->may_send ? size : wire->may_send;
        if (part == 0) {
            int type = next_frame(wire, milliseconds);
            if (type != CREDIT)
                return type;
            continue;
        }
        wire->sent += part;
        wire->may_send -= part;
        size -= part;
        if (!send_frame(wire->fd, DATA, data, part))
            return CLOSED;
    }
    return SENT;
}

static void test_one_sided(void)
{
    static struct wire wire;
    struct guest g;
    guest_run(&g, "an answer before the end of the request",
              "[\"/svc\",\"early\",\"8080\"]");
    EXPECT(&g, READY);
    memset(&wire, 0, sizeof(wire));
    wire.fd = dial(&g);
    CHECK(upload(&wire, 1, WAIT_MS) == SENT);
    CHECK(next_frame(&wire, WAIT_MS) == DATA && wire.size == 9 &&
          memcmp(wire.frame + 4, "too large", 9) == 0);
    CHECK(next_frame(&wire, WAIT_MS) == END);
    /* Nobody takes this. init says so by ending its side, not with a RESET,
     * which would put the answer in doubt. */
    CHECK(upload(&wire, 4 << 20, WAIT_MS) == CLOSED);
    close(wire.fd);
    stop(&g, ENDED);
    guest_end(&g);

    guest_run(&g, "a service that does not read",
              "[\"/svc\",\"deaf\",\"8080\"]");
    EXPECT(&g, READY);
    memset(&wire, 0, sizeof(wire));
    wire.fd = dial(&g);
    /* It is held back in the end, with everything taken off the socket: what
     * init left there would hold up all of a VM's connections. */
    CHECK(upload(&wire, 1u << 30, 500) == NO_FRAME);
    int waiting = 1;
    for (int64_t deadline = now_ms() + WAIT_MS;
         waiting && now_ms() < deadline; poll(NULL, 0, 1))
        must(ioctl(wire.fd, SIOCOUTQ, &waiting) == 0, "SIOCOUTQ");
    CHECK(waiting == 0);
    CHECK(echo_works(&g));
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[8080]}");
    stop(&g, ENDED);
    close(wire.fd);
    guest_end(&g);
}

/* Until no process of the service is left, or in vain. */
static void await_service_end(const struct guest *guest)
{
    int dead;
    int64_t deadline = now_ms() + WAIT_MS;
    while (count_children(guest, &dead) != 0 && now_ms() < deadline)
        poll(NULL, 0, 1);
    CHECK(count_children(guest, &dead) == 0);
}

#define ANSWERED "{\"type\":\"exited\",\"code\":5,\"signal\":0,\"oom\":false}"

static void test_drain(void)
{
    static struct wire wire;
    struct guest g;
    int64_t start;
    guest_run(&g, "the last answer reaches a client that is slow",
              "[\"/svc\",\"last\",\"8080\",\"900000\"]");
    EXPECT(&g, READY);
    memset(&wire, 0, sizeof(wire));
    wire.fd = dial(&g);
    int late = dial(&g);
    CHECK(upload(&wire, 1, WAIT_MS) == SENT);
    await_service_end(&g);
    CHECK(strcmp(next_line(&g, 300), "<nothing>") == 0);
    CHECK(dial(&g) < 0);
    say(&g, "{\"type\":\"ports\"}");
    EXPECT(&g, "{\"type\":\"ports\",\"listening\":[]}");
    say(&g, "{\"type\":\"stop\"}"); /* changes nothing any more */
    size_t used = 0;
    int type, same = 1;
    while ((type = next_frame(&wire, WAIT_MS)) == DATA) {
        for (size_t i = 0; i < wire.size; i++)
            same &= wire.frame[4 + i] == (used + i) % 251;
        used += wire.size;
    }
    CHECK(same && used == 900000 && type == END);
    /* All is said, but not yet that the client has it. */
    CHECK(strcmp(next_line(&g, 100), "<nothing>") == 0);
    close(wire.fd);
    CHECK(strcmp(read_end(late), "<reset>") == 0);
    close(late);
    EXPECT(&g, ANSWERED);
    EXPECT(&g, "<end>");
    guest_end(&g);

    guest_run(&g, "a client that never reads costs a bounded time",
              "[\"/svc\",\"last\",\"8080\",\"900000\"]");
    EXPECT(&g, READY);
    memset(&wire, 0, sizeof(wire));
    wire.fd = dial(&g);
    wire.keeps_credit = 1;
    start = now_ms();
    CHECK(upload(&wire, 1, WAIT_MS) == SENT);
    EXPECT(&g, ANSWERED);
    CHECK(now_ms() - start >= 3000 && now_ms() - start < 5000);
    EXPECT(&g, "<end>");
    guest_end(&g);
    while ((type = next_frame(&wire, WAIT_MS)) == DATA)
        ;
    CHECK(type == CLOSED); /* and not END */
    close(wire.fd);

    guest_run(&g, "a client that only stays costs no time",
              "[\"/svc\",\"hold\",\"8080\"]");
    EXPECT(&g, READY);
    int idle = dial(&g);
    CHECK(send_frame(idle, DATA, "x", 1));
    CHECK(echo_works(&g) == 0); /* "hold" says nothing, and ends in order */
    start = now_ms();
    say(&g, "{\"type\":\"stop\"}");
    CHECK(strcmp(read_end(idle), "") == 0);
    close(idle);
    EXPECT(&g, ENDED);
    CHECK(now_ms() - start < 1500);
    EXPECT(&g, "<end>");
    guest_end(&g);
}

static void test_output(void)
{
    struct guest g;
    guest_run(&g, "all output up to the last line",
              "[\"/svc\",\"flood\",\"30000\"]");
    EXPECT(&g, "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":false}");
    const char *at = guest_file(&g, "host/console");
    char line[64];
    int i = 0;
    for (; i < 30000; i++) {
        int length = snprintf(line, sizeof(line), "line %d of 30000\n", i);
        if (strncmp(at, line, (size_t)length) != 0)
            break;
        at += length;
    }
    CHECK(i == 30000 && *at == '\0');
    guest_end(&g);
}

/* ---- the test's own surroundings ---- */

static int has_word(const char *path, const char *word)
{
    const char *found = strstr(read_text(path), word);
    return found && (found[strlen(word)] == ' ' || found[strlen(word)] == '\n');
}

#define TOP "/sys/fs/cgroup"
#define LEAF TOP "/hamn-init-test-leaf"

static void move_processes(const char *from, const char *to)
{
    char all[8192], target[400], number[32], path[400], *next;
    snprintf(path, sizeof(path), "%s/cgroup.procs", from);
    snprintf(target, sizeof(target), "%s/cgroup.procs", to);
    snprintf(all, sizeof(all), "%.8000s", read_text(path));
    for (char *at = all; *at; at = next + 1) {
        long pid = strtol(at, &next, 10);
        if (next == at)
            break;
        snprintf(number, sizeof(number), "%ld", pid);
        (void)write_text(target, number); /* it may have ended */
    }
}

/* A place for the guests' cgroups with memory accounting. */
static void prepare_cgroup(void)
{
    static const char control[] = TOP "/cgroup.subtree_control";
    char path[400];
    must(strstr(read_text("/proc/self/cgroup"), "0::/") != NULL, "cgroup v2");
    if (!has_word(control, "memory") && write_text(control, "+memory") != 0) {
        /* A group with processes cannot also have children with limits. */
        must(mkdir(LEAF, 0755) == 0, LEAF);
        moved = 1;
        move_processes(TOP, LEAF);
        must(write_text(control, "+memory") == 0, control);
    }
    snprintf(cgroup_base, sizeof(cgroup_base), TOP "/hamn-init-test-%d",
             (int)getpid());
    must(mkdir(cgroup_base, 0755) == 0, cgroup_base);
    snprintf(path, sizeof(path), "%.260s/cgroup.subtree_control", cgroup_base);
    must(write_text(path, "+memory") == 0, path);
}

static int remove_entry(const char *path, const struct stat *info, int flag,
                        struct FTW *walk)
{
    (void)info;
    (void)flag;
    (void)walk;
    return remove(path);
}

static int remove_group(const char *path, const struct stat *info, int flag,
                        struct FTW *walk)
{
    (void)info;
    (void)walk;
    if (flag == FTW_DP)
        (void)rmdir(path); /* the files in it cannot be removed */
    return 0;
}

static pid_t owner;

static void clean_up(void)
{
    if (getpid() != owner)
        return;
    if (work[0])
        nftw(work, remove_entry, 16, FTW_DEPTH | FTW_PHYS | FTW_MOUNT);
    if (cgroup_base[0])
        nftw(cgroup_base, remove_group, 16, FTW_DEPTH | FTW_PHYS);
    if (moved) {
        (void)write_text(TOP "/cgroup.subtree_control", "-memory");
        move_processes(LEAF, TOP);
        if (rmdir(LEAF) != 0)
            fprintf(stderr, "test_init_linux: %s stays: %s\n", LEAF,
                    strerror(errno));
    }
}

int main(int argc, char **argv)
{
    if (argc != 3) {
        fprintf(stderr, "usage: test_init_linux HAMN_INIT SERVICE_FIXTURE\n");
        return 2;
    }
    if (geteuid() != 0) {
        fprintf(stderr, "test_init_linux: needs root\n");
        return 2;
    }
    owner = getpid();
    atexit(clean_up);
    signal(SIGPIPE, SIG_IGN);
    init_path = argv[1];
    fixture_path = argv[2];
    snprintf(work, sizeof(work), "/tmp/hamn-init-test-XXXXXX");
    must(mkdtemp(work) != NULL && chmod(work, 0755) == 0, work);
    prepare_cgroup();
    /* The "outside" network is the test's own, not the machine's. */
    must(unshare(CLONE_NEWNET) == 0 &&
             run("ip link set lo up; for d in all default; do "
                 "echo 0 >/proc/sys/net/ipv4/conf/$d/rp_filter; done") == 0,
         "network namespace");
    test_life();
    test_ends();
    test_stop();
    test_failures();
    test_ready();
    test_filter();
    test_outgoing();
    test_rights();
    test_unreadable_users();
    test_orphans();
    test_lease();
    test_failed_renewal();
    test_data();
    test_hostile_image();
    test_targets();
    test_limits();
    test_refused();
    test_reset();
    test_one_sided();
    test_drain();
    test_output();
    if (failures) {
        fprintf(stderr, "FAIL: %d checks of hamn-init in namespaces failed\n",
                failures);
        return 1;
    }
    printf("PASS: hamn-init in namespaces\n");
    return 0;
}
