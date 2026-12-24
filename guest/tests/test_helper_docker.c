/*
 * Runs the connection helper as the design does (17.3, 17.4): in containers of
 * a real Docker Engine, over the attach stream of the Engine's socket, without
 * capabilities, as uid 65532 and with a read-only root.
 *
 *   test_helper_docker HELPER             on Linux, beside the Engine
 *   test_helper_docker service PORT       in a container: 127.0.0.1 only
 *   test_helper_docker app NAME PORT COUNT BYTES WAIT     in a container
 *
 * HELPER and this program are static, and all that its image holds. The image
 * is imported, nothing is pulled. Needs the docker command, access to
 * /var/run/docker.sock, and that containers' processes are visible in /proc.
 * Makes an image, two networks and containers whose names begin with PREFIX, and
 * removes these names before and after.
 */
#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include "tests/helper_peer.h"

#ifndef PREFIX
#define PREFIX "hamn-helper-test-"
#endif
#define IMAGE PREFIX "image:1"
#define NETWORK PREFIX "net"
#define DEAD_NETWORK PREFIX "dead"
#define CONTAINERS                                                           \
    PREFIX "in " PREFIX "out " PREFIX "app " PREFIX "service " PREFIX         \
           "receive " PREFIX "once"
#define PORT 8080
#define WAIT_MS 45000 /* a bound, never an expected duration */
#define SOON_MS 5000  /* half of what Docker waits before it kills */

/* How the design runs a helper. */
#define HELPER_OPTIONS                                                       \
    "-i --pull never --user 65532:65532 --cap-drop ALL "                      \
    "--security-opt no-new-privileges --read-only --log-driver none "         \
    "--entrypoint /hamn-helper "

static int failures;
static const char *scenario = "";
static uint64_t next_seed = 1;

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d (%s): %s\n", __FILE__, __LINE__,     \
                    scenario, #condition);                                   \
            failures++;                                                      \
        }                                                                    \
    } while (0)

/* ---- commands ---- */

struct command {
    pthread_t thread;
    char line[1024];
    char output[8192];
    int status;
    int done;
};

static void *command_thread(void *argument)
{
    struct command *command = argument;
    size_t length = 0, n;
    FILE *file = popen(command->line, "r");
    if (file) {
        while ((n = fread(command->output + length, 1,
                          sizeof(command->output) - 1 - length, file)) > 0)
            length += n;
        command->status = pclose(file);
    } else {
        command->status = -1;
    }
    while (length > 0 && command->output[length - 1] == '\n')
        length--;
    command->output[length] = '\0';
    __atomic_store_n(&command->done, 1, __ATOMIC_RELEASE);
    return NULL;
}

static void begin(struct command *command, const char *format, ...)
{
    va_list arguments;
    command->output[0] = '\0';
    command->done = 0;
    va_start(arguments, format);
    vsnprintf(command->line, sizeof(command->line), format, arguments);
    va_end(arguments);
    if (pthread_create(&command->thread, NULL, command_thread, command) != 0)
        exit(2);
}

/* Plays the host until the command is over; every command has a timeout. */
static int finish(struct command *command, struct peer *peer)
{
    while (!__atomic_load_n(&command->done, __ATOMIC_ACQUIRE)) {
        if (peer && !(peer->ended && !peer->out_length))
            peer_step(peer, 10);
        else
            sleep_ms(5);
    }
    pthread_join(command->thread, NULL);
    return command->status;
}

/* Runs a command that has to succeed. Its output stays until the next call. */
static const char *run(const char *format, ...)
{
    static struct command command;
    char line[900];
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(line, sizeof(line), format, arguments);
    va_end(arguments);
    begin(&command, "timeout 60 %s 2>&1", line);
    if (finish(&command, NULL) != 0) {
        fprintf(stderr, "FAIL: %s\n%s\n", line, command.output);
        exit(1);
    }
    return command.output;
}

