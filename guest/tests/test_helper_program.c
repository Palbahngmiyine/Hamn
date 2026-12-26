/*
 * Runs the connection helper as a process, with pipes where Docker's streams
 * are, real sockets on 127.0.0.1, and plays the host, the service and the app.
 * Checks what PROTOCOL.md and design 17.3 promise from the outside.
 *
 *   test_helper_program HELPER [SEED]
 *
 * Portable; the list of open ports is checked on Linux only. Listens on
 * ports of 127.0.0.1 that the kernel chooses. Its processes die with it.
 */
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#ifdef __APPLE__
#include <libproc.h>
#endif

#include "tests/helper_peer.h"

#define WAIT_MS 30000 /* a bound, never an expected duration */
#define AT_ONCE_MS 2000 /* far below the ten seconds that Docker waits */

static int failures;
static const char *scenario = "", *helper_path;
static uint16_t service_port;
static pid_t service;
static uint64_t next_seed = 1, random_state;
/* Descriptors for the next helper: at first, and at most. 0: as they are. */
static rlim_t soft_limit, hard_limit;

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d (%s): %s\n", __FILE__, __LINE__,     \
                    scenario, #condition);                                   \
            failures++;                                                      \
        }                                                                    \
    } while (0)

static void must(int condition, const char *what)
{
    if (condition)
        return;
    fprintf(stderr, "test_helper_program: %s: %s\n", what, strerror(errno));
    exit(2);
}

struct helper {
    pid_t pid;
    struct peer peer;
};

static int errors_full; /* the next helper's standard error has no room */

/* Until not even one byte more goes in. */
static void fill(int fd)
{
    char bytes[4096] = { 0 };
    int flags = fcntl(fd, F_GETFL);
    must(fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0, "fcntl");
    for (size_t size = sizeof(bytes); size > 0; size /= 2)
        while (write(fd, bytes, size) > 0)
            ;
    must(fcntl(fd, F_SETFL, flags) == 0, "fcntl");
}

static void start(struct helper *helper, const char *const *arguments)
{
    int in[2], out[2], err[2];
    char *argv[40] = { (char *)(uintptr_t)helper_path };
    for (int i = 0; arguments[i]; i++)
        argv[i + 1] = (char *)(uintptr_t)arguments[i];
    must(pipe(in) == 0 && pipe(out) == 0 && pipe(err) == 0, "pipe");
    if (errors_full)
        fill(err[1]);
    helper->pid = fork();
    must(helper->pid >= 0, "fork");
    if (helper->pid == 0) {
        dup2(in[0], 0);
        dup2(out[1], 1);
        dup2(err[1], 2);
        for (int fd = 3; fd < 256; fd++)
            close(fd);
        signal(SIGPIPE, SIG_DFL);
        struct rlimit few = { soft_limit, hard_limit };
        if (soft_limit && setrlimit(RLIMIT_NOFILE, &few) != 0)
            _exit(127);
        execv(helper_path, argv);
        _exit(127);
    }
    close(in[0]);
    close(out[1]);
    close(err[1]);
    peer_init(&helper->peer, strcmp(arguments[0], "outer") == 0, in[1], out[0],
              err[0]);
}

static void start_inner(struct helper *helper, uint16_t port)
{
    char text[8];
    snprintf(text, sizeof(text), "%u", port);
    start(helper, (const char *const[]){ "inner", text, NULL });
}

/* The exit status, or -1 when it does not end in LIMIT ms and is killed. */
static int status_within(struct helper *helper, int limit)
{
    int status = 0;
    int64_t end = now_ms() + limit;
    while (waitpid(helper->pid, &status, WNOHANG) == 0) {
        if (now_ms() >= end) {
            kill(helper->pid, SIGKILL);
            waitpid(helper->pid, &status, 0);
            return -1;
        }
        sleep_ms(2);
    }
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1000 + WTERMSIG(status);
}

static void close_streams(struct helper *helper)
{
    close(helper->peer.to);
    close(helper->peer.from);
    if (helper->peer.errors >= 0)
        close(helper->peer.errors);
    peer_free(&helper->peer);
}

/* Ends the helper as the host does and checks that nothing was wrong. */
static void finish(struct helper *helper)
{
    CHECK(helper->peer.broken == 0);
    close(helper->peer.to);
    CHECK(status_within(helper, AT_ONCE_MS) == 0);
    CHECK(helper->peer.error_length == 0);
    helper->peer.to = open("/dev/null", O_RDONLY);
    close_streams(helper);
}

/* The processor time that a running helper has used, in milliseconds. */
static int64_t processor_ms(const struct helper *helper)
{
#ifdef __APPLE__
    struct rusage_info_v0 info;
    must(proc_pid_rusage(helper->pid, RUSAGE_INFO_V0, (rusage_info_t *)&info)
             == 0, "proc_pid_rusage");
    struct timespec unit; /* the times are in ticks of the machine's clock */
    clock_getres(CLOCK_UPTIME_RAW, &unit);
    return (int64_t)((info.ri_user_time + info.ri_system_time) *
                     (uint64_t)unit.tv_nsec / 1000000);
#else
    char path[64], line[1024];
    unsigned long user = 0, system = 0;
    snprintf(path, sizeof(path), "/proc/%d/stat", helper->pid);
    FILE *file = fopen(path, "r");
    must(file && fgets(line, sizeof(line), file), path);
    fclose(file);
    sscanf(strrchr(line, ')'), ") %*c %*d %*d %*d %*d %*d %*u %*u %*u %*u %*u "
           "%lu %lu", &user, &system);
    return (int64_t)(user + system) * 1000 / sysconf(_SC_CLK_TCK);
#endif
}

