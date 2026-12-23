/* What is said on the connections between services (host/service/mesh.h), over
 * real sockets and with definitions in a HOME of its own.
 *
 * This thread plays the guest, the other services and, through a serial queue,
 * the owner; the mesh reads on its own thread. mesh.c is compiled into this
 * file, so that its system calls can be made to fail and its log lines be read.
 * DEADLINE_MS only turns a hang into a failure, and nothing is ordered by
 * sleeping. After every case no descriptor may be left.
 *
 * Usage: test_service_mesh [seed]. The seed is printed. */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#include "core/log.h"
#include "core/profile.h"
#include "service/launchd.h"
#include "service/mesh.h"

static int seam(void);
static void seam_logmsg(const char *format, ...)
    __attribute__((format(printf, 1, 2)));

/* A filter is only ever removed from a descriptor that has one, which cannot
 * fail. */
static int seam_kevent(int queue, const struct kevent *changes, int count,
                       struct kevent *events, int event_count,
                       const struct timespec *timeout)
{
    if (count && changes->filter == EVFILT_READ && (changes->flags & EV_ADD) &&
        seam())
        return -1;
    return kevent(queue, changes, count, events, event_count, timeout);
}

/* Every call that can fail in the field, counted in one row. */
#define calloc(count, size) (seam() ? NULL : calloc(count, size))
#define socket(...) (seam() ? -1 : socket(__VA_ARGS__))
#define connect(...) (seam() ? -1 : connect(__VA_ARGS__))
#define write(...) (seam() ? -1 : write(__VA_ARGS__))
#define fcntl(...) (seam() ? -1 : fcntl(__VA_ARGS__))
#define setsockopt(...) (seam() ? -1 : setsockopt(__VA_ARGS__))
#define kevent(...) seam_kevent(__VA_ARGS__)
#define logmsg seam_logmsg
#include "../../host/service/mesh.c"
#undef calloc
#undef socket
#undef connect
#undef write
#undef fcntl
#undef setsockopt
#undef kevent
#undef logmsg

#define DEADLINE_MS 20000
#define DESCRIPTORS 2048

static char root[PATH_MAX];
/* Log lines come on the owner's queue; read them after a dispatch_sync. */
static char logged[1 << 16];
static unsigned log_lines;
static const char *test_case = "set up";

static void remove_tree(const char *path)
{
    DIR *directory = opendir(path);
    struct dirent *entry;
    while (directory && (entry = readdir(directory))) {
        char inner[PATH_MAX];
        if (strcmp(entry->d_name, ".") == 0 || strcmp(entry->d_name, "..") == 0)
            continue;
        snprintf(inner, sizeof(inner), "%s/%s", path, entry->d_name);
        if (entry->d_type == DT_DIR)
            remove_tree(inner);
        else
            unlink(inner);
    }
    if (directory)
        closedir(directory);
    rmdir(path);
}

static void fail_at(int line, const char *what)
{
    fprintf(stderr, "log:\n%sFAIL: %s:%d (%s): %s (errno %d)\n", logged,
            __FILE__, line, test_case, what, errno);
    remove_tree(root);
    exit(1);
}
#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition))                                                    \
            fail_at(__LINE__, #condition);                                   \
    } while (0)

/* ---- Seams ---- */

static atomic_int fail_in; /* 1: the next call fails; 0: none */
static atomic_int failed;

static int seam(void)
{
    int left = atomic_load(&fail_in);
    while (left > 0)
        if (atomic_compare_exchange_weak(&fail_in, &left, left - 1)) {
            if (left != 1)
                return 0;
            atomic_store(&failed, 1);
            errno = ENOBUFS;
            return 1;
        }
    return 0;
}

static void seam_logmsg(const char *format, ...)
{
    size_t used = strlen(logged);
    va_list arguments;
    va_start(arguments, format);
    int length = vsnprintf(logged + used, sizeof(logged) - used, format,
                           arguments);
    va_end(arguments);
    CHECK(length > 0 && used + (size_t)length + 1 < sizeof(logged));
    strcat(logged, "\n");
    log_lines++;
}

/* ---- Sockets ---- */

static int64_t clock_ms(void)
{
    return (int64_t)(clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000);
}

static int readable(int fd, int64_t milliseconds)
{
    struct pollfd wait = {.fd = fd, .events = POLLIN};
    int64_t end = clock_ms() + milliseconds;
    for (;;) {
        int64_t left = end - clock_ms();
        int count = poll(&wait, 1, left > 0 ? (int)left : 0);
        if (count >= 0 || errno != EINTR)
            return count > 0;
    }
}

/* Whether fd has exactly text to read, and with ends then its end too. */
static int reads(int fd, const char *text, int ends)
{
    char got[1024];
    size_t used = 0, want = strlen(text);
    while (used < want) {
        ssize_t count = readable(fd, DEADLINE_MS)
                            ? read(fd, got + used, want - used) : -1;
        if (count <= 0) {
            fprintf(stderr, "wanted %s, got %.*s\n", text, (int)used, got);
            return 0;
        }
        used += (size_t)count;
    }
    if (memcmp(got, text, want) != 0) {
        fprintf(stderr, "wanted %s, got %.*s\n", text, (int)used, got);
        return 0;
    }
    if (ends)
        return readable(fd, DEADLINE_MS) && read(fd, got, 1) == 0;
    return !readable(fd, 0);
}

static void says(int fd, const void *bytes, size_t length)
{
    CHECK(write(fd, bytes, length) == (ssize_t)length);
}

static void say(int fd, const char *text)
{
    says(fd, text, strlen(text));
}

/* [0] is ours and [1] for the mesh. */
static void make_pair(int pair[2])
{
    int one = 1;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0);
    CHECK(setsockopt(pair[0], SOL_SOCKET, SO_NOSIGPIPE, &one,
                     sizeof(one)) == 0);
}

static int count_descriptors(void)
{
    int count = 0;
    for (int fd = 0; fd < DESCRIPTORS; fd++)
        count += fcntl(fd, F_GETFD) >= 0;
    return count;
}

/* ---- Services ---- */

static const char *service_path(const char *name, const char *file)
{
    static char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/.hamn/%s/%s", root, name, file);
    return path;
}

static void make_service(const char *name, const char *connects)
{
    char text[1024];
    snprintf(text, sizeof(text),
             "kind: Service\nimage: {profile: default, reference: a}\n"
             "port: 80\ncpus: 1\nmemoryMiB: 256\nrootGiB: 1\nconnects: [%s]\n"
             "stored: {imageId: 'sha256:%064d', rootDisk: root-1.img}\n",
             connects, 0);
    CHECK(mkdir(service_path(name, ""), 0700) == 0);
    int fd = open(service_path(name, "config.yaml"),
                  O_WRONLY | O_CREAT | O_EXCL, 0600);
    CHECK(fd >= 0);
    say(fd, text);
    close(fd);
}

/* What launchd does for a registered service. */
static int listen_as(const char *name, int backlog)
{
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    const char *path = service_path(name, "mesh.sock");
    CHECK(strlen(path) < sizeof(address.sun_path));
    strcpy(address.sun_path, path);
    unlink(path);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(fd >= 0 && bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0 &&
          listen(fd, backlog) == 0);
    return fd;
}