static void clean(void)
{
    static struct command command;
    begin(&command, "timeout 60 docker rm -f " CONTAINERS " >/dev/null 2>&1;"
                    "timeout 60 docker network rm " NETWORK " " DEAD_NETWORK
                    " >/dev/null 2>&1;"
                    "timeout 60 docker image rm " IMAGE " >/dev/null 2>&1");
    finish(&command, NULL);
}

/* ---- containers ---- */

/* Attaches before the start, waits for 101, and only then starts it. Returns
 * the stream. */
static int attached_start(const char *name)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX,
                                   .sun_path = "/var/run/docker.sock" };
    char head[2048];
    size_t length = 0;
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0 || connect(fd, (struct sockaddr *)&address, sizeof(address))) {
        perror("FAIL: /var/run/docker.sock");
        exit(1);
    }
    int size = snprintf(head, sizeof(head),
                        "POST /containers/%s/attach?stream=1&stdin=1"
                        "&stdout=1&stderr=1 HTTP/1.1\r\nHost: docker\r\n"
                        "Connection: Upgrade\r\nUpgrade: tcp\r\n\r\n", name);
    if (write(fd, head, (size_t)size) != size)
        exit(1);
    do {
        if (length == sizeof(head) - 1 || read(fd, head + length, 1) != 1) {
            fprintf(stderr, "FAIL: no answer to attach\n");
            exit(1);
        }
        head[++length] = '\0';
    } while (!strstr(head, "\r\n\r\n"));
    if (strncmp(head, "HTTP/1.1 101 ", 13) != 0) {
        fprintf(stderr, "FAIL: attach: %.60s\n", head);
        exit(1);
    }
    run("docker start %s", name);
    return fd;
}

static void attach_and_start(struct peer *peer, int outer, const char *name)
{
    int fd = attached_start(name);
    peer_init(peer, outer, fd, fd, -1);
    peer->wrapped = 1;
}

static void start_inner(struct peer *peer, int port)
{
    CHECK(strcmp(run("docker create --name " PREFIX "in --network container:"
                     PREFIX "service " HELPER_OPTIONS IMAGE " inner %d "
                     ">/dev/null && docker inspect -f "
                     "'{{.Config.OpenStdin}} {{.Config.StdinOnce}} "
                     "{{.Config.Tty}}' " PREFIX "in", port),
                 "true true false") == 0);
    attach_and_start(peer, 0, PREFIX "in");
}

static void start_ready(struct peer *peer)
{
    start_inner(peer, PORT);
    CHECK(peer_run(peer, peer_is_ready, WAIT_MS));
}

static void leave(struct peer *peer, const char *name)
{
    close(peer->to);
    peer_free(peer);
    run("docker rm -f %s", name);
}

/* As the host ends it: standard input only. */
static void end_input(struct peer *peer, const char *name)
{
    int64_t begun = now_ms();
    CHECK(peer->broken == 0 && peer->error_length == 0);
    shutdown(peer->to, SHUT_WR);
    while (!peer->ended && now_ms() < begun + SOON_MS)
        peer_step(peer, 50);
    CHECK(peer->ended);
    CHECK(strcmp(run("docker wait %s", name), "0") == 0);
    printf("  end of input: gone after %lld ms\n",
           (long long)(now_ms() - begun));
    leave(peer, name);
}

static int pid_of(const char *name)
{
    return atoi(run("docker inspect -f '{{.State.Pid}}' %s", name));
}

static double cgroup_mb(const char *name)
{
    return atof(run("cat /sys/fs/cgroup$(cut -d: -f3 /proc/%d/cgroup)"
                    "/memory.current", pid_of(name))) / 1e6;
}

static uint32_t say_request(struct peer *peer, uint64_t up, uint64_t down,
                            unsigned wait_ms)
{
    struct request r = { .habit = HABIT_DUPLEX, .seed = next_seed++, .up = up,
                         .down = down, .wait_ms = wait_ms };
    return peer_open(peer, &r);
}