/* Nothing can happen now: the helper has to sleep, and not to ask in vain. */
static void check_sleeps(struct helper *helper)
{
    int64_t end = now_ms() + 300; /* what is still under way */
    while (now_ms() < end)
        peer_step(&helper->peer, 20);
    int64_t before = processor_ms(helper);
    end = now_ms() + 700;
    while (now_ms() < end)
        peer_step(&helper->peer, 50);
    int64_t used = processor_ms(helper) - before;
    if (used > 70) {
        fprintf(stderr, "FAIL: (%s): %lld ms of processor time while nothing "
                        "happens\n", scenario, (long long)used);
        failures++;
    }
}

static struct request request(enum habit habit, uint64_t up, uint64_t down)
{
    return (struct request){ .habit = habit, .seed = next_seed++, .up = up,
                             .down = down };
}

static int all_answered(const struct peer *peer)
{
    for (uint32_t i = 1; i <= peer->last; i++)
        if (peer->flows[i].state == FLOW_ASKED)
            return 0;
    return 1;
}

static uint32_t ask(struct helper *helper, const struct request *r)
{
#ifndef __linux__ /* macOS resets what does not fit into its queue of 128 */
    if (helper->peer.last % 100 == 99)
        CHECK(peer_run(&helper->peer, all_answered, WAIT_MS));
#endif
    return peer_open(&helper->peer, r);
}

static uint32_t say_request(struct helper *helper, enum habit habit,
                            uint64_t up, uint64_t down)
{
    struct request r = request(habit, up, down);
    return ask(helper, &r);
}

static struct report heard_of(struct helper *helper, uint32_t number)
{
    struct request r = { .habit = HABIT_REPORT,
                         .seed = helper->peer.flows[number].request.seed };
    uint32_t asked = peer_open(&helper->peer, &r);
    CHECK(peer_run(&helper->peer, peer_all_closed, WAIT_MS));
    CHECK(flow_holds_all(&helper->peer.flows[asked]));
    return flow_report(&helper->peer.flows[asked]);
}

static void start_ready(struct helper *helper)
{
    start_inner(helper, service_port);
    CHECK(peer_run(&helper->peer, peer_is_ready, WAIT_MS));
}

/* ---- arguments ---- */

static void test_arguments(void)
{
    static const char *const wrong[][4] = {
        { NULL }, { "inner", NULL }, { "outer", NULL }, { "other", "80", NULL },
        { "inner", "0", NULL }, { "inner", "65536", NULL },
        { "inner", "080", NULL }, { "inner", "+80", NULL },
        { "inner", "80 ", NULL }, { "inner", "", NULL },
        { "inner", "100000000000000000000", NULL },
        { "inner", "80", "81", NULL },
        { "outer", "127.0.0.1:80", NULL }, { "outer", "127.0.0.1=db", NULL },
        { "outer", "127.0.0.1:80=", NULL }, { "outer", "127.0.0.1:0=db", NULL },
        { "outer", "0.0.0.0:80=db", NULL }, { "outer", "db:80=db", NULL },
        { "outer", "127.1:80=db", NULL }, { "outer", "::1:80=db", NULL },
        { "outer", "127.0.0.1:80=d b", NULL },
        { "outer", "127.0.0.1:80=db=x", NULL },
        { "outer", "127.0.0.1:80=nnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnn"
                   "nnnnnnnnnnnnnnnnnnn", NULL },
        { "outer", "127.0.0.1:80=db", "x", NULL },
        { "machine", "x", NULL }, { "routes", "x", NULL },
        { "receive", NULL },
        { "receive", "0", NULL }, { "receive", "80", "81", NULL },
        { "send", "127.0.0.1:80", NULL }, { "send", "80", "4000", NULL },
        { "send", "0.0.0.0:80", "4000", NULL },
        { "send", "127.0.0.1:80=db", "4000", NULL },
        { "send", "127.0.0.1:80", "3999", NULL },
        { "send", "127.0.0.1:80", "60001", NULL },
        { "send", "127.0.0.1:80", "04000", NULL },
    };
    scenario = "wrong arguments";
    for (size_t i = 0; i < sizeof(wrong) / sizeof(wrong[0]); i++) {
        struct helper h;
        start(&h, wrong[i][0] ? wrong[i] : (const char *const[]){ "", NULL });
        if (status_within(&h, WAIT_MS) != 2) {
            fprintf(stderr, "FAIL: wrong arguments %zu: no usage\n", i);
            failures++;
        }
        while (!h.peer.ended)
            peer_step(&h.peer, 50);
        peer_step(&h.peer, 50);
        CHECK(strncmp(h.peer.error_text, "hamn-helper: usage", 18) == 0);
        close_streams(&h);
    }
    scenario = "nobody reads what is wrong";
    struct helper h;
    /* The last is a role that answers once, and finds nobody to connect to. */
    static const char *const unheard[][4] = {
        { "inner", "0", NULL }, { "receive", "0", NULL },
        { "send", "127.0.0.1:1", "4000", NULL },
    };
    static const int statuses[] = { 2, 2, -1 };
    errors_full = 1;
    for (size_t i = 0; i < 3; i++) {
        start(&h, unheard[i]);
        int status = status_within(&h, AT_ONCE_MS);
        CHECK(statuses[i] < 0 ? status == 0 || status == 1
                              : status == statuses[i]);
        close_streams(&h);
    }
    errors_full = 0;

    scenario = "an address that is taken";
    uint16_t port = 0;
    char text[64];
    int holder = bind_loopback(&port);
    must(listen(holder, 1) == 0, "listen");
    snprintf(text, sizeof(text), "127.0.0.1:%u=db", port);
    start(&h, (const char *const[]){ "outer", text, NULL });
    CHECK(status_within(&h, WAIT_MS) == 1);
    while (!h.peer.ended)
        peer_step(&h.peer, 50);
    peer_step(&h.peer, 50);
    CHECK(!h.peer.ready && strstr(h.peer.error_text, "listen"));
    close_streams(&h);
    close(holder);
}

