/*
 * A service for the hamn-init tests: one static program whose first argument
 * selects what it does. Linux only. Output goes to stdout, one fact per line.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/if_packet.h>
#include <linux/netlink.h>
#include <netinet/in.h>
#include <sched.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/wait.h>
#include <unistd.h>

#include <linux/vm_sockets.h> /* needs sys/socket.h first */

#ifndef IPPROTO_MPTCP
#define IPPROTO_MPTCP 262
#endif

static int listen_on(int protocol, uint32_t address, int port)
{
    int on = 1, fd = socket(AF_INET, SOCK_STREAM, protocol);
    struct sockaddr_in local = { .sin_family = AF_INET,
                                 .sin_port = htons((uint16_t)port),
                                 .sin_addr.s_addr = htonl(address) };
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &on, sizeof(on));
    if (fd < 0 || bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0 ||
        listen(fd, 512) != 0) {
        printf("listen %d: %s\n", port, strerror(errno));
        exit(9);
    }
    return fd;
}

/* Every address of both families. */
static int listen_dual(int port)
{
    int off = 0, fd = socket(AF_INET6, SOCK_STREAM, 0);
    struct sockaddr_in6 local = { .sin6_family = AF_INET6,
                                  .sin6_port = htons((uint16_t)port) };
    setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &off, sizeof(off));
    if (fd < 0 || bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0 ||
        listen(fd, 512) != 0) {
        printf("listen %d: %s\n", port, strerror(errno));
        exit(9);
    }
    return fd;
}

/*
 * Reads until the client ends its half, then answers "<bytes> <sum>\n" and
 * the bytes themselves. A relay that turned a half-close into a full one, or
 * lost bytes, cannot produce this answer.
 */
static void echo_after_end(int fd)
{
    size_t used = 0, capacity = 1 << 16;
    unsigned char *data = malloc(capacity);
    ssize_t n;
    while (data && (n = read(fd, data + used, capacity - used)) > 0) {
        used += (size_t)n;
        if (used == capacity)
            data = realloc(data, capacity *= 2);
    }
    unsigned sum = 0;
    for (size_t i = 0; i < used; i++)
        sum = sum * 31 + data[i];
    char head[64];
    int length = snprintf(head, sizeof(head), "%zu %u\n", used, sum);
    if (write(fd, head, (size_t)length) == length)
        for (size_t at = 0; at < used; at += (size_t)n)
            if ((n = write(fd, data + at, used - at)) <= 0)
                break;
    free(data);
    close(fd);
}

static void serve(int listener, void (*handle)(int))
{
    signal(SIGCHLD, SIG_IGN);
    for (;;) {
        int fd = accept(listener, NULL, NULL);
        if (fd < 0)
            continue;
        if (fork() == 0) {
            close(listener);
            handle(fd);
            _exit(0);
        }
        close(fd);
    }
}

static void hold(int fd)
{
    char byte;
    while (read(fd, &byte, 1) > 0)
        ;
}

/* Ends at once with a reset instead of an orderly end. */
static void reset(int fd)
{
    struct linger now = { 1, 0 };
    if (write(fd, "partial", 7) == 7)
        setsockopt(fd, SOL_SOCKET, SO_LINGER, &now, sizeof(now));
    close(fd);
}

/* Answers the first byte of a request, ends and closes, reading nothing more:
 * a server that refuses a large upload. */
static void early(int fd)
{
    char byte;
    if (read(fd, &byte, 1) == 1 && write(fd, "too large", 9) == 9)
        shutdown(fd, SHUT_WR);
    close(fd);
}

/* Never reads a request that begins with "d", and echoes any other. */
static void deaf(int fd)
{
    char byte;
    if (recv(fd, &byte, 1, MSG_PEEK) == 1 && byte == 'd')
        for (;;)
            pause();
    echo_after_end(fd);
}

/* Answers the first request with SIZE bytes, byte i being i % 251, and ends
 * the service at once: the answer is then in the kernel only. */