static int count_whole(const struct peer *peer, uint32_t from, uint32_t to)
{
    int whole = 0;
    for (uint32_t i = from; i <= to; i++)
        whole += flow_whole(&peer->flows[i]);
    return whole;
}

/* ---- the scenarios ---- */

static void check_privileges(const char *name)
{
    const char *status = run("cat /proc/%d/status", pid_of(name));
    CHECK(strstr(status, "Uid:\t65532\t65532\t65532\t65532\n"));
    CHECK(strstr(status, "Gid:\t65532\t65532\t65532\t65532\n"));
    CHECK(strstr(status, "CapPrm:\t0000000000000000\n"));
    CHECK(strstr(status, "CapEff:\t0000000000000000\n"));
    CHECK(strstr(status, "CapBnd:\t0000000000000000\n"));
    CHECK(strstr(status, "CapAmb:\t0000000000000000\n"));
    CHECK(strstr(status, "NoNewPrivs:\t1\n"));
}

static void test_inner(void)
{
    struct peer peer;
    scenario = "200 connections, 1 MiB each way, no privileges";
    start_ready(&peer);
    check_privileges(PREFIX "in");
    for (int i = 0; i < 200; i++)
        say_request(&peer, 1 << 20, 1 << 20, 0);
    int64_t begun = now_ms();
    CHECK(peer_run(&peer, peer_all_closed, WAIT_MS));
    int whole = count_whole(&peer, 1, 200);
    printf("  %d of 200 whole, %lld ms\n", whole,
           (long long)(now_ms() - begun));
    CHECK(whole == 200);

    scenario = "one of 200 clients takes nothing";
    uint32_t held = say_request(&peer, 1000, 8 << 20, 0);
    CHECK(held == 201);
    peer.flows[held].hold = 1;
    for (int i = 0; i < 199; i++)
        say_request(&peer, 262144, 262144, 0);
    begun = now_ms();
    int64_t end = begun + WAIT_MS;
    int closed = 0;
    while (closed < 199 && now_ms() < end && !peer.ended && !peer.broken) {
        peer_step(&peer, 50);
        closed = 0;
        for (uint32_t i = held + 1; i <= peer.last; i++)
            closed += peer.flows[i].state == FLOW_CLOSED;
    }
    whole = count_whole(&peer, held + 1, peer.last);
    printf("  %d of 199 whole beside it, %lld ms\n", whole,
           (long long)(now_ms() - begun));
    CHECK(whole == 199 && peer.flows[held].state == FLOW_OPEN);
    peer.flows[held].hold = 0;
    CHECK(peer_run(&peer, peer_all_closed, WAIT_MS));
    CHECK(flow_whole(&peer.flows[held]));
    end_input(&peer, PREFIX "in");
}

static void test_memory(void)
{
    struct peer peer;
    scenario = "memory with 200 connections stopped both ways";
    start_ready(&peer);
    double idle = cgroup_mb(PREFIX "in");
    for (int i = 0; i < 200; i++) {
        uint32_t number = say_request(&peer, 64 << 20, 64 << 20, 30000);
        peer.flows[number].hold = 1;
    }
    for (int64_t end = now_ms() + 3000; now_ms() < end;)
        peer_step(&peer, 50);
    int full = 0;
    for (uint32_t i = 1; i <= 200; i++)
        full += peer.flows[i].got == 262144 && peer.flows[i].may_send == 0;
    double stopped = cgroup_mb(PREFIX "in");
    printf("  helper's cgroup: %.1f MB idle, %.1f MB with %d of 200 full\n",
           idle, stopped, full);
    CHECK(full == 200 && stopped < 100);
    leave(&peer, PREFIX "in");
}

static void timed(struct peer *peer, const char *what, const char *line)
{
    static struct command command;
    int64_t begun = now_ms();
    begin(&command, "timeout 30 %s 2>&1", line);
    CHECK(finish(&command, peer) == 0);
    int64_t took = now_ms() - begun;
    printf("  %s: %lld ms\n", what, (long long)took);
    CHECK(took < SOON_MS);
}