/* The next connection to a service, whose first line is taken and checked. */
static int accept_one(int listener)
{
    int one = 1;
    CHECK(readable(listener, DEADLINE_MS));
    int fd = accept(listener, NULL, NULL);
    CHECK(fd >= 0);
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof(one));
    return fd;
}

static int accept_from_web(int listener)
{
    int fd = accept_one(listener);
    CHECK(reads(fd, "{\"from\":\"web\"}\n", 0));
    return fd;
}

/* ---- The owner ---- */

enum happening { WAIT_BEGINS, WAIT_ENDS, OUTGOING, INCOMING };

struct news_item {
    enum happening what;
    int guest, other;
    struct service_relay_meter *meter;
};

struct owner {
    dispatch_queue_t queue;
    struct service_mesh *mesh;
    pthread_mutex_t lock;
    pthread_cond_t changed;
    struct news_item items[4096];
    unsigned count, taken;
    int waiting; /* begun and not ended */
    int cancels_in_callback;
    int cancels_at_wait_end;
    int speaks_at_wait_end; /* a guest's end, or -1 */
    struct service_mesh_cancelled cancelled;
    int descriptors;
};

static struct owner owner;
static uint64_t base_seed;

static void note(enum happening what, int guest, int other,
                 struct service_relay_meter *meter)
{
    pthread_mutex_lock(&owner.lock);
    CHECK(owner.count < sizeof(owner.items) / sizeof(owner.items[0]));
    owner.items[owner.count++] = (struct news_item){what, guest, other, meter};
    pthread_cond_broadcast(&owner.changed);
    pthread_mutex_unlock(&owner.lock);
}

static void on_wait(void *context, int waiting)
{
    CHECK(context == &owner);
    owner.waiting += waiting ? 1 : -1;
    CHECK(owner.waiting >= 0);
    note(waiting ? WAIT_BEGINS : WAIT_ENDS, -1, -1, NULL);
    if (!waiting && owner.speaks_at_wait_end >= 0) {
        /* The mesh's thread has seen it when it has closed the other end. */
        say(owner.speaks_at_wait_end, "early");
        CHECK(reads(owner.speaks_at_wait_end, "", 1));
        owner.speaks_at_wait_end = -1;
    }
    if (owner.cancels_in_callback || (!waiting && owner.cancels_at_wait_end)) {
        owner.cancels_in_callback = owner.cancels_at_wait_end = 0;
        owner.cancelled = service_mesh_cancel_all(owner.mesh);
    }
}

static void on_outgoing(void *context, int guest, int target,
                        struct service_relay_meter *meter)
{
    CHECK(context == &owner);
    note(OUTGOING, guest, target, meter);
}

static void on_incoming(void *context, int fd,
                        struct service_relay_meter *meter)
{
    CHECK(context == &owner && (fd >= 0) == (meter != NULL));
    note(INCOMING, fd, -1, meter);
}

static struct news_item next_news(void)
{
    struct timespec end;
    clock_gettime(CLOCK_REALTIME, &end);
    end.tv_sec += DEADLINE_MS / 1000;
    pthread_mutex_lock(&owner.lock);
    while (owner.taken == owner.count)
        CHECK(pthread_cond_timedwait(&owner.changed, &owner.lock, &end) == 0);
    struct news_item item = owner.items[owner.taken++];
    pthread_mutex_unlock(&owner.lock);
    return item;
}

static int has_news(void)
{
    pthread_mutex_lock(&owner.lock);
    int has = owner.taken < owner.count;
    pthread_mutex_unlock(&owner.lock);
    return has;
}

static void expect(enum happening what)
{
    CHECK(next_news().what == what);
}

#define ON_QUEUE(...) dispatch_sync(owner.queue, ^{ __VA_ARGS__; })

/* Waits until the mesh is done with what it has read, and its news and log
 * lines are there: it holds its lock from the one to the other. */
static void settle(void)
{
    ON_QUEUE(service_mesh_held(owner.mesh));
    ON_QUEUE((void)0);
}

/* No news is left, on its way or missed. */
static void expect_quiet(void)
{
    settle();
    CHECK(owner.taken == owner.count);
}

static void set_up_named(const char *name, const char *test,
                         struct service_mesh_limits limits)
{
    static char *names[] = {"db", "store"};
    const struct service_list connects = {names, 2};
    const struct service_mesh_events events = {on_wait, on_outgoing,
                                               on_incoming, &owner};
    test_case = test;
    logged[0] = '\0';
    log_lines = 0;
    memset(&owner, 0, sizeof(owner));
    owner.speaks_at_wait_end = -1;
    pthread_mutex_init(&owner.lock, NULL);
    pthread_cond_init(&owner.changed, NULL);
    owner.descriptors = count_descriptors();
    owner.queue = dispatch_queue_create("owner", NULL);
    CHECK(service_mesh_create(name, &connects, owner.queue, &events, &limits,
                              &owner.mesh) == 0);
}

static const struct service_mesh_limits patient = {
    .line_ms = DEADLINE_MS, .answer_ms = DEADLINE_MS };

static void set_up(const char *test)
{
    set_up_named("web", test, patient);
}

/* Every slot is back, and once the mesh is gone every descriptor too. */
static void tear_down(void)
{
    expect_quiet();
    for (int i = 0; i < 2; i++)
        CHECK(atomic_load(&owner.mesh->targets[i].meter.used) == 0);
    for (struct sender *s = owner.mesh->senders; s; s = s->next)
        CHECK(atomic_load(&s->meter.used) == 0);
    CHECK(service_mesh_held(owner.mesh) == 0 && owner.waiting == 0);
    ON_QUEUE(service_mesh_destroy(owner.mesh));
    ON_QUEUE((void)0); /* the mesh is freed there */
    dispatch_release(owner.queue);
    CHECK(count_descriptors() == owner.descriptors);
    pthread_cond_destroy(&owner.changed);
    pthread_mutex_destroy(&owner.lock);
}

/* A connection of the guest to port 1026 that sends text; our end. */
static int ask_beside(const char *text, unsigned others)
{
    int pair[2];
    make_pair(pair);
    say(pair[0], text);
    const int theirs = pair[1];
    ON_QUEUE(service_mesh_outgoing(owner.mesh, theirs, others));
    return pair[0];
}

static int ask(const char *text)
{
    return ask_beside(text, 0);
}

static int come(const char *text)
{
    int pair[2];
    make_pair(pair);
    say(pair[0], text);
    const int theirs = pair[1];
    ON_QUEUE(service_mesh_incoming(owner.mesh, theirs));
    return pair[0];
}

static void give_back(struct news_item item)
{
    close(item.guest);
    if (item.other >= 0)
        close(item.other);
    service_relay_slot_give(item.meter);
}

static cJSON *observe(void)
{
    __block cJSON *reply = cJSON_CreateObject();
    ON_QUEUE(CHECK(service_mesh_observe(owner.mesh, reply) == 0));
    return reply;
}

static int number(const cJSON *entry, const char *key)
{
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(entry, key);
    CHECK(cJSON_IsNumber(item));
    return item->valueint;
}

/* The numbers of target i; failure NULL for none. */
static void expect_counts(int i, int open, int total, int failures,
                          const char *failure)
{
    cJSON *reply = observe();
    const cJSON *entry = cJSON_GetArrayItem(
        cJSON_GetObjectItemCaseSensitive(reply, "connects"), i);
    const cJSON *last = cJSON_GetObjectItemCaseSensitive(entry, "lastFailure");
    CHECK(number(entry, "open") == open && number(entry, "total") == total &&
          number(entry, "failed") == failures);
    CHECK(failure ? cJSON_IsString(last) &&
                        strcmp(last->valuestring, failure) == 0
                  : cJSON_IsNull(last));
    cJSON_Delete(reply);
}