/* ---- readiness ---- */

/* A port that refuses until it is opened. Linux keeps it for us meanwhile. */
struct late_port {
    int fd;
    uint16_t port;
};

static struct late_port reserve_port(void)
{
    struct late_port late = { .port = 0 };
    late.fd = bind_loopback(&late.port);
#ifndef __linux__ /* where a socket that only holds the port answers nothing */
    close(late.fd);
    late.fd = -1;
#endif
    return late;
}

static void open_port(struct late_port *late)
{
    if (late->fd < 0)
        late->fd = bind_loopback(&late->port);
    must(listen(late->fd, 64) == 0, "listen");
    fcntl(late->fd, F_SETFL, O_NONBLOCK);
}

static int accepted_within(struct peer *peer, int listener, int ms)
{
    int count = 0;
    for (int64_t end = now_ms() + ms; now_ms() < end;) {
        int fd = accept(listener, NULL, NULL);
        if (fd < 0) {
            peer_step(peer, 5);
            continue;
        }
        char byte;
        fcntl(fd, F_SETFL, 0);
        CHECK(read(fd, &byte, 1) == 0); /* it says nothing and ends in order */
        close(fd);
        count++;
    }
    return count;
}

static int got_ports(const struct peer *peer)
{
    return peer->port_answers > 0;
}

static void test_readiness(void)
{
    struct helper h;
    scenario = "a service that listens late, on 127.0.0.1 only";
    struct late_port late = reserve_port();
    start_inner(&h, late.port);
    CHECK(!peer_run(&h.peer, peer_is_ready, 700) && !h.peer.ended);
    open_port(&late);
    int64_t opened = now_ms();
    CHECK(peer_run(&h.peer, peer_is_ready, WAIT_MS));
    printf("  READY %lld ms after listen()\n", (long long)(now_ms() - opened));
    /* One connection told it, and none follows: 5 of the longest pauses. */
    CHECK(accepted_within(&h.peer, late.fd, 1000) == 1);
    finish(&h);
    close(late.fd);

    scenario = "a service on another port, until the deadline";
    late = reserve_port();
    struct late_port other = reserve_port();
    open_port(&other);
    start_inner(&h, late.port);
    CHECK(!peer_run(&h.peer, peer_is_ready, 400));
    peer_ask_ports(&h.peer);
    CHECK(peer_run(&h.peer, got_ports, WAIT_MS));
#ifdef __linux__
    int found = 0;
    for (size_t i = 0; i < h.peer.port_count; i++) {
        found |= h.peer.ports[i] == other.port;
        CHECK(h.peer.ports[i] != late.port);
        CHECK(i == 0 || h.peer.ports[i - 1] < h.peer.ports[i]);
    }
    CHECK(found);
#endif
    CHECK(accepted_within(&h.peer, other.fd, 1) == 0);
    /* The deadline is over: no attempt, even when the port opens now. */
    open_port(&late);
    CHECK(accepted_within(&h.peer, late.fd, 1000) == 0 && !h.peer.ready);
    peer_ask_ports(&h.peer);
    h.peer.port_answers = 0;
    CHECK(peer_run(&h.peer, got_ports, WAIT_MS));
    finish(&h);
    close(late.fd);
    close(other.fd);

    scenario = "nobody listens when a connection is opened";
    late = reserve_port();
    start_inner(&h, late.port);
    say_request(&h, HABIT_DUPLEX, 10, 10);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    CHECK(h.peer.flows[1].refusal == 4);
    finish(&h);
    if (late.fd >= 0)
        close(late.fd);
}

/* ---- bytes ---- */

static void check_whole(const struct helper *h, uint32_t from, uint32_t to)
{
    int whole = 0;
    int refused = 0, reset = 0;
    for (uint32_t i = from; i <= to; i++) {
        whole += flow_whole(&h->peer.flows[i]);
        refused += h->peer.flows[i].refusal != 0;
        reset += h->peer.flows[i].reset;
    }
    if (whole != (int)(to - from + 1)) {
        fprintf(stderr, "FAIL: (%s): %d of %u connections are whole, %d were "
                        "refused, %d reset\n",
                scenario, whole, to - from + 1, refused, reset);
        failures++;
    }
}