/* Fills everything between the helper and a host that stops reading. */
static void fill(struct peer *peer)
{
    start_ready(peer);
    for (int i = 0; i < 200; i++)
        say_request(peer, 0, 64 << 20, 0);
    for (int64_t end = now_ms() + WAIT_MS;
         peer->flows[200].got == 0 && now_ms() < end;)
        peer_step(peer, 50);
}

/* The control: why the host has to read on. Then it closes the stream, which is
 * the other way out, and the container has to be gone soon. */
static void check_hangs(const char *what)
{
    struct peer peer;
    static struct command command;
    scenario = what;
    fill(&peer);
    peer.deaf = 1;
    for (int64_t end = now_ms() + 1500; now_ms() < end;)
        peer_step(&peer, 50); /* its CREDIT goes on, so that all fills up */
    begin(&command, "timeout 15 docker %s " PREFIX "in 2>&1", what);
    int64_t begun = now_ms();
    int status = finish(&command, &peer);
    int hung = WIFEXITED(status) && WEXITSTATUS(status) == 124;
    printf("  docker %s, the host does not read: %s after %lld ms\n", what,
           hung ? "not done" : "done", (long long)(now_ms() - begun));
    CHECK(hung);
    close(peer.to);
    peer_free(&peer);
    /* The request that was given up may still be carried out: this one may
     * find the container being removed, or gone. */
    begun = now_ms();
    do {
        begin(&command, "timeout 30 docker rm -f " PREFIX "in >/dev/null 2>&1;"
                        "timeout 30 docker ps -aq --filter name=^" PREFIX
                        "in$");
        CHECK(finish(&command, NULL) == 0);
    } while (command.output[0] && now_ms() < begun + SOON_MS);
    int64_t took = now_ms() - begun;
    printf("  gone after the stream was closed: %lld ms\n", (long long)took);
    CHECK(!command.output[0] && took < SOON_MS);
}

static void test_stop(void)
{
    struct peer peer;
    scenario = "docker stop";
    start_ready(&peer);
    timed(&peer, "docker stop, idle", "docker stop " PREFIX "in");
    CHECK(strcmp(run("docker inspect -f '{{.State.ExitCode}}' " PREFIX "in"),
                 "0") == 0);
    leave(&peer, PREFIX "in");

    scenario = "docker stop while output flows";
    fill(&peer);
    timed(&peer, "docker stop, busy, the host reads on",
          "docker stop " PREFIX "in");
    leave(&peer, PREFIX "in");

    scenario = "docker rm -f while output flows";
    fill(&peer);
    timed(&peer, "docker rm -f, busy, the host reads on",
          "docker rm -f " PREFIX "in");
    close(peer.to);
    peer_free(&peer);

    check_hangs("stop");
    check_hangs("rm -f");
}

static int got_ports(const struct peer *peer)
{
    return peer->port_answers > 0;
}

static void test_ports(void)
{
    struct peer peer;
    scenario = "a service on another port, on a network of its own";
    start_inner(&peer, PORT + 1);
    CHECK(!peer_run(&peer, peer_is_ready, 1000));
    peer_ask_ports(&peer);
    CHECK(peer_run(&peer, got_ports, WAIT_MS));
    CHECK(peer.port_count == 1 && peer.ports[0] == PORT);
    /* The control: Docker's name server does listen there. */
    const char *table = run("grep ' 0B00007F:[0-9A-F]* 00000000:0000 0A ' "
                            "/proc/%d/net/tcp", pid_of(PREFIX "service"));
    printf("  ports told: %zu; left out: %.13s\n", peer.port_count,
           strstr(table, "0B00007F"));
    end_input(&peer, PREFIX "in");
}