/* ---- The decision ---- */

static uint32_t state;

static uint32_t next_random(uint32_t below)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state % below;
}

static int decide(const char *line, size_t length, const unsigned *open,
                  enum service_relay_reason *reason)
{
    static char *names[] = {"db", "store", "a_B-9"};
    const struct service_list connects = {names, 3};
    /* Its own block, so that a sanitizer sees a read past the end. */
    char *exact = malloc(length ? length : 1);
    CHECK(exact);
    memcpy(exact, line, length);
    int index = service_mesh_decide(exact, length, &connects, open, reason);
    free(exact);
    return index;
}

static void test_decision(void)
{
    static const char *const valid[] = {"{\"connect\":\"db\"}",
                                        "{\"connect\":\"store\"}",
                                        "{\"connect\":\"a_B-9\"}"};
    static const char *const refused[] = {
        "", "{", "{}", "\"db\"", "db", "{\"connect\":\"\"}",
        "{\"connect\":\"web\"}", "{\"connect\":\"DB\"}",
        "{\"connect\":\"dbx\"}", "{\"connect\":\"d\"}",
        "{\"connect\": \"db\"}", " {\"connect\":\"db\"}",
        "{\"connect\":\"db\"} ", "{\"connect\":\"db\"}\r",
        "{\"connect\":\"db\",\"connect\":\"db\"}", "{\"Connect\":\"db\"}",
        "{\"connect\":\"d\\u0062\"}", "{\"connect\":\"../db\"}",
        "{\"connect\":\"db/../db\"}", "{\"connect\":\"db", "{\"connect\":\"\"",
        "{\"connect\":\"}", "{\"connect\":db}", "{\"from\":\"db\"}",
        "{\"connect\":[\"db\"]}", "{\"connect\":\"localhost\"}",
        "{\"connect\":\"169.254.77.2\"}",
    };
    unsigned open[3] = {0};
    enum service_relay_reason reason;
    test_case = "decision";
    for (int i = 0; i < 3; i++) {
        CHECK(decide(valid[i], strlen(valid[i]), open, &reason) == i);
        open[i] = SERVICE_MESH_TARGET_CONNECTIONS - 1;
        CHECK(decide(valid[i], strlen(valid[i]), open, &reason) == i);
        open[i]++;
        CHECK(decide(valid[i], strlen(valid[i]), open, &reason) == -1 &&
              reason == SERVICE_RELAY_BUSY);
        /* The other targets do not care. */
        int other = (i + 1) % 3;
        CHECK(decide(valid[other], strlen(valid[other]), open, &reason) == other);
        open[i] = 0;
    }
    for (size_t i = 0; i < sizeof(refused) / sizeof(refused[0]); i++) {
        reason = SERVICE_RELAY_BUSY;
        CHECK(decide(refused[i], strlen(refused[i]), open, &reason) == -1 &&
              reason == SERVICE_RELAY_NOT_ALLOWED);
    }
    CHECK(decide("{\"connect\":\"db\0x\"}", 18, open, &reason) == -1);
    /* The longest name there is, and one more. */
    char line[128];
    for (int length = 63; length <= 64; length++) {
        char name[65];
        memset(name, 'n', sizeof(name));
        name[length] = '\0';
        char *names[] = {name};
        const struct service_list connects = {names, 1};
        int size = snprintf(line, sizeof(line), "{\"connect\":\"%s\"}", name);
        CHECK(service_mesh_decide(line, (size_t)size, &connects, open,
                                  &reason) == (length == 63 ? 0 : -1));
    }
    /* Only the one spelling of a name in the list may ever pass. */
    for (int round = 0; round < 200000; round++) {
        char text[64];
        size_t length = strlen(valid[round % 3]);
        memcpy(text, valid[round % 3], length);
        for (uint32_t edits = next_random(4); edits > 0; edits--) {
            uint32_t at = next_random((uint32_t)length + 1);
            uint32_t kind = next_random(3);
            char byte = (char)next_random(256);
            if (kind == 0 && at < length) {
                text[at] = byte;
            } else if (kind == 1 && at < length) {
                memmove(text + at, text + at + 1, length - at - 1);
                length--;
            } else if (length < sizeof(text)) {
                memmove(text + at + 1, text + at, length - at);
                text[at] = byte;
                length++;
            }
        }
        int want = -1;
        for (int i = 0; i < 3; i++)
            if (length == strlen(valid[i]) && memcmp(text, valid[i], length) == 0)
                want = i;
        CHECK(decide(text, length, open, &reason) == want);
    }
}

/* ---- Outgoing ---- */

static void test_served(void)
{
    set_up("a connection that is served");
    int db = listen_as("db", 8);
    int guest = ask("{\"connect\":\"db\"}\n");
    int target = accept_from_web(db);
    expect(WAIT_BEGINS);
    CHECK(service_mesh_held(owner.mesh) == 1);
    CHECK(!readable(guest, 0)); /* nothing before the target answered */
    expect_counts(0, 1, 1, 0, NULL);
    /* In pieces, and the target speaks at once. */
    say(target, "{\"ok\":");
    say(target, "true}\nHELLO\n{\"ok\":false}\n");
    expect(WAIT_ENDS);
    struct news_item item = next_news();
    CHECK(item.what == OUTGOING && item.meter->limit == 64);
    CHECK(reads(guest, "{\"ok\":true}\n", 0));
    CHECK(reads(item.other, "HELLO\n{\"ok\":false}\n", 0));
    /* What the guest sends now is the owner's. */
    say(guest, "frames");
    CHECK(reads(item.guest, "frames", 0));
    CHECK(service_mesh_held(owner.mesh) == 0);
    CHECK(fcntl(item.guest, F_GETFD) == FD_CLOEXEC &&
          fcntl(item.other, F_GETFD) == FD_CLOEXEC);
    expect_quiet();
    expect_counts(0, 1, 1, 0, NULL);
    give_back(item);
    expect_counts(0, 0, 1, 0, NULL);
    expect_counts(1, 0, 0, 0, NULL);
    CHECK(log_lines == 0);
    close(guest);
    close(target);
    close(db);
    tear_down();
}

