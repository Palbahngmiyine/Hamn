/*
 * The roles of the connection helper that answer one question: machine, routes,
 * receive and send. Each runs as a process of its own over pipes, as in a
 * container. Portable: the addresses of the "container" are given here, and an
 * address that never answers is a pipe that nobody empties.
 * tests/test_helper_docker.c has the real bridges.
 */
#include <arpa/inet.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int given_addresses(struct ifaddrs **all);
static void forget_addresses(struct ifaddrs *all);
static int watched_connect(struct in_addr address, uint16_t port);
#define getifaddrs given_addresses
#define freeifaddrs forget_addresses
#define local_connect_to watched_connect
#include "helper/isolation.c"
#undef local_connect_to
int local_connect_to(struct in_addr address, uint16_t port);

#include "helper/machine.h"
#include "helper/routes.h"

#define WAIT_MS 10000 /* a bound, never an expected duration */

static int failures;
static const char *scenario = "";

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d (%s): %s\n", __FILE__, __LINE__,     \
                    scenario, #condition);                                   \
            failures++;                                                      \
        }                                                                    \
    } while (0)

/* ---- the container ---- */

static struct sockaddr_in loopback, dead, own;
static struct sockaddr_in6 six;
/* As in a container: loopback, a network that is down, one without IPv4, and
 * its own, which is really 127.0.0.1, the only address every machine has. */
static struct ifaddrs interfaces[] = {
    { .ifa_next = &interfaces[1], .ifa_flags = IFF_UP | IFF_LOOPBACK,
      .ifa_addr = (struct sockaddr *)&loopback },
    { .ifa_next = &interfaces[2], .ifa_flags = 0,
      .ifa_addr = (struct sockaddr *)&dead },
    { .ifa_next = &interfaces[3], .ifa_flags = IFF_UP, .ifa_addr = NULL },
    { .ifa_next = &interfaces[4], .ifa_flags = IFF_UP,
      .ifa_addr = (struct sockaddr *)&six },
    { .ifa_next = NULL, .ifa_flags = IFF_UP,
      .ifa_addr = (struct sockaddr *)&own },
};
static int without_network;   /* only the interfaces before the last one */
static uint16_t silent_port;  /* connections there get no answer; 1: to all */
static int answer_after_ms;   /* 0, or then the kernel gives one up */
static int held_up_ms;        /* the process stands still before it connects */

static int given_addresses(struct ifaddrs **all)
{
    interfaces[3].ifa_next = without_network ? NULL : &interfaces[4];
    *all = interfaces;
    return 0;
}

static void forget_addresses(struct ifaddrs *all)
{
    (void)all;
}

static int watched_connect(struct in_addr address, uint16_t port)
{
    if (silent_port != 1 && silent_port != port)
        return local_connect_to(address, port);
    int ends[2];
    char bytes[4096] = { 0 };
    poll(NULL, 0, held_up_ms);
    if (pipe(ends) != 0 || fcntl(ends[1], F_SETFL, O_NONBLOCK) != 0)
        exit(9);
    while (write(ends[1], bytes, sizeof(bytes)) > 0 ||
           write(ends[1], bytes, 1) > 0)
        ;
    if (answer_after_ms && fork() == 0) {
        for (int fd = STDIN_FILENO; fd <= STDERR_FILENO; fd++)
            close(fd);
        close(ends[1]);
        poll(NULL, 0, answer_after_ms);
        _exit(0); /* and with it the only reader: an error at ENDS[1] */
    }
    if (answer_after_ms)
        close(ends[0]);
    return ends[1]; /* never writable */
}

/* ---- a role as a process ---- */

enum role { RECEIVE, SEND, MACHINE, ROUTES };

struct process {
    pid_t pid;
    int input, output, errors;
    char text[ROUTES_TEXT_CAP + 1]; /* all of standard output so far */
    size_t length;
};