static void app(struct command *command, const char *name, int count,
                size_t bytes, int wait)
{
    begin(command, "timeout 40 docker run --rm --pull never --name " PREFIX
          "app --log-driver none --network " NETWORK " --link-local-ip "
          "169.254.77.10 --add-host db:169.254.77.2 --add-host "
          "cache:169.254.77.3 --entrypoint /test " IMAGE " app %s 443 %d %zu "
          "%d 2>&1", name, count, bytes, wait);
}

static void test_outer(void)
{
    static struct peer peer;
    static struct command command;
    scenario = "an outer helper with two targets on port 443";
    run("docker create --name " PREFIX "out --network " NETWORK
        " --link-local-ip 169.254.77.2 --link-local-ip 169.254.77.3 "
        HELPER_OPTIONS IMAGE
        " outer 169.254.77.2:443=db 169.254.77.3:443=cache");
    attach_and_start(&peer, 1, PREFIX "out");
    CHECK(peer_run(&peer, peer_is_ready, WAIT_MS));
    check_privileges(PREFIX "out");
    app(&command, "db", 200, 262144, 0);
    CHECK(finish(&command, &peer) == 0);
    printf("  db: %s\n", command.output);
    CHECK(strcmp(command.output, "200 whole, 0 reset, 0 other") == 0);
    CHECK(peer.last == 200 && strcmp(peer.flows[1].target, "db") == 0);
    peer.refuse_from = 211;
    app(&command, "cache", 30, 1000, 0);
    CHECK(finish(&command, &peer) == 0);
    printf("  cache: %s\n", command.output);
    CHECK(strcmp(command.output, "10 whole, 20 reset, 0 other") == 0);
    CHECK(peer.last == 230 && strcmp(peer.flows[230].target, "cache") == 0);

    /* The app reads nothing for a while, so that what the host sends back
     * fills the other direction, and with that the host confirms no more. */
    scenario = "memory of an outer helper, stopped both ways";
    peer.refuse_from = 0;
    double idle = cgroup_mb(PREFIX "out");
    app(&command, "db", 200, 4 << 20, 10000);
    int64_t end = now_ms() + WAIT_MS;
    int full = 0;
    while (full < 200 && now_ms() < end) {
        peer_step(&peer, 50);
        full = 0;
        for (uint32_t i = 231; i <= peer.last; i++)
            full += peer.flows[i].may_get == 0 && peer.flows[i].may_send == 0;
    }
    for (end = now_ms() + 1000; now_ms() < end;)
        peer_step(&peer, 50); /* the kernel's buffers behind the windows */
    double stopped = cgroup_mb(PREFIX "out");
    printf("  helper's cgroup: %.1f MB idle, %.1f MB with %d of 200 full\n",
           idle, stopped, full);
    CHECK(full == 200 && stopped < 100);
    CHECK(finish(&command, &peer) == 0);
    CHECK(strcmp(command.output, "200 whole, 0 reset, 0 other") == 0);
    end_input(&peer, PREFIX "out");
}

/* ---- the roles that answer in lines ---- */

/* Adds what comes over a Docker stream to TEXT, standard error as well, until
 * it has LINES lines, or the stream ends, or WAIT_MS go by. */
static void hear(int fd, char *text, size_t capacity, int lines)
{
    unsigned char wrapper[8];
    struct timeval limit = { .tv_sec = WAIT_MS / 1000 };
    size_t length = strlen(text);
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof(limit));
    for (int seen = 0; seen < lines; seen++) {
        /* A line is one write of the helper and so one piece of the stream. */
        if (recv(fd, wrapper, sizeof(wrapper), MSG_WAITALL) != sizeof(wrapper))
            return;
        size_t piece = (size_t)wrapper[6] << 8 | wrapper[7];
        if (piece >= capacity - length ||
            recv(fd, text + length, piece, MSG_WAITALL) != (ssize_t)piece)
            return;
        length += piece;
        text[length] = '\0';
    }
}