/* A target that does not serve, in every way it can. */
static void test_refusals(void)
{
    static const struct {
        const char *answer, *told;
    } cases[] = {
        {"{\"ok\":false,\"reason\":\"notAllowed\"}\n", "notAllowed"},
        {"{\"ok\":false,\"reason\":\"stopped\"}\n", "stopped"},
        {"{\"ok\":false,\"reason\":\"refused\"}\n", "refused"},
        {"{\"ok\":false,\"reason\":\"failed\"}\n", "failed"},
        {"{\"ok\":false,\"reason\":\"busy\"}\n", "busy"},
        {"{\"ok\":false,\"reason\":\"secret words\"}\n", "failed"},
        {"{\"ok\":false}\n", "failed"},
        {"{\"ok\":true} \n", "failed"},
        {"\n", "failed"},
        {"", "failed"},                 /* ends before it answers */
        {"{\"ok\":true}", "failed"},    /* dies in the middle */
    };
    char told[64], overlong[600];
    set_up("a target that refuses");
    int db = listen_as("db", 8);
    int count = (int)(sizeof(cases) / sizeof(cases[0]));
    for (int i = 0; i <= count; i++) {
        const char *want = i < count ? cases[i].told : "failed";
        int guest = ask("{\"connect\":\"db\"}\n");
        int target = accept_from_web(db);
        expect(WAIT_BEGINS);
        if (i < count) {
            say(target, cases[i].answer);
        } else {
            /* More than a line, and it goes on. */
            memset(overlong, 'x', sizeof(overlong));
            says(target, overlong, sizeof(overlong));
        }
        if (i == count - 1 || i == count - 2)
            close(target);
        snprintf(told, sizeof(told), "{\"ok\":false,\"reason\":\"%s\"}\n", want);
        CHECK(reads(guest, told, 1));
        expect(WAIT_ENDS);
        expect_quiet();
        expect_counts(0, 0, i + 1, i + 1, want);
        close(guest);
        if (i != count - 1 && i != count - 2)
            close(target);
    }
    /* One line for the target, and nothing in it that the target wrote. */
    CHECK(log_lines == 1 && !strstr(logged, "secret"));
    CHECK(strcmp(logged, "web: a connection to db was refused: notAllowed: "
                         "it answered so\n") == 0);
    close(db);
    tear_down();
}

/* A target that nobody serves: nothing waits, so nothing is reported. */
static void test_absent(void)
{
    set_up("a target that is not there");
    static const char stopped[] = "{\"ok\":false,\"reason\":\"stopped\"}\n";
    unlink(service_path("db", "mesh.sock"));
    int guest = ask("{\"connect\":\"db\"}\n");
    CHECK(reads(guest, stopped, 1));
    close(guest);
    close(listen_as("db", 1)); /* the socket stays, as after a bootout */
    guest = ask("{\"connect\":\"db\"}\n");
    CHECK(reads(guest, stopped, 1));
    close(guest);
    expect_counts(0, 0, 2, 2, "stopped");
    unlink(service_path("db", "mesh.sock"));
    int file = open(service_path("db", "mesh.sock"), O_CREAT | O_WRONLY, 0600);
    CHECK(file >= 0);
    close(file);
    guest = ask("{\"connect\":\"db\"}\n");
    CHECK(reads(guest, "{\"ok\":false,\"reason\":\"failed\"}\n", 1));
    close(guest);
    expect_counts(0, 0, 3, 3, "failed");
    /* A profile that is gone altogether. */
    guest = ask("{\"connect\":\"store\"}\n");
    CHECK(reads(guest, stopped, 1));
    close(guest);
    expect_counts(1, 0, 1, 1, "stopped");
    settle();
    CHECK(strcmp(logged,
                 "web: a connection to db was refused: stopped: it is stopped\n"
                 "web: a connection to store was refused: stopped: it is "
                 "stopped\n") == 0);

    /* Its queue is full. macOS does not tell this from nobody listening. */
    int db = listen_as("db", 1), waiting[64], count = 0;
    for (int full = 0; !full; count += !full) {
        CHECK(count < 64);
        waiting[count] = ask("{\"connect\":\"db\"}\n");
        /* It is answered at once, or it waits. */
        while (!(full = readable(waiting[count], 1)) && !has_news())
            ;
        if (!full)
            expect(WAIT_BEGINS);
    }
    CHECK(count > 0 && reads(waiting[count], stopped, 1));
    close(waiting[count]);
    for (int i = 0; i < count; i++)
        close(waiting[i]);
    for (int i = 0; i < count; i++)
        expect(WAIT_ENDS);
    close(db);
    tear_down();
}

/* Requests that are none; nothing of them reaches a target or the log. */
static void test_malformed_requests(void)
{
    static const char refused[] = "{\"ok\":false,\"reason\":\"notAllowed\"}\n";
    static const char *const lines[] = {
        "\n", "{\"connect\":\"db\" }\n", "\x1b[31mred\n", "GET / HTTP/1.1\r\n",
        "{\"connect\":\"../db\"}\n",
    };
    char line[SERVICE_MESH_LINE_MAX + 2];
    set_up("requests that are none");
    int db = listen_as("db", 8);
    for (size_t i = 0; i < sizeof(lines) / sizeof(lines[0]); i++) {
        int guest = ask(lines[i]);
        CHECK(reads(guest, refused, 1));
        close(guest);
    }
    /* The longest line, one byte more, and one that never ends. */
    for (size_t length = SERVICE_MESH_LINE_MAX; length < sizeof(line); length++) {
        memset(line, 'x', length);
        line[length] = '\0';
        int long_one = ask("");
        says(long_one, line, SERVICE_MESH_LINE_MAX);
        CHECK(!readable(long_one, 50)); /* still waits for the newline */
        say(long_one, length == SERVICE_MESH_LINE_MAX ? "\n" : "x");
        CHECK(reads(long_one, refused, 1));
        close(long_one);
    }
    int guest = ask("{\"conn");
    CHECK(shutdown(guest, SHUT_WR) == 0);
    CHECK(reads(guest, refused, 1));
    close(guest);
    guest = ask(""); /* asked for nothing */
    close(guest);
    CHECK(!readable(db, 0));
    /* Known by its name, but not allowed. */
    for (int i = 0; i < 100; i++) {
        guest = ask("{\"connect\":\"queue\"}\n");
        CHECK(reads(guest, refused, 1));
        close(guest);
    }
    settle();
    CHECK(strcmp(logged, "web: a connection to an unnamed service was refused: "
                         "notAllowed: the request is malformed\n") == 0);
    owner.mesh->refused_log.open_at = 1; /* the pause is over */
    guest = ask("{\"connect\":\"queue\"}\n");
    CHECK(reads(guest, refused, 1));
    close(guest);
    settle();
    CHECK(log_lines == 2);
    CHECK(strstr(logged, "web: a connection to queue was refused: notAllowed: "
                         "it is not in this service's connects "
                         "(and 107 more not logged)\n"));
    expect_counts(0, 0, 0, 0, NULL);
    close(db);
    tear_down();
}