static int all_but_first_closed(const struct peer *peer)
{
    for (uint32_t i = 2; i <= peer->last; i++)
        if (peer->flows[i].state != FLOW_CLOSED)
            return 0;
    return 1;
}

static void test_bytes(void)
{
    struct helper h;
    scenario = "one connection, 32 MiB each way";
    start_ready(&h);
    say_request(&h, HABIT_DUPLEX, 32 << 20, 32 << 20);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 1);
    finish(&h);

    scenario = "200 connections, 256 KiB each way";
    start_ready(&h);
    for (int i = 0; i < 200; i++)
        say_request(&h, HABIT_DUPLEX, 262144 + (uint64_t)i, 262144);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 200);
    scenario = "and again on the same stream, empty and small ones";
    for (int i = 0; i < 200; i++)
        say_request(&h, HABIT_DUPLEX, (uint64_t)i % 3, (uint64_t)i % 5);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 201, 400);
    finish(&h);

    scenario = "one byte goes in wrong: a control";
    start_ready(&h);
    say_request(&h, HABIT_DUPLEX, 100000, 100);
    say_request(&h, HABIT_DUPLEX, 100000, 100);
    h.peer.flows[1].flip = 1;
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    CHECK(!flow_whole(&h.peer.flows[1]) && flow_whole(&h.peer.flows[2]));
    finish(&h);
}

static void test_half_close(void)
{
    struct helper h;
    scenario = "the client ends first";
    start_ready(&h);
    for (int i = 0; i < 100; i++)
        say_request(&h, HABIT_AFTER_END, 100000, 300000);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 100);
    finish(&h);

    scenario = "the service ends first";
    start_ready(&h);
    for (int i = 0; i < 20; i++)
        say_request(&h, HABIT_END_FIRST, 1000000, 300000);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    for (uint32_t i = 1; i <= 20; i++) {
        CHECK(flow_holds_all(&h.peer.flows[i]));
        struct report report = heard_of(&h, i);
        CHECK(report.got_all && report.ended == 1 && report.got == 1000000);
    }
    finish(&h);
}

static void test_stalls(void)
{
    struct helper h;
    scenario = "one of 200 clients takes nothing";
    start_ready(&h);
    for (int i = 0; i < 200; i++) {
        say_request(&h, HABIT_DUPLEX, 262144, i == 0 ? 8 << 20 : 262144);
        h.peer.flows[1].hold = 1;
    }
    int64_t begun = now_ms();
    CHECK(peer_run(&h.peer, all_but_first_closed, WAIT_MS));
    printf("  199 of 200 done after %lld ms\n", (long long)(now_ms() - begun));
    check_whole(&h, 2, 200);
    CHECK(h.peer.flows[1].state == FLOW_OPEN &&
          h.peer.flows[1].got <= 262144);
    h.peer.flows[1].hold = 0;
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 1);
    finish(&h);

    scenario = "the service does not read one of 200";
    start_ready(&h);
    for (int i = 0; i < 200; i++) {
        struct request r = request(HABIT_DUPLEX, i == 0 ? 8 << 20 : 262144,
                                   262144);
        r.wait_ms = i == 0 ? 3000 : 0;
        ask(&h, &r);
    }
    begun = now_ms();
    CHECK(peer_run(&h.peer, all_but_first_closed, WAIT_MS));
    int64_t took = now_ms() - begun;
    printf("  199 of 200 done after %lld ms\n", (long long)took);
    check_whole(&h, 2, 200);
    CHECK(h.peer.flows[1].state == FLOW_OPEN);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 1);
    finish(&h);
}

/* The host stops reading until the helper has no room for another frame, while
 * it still sends all that its windows allow, and then reads on. */
static void test_pause(void)
{
    static const size_t sips[] = { 0, 0, 0, 100000, 4096, 777, 61 };
    struct helper h;
    for (size_t round = 0; round < sizeof(sips) / sizeof(sips[0]); round++) {
        scenario = "a host that reads nothing for a while";
        uint64_t each = sips[round] && sips[round] < 1000 ? 5000 : 400000;
        start_ready(&h);
        for (int i = 0; i < 200; i++)
            say_request(&h, HABIT_DUPLEX, each, each);
        CHECK(peer_run(&h.peer, all_answered, WAIT_MS));
        h.peer.deaf = 1;
        for (int64_t end = now_ms() + 200; now_ms() < end;)
            peer_step(&h.peer, 20);
        for (int64_t end = now_ms() + WAIT_MS;
             h.peer.out_length > 0 && now_ms() < end;)
            peer_step(&h.peer, 20);
        CHECK(h.peer.out_length == 0); /* it still takes what it is sent */
        if (round == 0)
            check_sleeps(&h);
        h.peer.deaf = 0;
        h.peer.sip = sips[round];
        CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
        check_whole(&h, 1, 200);
        finish(&h);
    }
}

static int first_has_window(const struct peer *peer)
{
    return peer->flows[1].got == 262144;
}