/* Runs a role to its end, in a container with OPTIONS. Returns all it said. */
static const char *answer(const char *options, const char *role)
{
    static char text[128 * 1024];
    text[0] = '\0';
    run("docker create --name " PREFIX "once %s " HELPER_OPTIONS IMAGE " %s",
        options, role);
    int fd = attached_start(PREFIX "once");
    hear(fd, text, sizeof(text), 100);
    CHECK(strcmp(run("docker wait " PREFIX "once"), "0") == 0);
    close(fd);
    run("docker rm -f " PREFIX "once");
    return text;
}

static void test_machine(void)
{
    char id[64], expected[64];
    unsigned long long told = 0;
    scenario = "what the machine has, from a container with 16 MB";
    snprintf(id, sizeof(id), "%s", run("cat /proc/sys/kernel/random/boot_id"));
    const char *text = answer("--network none --memory 16m", "machine");
    snprintf(expected, sizeof(expected), "boot_id %s\nmem_available_kib ", id);
    CHECK(strncmp(text, expected, strlen(expected)) == 0);
    CHECK(sscanf(text + strlen(expected), "%llu", &told) == 1);
    unsigned long long here = strtoull(
        run("sed -n 's/^MemAvailable: *//p' /proc/meminfo"), NULL, 10);
    printf("  MemAvailable: told %llu kB, here %llu kB\n", told, here);
    CHECK(told > here / 2 && told < here * 2 && told > 16 * 1024);
}

/* The networks of the computer, which a container without a network of its own
 * does not have. */
static void test_routes(void)
{
    char gateway[64], expected[96];
    scenario = "the routes of the computer";
    snprintf(gateway, sizeof(gateway), "%s",
             run("docker network inspect -f '{{(index .IPAM.Config 0).Gateway}}' "
                 NETWORK));
    snprintf(expected, sizeof(expected), "\nroute %s/32\n", gateway);
    const char *text = answer("--network host", "routes");
    CHECK(strncmp(text, "route ", 6) == 0 && strstr(text, expected));
    CHECK(strstr(text, "\nroute 0.0.0.0/0\n") ||
          strncmp(text, "route 0.0.0.0/0\n", 16) == 0);
    CHECK(strlen(text) > 5 && strcmp(text + strlen(text) - 5, "\nend\n") == 0);
    text = answer("--network none", "routes");
    CHECK(strstr(text, "route 127.0.0.1/32\n") && !strstr(text, gateway));
}

/* The check of design 17.4 with this engine, which has its rules in place, and
 * the same sender where nothing is between it and the receiver. */