/* A guest that speaks or leaves before it was answered frees the target. */
static void test_impatient_guest(void)
{
    set_up("a guest that does not wait");
    int db = listen_as("db", 8);
    char flood[4096];
    memset(flood, 1, sizeof(flood));
    for (int i = 0; i < 4; i++) {
        int guest = ask("{\"connect\":\"db\"}\n");
        int target = accept_from_web(db);
        expect(WAIT_BEGINS);
        if (i == 0)
            say(guest, "x");
        else if (i == 1)
            says(guest, flood, sizeof(flood));
        else if (i == 2)
            CHECK(shutdown(guest, SHUT_WR) == 0);
        else
            close(guest);
        expect(WAIT_ENDS);
        CHECK(reads(target, "", 1));
        if (i < 3) {
            CHECK(reads(guest, "", 1));
            close(guest);
        }
        close(target);
        expect_counts(0, 0, i + 1, 0, NULL);
    }
    /* In the same piece as the request. */
    int guest = ask("{\"connect\":\"db\"}\nearly");
    CHECK(reads(guest, "", 1));
    close(guest);
    int target = accept_one(db);
    CHECK(reads(target, "{\"from\":\"web\"}\n", 1));
    close(target);

    /* The answer is there and the owner is busy: the guest is read still. */
    int pair[2];
    make_pair(pair);
    const int *ends = pair;
    say(pair[0], "{\"connect\":\"db\"}\n");
    unsigned before = owner.count;
    ON_QUEUE({
        service_mesh_outgoing(owner.mesh, ends[1], 0);
        int busy_target = accept_from_web(db);
        say(busy_target, "{\"ok\":true}\n");
        /* The mesh has read it once it no longer looks at the target. */
        int64_t end = clock_ms() + DEADLINE_MS;
        int answered = 0;
        while (!answered && clock_ms() < end) {
            pthread_mutex_lock(&owner.mesh->lock);
            answered = owner.mesh->live->step == STEP_DONE;
            pthread_mutex_unlock(&owner.mesh->lock);
        }
        CHECK(answered && !readable(ends[0], 0));
        say(ends[0], "early");
        CHECK(reads(ends[0], "", 1));
        CHECK(reads(busy_target, "", 1));
        close(busy_target);
        close(ends[0]);
    });
    settle();
    /* Begun or not when it ended, it is never handed over. */
    pthread_mutex_lock(&owner.lock);
    for (unsigned i = before; i < owner.count; i++)
        CHECK(owner.items[i].what == WAIT_BEGINS ||
              owner.items[i].what == WAIT_ENDS);
    owner.taken = owner.count;
    pthread_mutex_unlock(&owner.lock);

    /* Between the end of the wait and the answer. */
    guest = ask("{\"connect\":\"db\"}\n");
    target = accept_from_web(db);
    expect(WAIT_BEGINS);
    ON_QUEUE(owner.speaks_at_wait_end = guest);
    say(target, "{\"ok\":true}\n");
    expect(WAIT_ENDS);
    CHECK(reads(target, "", 1));
    expect_quiet();
    close(guest);
    close(target);
    CHECK(log_lines == 0);
    close(db);
    tear_down();
}

static void test_deadlines(void)
{
    const struct service_mesh_limits hasty = {.line_ms = 100, .answer_ms = 150};
    set_up_named("web", "deadlines", hasty);
    int db = listen_as("db", 8);
    int64_t start = clock_ms();
    int silent = ask("{\"connect\"");
    CHECK(reads(silent, "{\"ok\":false,\"reason\":\"notAllowed\"}\n", 1));
    CHECK(clock_ms() - start >= 100);
    close(silent);
    start = clock_ms();
    int peer = come("");
    CHECK(reads(peer, "{\"ok\":false,\"reason\":\"notAllowed\"}\n", 1));
    CHECK(clock_ms() - start >= 100);
    close(peer);
    struct news_item item = next_news();
    CHECK(item.what == INCOMING && item.guest == -1);
    start = clock_ms();
    int guest = ask("{\"connect\":\"db\"}\n");
    int target = accept_from_web(db); /* accepts, and says nothing */
    CHECK(reads(guest, "{\"ok\":false,\"reason\":\"failed\"}\n", 1));
    CHECK(clock_ms() - start >= 150);
    CHECK(reads(target, "", 1));
    expect(WAIT_BEGINS);
    expect(WAIT_ENDS);
    close(target);
    close(guest);
    CHECK(strstr(logged, "db was refused: failed: it did not answer in time"));

    /* Once it is handed over, no deadline of the mesh is left. */
    guest = ask("{\"connect\":\"db\"}\n");
    target = accept_from_web(db);
    say(target, "{\"ok\":true}\n");
    do
        item = next_news();
    while (item.what != OUTGOING);
    CHECK(reads(guest, "{\"ok\":true}\n", 0));
    CHECK(!readable(guest, 400) && !readable(target, 0));
    give_back(item);
    close(guest);
    close(target);
    close(db);
    tear_down();
}

static void test_limits(void)
{
    static const char busy[] = "{\"ok\":false,\"reason\":\"busy\"}\n";
    enum { MOST = SERVICE_MESH_TARGET_CONNECTIONS };
    int guests[MOST], targets[MOST];
    set_up("limits");
    int db = listen_as("db", 100), store = listen_as("store", 8);
    for (int i = 0; i < MOST; i++) {
        guests[i] = ask("{\"connect\":\"db\"}\n");
        targets[i] = accept_from_web(db);
        expect(WAIT_BEGINS);
    }
    CHECK(service_mesh_held(owner.mesh) == MOST);
    for (int i = 0; i < 3; i++) {
        int refused = ask("{\"connect\":\"db\"}\n");
        CHECK(reads(refused, busy, 1));
        close(refused);
    }
    CHECK(!readable(db, 0));
    expect_counts(0, MOST, MOST + 3, 3, "busy");
    /* Another target has room. */
    int other = ask("{\"connect\":\"store\"}\n");
    int other_target = accept_from_web(store);
    expect(WAIT_BEGINS);
    /* Those that were there go on, and an end makes room for one. */
    struct news_item items[MOST];
    for (int i = 0; i < MOST; i++) {
        say(targets[i], "{\"ok\":true}\n");
        expect(WAIT_ENDS);
        items[i] = next_news();
        CHECK(items[i].what == OUTGOING && reads(guests[i], "{\"ok\":true}\n", 0));
    }
    int refused = ask("{\"connect\":\"db\"}\n");
    CHECK(reads(refused, busy, 1));
    close(refused);
    give_back(items[0]);
    int again = ask("{\"connect\":\"db\"}\n");
    int again_target = accept_from_web(db);
    expect(WAIT_BEGINS);
    close(again);
    expect(WAIT_ENDS);
    close(again_target);

    /* The whole VM: the owner has 197, one waits here, two more fit. */
    int more[2] = {ask_beside("", 197), ask_beside("", 197)};
    CHECK(service_mesh_held(owner.mesh) == 3);
    refused = ask_beside("", 197);
    CHECK(reads(refused, busy, 1)); /* without a request */
    close(refused);
    CHECK(!readable(more[0], 0) && !readable(more[1], 0));
    CHECK(service_mesh_held(owner.mesh) == 3);
    close(more[0]);
    close(more[1]);
    close(other);
    expect(WAIT_ENDS);
    close(other_target);
    for (int i = 0; i < MOST; i++) {
        if (i > 0)
            give_back(items[i]);
        close(guests[i]);
        close(targets[i]);
    }
    /* The mesh sees the two that left without a word on its own thread. */
    int64_t end = clock_ms() + DEADLINE_MS;
    while (service_mesh_held(owner.mesh) > 0 && clock_ms() < end)
        poll(NULL, 0, 1);
    close(db);
    close(store);
    tear_down();
}

/* ---- Incoming ---- */