static void test_aborts(void)
{
    struct helper h;
    scenario = "a service that answers early and closes";
    start_ready(&h);
    for (int i = 0; i < 20; i++) {
        struct request r = request(HABIT_EARLY, 2000000, 200000);
        r.wait_ms = 60000;
        ask(&h, &r);
    }
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    for (uint32_t i = 1; i <= 20; i++)
        CHECK(flow_holds_all(&h.peer.flows[i])); /* the whole answer */
    finish(&h);

    scenario = "a service that resets";
    start_ready(&h);
    for (int i = 0; i < 20; i++) {
#ifdef __linux__
        struct request r = request(HABIT_ABORT, 0, 200000);
#else /* macOS now and then loses a reset right after data: the connection stays
       * in FIN_WAIT_2, and nobody is told */
        struct request r = request(HABIT_ABORT_LATE, 0, 200000);
#endif
        r.wait_ms = 60000;
        ask(&h, &r);
    }
    say_request(&h, HABIT_DUPLEX, 1000, 1000);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    for (uint32_t i = 1; i <= 20; i++)
        CHECK(h.peer.flows[i].reset && !h.peer.flows[i].got_end &&
              !h.peer.flows[i].wrong);
    check_whole(&h, 21, 21);
    finish(&h);

    scenario = "a service that resets while its client takes nothing";
    start_ready(&h);
    say_request(&h, HABIT_ABORT_LATE, 0, 300000);
    h.peer.flows[1].hold = 1;
    CHECK(peer_run(&h.peer, first_has_window, WAIT_MS));
    for (int64_t end = now_ms() + 1200; now_ms() < end;)
        peer_step(&h.peer, 50);
    check_sleeps(&h);
    CHECK(h.peer.flows[1].state == FLOW_OPEN);
    h.peer.flows[1].hold = 0; /* and only now it can be told */
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    CHECK(h.peer.flows[1].reset && !h.peer.flows[1].wrong);
    finish(&h);

    scenario = "a client that resets, with bytes under way";
    start_ready(&h);
    for (int i = 0; i < 40; i++)
        say_request(&h, HABIT_DUPLEX, 4 << 20, 4 << 20);
    for (int64_t end = now_ms() + WAIT_MS;
         h.peer.flows[40].got == 0 && now_ms() < end;)
        peer_step(&h.peer, 50);
    for (uint32_t i = 1; i <= 20; i++)
        peer_reset(&h.peer, i);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 21, 40);
    struct report report = heard_of(&h, 1);
    CHECK(report.ended == 2 && !report.got_all);
    finish(&h);
}

/* ---- the end of the helper ---- */

static int has_much(const struct peer *peer)
{
    return peer->flows[1].got > 0;
}

/* How: 0 the end of standard input, 1 SIGTERM, 2 SIGKILL. */
static void check_end(int how, int blocked)
{
    struct helper h;
    scenario = how == 0 ? (blocked ? "end of input, output full"
                                   : "end of input")
               : how == 1 ? (blocked ? "SIGTERM, output full" : "SIGTERM")
                          : "SIGKILL";
    start_ready(&h);
    uint32_t number = say_request(&h, HABIT_DUPLEX, 0, 64 << 20);
    say_request(&h, HABIT_AFTER_END, 1000000000, 0);
    if (blocked) {
        for (int i = 0; i < 20; i++)
            say_request(&h, HABIT_DUPLEX, 0, 64 << 20);
        CHECK(peer_run(&h.peer, has_much, WAIT_MS));
        h.peer.deaf = 1;
        /* Until its pipe is full and stays so. */
        struct pollfd p = { .fd = h.peer.from, .events = POLLIN };
        CHECK(poll(&p, 1, WAIT_MS) == 1);
        for (int i = 0; i < 40; i++)
            peer_step(&h.peer, 10);
    } else {
        CHECK(peer_run(&h.peer, has_much, WAIT_MS));
    }
    int64_t begun = now_ms();
    if (how == 0)
        close(h.peer.to);
    else
        kill(h.pid, how == 1 ? SIGTERM : SIGKILL);
    CHECK(status_within(&h, AT_ONCE_MS) == (how == 2 ? 1000 + SIGKILL : 0));
    printf("  %s: ended after %lld ms\n", scenario,
           (long long)(now_ms() - begun));
    CHECK(h.peer.error_length == 0);
    uint64_t seed = h.peer.flows[number].request.seed;
    if (how == 0)
        h.peer.to = open("/dev/null", O_RDONLY);
    close_streams(&h);

    /* The service was told that the connection was cut, not that it ended. */
    struct request r = { .habit = HABIT_REPORT, .seed = seed };
    start_ready(&h);
    uint32_t asked = peer_open(&h.peer, &r);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    CHECK(flow_report(&h.peer.flows[asked]).ended == 2);
    finish(&h);
}

static void test_ends(void)
{
    for (int blocked = 0; blocked < 2; blocked++)
        for (int how = 0; how < 2; how++)
            check_end(how, blocked);
    check_end(2, 0);

    struct helper h;
    scenario = "SIGTERM while nobody listens yet";
    struct late_port late = reserve_port();
    start_inner(&h, late.port);
    CHECK(!peer_run(&h.peer, peer_is_ready, 300));
    kill(h.pid, SIGTERM);
    CHECK(status_within(&h, AT_ONCE_MS) == 0);
    close_streams(&h);
    if (late.fd >= 0)
        close(late.fd);

    scenario = "the host reads no more";
    start_ready(&h);
    close(h.peer.from);
#ifndef __linux__ /* where only a write tells */
    peer_ask_ports(&h.peer);
    peer_step(&h.peer, 50);
#endif
    CHECK(status_within(&h, AT_ONCE_MS) == 1);
    h.peer.from = open("/dev/null", O_RDONLY);
    close_streams(&h);
}