static void test_isolation(void)
{
    char heard[256] = "", address[64] = "", role[128];
    scenario = "from the default bridge to the bridge of a service";
    run("docker create --name " PREFIX "receive --network " NETWORK " "
        HELPER_OPTIONS IMAGE " receive 7000");
    int receiver = attached_start(PREFIX "receive");
    hear(receiver, heard, sizeof(heard), 1);
    CHECK(sscanf(heard, "ready %60s", address) == 1);
    const char *ip = run("docker inspect -f '{{range .NetworkSettings.Networks}}"
                         "{{.IPAddress}}{{end}}' " PREFIX "receive");
    CHECK(ip[0] && strncmp(address, ip, strlen(ip)) == 0 &&
          strcmp(address + strlen(ip), ":7000") == 0);
    check_privileges(PREFIX "receive");
    snprintf(role, sizeof(role), "send %s 4000", address);
    int64_t begun = now_ms();
    const char *text = answer("--network bridge", role);
    printf("  %s (%lld ms)\n", strchr(text, '\n') ? strchr(text, '\n') + 1 : text,
           (long long)(now_ms() - begun));
    CHECK(strncmp(text, "ready ", 6) == 0 && strstr(text, "\nresult timeout\n"));

    scenario = "the control: on the same bridge";
    text = answer("--network " NETWORK, role);
    CHECK(strncmp(text, "ready ", 6) == 0 &&
          strstr(text, "\nresult connected\n"));

    /* The sender has an address there, and says that it is ready. */
    scenario = "a sender whose next hop answers nobody";
    run("docker network create -o com.docker.network.bridge.inhibit_ipv4=true "
        DEAD_NETWORK);
    text = answer("--network " DEAD_NETWORK, role);
    printf("  next hop dead: %s", strchr(text, '\n') ? strchr(text, '\n') + 1
                                                     : text);
    CHECK(strncmp(text, "ready ", 6) == 0 && strstr(text, "result failed\n") &&
          !strstr(text, "result timeout"));

    scenario = "without a network";
    run("docker create --name " PREFIX "once --network none " HELPER_OPTIONS
        IMAGE " %s", role);
    int fd = attached_start(PREFIX "once");
    char nothing[256] = "";
    hear(fd, nothing, sizeof(nothing), 100);
    CHECK(strstr(nothing, "no network has an IPv4 address") &&
          !strstr(nothing, "ready") && !strstr(nothing, "result"));
    CHECK(strcmp(run("docker wait " PREFIX "once"), "1") == 0);
    close(fd);
    run("docker rm -f " PREFIX "once");

    /* What the host must not take for a barrier: nobody was there. */
    scenario = "a receiver that is gone";
    run("docker stop -t 30 " PREFIX "receive");
    CHECK(strcmp(run("docker inspect -f '{{.State.ExitCode}}' " PREFIX
                     "receive"), "0") == 0);
    close(receiver);
    run("docker rm -f " PREFIX "receive");
    text = answer("--network " NETWORK, role);
    printf("  nobody there, same bridge: %s\n",
           strchr(text, '\n') ? strchr(text, '\n') + 1 : text);
    CHECK(!strstr(text, "result connected"));
}

static int in_container(int argc, char **argv)
{
    if (argc == 3 && strcmp(argv[1], "service") == 0) {
        uint16_t port = (uint16_t)atoi(argv[2]);
        int listener = bind_loopback(&port);
        if (listen(listener, 1024) != 0)
            return 2;
        serve(listener);
    }
    if (argc == 7 && strcmp(argv[1], "app") == 0) {
        struct addrinfo hints = { .ai_family = AF_INET,
                                  .ai_socktype = SOCK_STREAM };
        struct addrinfo *found;
        if (getaddrinfo(argv[2], NULL, &hints, &found) != 0)
            return 2;
        struct app_result r = run_app(
            ((struct sockaddr_in *)(void *)found->ai_addr)->sin_addr,
            (uint16_t)atoi(argv[3]), atoi(argv[4]), (size_t)atoll(argv[5]),
            atoi(argv[6]));
        printf("%d whole, %d reset, %d other\n", r.whole, r.reset, r.other);
        return 0;
    }
    fprintf(stderr, "usage: test_helper_docker HELPER\n");
    return 2;
}

int main(int argc, char **argv)
{
    signal(SIGPIPE, SIG_IGN);
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc != 2)
        return in_container(argc, argv);
    atexit(clean);
    char folder[] = "/tmp/" PREFIX "XXXXXX";
    if (!mkdtemp(folder)) {
        perror("mkdtemp");
        return 2;
    }
    clean();
    run("cp %s %s/hamn-helper", argv[1], folder);
    run("cp %s %s/test", argv[0], folder);
    run("sh -c 'tar -C %s -cf - hamn-helper test | docker import - " IMAGE "'",
        folder);
    run("rm %s/hamn-helper %s/test", folder, folder);
    rmdir(folder);
    run("docker network create " NETWORK);
    run("docker run -d --pull never --name " PREFIX "service --network " NETWORK
        " --log-driver none --entrypoint /test " IMAGE " service %d", PORT);

    test_inner();
    test_memory();
    test_stop();
    test_ports();
    test_outer();
    test_machine();
    test_routes();
    test_isolation();

    if (failures) {
        fprintf(stderr, "FAIL: %d checks with Docker failed\n", failures);
        return 1;
    }
    printf("PASS: the connection helper in containers\n");
    return 0;
}