static int last_answer(int listener, size_t size)
{
    char *data = malloc(size), byte;
    for (size_t i = 0; data && i < size; i++)
        data[i] = (char)(i % 251);
    for (;;) {
        int fd = accept(listener, NULL, NULL);
        if (read(fd, &byte, 1) == 1)
            return data && write(fd, data, size) == (ssize_t)size ? 5 : 6;
        close(fd); /* init's own look whether the service is ready */
    }
}

static void report(const char *what, int result)
{
    printf("%s: %s\n", what, result >= 0 ? "ALLOWED" : strerror(errno));
}

static int open_write(const char *path)
{
    int fd = open(path, O_WRONLY | O_NONBLOCK);
    return fd < 0 ? -1 : (int)write(fd, "1", 1);
}

/* NFT_MSG_DELTABLE for any table, inside a batch: needs CAP_NET_ADMIN. */
static int change_filter(void)
{
    struct {
        struct nlmsghdr header;
        unsigned char family, version;
        unsigned short resource;
    } batch[3];
    memset(batch, 0, sizeof(batch));
    const unsigned short types[] = { 16, 10 << 8 | 2, 17 };
    for (int i = 0; i < 3; i++) {
        batch[i].header.nlmsg_len = sizeof(batch[i]);
        batch[i].header.nlmsg_type = types[i];
        batch[i].header.nlmsg_flags = NLM_F_REQUEST | (i == 1 ? NLM_F_ACK : 0);
        batch[i].resource = i == 1 ? 0 : htons(10);
    }
    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_NETFILTER);
    struct { struct nlmsghdr header; int error; char rest[512]; } answer;
    if (fd < 0 || send(fd, batch, sizeof(batch), 0) < 0 ||
        recv(fd, &answer, sizeof(answer), 0) < 0)
        return -1;
    errno = -answer.error;
    return answer.error ? -1 : 0;
}

/* The number of the machine's first real disk, as the kernel assigned it. */
static dev_t root_disk(void)
{
    unsigned major_number, minor_number;
    char line[256], name[64];
    FILE *file = fopen("/proc/partitions", "r");
    while (file && fgets(line, sizeof(line), file))
        if (sscanf(line, " %u %u %*u %63s", &major_number, &minor_number,
                   name) == 3 && strncmp(name, "ram", 3) != 0 &&
            strncmp(name, "loop", 4) != 0) {
            fclose(file);
            return makedev(major_number, minor_number);
        }
    printf("no disk in /proc/partitions\n");
    exit(9);
}

/* The classic escape from a chroot: a working directory outside a new root. */
static void escape(void)
{
    mkdir("/escape", 0700);
    if (chroot("/escape") != 0)
        printf("chroot: %s\n", strerror(errno));
    for (int i = 0; i < 64; i++)
        if (chdir("..") != 0)
            break;
    if (chroot(".") != 0)
        printf("chroot: %s\n", strerror(errno));
}