static struct process start(enum role role, uint16_t port, int wait_ms)
{
    struct process p = { 0 };
    int in[2], out[2], err[2];
    if (pipe(in) || pipe(out) || pipe(err) || (p.pid = fork()) < 0) {
        perror("start");
        exit(2);
    }
    if (p.pid == 0) {
        alarm(60);
        dup2(in[0], STDIN_FILENO);
        dup2(out[1], STDOUT_FILENO);
        dup2(err[1], STDERR_FILENO);
        close(in[0]), close(in[1]), close(out[0]);
        close(out[1]), close(err[0]), close(err[1]);
        if (role == MACHINE)
            machine_run();
        if (role == ROUTES)
            routes_run();
        if (role == RECEIVE)
            isolation_receive(port);
        isolation_send(own.sin_addr, port, wait_ms);
    }
    close(in[0]), close(out[1]), close(err[1]);
    p.input = in[1], p.output = out[0], p.errors = err[0];
    return p;
}

/* Reads until the text has LINES lines, or its end. */
static void hear(struct process *p, int lines)
{
    int64_t until = now_ms() + WAIT_MS;
    for (;;) {
        int seen = 0;
        for (size_t i = 0; i < p->length; i++)
            seen += p->text[i] == '\n';
        struct pollfd ready = { p->output, POLLIN, 0 };
        int64_t left = until - now_ms();
        if (seen >= lines || left <= 0 || poll(&ready, 1, (int)left) <= 0)
            return;
        ssize_t n = read(p->output, p->text + p->length,
                         sizeof(p->text) - 1 - p->length);
        if (n <= 0)
            return;
        p->length += (size_t)n;
        p->text[p->length] = '\0';
    }
}