static void test_incoming(void)
{
    static const char refused[] = "{\"ok\":false,\"reason\":\"notAllowed\"}\n";
    /* Not one of them connects to db: another service, one that connects to
     * something else, a Docker profile, a broken definition, a name that no
     * profile has, this service itself, and what is no request. */
    static const char *const strangers[] = {
        "{\"from\":\"store\"}\n", "{\"from\":\"docker\"}\n",
        "{\"from\":\"broken\"}\n", "{\"from\":\"nobody\"}\n",
        "{\"from\":\"db\"}\n", "{\"from\":\"../web\"}\n",
        "{\"connect\":\"web\"}\n", "{\"from\":\"web\" }\n", "\n",
    };
    set_up_named("db", "connections from other services", patient);
    for (size_t i = 0; i < sizeof(strangers) / sizeof(strangers[0]); i++) {
        int peer = come(strangers[i]);
        struct news_item item = next_news();
        CHECK(item.what == INCOMING && item.guest == -1);
        CHECK(reads(peer, refused, 1));
        close(peer);
    }
    settle();
    CHECK(strcmp(logged, "db: a connection from store was refused: notAllowed: "
                         "its definition does not connect to this service\n") == 0);
    /* One that says nothing and leaves. */
    int peer = come("");
    close(peer);
    CHECK(next_news().guest == -1);

    /* Bytes after the line are left for the relay. */
    peer = come("{\"from\":\"web\"}\nEARLY");
    struct news_item web = next_news();
    CHECK(web.what == INCOMING && web.guest >= 0);
    CHECK(reads(web.guest, "EARLY", 0));
    CHECK(service_mesh_answer_ok(web.guest) == 0);
    CHECK(reads(peer, "{\"ok\":true}\n", 0));
    int second = come("{\"from\":\"web\"}\n");
    struct news_item again = next_news();
    CHECK(again.guest >= 0 && again.meter == web.meter);
    int api = come("{\"from\":\"api\"}\n");
    struct news_item from_api = next_news();
    CHECK(from_api.guest >= 0 && from_api.meter != web.meter);

    CHECK(service_mesh_incoming_activity(owner.mesh) == 0);
    atomic_store(&web.meter->last_activity_ms, 77);
    CHECK(service_mesh_incoming_activity(owner.mesh) == 77);
    atomic_store(&from_api.meter->last_activity_ms, 78);
    CHECK(service_mesh_incoming_activity(owner.mesh) == 78);
    give_back(from_api);
    cJSON *reply = observe();
    char *text = cJSON_PrintUnformatted(
        cJSON_GetObjectItemCaseSensitive(reply, "from"));
    CHECK(text && strcmp(text, "[{\"name\":\"web\",\"open\":2}]") == 0);
    cJSON_free(text);
    cJSON_Delete(reply);

    /* Whoever left meanwhile cannot be told. */
    close(second);
    CHECK(service_mesh_answer_ok(again.guest) == -1);
    give_back(again);
    give_back(web);
    close(peer);
    close(api);
    tear_down();

    set_up_named("db", "too many connections of one service", patient);
    static struct news_item items[SERVICE_VM_CONNECTIONS];
    static int peers[SERVICE_VM_CONNECTIONS];
    for (int i = 0; i < SERVICE_VM_CONNECTIONS; i++) {
        peers[i] = come("{\"from\":\"web\"}\n");
        items[i] = next_news();
        CHECK(items[i].guest >= 0);
    }
    peer = come("{\"from\":\"web\"}\n");
    CHECK(reads(peer, "{\"ok\":false,\"reason\":\"busy\"}\n", 1));
    CHECK(next_news().guest == -1);
    close(peer);
    for (int i = 0; i < SERVICE_VM_CONNECTIONS; i++) {
        CHECK(!readable(peers[i], 0));
        give_back(items[i]);
        close(peers[i]);
    }
    tear_down();
}

/* ---- The end of a VM ---- */

static struct service_mesh_cancelled cancel(void)
{
    __block struct service_mesh_cancelled cancelled;
    ON_QUEUE(cancelled = service_mesh_cancel_all(owner.mesh));
    return cancelled;
}

static void test_cancelling(void)
{
    set_up("cancelling");
    int db = listen_as("db", 8);
    struct service_mesh_cancelled cancelled = cancel();
    CHECK(cancelled.target_waits == 0 && cancelled.incoming == 0);

    /* In every step at once: a request that is not complete, one whose target
     * is silent, a peer that said nothing; and one that the owner has. */
    int asking = ask("{\"connect\"");
    int served = ask("{\"connect\":\"db\"}\n");
    int served_target = accept_from_web(db);
    say(served_target, "{\"ok\":true}\n");
    struct news_item item;
    do
        item = next_news();
    while (item.what != OUTGOING);
    CHECK(reads(served, "{\"ok\":true}\n", 0));
    int waiting = ask("{\"connect\":\"db\"}\n");
    int target = accept_from_web(db);
    expect(WAIT_BEGINS);
    int peer = come("{\"from\"");
    CHECK(service_mesh_held(owner.mesh) == 2);
    cancelled = cancel();
    owner.waiting -= (int)cancelled.target_waits;
    CHECK(cancelled.target_waits == 1 && cancelled.incoming == 1);
    CHECK(service_mesh_held(owner.mesh) == 0);
    /* All closed when it returned, without a word. */
    CHECK(readable(asking, 0) && reads(asking, "", 1));
    CHECK(readable(waiting, 0) && reads(waiting, "", 1));
    CHECK(readable(target, 0) && reads(target, "", 1));
    CHECK(readable(peer, 0) && reads(peer, "", 1));
    CHECK(!readable(served, 0) && !readable(served_target, 0));
    give_back(item);
    int all[] = {asking, waiting, target, peer, served, served_target};
    for (int i = 0; i < 6; i++)
        close(all[i]);
    cancelled = cancel();
    CHECK(cancelled.target_waits == 0 && cancelled.incoming == 0);

    /* With outcomes that the owner has not heard of: it was busy meanwhile. */
    int out[2], in[2];
    make_pair(out);
    make_pair(in);
    const int *guest = out, *other = in;
    say(out[0], "{\"connect\":\"db\"}\n");
    say(in[0], "{\"from\":\"nobody\"}\n");
    __block struct service_mesh_cancelled unheard;
    ON_QUEUE({
        service_mesh_outgoing(owner.mesh, guest[1], 0);
        service_mesh_incoming(owner.mesh, other[1]);
        int late = accept_from_web(db);
        CHECK(reads(other[0], "{\"ok\":false,\"reason\":\"notAllowed\"}\n", 1));
        say(late, "{\"ok\":true}\n");
        unheard = service_mesh_cancel_all(owner.mesh);
        CHECK(readable(guest[0], 0) && reads(guest[0], "", 1));
        CHECK(reads(late, "", 1));
        close(late);
    });
    CHECK(unheard.target_waits == 0 && unheard.incoming == 1);
    close(out[0]);
    close(in[0]);
    expect_quiet();
    CHECK(log_lines == 0);

    /* From within a callback, with more to come. */
    int first = ask("{\"connect\"");
    ON_QUEUE(owner.cancels_in_callback = 1);
    int second = ask("{\"connect\":\"db\"}\n");
    expect(WAIT_BEGINS);
    settle();
    CHECK(owner.cancelled.target_waits == 1 && owner.cancelled.incoming == 0);
    owner.waiting = 0;
    CHECK(reads(first, "", 1) && reads(second, "", 1));
    close(first);
    close(second);
    target = accept_one(db);
    close(target);

    /* From the end of a wait whose connection was to be handed over next. */
    waiting = ask("{\"connect\":\"db\"}\n");
    target = accept_from_web(db);
    expect(WAIT_BEGINS);
    ON_QUEUE(owner.cancels_at_wait_end = 1);
    say(target, "{\"ok\":true}\n");
    expect(WAIT_ENDS);
    expect_quiet();
    CHECK(owner.cancelled.target_waits == 0 && owner.cancelled.incoming == 0);
    CHECK(reads(waiting, "", 1) && reads(target, "", 1));
    expect_counts(0, 0, 5, 0, NULL);
    close(waiting);
    close(target);

    /* The next VM starts anew. */
    waiting = ask("{\"connect\":\"db\"}\n");
    target = accept_from_web(db);
    expect(WAIT_BEGINS);
    say(target, "{\"ok\":true}\n");
    expect(WAIT_ENDS);
    item = next_news();
    CHECK(item.what == OUTGOING);
    give_back(item);
    close(waiting);
    close(target);
    /* And destroying is cancelling too. */
    waiting = ask("{\"connect\":\"db\"}\n");
    target = accept_from_web(db);
    expect(WAIT_BEGINS);
    owner.waiting = 0;
    ON_QUEUE(service_mesh_destroy(owner.mesh));
    CHECK(reads(waiting, "", 1) && reads(target, "", 1));
    ON_QUEUE((void)0); /* the mesh is freed there, after its last news */
    CHECK(owner.taken == owner.count);
    close(waiting);
    close(target);
    close(db);
    dispatch_release(owner.queue);
    CHECK(count_descriptors() == owner.descriptors);
}