/* ---- a host that breaks the rules ---- */

/* splitmix64, as in test_helper.c */
static size_t random_below(size_t limit)
{
    uint64_t z = random_state += UINT64_C(0x9e3779b97f4a7c15);
    z = (z ^ z >> 30) * UINT64_C(0xbf58476d1ce4e5b9);
    z = (z ^ z >> 27) * UINT64_C(0x94d049bb133111eb);
    return (size_t)((z ^ z >> 31) % limit);
}

static int all_answer(const struct peer *peer)
{
    for (uint32_t i = 1; i <= peer->last; i++)
        if (peer->flows[i].got == 0)
            return 0;
    return 1;
}

/* Frames of any kind in any order, mostly allowed ones, to a running helper
 * with a service behind it. It has to go on or to end as it says. */
static void test_random_host(void)
{
    static unsigned char bytes[300000];
    int refused = 0, ended = 0;
    scenario = "a host that says anything";
    for (int round = 0; round < 60; round++) {
        struct helper h;
        const uint32_t first = 30;
        uint32_t opened = first;
        size_t used = 0;
        start_ready(&h);
        for (uint32_t i = 0; i < first; i++) /* only the request goes out */
            h.peer.flows[say_request(&h, HABIT_DUPLEX, 1 << 20, 300000)]
                .may_send = REQUEST_SIZE;
        CHECK(peer_run(&h.peer, all_answer, WAIT_MS));
        while (h.peer.out_length > 0 && !h.peer.ended)
            peer_step(&h.peer, 50); /* no frame is left unfinished */
        for (size_t i = random_below(100); i > 0; i--) {
            static const unsigned char kinds[] = { 1, 1, 1, 1, 1, 1, 2, 2, 5, 4 };
            size_t type = random_below(100) ? kinds[random_below(10)]
                                             : random_below(11);
            uint32_t number = type == 5 ? ++opened
                                        : 1 + (uint32_t)random_below(first);
            size_t length = type == 1 ? 1 + random_below(500)
                                      : type == 2 ? 4 : type == 7 ? 1 : 0;
            unsigned char *out = bytes + used;
            memset(out, 0, 8 + length);
            out[0] = (unsigned char)type;
            out[2] = (unsigned char)(length >> 8);
            out[3] = (unsigned char)length;
            out[7] = (unsigned char)(type >= 8 ? 0 : number);
            out[11] = type == 2; /* a CREDIT of one byte */
            used += 8 + length;
        }
        for (size_t at = 0; at < used;) {
            static char dropped[65536];
            struct pollfd p[2] = { { .fd = h.peer.to, .events = POLLOUT },
                                   { .fd = h.peer.from, .events = POLLIN } };
            must(poll(p, 2, WAIT_MS) > 0, "poll");
            if (p[1].revents && read(h.peer.from, dropped, sizeof(dropped)) == 0)
                break;
            size_t part = 1 + random_below(random_below(2) ? 9 : 9000);
            if (part > used - at)
                part = used - at;
            ssize_t n = p[0].revents ? write(h.peer.to, bytes + at, part) : 0;
            if (n < 0 && errno == EPIPE)
                break;
            at += n > 0 ? (size_t)n : 0;
        }
        sleep_ms((int)random_below(20));
        close(h.peer.to);
        h.peer.to = open("/dev/null", O_RDONLY);
        int status = status_within(&h, WAIT_MS);
        h.peer.deaf = 1;
        peer_step(&h.peer, 0);
        CHECK(status == 0 || status == 3);
        CHECK(strcmp(h.peer.error_text, status == 0 ? ""
                     : "hamn-helper: the host broke the protocol\n") == 0);
        refused += status == 3;
        ended += status == 0;
        close_streams(&h);
    }
    printf("  %d of 60 were refused\n", refused);
    CHECK(refused > 5 && ended > 5);
}

static void test_wrong_frames(void)
{
    static const struct {
        const char *what;
        size_t length;
        unsigned char bytes[16];
    } wrong[] = {
        { "an unknown type", 8, { 77, 0, 0, 0, 0, 0, 0, 1 } },
        { "a length beyond the limit", 8, { 1, 1, 0, 1, 0, 0, 0, 1 } },
        { "a number that was never opened", 8, { 3, 0, 0, 0, 0, 0, 0, 9 } },
        { "a number left out", 8, { 5, 0, 0, 0, 0, 0, 0, 3 } },
        { "text", 9, { 's', 'e', 'c', 'r', 'e', 't', '-', '1', '\n' } },
    };
    for (size_t i = 0; i < sizeof(wrong) / sizeof(wrong[0]); i++) {
        struct helper h;
        scenario = wrong[i].what;
        start_ready(&h);
        say_request(&h, HABIT_DUPLEX, 1000, 1000);
        CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
        peer_send(&h.peer, wrong[i].bytes, wrong[i].length);
        for (int64_t end = now_ms() + WAIT_MS;
             (!h.peer.ended || h.peer.errors >= 0) && now_ms() < end;)
            peer_step(&h.peer, 50);
        CHECK(status_within(&h, AT_ONCE_MS) == 3);
        CHECK(strcmp(h.peer.error_text,
                     "hamn-helper: the host broke the protocol\n") == 0);
        close_streams(&h);
    }
}