/* Waits for the end. Returns the exit status, or -1; ERRORS has its line. */
static int ended(struct process *p, char errors[256])
{
    int status = -1;
    int64_t until = now_ms() + WAIT_MS;
    while (waitpid(p->pid, &status, WNOHANG) == 0) {
        if (now_ms() > until) {
            kill(p->pid, SIGKILL);
            waitpid(p->pid, &status, 0);
        }
        nanosleep(&(struct timespec){ .tv_nsec = 1000000 }, NULL);
    }
    ssize_t n = read(p->errors, errors, 255);
    errors[n > 0 ? n : 0] = '\0';
    hear(p, 1000);
    if (p->input >= 0)
        close(p->input);
    close(p->output), close(p->errors);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static void end_input(struct process *p)
{
    close(p->input);
    p->input = -1;
}

/* "ready 127.0.0.1:PORT" with any port, and then exactly REST. */
static int says_ready_and(const struct process *p, const char *rest)
{
    unsigned port = 0;
    int length = 0;
    return sscanf(p->text, "ready 127.0.0.1:%u%n", &port, &length) == 1 &&
           port > 0 && p->text[length] == '\n' &&
           strcmp(p->text + length + 1, rest) == 0;
}

static uint16_t free_port(void)
{
    struct sockaddr_in address = loopback;
    socklen_t size = sizeof(address);
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (bind(fd, (struct sockaddr *)&address, size) != 0 ||
        getsockname(fd, (struct sockaddr *)&address, &size) != 0)
        exit(2);
    close(fd);
    return ntohs(address.sin_port);
}

/* ---- isolation ---- */

static void test_receiver_and_sender(void)
{
    char errors[256], expected[64];
    uint16_t port = free_port();
    scenario = "a receiver tells its address and takes every connection";
    struct process receiver = start(RECEIVE, port, 0);
    hear(&receiver, 1);
    snprintf(expected, sizeof(expected), "ready 127.0.0.1:%u\n", port);
    CHECK(strcmp(receiver.text, expected) == 0);
    for (int i = 0; i < 3; i++) {
        struct process sender = start(SEND, port, 5000);
        CHECK(ended(&sender, errors) == 0);
        CHECK(says_ready_and(&sender, "result connected\n"));
        CHECK(errors[0] == '\0');
    }
    CHECK(waitpid(receiver.pid, NULL, WNOHANG) == 0);
    CHECK(strcmp(receiver.text, expected) == 0);

    scenario = "a port that is taken";
    struct process second = start(RECEIVE, port, 0);
    CHECK(ended(&second, errors) == 1);
    CHECK(second.length == 0 && strstr(errors, "listen on the own address"));

    scenario = "the end of a receiver";
    end_input(&receiver);
    CHECK(ended(&receiver, errors) == 0 && errors[0] == '\0');

    scenario = "a refused connection is no timeout";
    struct process sender = start(SEND, port, 5000);
    CHECK(ended(&sender, errors) == 0);
    CHECK(says_ready_and(&sender, "result failed\n"));
    CHECK(strncmp(errors, "hamn-helper: connect: ", 22) == 0);
}

static void test_no_answer(void)
{
    char errors[256];
    uint16_t port = free_port();
    scenario = "no answer";
    silent_port = port;
    int64_t begun = now_ms();
    struct process sender = start(SEND, port, ISOLATION_WAIT_MIN_MS);
    CHECK(ended(&sender, errors) == 0);
    CHECK(now_ms() - begun >= ISOLATION_WAIT_MIN_MS);
    CHECK(says_ready_and(&sender, "result timeout\n") && errors[0] == '\0');

    scenario = "the host leaves while the sender waits";
    sender = start(SEND, port, 60000);
    hear(&sender, 1);
    end_input(&sender);
    CHECK(ended(&sender, errors) == 0);
    CHECK(says_ready_and(&sender, "")); /* and no result */

    scenario = "the host says something";
    sender = start(SEND, port, 60000);
    hear(&sender, 1);
    CHECK(write(sender.input, "x", 1) == 1);
    CHECK(ended(&sender, errors) == 3 && says_ready_and(&sender, ""));
    silent_port = 0;
}

/* An engine can pause a container at any moment. What passed before the kernel
 * sent anything is no wait for an answer: this one has a refusal to come. */
static void test_held_up(void)
{
    char errors[256];
    scenario = "held up before the connection begins";
    silent_port = free_port();
    held_up_ms = ISOLATION_WAIT_MIN_MS + 500;
    answer_after_ms = 500;
    struct process sender = start(SEND, silent_port, ISOLATION_WAIT_MIN_MS);
    CHECK(ended(&sender, errors) == 0);
    CHECK(says_ready_and(&sender, "result failed\n"));
    silent_port = 0;
    held_up_ms = answer_after_ms = 0;
}

/* A next hop or a receiver that nobody finds: the kernel says so after 3 s,
 * and that is no barrier. The shortest wait that the host can ask for is
 * longer. */
static void test_unreachable(void)
{
    char errors[256];
    scenario = "the kernel gives up after 3 s";
    silent_port = free_port();
    answer_after_ms = 3000;
    struct process sender = start(SEND, silent_port, ISOLATION_WAIT_MIN_MS);
    CHECK(ended(&sender, errors) == 0);
    CHECK(says_ready_and(&sender, "result failed\n"));
    CHECK(strncmp(errors, "hamn-helper: connect: ", 22) == 0);
    silent_port = 0;
    answer_after_ms = 0;
}

/* Never "blocked": whoever cannot reach itself says nothing at all. */
static void test_no_network(void)
{
    char errors[256];
    for (enum role role = RECEIVE; role <= SEND; role++) {
        scenario = "no address of its own";
        without_network = 1;
        struct process p = start(role, free_port(), ISOLATION_WAIT_MIN_MS);
        CHECK(ended(&p, errors) == 1);
        CHECK(p.length == 0 && strstr(errors, "no network has an IPv4 address"));
        without_network = 0;

        scenario = "an own address that does not answer";
        silent_port = 1;
        p = start(role, free_port(), ISOLATION_WAIT_MIN_MS);
        CHECK(ended(&p, errors) == 1);
        CHECK(p.length == 0 && strstr(errors, "connect to the own address"));
        silent_port = 0;
    }
}

/* ---- machine ---- */

#define ID "01234567-89ab-cdef-0123-456789abcdef"
#define MEMORY "MemTotal:       16384000 kB\nMemFree:          100 kB\n"      \
               "MemAvailable:    7654321 kB\nBuffers:            1 kB\n"

static int text_of(char out[MACHINE_TEXT_CAP], const char *id,
                   const char *memory)
{
    FILE *files[2] = { tmpfile(), tmpfile() };
    if (!files[0] || !files[1])
        exit(2);
    fputs(id, files[0]), fputs(memory, files[1]);
    rewind(files[0]), rewind(files[1]);
    int length = machine_text(out, files[0], files[1]);
    fclose(files[0]), fclose(files[1]);
    return length;
}

static void test_machine(void)
{
    char out[MACHINE_TEXT_CAP];
    static const char whole[] =
        "boot_id " ID "\nmem_available_kib 7654321\n";
    scenario = "the values of a machine";
    CHECK(text_of(out, ID "\n", MEMORY) == (int)strlen(whole));
    CHECK(strcmp(out, whole) == 0);
    CHECK(text_of(out, ID "\n", "MemAvailable:          0 kB\n") > 0);
    CHECK(strstr(out, "\nmem_available_kib 0\n"));
    CHECK(text_of(out, ID "\n", "MemAvailable: 999999999999999 kB\n") > 0);

    static const char *const ids[] = {
        "", "\n", ID, ID "x\n", ID "\r\n", "0" ID "\n",
        "01234567-89ab-cdef-0123-456789abcde\n",
        "01234567-89AB-cdef-0123-456789abcdef\n",
        "01234567089ab-cdef-0123-456789abcdef\n",
        "0123456--89ab-cdef-0123-456789abcdef\n",
        "01234567-89ab-cdef-0123-456789abcdeg\n",
    };
    for (size_t i = 0; i < sizeof(ids) / sizeof(ids[0]); i++) {
        scenario = ids[i];
        CHECK(text_of(out, ids[i], MEMORY) == -1);
    }
    static const char *const memories[] = {
        "", "MemTotal: 1 kB\n", "MemAvailable:\n", "MemAvailable: kB\n",
        "MemAvailable: 12\n", "MemAvailable: 12 kB", "MemAvailable: 12 MB\n",
        "MemAvailable: -12 kB\n", "MemAvailable: 1 2 kB\n",
        "MemAvailable: 1000000000000000 kB\n", "XMemAvailable: 12 kB\n",
        "MemAvailable 12 kB\n",
    };
    for (size_t i = 0; i < sizeof(memories) / sizeof(memories[0]); i++) {
        scenario = memories[i];
        CHECK(text_of(out, ID "\n", memories[i]) == -1);
    }

    scenario = "the machine of this test";
    char errors[256];
    struct process p = start(MACHINE, 0, 0);
    int status = ended(&p, errors);
#ifdef __linux__
    char id[64] = "";
    FILE *file = fopen("/proc/sys/kernel/random/boot_id", "r");
    CHECK(file && fgets(id, sizeof(id), file));
    if (file)
        fclose(file);
    CHECK(status == 0 && errors[0] == '\0');
    CHECK(strncmp(p.text, "boot_id ", 8) == 0 &&
          strncmp(p.text + 8, id, strlen(id)) == 0);
#else
    CHECK(status == 1 && p.length == 0 && strstr(errors, "/proc/"));
#endif
}

/* ---- routes ---- */

static char routes[ROUTES_TEXT_CAP];

static int routes_of(const char *table)
{
    FILE *file = tmpfile();
    if (!file)
        exit(2);
    fputs(table, file);
    rewind(file);
    int length = routes_text(routes, file);
    fclose(file);
    return length;
}

/* COUNT addresses of the longest form with one prefix each. */
static int many_routes(int count)
{
    FILE *file = tmpfile();
    if (!file)
        exit(2);
    fputs("Main:\n", file);
    for (int i = 0; i < count; i++)
        fprintf(file, "   |-- 255.%d.%d.%d\n      /32 link UNICAST\n",
                200 + i / 256, 200 + i / 16 % 16, 200 + i % 16);
    rewind(file);
    int length = routes_text(routes, file);
    fclose(file);
    return length;
}

static void test_routes(void)
{
    /* Linux 6.8, shortened: a VPN's table, two prefixes that begin at one
     * address, a route that refuses, and one for a type of service. */
    scenario = "the tables of a computer";
    CHECK(routes_of("Id 100:\n"
                    "  |-- 203.0.113.0\n"
                    "     /24 universe UNICAST\n"
                    "Main:\n"
                    "  +-- 0.0.0.0/0 3 0 4\n"
                    "     |-- 0.0.0.0\n"
                    "        /0 universe UNICAST\n"
                    "     +-- 10.0.0.0/8 2 0 2\n"
                    "        |-- 10.0.0.0\n"
                    "           /24 link UNICAST\n"
                    "           /8 universe UNREACHABLE\n"
                    "        |-- 10.9.0.0\n"
                    "           /16 universe UNICAST tos=16\n"
                    "Local:\n"
                    "  |-- 192.168.64.9\n"
                    "     /32 host LOCAL\n") == (int)strlen(routes));
    CHECK(strcmp(routes, "route 203.0.113.0/24\nroute 0.0.0.0/0\n"
                         "route 10.0.0.0/24\nroute 10.0.0.0/8\n"
                         "route 10.9.0.0/16\nroute 192.168.64.9/32\nend\n") == 0);

    static const char *const others[] = {
        "", "\n", "Main:\n", "Main:\n  +-- 10.0.0.0/8 2 0 2\n",
        "Main:\n  |-- 10.0.0.0\n", "text\n",
        /* a prefix without its address */
        "Main:\n     /24 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\nLocal:\n     /24 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n  +-- 10.0.0.0/8 2 0 2\n     /24 link UNICAST\n",
        /* no address, no prefix */
        "Main:\n  |-- 10.0.0\n     /24 link UNICAST\n",
        "Main:\n  |-- 10.0.0.256\n     /24 link UNICAST\n",
        "Main:\n  |-- fe80::1\n     /24 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n     /33 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n     /024 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n     / link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n     /-1 link UNICAST\n",
        "Main:\n  |-- 10.0.0.0\n     /24\n",
        /* one route and then something else, or a file that is cut */
        "Main:\n  |-- 10.0.0.0\n     /24 link UNICAST\nmore\n",
        "Main:\n  |-- 10.0.0.0\n     /24 link UNICAST",
    };
    for (size_t i = 0; i < sizeof(others) / sizeof(others[0]); i++) {
        scenario = others[i];
        CHECK(routes_of(others[i]) == -1);
    }
    scenario = "a line that is too long";
    char line[600];
    snprintf(line, sizeof(line), "Main:\n  |-- 10.0.0.0\n     /24 link %500s\n",
             "UNICAST");
    CHECK(routes_of(line) == -1);

    scenario = "the most routes, and one more";
    int length = many_routes(ROUTES_MAX);
    CHECK(length == (int)sizeof(routes) - 1 && length == (int)strlen(routes));
    CHECK(strcmp(routes + length - 5, "\nend\n") == 0);
    CHECK(many_routes(ROUTES_MAX + 1) == -1);

    scenario = "the routes of this test";
    char errors[256];
    static struct process p;
    p = start(ROUTES, 0, 0);
    hear(&p, ROUTES_MAX + 2);
    int status = ended(&p, errors);
#ifdef __linux__
    CHECK(status == 0 && errors[0] == '\0');
    CHECK(strstr(p.text, "route 127.0.0.0/8\n") &&
          strstr(p.text, "route 127.0.0.1/32\n"));
    CHECK(p.length > 5 && strcmp(p.text + p.length - 5, "\nend\n") == 0);
#else
    CHECK(status == 1 && p.length == 0 && strstr(errors, "/proc/net/fib_trie"));
#endif
}

int main(void)
{
    signal(SIGPIPE, SIG_IGN);
    loopback = (struct sockaddr_in){ .sin_family = AF_INET,
                                     .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    own = loopback;
    dead = loopback;
    dead.sin_addr.s_addr = htonl(0xc0000201); /* 192.0.2.1, documentation */
    six.sin6_family = AF_INET6;

    test_receiver_and_sender();
    test_no_answer();
    test_unreachable();
    test_held_up();
    test_no_network();
    test_machine();
    test_routes();
    if (failures) {
        fprintf(stderr, "FAIL: %d checks of the answering roles failed\n",
                failures);
        return 1;
    }
    printf("PASS: the helper's roles that answer once\n");
    return 0;
}