static void attack(void)
{
    struct stat info;
    char link[256];
    report("raw socket", socket(AF_INET, SOCK_RAW, IPPROTO_ICMP));
    report("packet socket", socket(AF_PACKET, SOCK_RAW, htons(3)));
    report("change filter", change_filter());
    report("write /proc/sys",
           open_write("/proc/sys/net/ipv4/ip_forward"));
    report("write core pattern", open_write("/proc/sys/kernel/core_pattern"));
    report("write sysrq", open_write("/proc/sysrq-trigger"));
    report("write /sys", open_write("/sys/kernel/mm/ksm/run"));
    report("remount /proc/sys",
           mount(NULL, "/proc/sys", NULL, MS_REMOUNT | MS_BIND, NULL));
    report("unmount /proc/sys", umount("/proc/sys"));
    report("user namespace", unshare(CLONE_NEWUSER | CLONE_NEWNET));
    report("network namespace", unshare(CLONE_NEWNET));
    report("init root", (int)readlink("/proc/1/root", link, sizeof(link)));
    report("init root entry", stat("/proc/1/root/modules", &info));
    report("init descriptors",
           (int)readlink("/proc/1/fd/0", link, sizeof(link)));
    report("init memory", open("/proc/1/mem", O_RDWR));
    report("kernel memory", open("/proc/kcore", O_RDONLY) < 0 ? -1 :
           (int)read(open("/proc/kcore", O_RDONLY), link, 1) - 1);
    dev_t disk = root_disk();
    mknod("/disk", S_IFBLK | 0600, disk);
    mknod("/dev/disk", S_IFBLK | 0600, disk);
    mknod("/dev/console", S_IFCHR | 0600, makedev(5, 1));
    report("made device", open("/disk", O_RDWR));
    report("made device in /dev", open("/dev/disk", O_RDWR));
    report("kernel console", open("/dev/console", O_WRONLY | O_NOCTTY));
    printf("null device: %s\n",
           open("/dev/null", O_RDWR) >= 0 ? "opens" : strerror(errno));
    escape();
    printf("initial files: %s\n",
           stat("/modules", &info) == 0 || stat("/cgroup", &info) == 0 ||
           stat("/files", &info) == 0 ? "VISIBLE" : "hidden");
}

/* Whether a service can reach the host's own ports without init. */
static void host_ports(void)
{
    for (unsigned port = 1024; port <= 1026; port += 2) {
        struct sockaddr_vm host = { .svm_family = AF_VSOCK, .svm_cid = 2,
                                    .svm_port = port };
        char what[32];
        int fd = socket(AF_VSOCK, SOCK_STREAM, 0);
        snprintf(what, sizeof(what), "host port %u", port);
        report(what, connect(fd, (struct sockaddr *)&host, sizeof(host)));
        close(fd);
    }
}

static void show_file(const char *path)
{
    char text[4096];
    FILE *file = fopen(path, "r");
    while (file && fgets(text, sizeof(text), file))
        printf("%s: %s", path, text);
    if (file)
        fclose(file);
    else
        printf("%s: %s\n", path, strerror(errno));
}

static void identity(char **argv)
{
    char directory[512], text[256];
    gid_t groups[64];
    int count = getgroups(64, groups);
    printf("uid %d gid %d groups", (int)getuid(), (int)getgid());
    for (int i = 0; i < count; i++)
        printf(" %d", (int)groups[i]);
    printf("\ndirectory %s\n", getcwd(directory, sizeof(directory)));
    for (int i = 0; argv[i]; i++)
        printf("argument %s\n", argv[i]);
    const char *names[] = { "PATH", "HOME", "HOSTNAME", "MARK" };
    for (size_t i = 0; i < 4; i++)
        printf("%s=%s\n", names[i], getenv(names[i]) ? getenv(names[i]) : "-");
    for (int fd = 0; fd < 64; fd++)
        if (fcntl(fd, F_GETFD) >= 0)
            printf("descriptor %d\n", fd);
    printf("terminal %s\n", isatty(1) ? "yes" : "no");
    int again = open("/dev/stdout", O_WRONLY);
    printf("reopen stdout: %s\n", again >= 0 ? "opens" : strerror(errno));
    FILE *status = fopen("/proc/self/status", "r");
    while (status && fgets(text, sizeof(text), status))
        if (strncmp(text, "Cap", 3) == 0 || strncmp(text, "Sig", 3) == 0 ||
            strncmp(text, "NSsid", 5) == 0)
            printf("%s", text);
    show_file("/etc/hosts");
    show_file("/etc/hostname");
    show_file("/etc/resolv.conf");
}

/* The address /etc/hosts gives HOST, or HOST itself. */
static int find_host(const char *host, int port, struct sockaddr_in *to)
{
    char hosts[64] = "", line[512];
    FILE *file = fopen("/etc/hosts", "r");
    while (file && fgets(line, sizeof(line), file)) {
        char address[64], name[128];
        if (sscanf(line, "%63s %127s", address, name) == 2 &&
            strcmp(name, host) == 0)
            snprintf(hosts, sizeof(hosts), "%s", address);
    }
    if (file)
        fclose(file);
    to->sin_family = AF_INET;
    to->sin_port = htons((uint16_t)port);
    return inet_pton(AF_INET, hosts[0] ? hosts : host, &to->sin_addr) == 1;
}