/* DATA for a closed number has no place, and what follows it in the same read
 * must not be taken for one of that place. */
static void test_late_data_then_ports(void)
{
    static const unsigned char bytes[] = {
        1, 0, 0, 3, 0, 0, 0, 1, 'a', 'b', 'c', /* DATA for number 1 */
        9, 0, 0, 0, 0, 0, 0, 0,                /* PORTS */
    };
    struct helper h;
    scenario = "late DATA and PORTS in one piece";
    start_ready(&h);
    say_request(&h, HABIT_DUPLEX, 10, 10);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    peer_send(&h.peer, bytes, sizeof(bytes));
    CHECK(peer_run(&h.peer, got_ports, WAIT_MS));
    if (h.peer.error_length > 0)
        fprintf(stderr, "%s\n", h.peer.error_text);
    finish(&h);
}

/* ---- the outer helper ---- */

struct app_thread {
    pthread_t thread;
    uint16_t port;
    int count;
    size_t bytes;
    struct app_result result;
    int done;
};

static void *app_thread(void *argument)
{
    struct app_thread *app = argument;
    struct in_addr loopback = { .s_addr = htonl(INADDR_LOOPBACK) };
    app->result = run_app(loopback, app->port, app->count, app->bytes, 0);
    __atomic_store_n(&app->done, 1, __ATOMIC_RELEASE);
    return NULL;
}

static struct app_result apps_through(struct helper *h, uint16_t port,
                                      int count, size_t bytes)
{
    struct app_thread app = { .port = port, .count = count, .bytes = bytes };
    must(pthread_create(&app.thread, NULL, app_thread, &app) == 0, "thread");
    for (int64_t end = now_ms() + WAIT_MS;
         !__atomic_load_n(&app.done, __ATOMIC_ACQUIRE);) {
        if (now_ms() > end || h->peer.ended) {
            CHECK(!"the apps are done in time");
            exit(1); /* their threads still wait */
        }
        peer_step(&h->peer, 20);
    }
    pthread_join(app.thread, NULL);
    CHECK(peer_run(&h->peer, peer_all_closed, WAIT_MS));
    return app.result;
}

static uint16_t start_outer(struct helper *h, const char *second)
{
    static char texts[2][128];
    uint16_t ports[2] = { 0, 0 };
    int holders[2] = { bind_loopback(&ports[0]), bind_loopback(&ports[1]) };
    close(holders[0]);
    close(holders[1]);
    snprintf(texts[0], sizeof(texts[0]), "127.0.0.1:%u=db", ports[0]);
    snprintf(texts[1], sizeof(texts[1]), "127.0.0.1:%u=%s", ports[1],
             second ? second : "x");
    start(h, (const char *const[]){ "outer", texts[0],
                                    second ? texts[1] : NULL, NULL });
    CHECK(peer_run(&h->peer, peer_is_ready, WAIT_MS));
    if (second) {
        struct app_result r = apps_through(h, ports[1], 1, 10);
        CHECK(r.whole == 1 && strcmp(h->peer.flows[1].target, second) == 0);
    }
    return ports[0];
}

static int an_open(const struct peer *peer)
{
    return peer->last > 0;
}