/* ---- Observations ---- */

static void test_observations(void)
{
    struct timeval wall;
    set_up("observations");
    cJSON *reply = observe();
    char *text = cJSON_PrintUnformatted(reply);
    CHECK(strcmp(text, "{\"from\":[],\"connects\":["
                       "{\"name\":\"db\",\"open\":0,\"total\":0,\"failed\":0,"
                       "\"lastActivityMs\":null,\"lastFailure\":null},"
                       "{\"name\":\"store\",\"open\":0,\"total\":0,\"failed\":0,"
                       "\"lastActivityMs\":null,\"lastFailure\":null}]}") == 0);
    cJSON_free(text);
    cJSON_Delete(reply);
    atomic_store(&owner.mesh->targets[1].meter.last_activity_ms,
                 clock_gettime_nsec_np(CLOCK_MONOTONIC) / 1000000 - 60000);
    gettimeofday(&wall, NULL);
    double before = (double)wall.tv_sec * 1000 + wall.tv_usec / 1000 - 60000;
    reply = observe();
    gettimeofday(&wall, NULL);
    double after = (double)wall.tv_sec * 1000 + wall.tv_usec / 1000 - 60000;
    double when = cJSON_GetObjectItemCaseSensitive(
        cJSON_GetArrayItem(cJSON_GetObjectItemCaseSensitive(reply, "connects"),
                           1), "lastActivityMs")->valuedouble;
    CHECK(when >= before - 2 && when <= after + 2);
    cJSON_Delete(reply);
    tear_down();
}

/* What init refused by itself counts like what the mesh refuses, and may not
 * fill the log however often it is told. */
static void test_refused_in_the_guest(void)
{
    set_up("refused in the guest");
    CHECK(service_mesh_connects(owner.mesh)->count == 2 &&
          strcmp(service_mesh_connects(owner.mesh)->items[1], "store") == 0);
    ON_QUEUE(service_mesh_refused(owner.mesh, 0, 12, SERVICE_RELAY_BUSY));
    expect_counts(0, 0, 12, 12, "busy");
    expect_counts(1, 0, 0, 0, NULL);
    ON_QUEUE(service_mesh_refused(owner.mesh, 1, 1, SERVICE_RELAY_FAILED));
    CHECK(strcmp(logged,
                 "web: 12 connections to db were refused in the VM: busy\n"
                 "web: 1 connection to store was refused in the VM: "
                 "failed\n") == 0);
    int guest = ask("{\"connect\":\"db\"}\n"); /* nobody listens */
    CHECK(reads(guest, "{\"ok\":false,\"reason\":\"stopped\"}\n", 1));
    close(guest);
    expect_counts(0, 0, 13, 13, "stopped");
    for (int i = 0; i < 1000; i++)
        ON_QUEUE(service_mesh_refused(owner.mesh, 0, 1000000,
                                      SERVICE_RELAY_FAILED));
    expect_counts(0, 0, 1000000013, 1000000013, "failed");
    CHECK(log_lines == 2);
    /* The next line in the log tells how many were left out. */
    owner.mesh->targets[0].log.open_at = 0;
    ON_QUEUE(service_mesh_refused(owner.mesh, 0, 2, SERVICE_RELAY_BUSY));
    CHECK(log_lines == 3 &&
          strstr(logged, "web: 2 connections to db were refused in the VM: "
                         "busy (and 1000000001 more not logged)\n"));
    tear_down();
}

/* ---- Failing calls ---- */

static void test_faults(void)
{
    int runs = 0;
    int db = listen_as("db", 8);
    for (int nth = 1;; nth++) {
        set_up("failing calls");
        atomic_store(&failed, 0);
        atomic_store(&fail_in, nth);
        int guest = ask("{\"connect\":\"db\"}\n");
        /* Served, or told and closed; never left without an outcome. */
        struct news_item item = {.what = WAIT_ENDS};
        int target = -1, done = 0;
        struct pollfd wait[2] = {{.fd = db, .events = POLLIN},
                                 {.fd = guest, .events = POLLIN}};
        while (!done) {
            CHECK(poll(wait, 2, DEADLINE_MS) > 0);
            if (wait[1].revents) {
                done = 1;
            } else if (target < 0) {
                target = accept(db, NULL, NULL);
                CHECK(target >= 0);
                int one = 1;
                if (setsockopt(target, SOL_SOCKET, SO_NOSIGPIPE, &one,
                               sizeof(one)) == 0)
                    (void)!write(target, "{\"ok\":true}\n", 12);
                wait[0].fd = -1;
            }
        }
        settle();
        char got[64] = "";
        ssize_t count = read(guest, got, sizeof(got) - 1);
        int served = 0;
        while (owner.taken < owner.count) {
            item = next_news();
            served |= item.what == OUTGOING;
        }
        CHECK(served == (count > 0 && strcmp(got, "{\"ok\":true}\n") == 0));
        if (served)
            give_back(item);
        else
            CHECK(count == 0 || strstr(got, "\"failed\""));
        CHECK(served || atomic_load(&failed));
        close(guest);
        if (target >= 0)
            close(target);
        while ((target = readable(db, 0) ? accept(db, NULL, NULL) : -1) >= 0)
            close(target);

        int peer = come("{\"from\":\"nobody\"}\n");
        item = next_news();
        CHECK(item.what == INCOMING && item.guest == -1);
        close(peer);
        int finished = !atomic_load(&failed);
        atomic_store(&fail_in, 0);
        tear_down();
        runs++;
        if (finished)
            break;
    }
    CHECK(runs > 15); /* or the seams are not in place */
    close(db);

    /* A mesh that cannot be made leaves nothing. */
    static char *names[] = {"db"};
    const struct service_list connects = {names, 1};
    const struct service_mesh_events events = {on_wait, on_outgoing,
                                               on_incoming, &owner};
    dispatch_queue_t queue = dispatch_queue_create("none", NULL);
    int before = count_descriptors();
    int made = 0;
    for (int nth = 1; !made; nth++) {
        struct service_mesh *mesh;
        atomic_store(&fail_in, nth);
        errno = 0;
        made = service_mesh_create("web", &connects, queue, &events, &patient,
                                   &mesh) == 0;
        atomic_store(&fail_in, 0);
        CHECK(made ? mesh != NULL : mesh == NULL && errno == ENOBUFS);
        if (made)
            dispatch_sync(queue, ^{ service_mesh_destroy(mesh); });
        dispatch_sync(queue, ^{});
        CHECK(count_descriptors() == before);
        CHECK(made ? nth > 4 : 1);
    }
    char *home = strdup(getenv("HOME")), deep[PATH_MAX];
    CHECK(home);
    snprintf(deep, sizeof(deep), "%s/%0100d", root, 0);
    CHECK(mkdir(deep, 0700) == 0);
    setenv("HOME", deep, 1);
    snprintf(deep + strlen(deep), sizeof(deep) - strlen(deep), "/.hamn");
    CHECK(mkdir(deep, 0700) == 0);
    struct service_mesh *mesh;
    CHECK(service_mesh_create("web", &connects, queue, &events, &patient,
                              &mesh) == -1 && errno == ENAMETOOLONG && !mesh);
    setenv("HOME", home, 1);
    free(home);
    dispatch_release(queue);
}