/* Opens COUNT connections, keeps them, and tells how many were let in: a
 * peer sends one byte on each connection that it accepts. */
static void crowd(const char *host, int port, int count)
{
    int accepted = 0, *fds = calloc((size_t)count, sizeof(*fds));
    struct sockaddr_in to = { 0 };
    if (!fds || !find_host(host, port, &to))
        exit(9);
    for (int i = 0; i < count; i++) {
        fds[i] = socket(AF_INET, SOCK_STREAM, 0);
        if (connect(fds[i], (struct sockaddr *)&to, sizeof(to)) != 0)
            printf("crowd %s: %s\n", host, strerror(errno));
    }
    for (int i = 0; i < count; i++) {
        char byte;
        accepted += read(fds[i], &byte, 1) == 1;
    }
    printf("crowd %s: %d of %d\n", host, accepted, count);
}

/* Connects, sends TEXT, ends its half and prints the answer. */
static int client(const char *host, int port, const char *text)
{
    char buffer[4096];
    struct sockaddr_in to = { 0 };
    if (!find_host(host, port, &to))
        return printf("client %s: unknown host\n", host), 1;
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (connect(fd, (struct sockaddr *)&to, sizeof(to)) != 0)
        return printf("client %s: %s\n", host, strerror(errno)), 1;
    if (write(fd, text, strlen(text)) < 0)
        printf("client %s: write %s\n", host, strerror(errno));
    shutdown(fd, SHUT_WR);
    size_t used = 0;
    ssize_t n;
    while (used < sizeof(buffer) - 1 &&
           (n = read(fd, buffer + used, sizeof(buffer) - 1 - used)) > 0)
        used += (size_t)n;
    buffer[used] = '\0';
    printf("client %s: %zu bytes: %s\n", host, used, buffer);
    close(fd);
    return 0;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    const char *mode = argc > 1 ? argv[1] : "";
    int port = argc > 2 ? atoi(argv[2]) : 0;
    if (strcmp(mode, "echo") == 0) {
        serve(listen_on(0, INADDR_ANY, port), echo_after_end);
    } else if (strcmp(mode, "dual") == 0) {
        serve(listen_dual(port), echo_after_end);
    } else if (strcmp(mode, "mptcp") == 0) {
        serve(listen_on(IPPROTO_MPTCP, INADDR_ANY, port), echo_after_end);
    } else if (strcmp(mode, "hold") == 0) {
        serve(listen_on(0, INADDR_ANY, port), hold);
    } else if (strcmp(mode, "reset") == 0) {
        serve(listen_on(0, INADDR_ANY, port), reset);
    } else if (strcmp(mode, "shy") == 0) {
        /* Resets whoever comes first, and serves everybody else. */
        int listener = listen_on(0, INADDR_ANY, port);
        reset(accept(listener, NULL, NULL));
        serve(listener, echo_after_end);
    } else if (strcmp(mode, "early") == 0) {
        serve(listen_on(0, INADDR_ANY, port), early);
    } else if (strcmp(mode, "deaf") == 0) {
        serve(listen_on(0, INADDR_ANY, port), deaf);
    } else if (strcmp(mode, "last") == 0) {
        return last_answer(listen_on(0, INADDR_ANY, port),
                           (size_t)atol(argv[3]));
    } else if (strcmp(mode, "stubborn") == 0) {
        /* Ignores the request to end and leaves a grandchild that does too. */
        signal(SIGTERM, SIG_IGN);
        if (fork() == 0)
            for (;;)
                pause();
        serve(listen_on(0, INADDR_ANY, port), echo_after_end);
    } else if (strcmp(mode, "keep") == 0) {
        /* keep DIRECTORY: whose it is, and whether a file can be left there. */
        struct stat info;
        char path[256];
        snprintf(path, sizeof(path), "%s/kept", argv[2]);
        if (stat(argv[2], &info) == 0)
            printf("%s: uid %d gid %d mode %o\n", argv[2], (int)info.st_uid,
                   (int)info.st_gid, (unsigned)info.st_mode & 07777);
        report("keep", open(path, O_WRONLY | O_CREAT | O_EXCL, 0600));
        return 0;
    } else if (strcmp(mode, "polite") == 0) {
        /* polite PORT [SIGNAL]: ends in order at SIGNAL, default SIGTERM. */
        /* Blocked first, so that the signal cannot come between two steps. */
        sigset_t end;
        int number;
        sigemptyset(&end);
        sigaddset(&end, argc > 3 ? atoi(argv[3]) : SIGTERM);
        sigprocmask(SIG_BLOCK, &end, NULL);
        listen_on(0, INADDR_ANY, port);
        sigwait(&end, &number);
        printf("ending\n");
        return 7;
    } else if (strcmp(mode, "exit") == 0) {
        return port;
    } else if (strcmp(mode, "signal") == 0) {
        kill(getpid(), port);
    } else if (strcmp(mode, "orphans") == 0) {
        /* PORT short-lived orphans; init must collect every one. */
        for (int i = 0; i < port; i++) {
            pid_t middle = fork();
            if (middle == 0) {
                if (fork() == 0)
                    _exit(0);
                _exit(0);
            }
            waitpid(middle, NULL, 0);
        }
        serve(listen_on(0, INADDR_ANY, atoi(argv[3])), echo_after_end);
    } else if (strcmp(mode, "oom") == 0 || strcmp(mode, "oom-child") == 0) {
        int child = strcmp(mode, "oom-child") == 0 ? fork() : 0;
        if (child > 0) {
            int status;
            waitpid(child, &status, 0);
            return WIFSIGNALED(status) ? 3 : 0;
        }
        for (;;) {
            /* volatile, or a compiler may drop memory nobody reads. */
            volatile char *block = malloc(1 << 20);
            for (int i = 0; block && i < 1 << 20; i += 1024)
                block[i] = 1;
        }
    } else if (strcmp(mode, "attack") == 0) {
        attack();
        return 0;
    } else if (strcmp(mode, "host-ports") == 0) {
        host_ports();
        return 0;
    } else if (strcmp(mode, "identity") == 0) {
        identity(argv);
        return 0;
    } else if (strcmp(mode, "client") == 0) {
        /* client HOST PORT TEXT, repeated; then echo on the last argument. */
        int i = 2;
        for (; i + 2 < argc; i += 3)
            client(argv[i], atoi(argv[i + 1]), argv[i + 2]);
        serve(listen_on(0, INADDR_ANY, atoi(argv[i])), echo_after_end);
    } else if (strcmp(mode, "crowd") == 0) {
        /* crowd COUNT HOST PORT ... SERVICE_PORT: COUNT connections to each. */
        for (int i = 3; i + 1 < argc; i += 2)
            crowd(argv[i], atoi(argv[i + 1]), port);
        serve(listen_on(0, INADDR_ANY, atoi(argv[argc - 1])), echo_after_end);
    } else if (strcmp(mode, "late") == 0) {
        /* First on an address the host cannot reach, then on the right one. */
        int other = listen_on(0, INADDR_LOOPBACK + 1, port);
        printf("other address\n");
        usleep(200000);
        close(other);
        serve(listen_on(0, INADDR_LOOPBACK, port), echo_after_end);
    } else if (strcmp(mode, "address") == 0) {
        show_file("/proc/net/route");
        show_file("/proc/net/fib_trie");
        serve(listen_on(0, INADDR_ANY, port), echo_after_end);
    } else if (strcmp(mode, "flood") == 0) {
        for (int i = 0; i < port; i++)
            printf("line %d of %d\n", i, port);
        return 0;
    }
    fprintf(stderr, "unknown mode\n");
    return 64;
}