static void test_outer(void)
{
    struct helper h;
    static char longest[64];
    memset(longest, 'n', 63);
    scenario = "many connections to a target and back, 256 KiB";
    uint16_t port = start_outer(&h, longest);
#ifdef __linux__
    const int many = 200;
#else /* macOS resets what does not fit into its queue of 128 */
    const int many = 100;
#endif
    struct app_result r = apps_through(&h, port, many, 262144);
    printf("  %d whole, %d reset, %d other\n", r.whole, r.reset, r.other);
    CHECK(r.whole == many && (int)h.peer.last == many + 1);
    CHECK(strcmp(h.peer.flows[2].target, "db") == 0);
    scenario = "connections that say nothing";
    r = apps_through(&h, port, 50, 0);
    CHECK(r.whole == 50);
    finish(&h);

    scenario = "the host refuses from the 21st on";
    port = start_outer(&h, NULL);
    h.peer.refuse_from = 21;
    r = apps_through(&h, port, 50, 100000);
    CHECK(r.whole == 20 && r.reset == 30 && r.other == 0);
    finish(&h);

#ifdef __linux__ /* macOS lets fewer wait for accept(), and an app that resets
                  * looks to poll() like one that ended */
    scenario = "more connections at once than places";
    port = start_outer(&h, NULL);
    h.peer.refuse_from = 201;
    r = apps_through(&h, port, 400, 1000);
    printf("  400 at once: %d whole, %d reset, %d other, %u opened\n", r.whole,
           r.reset, r.other, h.peer.last);
    CHECK(r.whole == 200 && r.reset == 200 && r.other == 0 &&
          h.peer.last == 400);
    finish(&h);

    scenario = "the app gives up before the host answers";
    port = start_outer(&h, NULL);
    h.peer.answer = 0;
    struct sockaddr_in address = { .sin_family = AF_INET,
                                   .sin_port = htons(port),
                                   .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    must(connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0,
         "connect");
    CHECK(peer_run(&h.peer, an_open, WAIT_MS));
    struct linger now = { .l_onoff = 1, .l_linger = 0 };
    setsockopt(fd, SOL_SOCKET, SO_LINGER, &now, sizeof(now));
    close(fd);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    CHECK(h.peer.flows[1].reset);
    static const unsigned char opened[8] = { 6, 0, 0, 0, 0, 0, 0, 1 };
    peer_send(&h.peer, opened, 8); /* it crosses the RESET */
    h.peer.answer = 1;
    r = apps_through(&h, port, 1, 5000);
    CHECK(r.whole == 1);
    finish(&h);
#else
    (void)an_open;
#endif
}

/* ---- few descriptors ---- */

static void test_descriptors(void)
{
    struct helper h;
    scenario = "an inner helper without descriptors";
    soft_limit = hard_limit = 13; /* the three streams, and ten */
    start_ready(&h);
    for (int i = 0; i < 40; i++)
        say_request(&h, HABIT_DUPLEX, 1 << 20, 1 << 20);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    int whole = 0, refused = 0;
    for (uint32_t i = 1; i <= 40; i++) {
        whole += flow_whole(&h.peer.flows[i]);
        refused += h.peer.flows[i].refusal == 4;
    }
    printf("  %d whole, %d refused\n", whole, refused);
    CHECK(whole == 10 && refused == 30);
    say_request(&h, HABIT_DUPLEX, 1000, 1000); /* and it goes on */
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 41, 41);
    finish(&h);

#ifdef __linux__ /* macOS drops a connection that it has no descriptor for */
    scenario = "an outer helper without descriptors";
    soft_limit = hard_limit = 14; /* one more for the listener */
    uint16_t port = start_outer(&h, NULL);
    struct app_result r = apps_through(&h, port, 60, 100000);
    printf("  %d whole, %d reset, %d other\n", r.whole, r.reset, r.other);
    CHECK(r.whole == 60 && h.peer.last == 60);
    h.peer.answer = 0; /* all places taken, and more in the queue */
    int fds[12];
    struct sockaddr_in address = { .sin_family = AF_INET,
                                   .sin_port = htons(port),
                                   .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    for (int i = 0; i < 12; i++) {
        fds[i] = socket(AF_INET, SOCK_STREAM, 0);
        must(connect(fds[i], (struct sockaddr *)&address, sizeof(address)) == 0,
             "connect");
    }
    check_sleeps(&h);
    CHECK(h.peer.last == 70);
    kill(h.pid, SIGTERM);
    CHECK(status_within(&h, AT_ONCE_MS) == 0);
    close_streams(&h);
    for (int i = 0; i < 12; i++)
        close(fds[i]);
#endif

    scenario = "few descriptors at first, and more allowed";
    soft_limit = 20;
    hard_limit = 1000;
    start_ready(&h);
    soft_limit = hard_limit = 0;
    for (int i = 0; i < 200; i++)
        say_request(&h, HABIT_DUPLEX, 100000, 100000);
    CHECK(peer_run(&h.peer, peer_all_closed, WAIT_MS));
    check_whole(&h, 1, 200);
    finish(&h);
}

static void *wait_for_end(void *argument)
{
    char byte;
    while (read(*(int *)argument, &byte, 1) != 0)
        ;
    _exit(0);
}

int main(int argc, char **argv)
{
    if (argc != 2 && argc != 3) {
        fprintf(stderr, "usage: %s HELPER [SEED]\n", argv[0]);
        return 2;
    }
    helper_path = argv[1];
    random_state = argc > 2 ? strtoull(argv[2], NULL, 0)
                            : (uint64_t)time(NULL) ^ (uint64_t)getpid() << 32;
    printf("test_helper_program: seed 0x%llx\n",
           (unsigned long long)random_state);
    fflush(stdout);
    signal(SIGPIPE, SIG_IGN);
    setvbuf(stdout, NULL, _IOLBF, 0);
    int listener = bind_loopback(&service_port);
    must(listen(listener, 1024) == 0, "listen");
    int alive[2]; /* its end tells the service that this program is gone */
    must(pipe(alive) == 0, "pipe");
    service = fork();
    must(service >= 0, "fork");
    if (service == 0) {
        pthread_t thread;
        close(alive[1]);
        must(pthread_create(&thread, NULL, wait_for_end, &alive[0]) == 0,
             "thread");
        serve(listener);
    }
    close(alive[0]);
    close(listener);

    test_arguments();
    test_readiness();
    test_bytes();
    test_half_close();
    test_stalls();
    test_pause();
    test_aborts();
    test_ends();
    test_wrong_frames();
    test_random_host();
    test_late_data_then_ports();
    test_outer();
    test_descriptors();

    kill(service, SIGKILL);
    waitpid(service, NULL, 0);
    if (failures) {
        fprintf(stderr, "FAIL: %d checks of the running helper failed\n",
                failures);
        return 1;
    }
    printf("PASS: the connection helper as a process\n");
    return 0;
}