/* ---- Everything at once ---- */

/* Many connections in random steps, with VMs that end in between. Whatever
 * happens, each wait that began ends or is handed over, each peer has one
 * outcome, and what the guest is told is what the target answered. */
static void test_random(int rounds)
{
    enum { MOST = 40 };
    static const char *const answers[] = {
        "{\"ok\":true}\n", "{\"ok\":false,\"reason\":\"busy\"}\n",
        "{\"ok\":false,\"reason\":\"refused\"}\n", "nonsense\n", "",
    };
    static const char *const requests[] = {
        "{\"connect\":\"db\"}\n", "{\"connect\":\"store\"}\n",
        "{\"connect\":\"queue\"}\n", "\x7f\x00{\n",
    };
    set_up("random steps");
    int listeners[2] = {listen_as("db", 100), listen_as("store", 100)};
    unsigned cancelled_waits = 0, cancelled_peers = 0, peers = 0;
    unsigned outcomes = 0, served = 0;
    for (int round = 0; round < rounds; round++) {
        int guests[MOST], targets[2 * MOST], target_count = 0;
        const char *left[MOST];
        for (int i = 0; i < MOST; i++)
            guests[i] = -1;
        int steps = 150 + (int)next_random(100);
        while (steps-- > 0) {
            int i = (int)next_random(MOST);
            uint32_t what = next_random(100);
            if (guests[i] < 0) {
                int peer = next_random(4) == 0;
                left[i] = peer ? (next_random(2) ? "{\"from\":\"web\"}\n"
                                                 : "{\"from\":\"store\"}\n")
                               : requests[next_random(4)];
                guests[i] = peer ? come("") : ask("");
                peers += (unsigned)peer;
            } else if (what < 60 && *left[i]) {
                size_t length = 1 + next_random((uint32_t)strlen(left[i]));
                (void)!write(guests[i], left[i], length);
                left[i] += length;
            } else if (what < 70) {
                close(guests[i]);
                guests[i] = -1;
            } else if (what < 73) {
                (void)!write(guests[i], "early", 5);
            } else if (what < 75) {
                struct service_mesh_cancelled now = cancel();
                cancelled_waits += now.target_waits;
                cancelled_peers += now.incoming;
            } else {
                int which = (int)next_random(2);
                int fd = target_count < 2 * MOST && readable(listeners[which], 0)
                             ? accept(listeners[which], NULL, NULL) : -1;
                int one = 1;
                if (fd >= 0 && setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one,
                                          sizeof(one)) != 0) {
                    close(fd); /* the mesh has left; writing would signal */
                } else if (fd >= 0) {
                    targets[target_count++] = fd;
                } else if (target_count > 0) {
                    fd = targets[--target_count];
                    const char *answer = answers[next_random(5)];
                    (void)!write(fd, answer, strlen(answer));
                    close(fd);
                }
            }
            /* What the owner got goes back at once. */
            pthread_mutex_lock(&owner.lock);
            while (owner.taken < owner.count) {
                struct news_item item = owner.items[owner.taken++];
                outcomes += item.what == INCOMING;
                served += item.what == OUTGOING;
                if (item.guest >= 0)
                    give_back(item);
            }
            owner.taken = owner.count = 0;
            pthread_mutex_unlock(&owner.lock);
        }
        struct service_mesh_cancelled last = cancel();
        cancelled_waits += last.target_waits;
        cancelled_peers += last.incoming;
        for (int i = 0; i < MOST; i++)
            if (guests[i] >= 0)
                close(guests[i]);
        while (target_count > 0)
            close(targets[--target_count]);
        for (int i = 0; i < 2; i++)
            for (int fd; readable(listeners[i], 0); close(fd))
                CHECK((fd = accept(listeners[i], NULL, NULL)) >= 0);
        settle();
        while (owner.taken < owner.count) {
            struct news_item item = next_news();
            outcomes += item.what == INCOMING;
            served += item.what == OUTGOING;
            if (item.guest >= 0)
                give_back(item);
        }
        owner.taken = owner.count = 0;
        CHECK(owner.waiting == (int)cancelled_waits);
        CHECK(outcomes + cancelled_peers == peers);
        for (int i = 0; i < 2; i++)
            CHECK(atomic_load(&owner.mesh->targets[i].meter.used) == 0);
    }
    CHECK(rounds < 20 || (served > 0 && cancelled_waits > 0 &&
                          cancelled_peers > 0));
    owner.waiting = 0;
    close(listeners[0]);
    close(listeners[1]);
    tear_down();
}

int main(int argc, char **argv)
{
    struct rlimit files = {DESCRIPTORS, DESCRIPTORS};
    base_seed = argc > 1 ? strtoull(argv[1], NULL, 0) : arc4random();
    state = (uint32_t)base_seed | 1;
    printf("test_service_mesh: seed %" PRIu64 "\n", base_seed);
    fflush(stdout);
    char directory[] = "/tmp/hamn-mesh.XXXXXX";
    CHECK(mkdtemp(directory) && realpath(directory, root));
    CHECK(setrlimit(RLIMIT_NOFILE, &files) == 0);
    CHECK(setenv("HOME", root, 1) == 0);
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/.hamn", root);
    CHECK(mkdir(path, 0700) == 0);
    make_service("web", "db, store");
    make_service("api", "db");
    make_service("db", "");
    make_service("store", "");
    make_service("broken", "[");
    CHECK(mkdir(service_path("docker", ""), 0700) == 0);
    int fd = open(service_path("docker", "config.yaml"), O_CREAT | O_WRONLY,
                  0600);
    CHECK(fd >= 0);
    say(fd, "cpus: 2\nmemoryMiB: 2048\ndiskGiB: 20\n");
    close(fd);

    /* libdispatch keeps descriptors of its own once it is used. */
    set_up("warm up");
    ON_QUEUE(service_mesh_destroy(owner.mesh));
    ON_QUEUE((void)0);
    dispatch_release(owner.queue);

    test_decision();
    test_served();
    test_absent();
    test_refusals();
    test_malformed_requests();
    test_impatient_guest();
    test_deadlines();
    test_limits();
    test_incoming();
    test_cancelling();
    test_observations();
    test_refused_in_the_guest();
    test_faults();
    test_random(200);
    remove_tree(root);
    puts("test_service_mesh: ok");
    return 0;
}
