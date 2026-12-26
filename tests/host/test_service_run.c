/* The process of a service (cmd_service_run.c, service/run*.c) against a VM
 * that this test plays: every step of a wake, a sleep and a stop, with a
 * failure, SIGTERM and SIGKILL at each of them, and what is left behind.
 *
 * The test is launchd and the VM. It holds the listening sockets, starts the
 * process as `hamn service-run` (this executable, which has that name because
 * core/lifecycle.h asks for it), and talks with the fakes in that process over
 * a socket pair: each call of Virtualization.framework, launchd, admission and
 * the boot kit is reported there and answered from here. Locks, files, control
 * socket, consoles, relay and mesh are the real ones. So a case waits for what
 * happens, with a deadline only for a failure, and not for time.
 *
 * Makefile: cmd_service_run.c and run*.c are compiled a second time with the
 * functions below renamed to fake_*, an idle second of 20 ms and shorter waits. */
#include <IOKit/IOMessage.h>
#include <IOKit/pwr_mgt/IOPMLib.h>
#include <arpa/inet.h>
#include <assert.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <mach-o/dyld.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "cli.h"
#include "core/admission.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "service/bootkit.h"
#include "service/frame.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/machine.h"
#include "service/mesh.h"
#include "service/record.h"
#include "service/run_guest.h"
#include "util/fs.h"
#include "util/proc.h"
#include "vmrun/ctlsock.h"
#include "vmrun/owner.h"
#include "vz/vz_shim.h"

#define FAILURE_DEADLINE_MS 20000
#define SECRET "s3cret-value-of-a-variable"

/* What the fakes do, as bits; the test may change them at any time. */
enum {
    FAIL_SOCKETS = 1 << 0,
    FAIL_IMAGE = 1 << 1,
    FAIL_KIT = 1 << 2,
    HOLD_KIT = 1 << 3, /* the worker stays in PREPARE */
    REFUSE = 1 << 4,
    FAIL_ADMIT = 1 << 5,
    HOLD_ADMIT = 1 << 6,
    FAIL_IDENTITY = 1 << 7,
    HOLD_IDENTITY = 1 << 8,
    FAIL_CREATE = 1 << 9,
    FAIL_CONTROL = 1 << 10,
    FAIL_LISTEN = 1 << 11,
    FAIL_RECORD = 1 << 12,
    HOLD_RECORD = 1 << 13,
};

/* Over the socket pair, with at most one descriptor.
 * From the fakes: T the sockets are taken (not listed in process.seen; stop
 * signals are caught from here on), P the boot kit is asked for, A admission, I the identity
 * files are written, N the result is written, C a VM is created (value: its
 * cpus), S started, D connected to (value: which one; the guest's end), F
 * forced off, R released, U the registration ends, K a descriptor arrived.
 * To them: m value is the new set of bits, s the VM started, e it did not, o
 * it is off, x off with an error, f the answer to F with off, c a connection
 * to port 1024 and 6 to 1026 (the host's end), d and n the connection that was
 * asked for as value is made or refused, b the kernel panics, with the secret
 * in its reason for value 1, and for value 2 it ends within that; w the Mac woke.
 *
 * Who sends a descriptor keeps its own copy until it has arrived: macOS shuts
 * down a Unix socket that is only on its way when another one is closed. */
struct message {
    char kind;
    int value;
};

static void send_message(int channel, char kind, int value, int fd)
{
    struct message message = { kind, value };
    struct iovec part = { &message, sizeof(message) };
    union {
        struct cmsghdr header;
        char space[CMSG_SPACE(sizeof(int))];
    } control;
    struct msghdr header = { .msg_iov = &part, .msg_iovlen = 1 };
    if (fd >= 0) {
        header.msg_control = &control;
        header.msg_controllen = sizeof(control);
        *CMSG_FIRSTHDR(&header) = (struct cmsghdr){
            CMSG_LEN(sizeof(int)), SOL_SOCKET, SCM_RIGHTS };
        memcpy(CMSG_DATA(CMSG_FIRSTHDR(&header)), &fd, sizeof(fd));
    }
    /* The other end may be gone; whoever waits for it finds that out. */
    while (sendmsg(channel, &header, 0) < 0 && errno == EINTR)
        ;
}

/* 1, or 0 when the other end is closed. */
static int receive_message(int channel, struct message *message, int *fd)
{
    struct iovec part = { message, sizeof(*message) };
    char space[CMSG_SPACE(sizeof(int))] = { 0 };
    struct msghdr header = { .msg_iov = &part, .msg_iovlen = 1,
                             .msg_control = space,
                             .msg_controllen = sizeof(space) };
    ssize_t count;
    while ((count = recvmsg(channel, &header, MSG_WAITALL)) < 0 &&
           errno == EINTR)
        ;
    *fd = -1;
    if (count != sizeof(*message))
        return 0;
    struct cmsghdr *item = CMSG_FIRSTHDR(&header);
    if (item && item->cmsg_type == SCM_RIGHTS)
        memcpy(fd, CMSG_DATA(item), sizeof(*fd));
    return 1;
}

/* ---- In the service-run process ---- */

enum { LISTEN_FD = 3, MESH_FD, CHANNEL_FD };

struct service_limits test_limits;
static atomic_int bits;

struct vz_vm {
    int serial, output;
    struct {
        vz_connection_fn incoming;
        void *context;
    } ports[2]; /* 1024 and 1026 */
    struct vz_vm_events events;
    void (*stopped)(void *context, const char *error);
    void *stopped_context;
};
static struct vz_vm *present;

static struct {
    vz_connection_fn connected;
    void *context;
    int host, guest;
} dials[1024];
static int dial_count;
static IOServiceInterestCallback power_callback;

static int bit(int which)
{
    return (atomic_load(&bits) & which) != 0;
}

static void tell(char kind, int value, int fd)
{
    send_message(CHANNEL_FD, kind, value, fd);
}

/* Reports a step of the worker, and stays in it while hold is set. */
static void step(char kind, int hold)
{
    tell(kind, 0, -1);
    while (bit(hold))
        usleep(1000);
}

static void answer_dial(int index, int accepted)
{
    vz_connection_fn connected = dials[index].connected;
    if (!connected)
        return;
    dials[index].connected = NULL;
    close(dials[index].guest);
    if (!accepted)
        close(dials[index].host);
    connected(dials[index].context, accepted ? dials[index].host : -1);
}

static void take_command(void *context)
{
    struct message message;
    int fd;
    (void)context;
    if (!receive_message(CHANNEL_FD, &message, &fd))
        _exit(98);
    if (fd >= 0)
        tell('K', 0, -1);
    struct vz_vm *vm = present;
    if (message.kind == 'm') {
        atomic_store(&bits, message.value);
    } else if (message.kind == 'w') {
        power_callback(NULL, 0, kIOMessageSystemHasPoweredOn, NULL);
    } else if (message.kind == 'd' || message.kind == 'n') {
        answer_dial(message.value, message.kind == 'd');
    } else if (!vm) {
        if (fd >= 0)
            close(fd);
    } else if (message.kind == 'c' || message.kind == '6') {
        int port = message.kind == '6';
        vm->ports[port].incoming(vm->ports[port].context, fd);
    } else if (message.kind == 'b' && message.value == 2) {
        assert(dprintf(vm->serial, "Kernel panic - not syncing: lost %.9s",
                       SECRET) > 0);
    } else if (message.kind == 'b') {
        const char *said = message.value ? "lost " SECRET : "test panic";
        assert(dprintf(vm->serial,
                       "[    1.0] Kernel panic - not syncing: %s\n"
                       "[    1.0] ---[ end Kernel panic - not syncing: %s ]---\n",
                       said, said) > 0);
    } else if (message.kind == 's') {
        vm->events.started(vm->events.context, NULL);
    } else if (message.kind == 'e') {
        vm->events.started(vm->events.context, "no hypervisor today");
        vm->events.off(vm->events.context, "no hypervisor today");
    } else {
        assert(message.kind == 'o' || message.kind == 'x' ||
               message.kind == 'f');
        vm->events.off(vm->events.context,
                       message.kind == 'x' ? "the VM process crashed" : NULL);
        if (message.kind == 'f' && present == vm) /* not after its release */
            vm->stopped(vm->stopped_context, NULL);
    }
}

vz_vm *fake_vz_vm_create(const vz_vm_spec *spec, vz_state_cb cb, void *ud,
                         char **err)
{
    (void)cb;
    (void)ud;
    if (bit(FAIL_CREATE)) {
        *err = strdup("the storage device attachment is invalid");
        return NULL;
    }
    assert(!present && spec->kernel && spec->initrd && spec->serial_fd > 2 &&
           spec->output_fd > 2 && strlen(spec->mac_addr) == 17 &&
           access(spec->disk_img, R_OK | W_OK) == 0);
    present = calloc(1, sizeof(*present));
    present->serial = fcntl(spec->serial_fd, F_DUPFD_CLOEXEC, 3);
    present->output = fcntl(spec->output_fd, F_DUPFD_CLOEXEC, 3);
    /* A service that prints its secret, and the rest of it at its end. */
    assert(dprintf(present->output, "key=%.9s", SECRET) == 13);
    /* Root in the guest can print on the console of the kernel too. */
    assert(dprintf(present->serial, "boot key=%.9s", SECRET) == 18 &&
           dprintf(present->serial, "%s\n", &SECRET[9]) > 1);
    tell('C', (int)spec->cpus, -1);
    return present;
}

int fake_vz_vm_listen(vz_vm *vm, uint32_t port, int once,
                      vz_connection_fn incoming, void *context)
{
    if (bit(FAIL_LISTEN))
        return -1;
    assert((port == 1024 && once) || (port == 1026 && !once));
    vm->ports[port == 1026].incoming = incoming;
    vm->ports[port == 1026].context = context;
    return 0;
}

void fake_vz_vm_start_async(vz_vm *vm, int timeout_ms,
                            const struct vz_vm_events *events)
{
    assert(timeout_ms > 0);
    vm->events = *events;
    tell('S', 0, -1);
}

void fake_vz_vm_force_stop_async(vz_vm *vm, int timeout_ms,
                                 void (*done)(void *, const char *),
                                 void *context)
{
    (void)timeout_ms;
    vm->stopped = done;
    vm->stopped_context = context;
    tell('F', 0, -1);
}

void fake_vz_vm_connect(vz_vm *vm, uint32_t port, vz_connection_fn connected,
                        void *context)
{
    int ends[2];
    assert(vm == present && port == 1025 && dial_count < 1024 &&
           socketpair(AF_UNIX, SOCK_STREAM, 0, ends) == 0);
    fcntl(ends[0], F_SETFD, FD_CLOEXEC);
    fcntl(ends[1], F_SETFD, FD_CLOEXEC);
    dials[dial_count].connected = connected;
    dials[dial_count].context = context;
    dials[dial_count].host = ends[0];
    dials[dial_count].guest = ends[1];
    tell('D', dial_count++, ends[1]);
}

void fake_vz_vm_release(vz_vm *vm)
{
    assert(vm == present);
    present = NULL;
    for (int i = 0; i < dial_count; i++)
        answer_dial(i, 0);
    close(vm->serial);
    assert(dprintf(vm->output, "%s\n", &SECRET[9]) > 1);
    close(vm->output);
    free(vm);
    tell('R', 0, -1);
}

void fake_vz_runloop(void)
{
    dispatch_main();
}

int fake_service_sockets_take(struct service_sockets *sockets)
{
    struct sockaddr_in address;
    socklen_t length = sizeof(address);
    tell('T', 0, -1);
    if (bit(FAIL_SOCKETS)) {
        log_set_error("another program had the port");
        errno = EADDRINUSE;
        return -1;
    }
    *sockets = (struct service_sockets){ .listen = LISTEN_FD, .mesh = MESH_FD,
                                         .listen_address.family = AF_INET };
    assert(getsockname(LISTEN_FD, (struct sockaddr *)&address, &length) == 0);
    sockets->listen_address.port = ntohs(address.sin_port);
    snprintf(sockets->listen_address.host,
             sizeof(sockets->listen_address.host), "127.0.0.1");
    return 0;
}

int fake_service_job_unregister(const struct service_job *job)
{
    assert(strcmp(job->name, "nobody") == 0);
    tell('U', 0, -1);
    return 0;
}

enum service_bootkit_status fake_service_bootkit_prepare(
    struct service_bootkit *kit, char *error, size_t cap)
{
    step('P', HOLD_KIT);
    snprintf(error, cap, "this build has no kit");
    snprintf(kit->kernel, sizeof(kit->kernel), "/kernel");
    snprintf(kit->initrd, sizeof(kit->initrd), "/initrd");
    return bit(FAIL_KIT) ? SERVICE_BOOTKIT_ABSENT : SERVICE_BOOTKIT_READY;
}

static void put(struct service_list *list, const char *text)
{
    list->items = realloc(list->items, (list->count + 1) * sizeof(char *));
    list->items[list->count++] = strdup(text);
}

enum service_image_status fake_service_image_load(
    const char *image_id, unsigned root_gib, struct service_image *image,
    char *error, size_t cap)
{
    assert(strncmp(image_id, "sha256:", 7) == 0 && root_gib == 1);
    if (bit(FAIL_IMAGE)) {
        snprintf(error, cap, "the converted image is not in the cache");
        return SERVICE_IMAGE_MISSING;
    }
    *image = (struct service_image){ .user = strdup("1000"),
                                     .workdir = strdup("/app"),
                                     .stop_signal = strdup("SIGUSR1") };
    put(&image->entrypoint, "/web");
    put(&image->env, "WHO=image");
    put(&image->env, "ONLY=image");
    return SERVICE_IMAGE_OK;
}

int fake_admission_admit(const char *profile,
                         const struct admission_request *request,
                         const struct admission_limits *limits,
                         struct admission_lock *lock, char **refusal)
{
    assert(strcmp(profile, "web") == 0 && request->memory_mib == 256 &&
           limits->memory_reserve_mib == 77); /* what vm start stored */
    step('A', HOLD_ADMIT);
    if (bit(REFUSE)) {
        *refusal = strdup("{\"admission\":\"refused\"}");
        log_set_error("the VMs would need too much memory");
        return ADMISSION_REFUSED;
    }
    if (bit(FAIL_ADMIT)) {
        log_set_error("the admission lock cannot be taken");
        return -1;
    }
    return admission_lock_acquire(lock);
}

int fake_vm_owner_write_identity(struct vm_owner *owner, const char *pidfile,
                                 const char *identity)
{
    step('I', HOLD_IDENTITY);
    if (!bit(FAIL_IDENTITY))
        return vm_owner_write_identity(owner, pidfile, identity);
    errno = ENOSPC;
    return -1;
}

int fake_vm_owner_serve_control(struct vm_owner *owner, const char *path,
                                const struct ctlsock_handlers *handlers)
{
    if (!bit(FAIL_CONTROL))
        return vm_owner_serve_control(owner, path, handlers);
    errno = EMFILE;
    return -1;
}

int fake_service_outcome_write(const char *dir,
                               const struct service_outcome *outcome,
                               int failures_changed)
{
    step('N', HOLD_RECORD);
    if (!bit(FAIL_RECORD))
        return service_outcome_write(dir, outcome, failures_changed);
    errno = ENOSPC;
    return -1;
}

io_connect_t fake_IORegisterForSystemPower(void *context,
                                           IONotificationPortRef *port,
                                           IOServiceInterestCallback callback,
                                           io_object_t *notifier)
{
    (void)context;
    (void)notifier;
    *port = NULL;
    power_callback = callback;
    return 1;
}

void fake_IONotificationPortSetDispatchQueue(IONotificationPortRef port,
                                             dispatch_queue_t queue)
{
    (void)port;
    (void)queue;
}

static int be_service_run(int argc, char **argv)
{
    const char *limits = getenv("TEST_LIMITS");
    unsigned long long value[5];
    assert(limits && sscanf(limits, "%llu,%llu,%llu,%llu,%llu", &value[0],
                            &value[1], &value[2], &value[3], &value[4]) == 5);
    test_limits = (struct service_limits){ value[0], value[1], value[2],
                                           value[3], value[4] };
    atomic_store(&bits, atoi(getenv("TEST_BITS")));
    for (int fd = LISTEN_FD; fd <= CHANNEL_FD; fd++)
        fcntl(fd, F_SETFD, FD_CLOEXEC);
    dispatch_source_t commands = dispatch_source_create(
        DISPATCH_SOURCE_TYPE_READ, CHANNEL_FD, 0, dispatch_get_main_queue());
    dispatch_source_set_event_handler_f(commands, take_command);
    dispatch_resume(commands);
    log_set_timestamps(1);
    return cmd_service_run(argc, argv);
}

/* ---- The test: launchd and the VM ---- */

static char executable[PATH_MAX];
static char home[] = "/tmp/hamn-run-XXXXXX";
static int listener = -1, mesh = -1;
static uint16_t port;
static const char *protocol = "http"; /* of the next definition */
static const char *case_name;

/* One service-run process. */
static struct {
    pid_t pid;
    int channel;
    char seen[4096]; /* the kinds of messages so far */
    size_t count;
    int last_value;
    struct arrived {
        struct message message;
        int fd;
    } early[32], /* read while K was awaited */
      dials[8];  /* D, while something else was awaited */
    size_t early_count, dial_count;
} process;

#define DEFAULT_LIMITS "15000,15000,15000,15000,300"

static uint32_t seed;

static uint32_t random_below(uint32_t limit)
{
    seed = seed * 1103515245u + 12345u;
    return (seed >> 16) % limit;
}

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

static const char *at(const char *name)
{
    static char path[4][PATH_MAX];
    static int next;
    next = (next + 1) % 4;
    snprintf(path[next], sizeof(path[next]), "%s/.hamn/web/%s", home, name);
    return path[next];
}

static int exists(const char *name)
{
    struct stat status;
    return lstat(at(name), &status) == 0;
}

static char *read_all(const char *path)
{
    int fd = open(path, O_RDONLY);
    struct stat status;
    if (fd < 0)
        return strdup("");
    assert(fstat(fd, &status) == 0);
    char *text = calloc(1, (size_t)status.st_size + 1);
    assert(read(fd, text, (size_t)status.st_size) == status.st_size);
    close(fd);
    return text;
}

static void fail_case(const char *format, ...)
    __attribute__((format(printf, 1, 2), noreturn));

static void fail_case(const char *format, ...)
{
    va_list arguments;
    fprintf(stderr, "FAIL: %s: ", case_name);
    va_start(arguments, format);
    vfprintf(stderr, format, arguments);
    va_end(arguments);
    char *log = read_all(at("logs/service-run.log"));
    fprintf(stderr, "\n  events: %s\n%s", process.seen, log);
    exit(1);
}

#define CHECK(condition)                                                    \
    do {                                                                    \
        if (!(condition))                                                   \
            fail_case("line %d: %s", __LINE__, #condition);                 \
    } while (0)

static void write_text(const char *path, const char *text)
{
    CHECK(fs_write_file_atomic(path, text, strlen(text), 0600) == 0);
}

/* config.yaml of web with extra settings; idle 0 for one that never sleeps. */
static void define(int idle, const char *extra)
{
    char text[4096], reason[SERVICE_REASON_CAP], version[SERVICE_VERSION_CAP];
    char image[SERVICE_IMAGE_ID_CAP] = "sha256:", idle_line[64] = "";
    struct service_definition definition;
    memset(image + 7, 'a', 64);
    image[71] = '\0';
    if (idle)
        snprintf(idle_line, sizeof(idle_line), "  idleSeconds: %d\n", idle);
    snprintf(text, sizeof(text),
             "apiVersion: hamn/v1\nkind: Service\nmetadata:\n  name: web\n"
             "spec:\n  image:\n    profile: docker\n    reference: web\n"
             "  port: 8080\n  listen: 127.0.0.1:%u\n  protocol: %s\n%s"
             "  cpus: 1\n  memoryMiB: 256\n  rootGiB: 1\n"
             "  env:\n    WHO: definition\n  secretEnv: [TOKEN]\n%s",
             port, protocol, idle_line, extra);
    if (service_definition_parse(text, strlen(text), &definition, reason) != 0)
        fail_case("the test's own definition: %s", reason);
    snprintf(definition.dir, sizeof(definition.dir), "%s/.hamn/web", home);
    definition.image_id = strdup(image);
    definition.root_disk = strdup("root-1.img");
    CHECK(service_map_set(&definition.secrets, "TOKEN", SECRET) == 0 &&
          service_definition_save(&definition, version, reason) == 0);
    service_definition_free(&definition);
}

static void remove_home(void)
{
    char command[PATH_MAX + 16];
    snprintf(command, sizeof(command), "rm -rf %s", home);
    (void)system(command);
}

static void open_sockets(void)
{
    struct sockaddr_in address = { .sin_family = AF_INET,
                                   .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    struct sockaddr_un path = { .sun_family = AF_UNIX };
    socklen_t length = sizeof(address);
    if (listener >= 0)
        close(listener);
    if (mesh >= 0)
        close(mesh);
    listener = socket(AF_INET, SOCK_STREAM, 0);
    mesh = socket(AF_UNIX, SOCK_STREAM, 0);
    snprintf(path.sun_path, sizeof(path.sun_path), "%s", at("mesh.sock"));
    unlink(path.sun_path);
    CHECK(bind(listener, (struct sockaddr *)&address, sizeof(address)) == 0 &&
          getsockname(listener, (struct sockaddr *)&address, &length) == 0 &&
          listen(listener, 128) == 0 &&
          bind(mesh, (struct sockaddr *)&path, sizeof(path)) == 0 &&
          listen(mesh, 128) == 0 &&
          fcntl(listener, F_SETFL, O_NONBLOCK) == 0 &&
          fcntl(mesh, F_SETFL, O_NONBLOCK) == 0 &&
          fcntl(listener, F_SETFD, FD_CLOEXEC) == 0 &&
          fcntl(mesh, F_SETFD, FD_CLOEXEC) == 0);
    port = ntohs(address.sin_port);
}

/* An empty HOME with the service web, which sleeps after 200 ms. */
static void begin(const char *name)
{
    char reason[SERVICE_REASON_CAP];
    case_name = name;
    process.seen[0] = '\0';
    process.count = 0;
    remove_home();
    CHECK(mkdir(home, 0700) == 0 && fs_mkdirs(at("logs"), 0700) == 0);
    open_sockets();
    define(10, "");
    int disk = open(at("root-1.img"), O_CREAT | O_WRONLY, 0600);
    CHECK(disk >= 0 && ftruncate(disk, 4096) == 0 && close(disk) == 0);
    setenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "77", 1);
    CHECK(service_admission_store(at(""), reason) == 0);
    unsetenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB");
}

static void launch_as(const char *name, const char *hash, int set,
                      const char *limits)
{
    int ends[2];
    char number[16];
    /* A stream: a pair of datagram sockets does not tell of the other's end. */
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, ends) == 0);
    fcntl(ends[0], F_SETFD, FD_CLOEXEC);
    snprintf(number, sizeof(number), "%d", set);
    process.pid = fork();
    CHECK(process.pid >= 0);
    if (process.pid == 0) {
        /* Away from the numbers they are to have. */
        int from[3] = { fcntl(listener, F_DUPFD, 20), fcntl(mesh, F_DUPFD, 20),
                        fcntl(ends[1], F_DUPFD, 20) };
        int log = open(at("logs/service-run.log"),
                       O_WRONLY | O_CREAT | O_APPEND, 0644);
        if (log >= 0) {
            dup2(log, STDOUT_FILENO);
            dup2(log, STDERR_FILENO);
        }
        for (int i = 0; i < 3; i++)
            dup2(from[i], LISTEN_FD + i);
        for (int fd = CHANNEL_FD + 1; fd < 64; fd++)
            close(fd);
        setenv("TEST_LIMITS", limits, 1);
        setenv("TEST_BITS", number, 1);
        execl(executable, "hamn", "service-run", name, hash, NULL);
        _exit(97);
    }
    close(ends[1]);
    process.channel = ends[0];
}

static void launch(int set, const char *limits)
{
    char hash[SERVICE_HOME_HASH_CAP];
    CHECK(service_home_hash(hash) == 0);
    launch_as("web", hash, set, limits);
}

/* What came is in *arrived; 0 at the end of the process. */
static int read_message(struct arrived *arrived)
{
    struct pollfd ready = { .fd = process.channel, .events = POLLIN };
    int waited;
    while ((waited = poll(&ready, 1, FAILURE_DEADLINE_MS)) < 0 &&
           errno == EINTR)
        ;
    if (waited == 0)
        fail_case("nothing happens any more");
    return receive_message(process.channel, &arrived->message, &arrived->fd);
}

static struct arrived take_first(struct arrived *list, size_t *count)
{
    struct arrived first = list[0];
    memmove(list, list + 1, --*count * sizeof(*list));
    return first;
}

/* The next message, or 0 at the end of the process. */
static char next_message(int *fd)
{
    struct arrived next;
    if (process.early_count)
        next = take_first(process.early, &process.early_count);
    else if (!read_message(&next))
        return 0;
    if (next.message.kind != 'T') {
        CHECK(process.count < sizeof(process.seen) - 1);
        process.seen[process.count++] = next.message.kind;
        process.seen[process.count] = '\0';
    }
    process.last_value = next.message.value;
    *fd = next.fd;
    return next.message.kind;
}

/* Waits for kind and returns the descriptor that came with it. */
static int await(char kind)
{
    int fd;
    char seen;
    if (kind == 'D' && process.dial_count) {
        struct arrived dial = take_first(process.dials, &process.dial_count);
        process.last_value = dial.message.value;
        return dial.fd;
    }
    while ((seen = next_message(&fd)) != kind) {
        if (!seen)
            fail_case("the process ended before %c", kind);
        if (seen == 'D') {
            CHECK(process.dial_count < 8);
            process.dials[process.dial_count++] = (struct arrived){
                { seen, process.last_value }, fd };
        }
    }
    return fd;
}

static void command(char kind, int value, int fd)
{
    send_message(process.channel, kind, value, fd);
    if (fd < 0)
        return;
    struct arrived arrived;
    while (read_message(&arrived) && arrived.message.kind != 'K') {
        CHECK(process.early_count < 32);
        process.early[process.early_count++] = arrived;
    }
    close(fd);
}

/* Waits for the end of the process, which must be the one that is meant. */
static void await_exit(int killed)
{
    int fd, status;
    while (next_message(&fd))
        if (fd >= 0)
            close(fd);
    close(process.channel);
    while (process.dial_count)
        close(process.dials[--process.dial_count].fd);
    CHECK(waitpid(process.pid, &status, 0) == process.pid);
    if (killed ? !WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL
               : !WIFEXITED(status) || WEXITSTATUS(status) != 0)
        fail_case("the process ended with status 0x%x", status);
}

static int seen(char kind)
{
    int times = 0;
    for (const char *at_kind = process.seen; *at_kind; at_kind++)
        times += *at_kind == kind;
    return times;
}

static int connect_tcp(void)
{
    struct sockaddr_in address = { .sin_family = AF_INET,
                                   .sin_port = htons(port),
                                   .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int fd = socket(AF_INET, SOCK_STREAM, 0), on = 1;
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
    CHECK(connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0);
    return fd;
}

static int connect_unix(const char *path)
{
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    int fd = socket(AF_UNIX, SOCK_STREAM, 0), on = 1;
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
    snprintf(address.sun_path, sizeof(address.sun_path), "%s", path);
    CHECK(connect(fd, (struct sockaddr *)&address, sizeof(address)) == 0);
    return fd;
}

static void say(int fd, const char *text)
{
    CHECK(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
}

/* A client that has sent its request. */
static int request(void)
{
    int fd = connect_tcp();
    say(fd, "GET / HTTP/1.1\r\nHost: web\r\n\r\n");
    return fd;
}

/* One read, 0 at the end of input or after a reset. */
static size_t read_some(int fd, char *bytes, size_t cap)
{
    struct pollfd ready = { .fd = fd, .events = POLLIN };
    int waited;
    while ((waited = poll(&ready, 1, FAILURE_DEADLINE_MS)) < 0 &&
           errno == EINTR)
        ;
    if (waited == 0)
        fail_case("nothing comes from a peer any more");
    ssize_t count = read(fd, bytes, cap);
    return count > 0 ? (size_t)count : 0;
}

/* Everything up to the end; closes fd. */
static const char *read_to_end(int fd)
{
    static char text[65536];
    size_t used = 0, count;
    while ((count = read_some(fd, text + used, sizeof(text) - 1 - used)))
        used += count;
    text[used] = '\0';
    close(fd);
    return text;
}

/* A line without its newline, or "" at the end. */
static const char *read_line(int fd)
{
    static char line[SERVICE_GUEST_CONFIG_MAX + 1];
    size_t used = 0;
    while (used < sizeof(line) && read_some(fd, line + used, 1)) {
        if (line[used] == '\n') {
            line[used] = '\0';
            return line;
        }
        used++;
    }
    return "";
}

static void expect_line(int fd, const char *expected)
{
    const char *line = read_line(fd);
    if (strcmp(line, expected) != 0)
        fail_case("expected the line %s, got '%s'", expected, line);
}

static void expect_unavailable(int client)
{
    const char *answer = read_to_end(client);
    if (strncmp(answer, "HTTP/1.1 503 ", 13) != 0 ||
        !strstr(answer, "Retry-After: "))
        fail_case("expected 503 with Retry-After, got '%s'", answer);
}

/* ---- The guest ---- */

static int guest_connects(char kind)
{
    int ends[2], on = 1;
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, ends) == 0);
    fcntl(ends[0], F_SETFD, FD_CLOEXEC);
    setsockopt(ends[0], SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
    command(kind, 0, ends[1]);
    return ends[0];
}

/* From the start of the VM to the configuration, which config receives. */
static int boot(char *config, size_t cap)
{
    await('S');
    command('s', 0, -1);
    int control = guest_connects('c');
    say(control, "{\"type\":\"hello\",\"protocol\":1}\n");
    const char *line = read_line(control);
    CHECK(strncmp(line, "{\"type\":\"config\",", 17) == 0);
    if (config)
        snprintf(config, cap, "%s", line);
    return control;
}

static int boot_ready(void)
{
    int control = boot(NULL, 0);
    say(control, "{\"type\":\"ready\"}\n");
    await('N'); /* the result */
    return control;
}

/* The guest's end of the next connection to the service, which it takes. */
static int take_dial(void)
{
    int fd = await('D'), on = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, sizeof(on));
    command('d', process.last_value, -1);
    return fd;
}

/* The guest at fd takes a request from the frames and answers text, which the
 * client at peer must get to the last byte; then the connection is over. */
static void serve(int fd, int peer, const char *text)
{
    struct service_frames frames;
    char request_text[1024] = "", bytes[2048];
    uint8_t header[4] = { 1, 0, 0, (uint8_t)strlen(text) };
    size_t used = 0, count;
    service_frames_init(&frames);
    while (!strstr(request_text, "\r\n\r\n")) {
        const uint8_t *next = (const uint8_t *)bytes, *data;
        size_t length;
        count = read_some(fd, bytes, sizeof(bytes));
        CHECK(count > 0);
        while (service_frames_next(&frames, &next, &count, &data, &length) ==
               SERVICE_FRAME_DATA) {
            CHECK(used + length < sizeof(request_text));
            memcpy(request_text + used, data, length);
            request_text[used += length] = '\0';
        }
    }
    CHECK(strlen(text) < 256 && write(fd, header, 4) == 4);
    say(fd, text);
    CHECK(write(fd, "\3\0\0\0", 4) == 4);
    const char *answer = read_to_end(peer);
    if (strcmp(answer, text) != 0)
        fail_case("the client got '%s'", answer);
    while (read_some(fd, bytes, sizeof(bytes)))
        ;
    close(fd);
}

/* The rest of a stop that the guest was told of. */
static void power_off(int control)
{
    expect_line(control, "{\"type\":\"stop\"}");
    say(control, "{\"type\":\"exited\",\"code\":0,\"signal\":15,\"oom\":false}\n");
    close(control);
    command('o', 0, -1);
    await('R');
}

/* ---- What is left ---- */

static struct profile web(void)
{
    struct profile profile = { .name = "web", .kind = PROFILE_KIND_SERVICE };
    snprintf(profile.dir, sizeof(profile.dir), "%s/.hamn/web", home);
    return profile;
}

static void expect_owner(enum vm_process_state state)
{
    struct profile profile = web();
    int pid = -1;
    CHECK(vm_process_probe(&profile, &pid) == state);
    CHECK(state != VM_PROCESS_VERIFIED || pid == process.pid);
}

static int is_free(const char *lock_file)
{
    char path[PATH_MAX];
    snprintf(path, sizeof(path), "%s/.hamn/.locks/%s", home, lock_file);
    int fd = open(path, O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return 1;
    int taken = flock(fd, LOCK_EX | LOCK_NB) == 0;
    close(fd);
    return taken;
}

static void expect_free(const char *lock_file)
{
    if (!is_free(lock_file))
        fail_case("%s is still held", lock_file);
}

/* The process lets go of it soon. The lifecycle lock is released after the
 * result was written, while the first connections are forwarded already. */
static void await_free(const char *lock_file)
{
    for (uint64_t end = awake_ms() + FAILURE_DEADLINE_MS; !is_free(lock_file);
         usleep(1000))
        if (awake_ms() > end)
            fail_case("%s is not released", lock_file);
}

static void expect_no_secret(const char *name)
{
    char *text = read_all(at(name));
    if (strstr(text, SECRET))
        fail_case("%s holds a secret", name);
    free(text);
}

static void expect_clean(void)
{
    static const char *const gone[] = { "vmrun.pid", "vmrun.identity",
                                        "vmrun.sock" };
    for (size_t i = 0; i < 3; i++)
        if (exists(gone[i]))
            fail_case("%s is left", gone[i]);
    expect_owner(VM_PROCESS_STALE);
    expect_free("web.lock");
    expect_free(".admission.lock");
    char *state = read_all(at("state.json"));
    CHECK(!strstr(state, "running"));
    free(state);
    CHECK(exists("mesh.sock"));
    expect_no_secret("logs/service-run.log");
    expect_no_secret("logs/serial.log");
    expect_no_secret("service-result.json");
}

/* The result file must say this; the caller frees the rest of it. */
static struct service_outcome outcome(enum service_result result,
                                      enum service_reason reason,
                                      const char *detail)
{
    struct service_outcome found;
    char problem[SERVICE_REASON_CAP];
    if (service_outcome_read(at(""), &found, problem) != 1)
        fail_case("no result: %s", problem);
    if (found.result != result || found.reason != reason ||
        !strstr(found.detail, detail))
        fail_case("result %d, reason %d, detail '%s'", (int)found.result,
                  (int)found.reason, found.detail);
    return found;
}

static void expect_outcome(enum service_result result,
                           enum service_reason reason, const char *detail,
                           unsigned failures)
{
    struct service_outcome found = outcome(result, reason, detail);
    if (found.failures != failures)
        fail_case("%u failures in the file", found.failures);
    service_outcome_free(&found);
}

/* Who connects to web: a client of its address, or the service api, over the
 * internal socket. define_other has to say that api may. */
enum caller { A_CLIENT, A_SERVICE };

static int arrive(enum caller caller)
{
    if (caller == A_CLIENT)
        return request();
    int peer = connect_unix(at("mesh.sock"));
    say(peer, "{\"from\":\"api\"}\n");
    return peer;
}

/* As serve. A service hears first that it is connected. */
static void serve_caller(int fd, int peer, enum caller caller, const char *text)
{
    if (caller == A_SERVICE) {
        expect_line(peer, "{\"ok\":true}");
        say(peer, "GET / HTTP/1.1\r\n\r\n");
    }
    serve(fd, peer, text);
}

/* A new process serves whoever waits, whatever the last one left. */
static void expect_next_wake_serves_caller(int peer, enum caller caller)
{
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    serve_caller(take_dial(), peer, caller, "HTTP/1.1 200 OK\r\n\r\nfine");
    power_off(control);
    await_exit(0);
    expect_clean();
}

static void expect_next_wake_serves(int client)
{
    expect_next_wake_serves_caller(client, A_CLIENT);
}

/* ---- Cases ---- */

static void a_process_without_work_ends(void)
{
    char hash[SERVICE_HOME_HASH_CAP];
    CHECK(service_home_hash(hash) == 0);

    begin("nothing waits");
    launch(0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(!process.count && !exists("service-result.json"));
    expect_clean();

    begin("a deleted service");
    close(request());
    write_text(at("deleted"), "");
    launch(0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(!process.count && !exists("service-result.json"));

    begin("another HOME");
    close(request());
    launch_as("web", "00000000", 0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(!process.count && !exists("service-result.json"));

    /* Or launchd would start the next one after a second, again and again. */
    begin("a Docker profile");
    close(request());
    write_text(at("config.yaml"), "cpus: 1\n");
    uint64_t start = awake_ms();
    launch(0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(awake_ms() - start >= 500); /* SERVICE_RUN_LINGER_MS */
    CHECK(!process.count && !exists("service-result.json"));

    begin("a name that is no profile");
    char reason[SERVICE_REASON_CAP];
    struct service_list names = { 0 };
    CHECK(service_registered_add("nobody", reason) == 0);
    /* As launchd leaves them behind a folder that was removed. */
    CHECK(mkdir(at("../nobody"), 0755) == 0 &&
          mkdir(at("../nobody/logs"), 0744) == 0);
    write_text(at("../nobody/logs/service-run.log"), "a line\n");
    launch_as("nobody", hash, 0, DEFAULT_LIMITS);
    await('U');
    await_exit(0);
    CHECK(service_registered_read(&names, reason) == 0);
    CHECK(!exists("../nobody"));

    begin("a name that is no profile, with something of the user's");
    CHECK(service_registered_add("nobody", reason) == 0);
    CHECK(mkdir(at("../nobody"), 0755) == 0);
    write_text(at("../nobody/notes"), "mine");
    launch_as("nobody", hash, 0, DEFAULT_LIMITS);
    await('U');
    await_exit(0);
    CHECK(exists("../nobody/notes"));
}

static void a_connection_wakes_and_quiet_ends(void)
{
    char config[4096], token[SERVICE_START_TOKEN_CAP], reply[4096];
    char reason[SERVICE_REASON_CAP];
    begin("a wake and a sleep");
    CHECK(service_start_request_write(at(""), token) == 0);
    /* An interrupted replacement has to know that this version answers. */
    CHECK(service_replacement_begin("web", 1, reason) == 0);
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot(config, sizeof(config));
    /* The definition over the image, the secret over both, each once. */
    CHECK(strstr(config, "\"env\":[\"ONLY=image\",\"TOKEN=" SECRET
                         "\",\"WHO=definition\"]"));
    CHECK(strstr(config, "\"argv\":[\"/web\"]") &&
          strstr(config, "\"user\":\"1000\",\"workdir\":\"/app\"") &&
          strstr(config, "\"port\":8080,\"connects\":[]") &&
          strstr(config, "\"stopSignal\":10,\"stopGraceMs\":10000,"
                         "\"timeMs\":"));
    expect_owner(VM_PROCESS_VERIFIED);
    await_free(".admission.lock");
    CHECK(!exists("service-start.json"));
    say(control, "{\"type\":\"ready\"}\n");
    int guest = take_dial();
    await_free("web.lock");
    struct service_outcome found = outcome(SERVICE_RESULT_READY,
                                           SERVICE_REASON_NONE, "");
    CHECK(strcmp(found.request, token) == 0 &&
          found.process.pid == process.pid && !found.failures);
    service_outcome_free(&found);
    CHECK(exists("service-answered.json"));

    CHECK(ctlsock_query_service(at("vmrun.sock"), reply, sizeof(reply),
                                FAILURE_DEADLINE_MS) == CTLSOCK_QUERY_OK);
    CHECK(strstr(reply, "\"state\":\"running\"") &&
          strstr(reply, "\"openConnections\":1") &&
          strstr(reply, "\"from\":[],\"connects\":[]") &&
          !strstr(reply, "\"readySinceMs\":null"));

    command('w', 0, -1);
    CHECK(strncmp(read_line(control), "{\"type\":\"time\",\"timeMs\":", 24) == 0);

    serve(guest, client,
          "HTTP/1.1 200 OK\r\n\r\nhello");
    power_off(control);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_READY, SERVICE_REASON_NONE, "", 0);
    char *printed = read_all(at("logs/service.log"));
    CHECK(strcmp(printed, "key=[redacted]\n") == 0);
    free(printed);
    printed = read_all(at("logs/serial.log"));
    CHECK(strcmp(printed, "boot key=[redacted]\n") == 0);
    free(printed);
    CHECK(strcmp(process.seen, "PAICSNDR") == 0 ||
          strcmp(process.seen, "PAICSDNR") == 0);
}

/* A new version can print what the one before has left on the data disk. */
static void the_secrets_of_the_version_before_are_hidden(void)
{
    char reason[SERVICE_REASON_CAP];
    begin("the replaced version had another secret");
    char *config = read_all(at("config.yaml"));
    char *secret = strstr(config, SECRET);
    CHECK(secret);
    size_t before = (size_t)(secret - config);
    char *previous = malloc(strlen(config) + 1);
    CHECK(previous);
    sprintf(previous, "%.*skey%s", (int)before, config,
            secret + strlen(SECRET));
    write_text(at("config.yaml"), previous);
    CHECK(service_replacement_begin("web", 1, reason) == 0);
    write_text(at("config.yaml"), config);
    free(previous);
    free(config);
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    int refused = guest_connects('6');
    say(refused, "{\"connect\":\"key\"}\n");
    expect_line(refused, "{\"ok\":false,\"reason\":\"notAllowed\"}");
    close(refused);
    serve(take_dial(), client, "HTTP/1.1 200 OK\r\n\r\nhello");
    power_off(control);
    await_exit(0);
    char *printed = read_all(at("logs/service.log"));
    CHECK(strcmp(printed, "[redacted]=[redacted]\n") == 0);
    free(printed);
    printed = read_all(at("logs/service-run.log"));
    CHECK(strstr(printed, "a connection to an unnamed service was refused"));
    free(printed);
    printed = read_all(at("logs/serial.log"));
    CHECK(strcmp(printed, "boot [redacted]=[redacted]\n") == 0);
    free(printed);
}

static void define_other(const char *name, const char *extra);

static void a_connection_during_the_sleep(enum caller caller)
{
    begin(caller == A_CLIENT ? "a connection after the guest was told to stop" :
          "another service connects after the guest was told to stop");
    define_other("api", "connects: [web]\n");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    serve(take_dial(), client, "HTTP/1.1 200 OK\r\n\r\nfirst");
    expect_line(control, "{\"type\":\"stop\"}");
    client = arrive(caller);
    say(control,
        "{\"type\":\"exited\",\"code\":0,\"signal\":15,\"oom\":false}\n");
    command('o', 0, -1);
    close(control);
    await_exit(0);
    CHECK(seen('D') == 1); /* left in the backlog, for the next process */
    /* It hears nothing until then, neither a refusal nor an end. */
    struct pollfd waiting = { .fd = client, .events = POLLIN };
    CHECK(poll(&waiting, 1, 0) == 0);
    expect_clean();
    expect_next_wake_serves_caller(client, caller);

    begin(caller == A_CLIENT ? "connections around the end of the idle time" :
          "another service connects around the end of the idle time");
    define_other("api", "connects: [web]\n");
    client = arrive(caller);
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    int served = 0;
    for (;; served++) {
        serve_caller(take_dial(), client, caller,
                     "HTTP/1.1 200 OK\r\n\r\nagain");
        client = -1;
        if (served == 30)
            break;
        usleep(190000 + random_below(20000)); /* asleep after 200 ms */
        struct pollfd told = { .fd = control, .events = POLLIN };
        client = arrive(caller);
        while (poll(&told, 1, 0) == 0 && !process.dial_count) {
            struct pollfd dialled = { .fd = process.channel,
                                      .events = POLLIN };
            if (poll(&dialled, 1, 10) == 1)
                break;
        }
        if (poll(&told, 1, 0) == 1)
            break; /* too late for this process */
    }
    power_off(control);
    await_exit(0);
    CHECK(seen('D') == served + 1); /* the last round did not count itself */
    if (client >= 0)
        expect_next_wake_serves_caller(client, caller);
}

static void a_connection_during_the_sleep_is_not_lost(void)
{
    a_connection_during_the_sleep(A_CLIENT);
}

/* The internal socket has a backlog of its own. What waits there keeps the
 * service awake, or is for the next process. */
static void a_service_that_connects_during_the_sleep_is_not_lost(void)
{
    a_connection_during_the_sleep(A_SERVICE);
}

static void one_that_never_sleeps_wakes_by_itself(void)
{
    begin("a service that never sleeps");
    define(0, "");
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    /* Longer than the 200 ms after which the others sleep. */
    struct pollfd ready = { .fd = control, .events = POLLIN };
    CHECK(poll(&ready, 1, 500) == 0);
    kill(process.pid, SIGTERM);
    power_off(control);
    await_exit(0);
    expect_clean();
}

/* Each failure before there is a VM, or while it is made. */
static void failures_are_told_and_leave_nothing(void)
{
    static const struct {
        const char *name;
        int set;
        enum service_reason reason;
        const char *detail, *events;
    } cases[] = {
        { "the converted image is gone", FAIL_IMAGE, SERVICE_REASON_PREPARE,
          "converted image", "N" },
        { "a build without a kit", FAIL_KIT, SERVICE_REASON_PREPARE, "no kit",
          "PN" },
        { "admission cannot be decided", FAIL_ADMIT, SERVICE_REASON_ADMISSION,
          "admission lock", "PAN" },
        { "the identity files cannot be written", FAIL_IDENTITY,
          SERVICE_REASON_VM, "No space left", "PAIN" },
        { "a disk cannot be attached", FAIL_CREATE, SERVICE_REASON_VM,
          "storage device attachment", "PAIN" },
        { "the control socket cannot be opened", FAIL_CONTROL,
          SERVICE_REASON_VM, "control socket", "PAICNR" },
        { "the VM has no vsock", FAIL_LISTEN, SERVICE_REASON_VM, "vsock",
          "PAICNR" },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        begin(cases[i].name);
        int client = request();
        launch(cases[i].set, DEFAULT_LIMITS);
        expect_unavailable(client);
        await_exit(0);
        CHECK(strcmp(process.seen, cases[i].events) == 0);
        expect_clean();
        expect_outcome(SERVICE_RESULT_FAILED, cases[i].reason, cases[i].detail,
                       1);
    }
}

static void what_is_wrong_on_disk_is_told(void)
{
    begin("a damaged definition");
    int client = request();
    write_text(at("config.yaml"), "kind: Service\nport: many\n");
    launch(0, DEFAULT_LIMITS);
    CHECK(strcmp(read_to_end(client), "") == 0); /* its protocol is unknown */
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE, "port", 1);

    /* Whether this one ever sleeps is not known. One that does not is started
     * again by launchd at once, so the process has to stay a while. */
    begin("a damaged definition, and nobody waits");
    write_text(at("config.yaml"), "kind: Service\nport: many\n");
    uint64_t start = awake_ms();
    launch(0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(awake_ms() - start >= 300); /* the hold time of DEFAULT_LIMITS */
    CHECK(!seen('A') && !seen('C'));
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE, "port", 1);

    begin("another address than launchd's");
    port++;
    define(10, "");
    port--;
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE,
                   "another address", 1);

    begin("a target that is gone");
    define(10, "  connects: [db]\n");
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE, "service db",
                   1);

    begin("the root disk is gone");
    unlink(at("root-1.img"));
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE, "root-1.img",
                   1);

    /* The data disk can have secrets that only this record knows. */
    begin("a replacement record that cannot be read");
    write_text(at("service-replacement.json"), "{}");
    CHECK(chmod(at("service-replacement.json"), 0) == 0);
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    CHECK(!strchr(process.seen, 'C'));
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE,
                   "service-replacement.json", 1);

    begin("damaged admission limits");
    write_text(at("service-admission.json"), "{}");
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_ADMISSION, "limits",
                   1);
}

/* launchd opens the log by its name, whatever is there. */
static void a_log_that_is_another_file_is_left_alone(void)
{
    enum { SIZE = 2 << 20 }; /* more than a log may have */
    for (int symbolic = 0; symbolic < 2; symbolic++) {
        struct stat status;
        begin(symbolic ? "a log that is a link" : "a log with two names");
        write_text(at("config.yaml"), "cpus: 1\n"); /* which it logs */
        write_text(at("data.img"), "data");
        CHECK(truncate(at("data.img"), SIZE) == 0);
        CHECK((symbolic ? symlink("../data.img", at("logs/service-run.log")) :
               link(at("data.img"), at("logs/service-run.log"))) == 0);
        launch(0, DEFAULT_LIMITS);
        await_exit(0);
        CHECK(stat(at("data.img"), &status) == 0 && status.st_size == SIZE);
        char *log = read_all(at("logs/service-run.log"));
        CHECK(strstr(log, "is not one of a service"));
        free(log);
    }
}

/* Behind a link are the files of somebody else, another service perhaps. */
static void a_link_in_place_of_the_folder_is_not_followed(void)
{
    char token[SERVICE_START_TOKEN_CAP], other[PATH_MAX];
    begin("a link in place of the folder");
    CHECK(service_start_request_write(at(""), token) == 0);
    snprintf(other, sizeof(other), "%s/.hamn/other", home);
    char folder[PATH_MAX];
    snprintf(folder, sizeof(folder), "%s/.hamn/web", home);
    CHECK(rename(folder, other) == 0 && symlink("other", folder) == 0);
    uint64_t start = awake_ms();
    launch(0, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(awake_ms() - start >= 500); /* SERVICE_RUN_LINGER_MS */
    CHECK(!process.count && exists("service-start.json") &&
          !exists("service-result.json"));
}

static void a_disk_in_use_is_waited_for(void)
{
    begin("the disk of a killed owner is still open");
    int disk = open(at("root-1.img"), O_RDWR | O_CLOEXEC);
    CHECK(flock(disk, LOCK_EX) == 0);
    int client = request();
    launch(0, DEFAULT_LIMITS);
    await('T');
    struct pollfd ready = { .fd = process.channel, .events = POLLIN };
    CHECK(poll(&ready, 1, 300) == 0); /* no VM while it is in use */
    close(disk);
    int control = boot_ready();
    serve(take_dial(), client,
          "HTTP/1.1 200 OK\r\n\r\nlate");
    power_off(control);
    await_exit(0);

    begin("the disk stays in use");
    disk = open(at("root-1.img"), O_RDWR | O_CLOEXEC);
    CHECK(flock(disk, LOCK_EX) == 0);
    client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    await_exit(0);
    CHECK(!seen('C'));
    close(disk);
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE,
                   "still in use", 1);
}

static void the_lock_is_waited_for(void)
{
    struct vm_lifecycle_lock lock;
    begin("another command holds the lock");
    CHECK(vm_lifecycle_lock_acquire("web", &lock) == 0);
    int client = request();
    launch(0, "300,15000,15000,15000,300");
    expect_unavailable(client);
    await_exit(0);
    CHECK(strcmp(process.seen, "N") == 0);
    /* No failure of the service: the next connection may try at once. */
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_LOCK, "lock", 0);

    vm_lifecycle_lock_release(&lock);

    begin("SIGTERM until it waits for the lock");
    CHECK(vm_lifecycle_lock_acquire("web", &lock) == 0);
    client = request();
    for (int round = 0; round < 100; round++) {
        launch(0, DEFAULT_LIMITS);
        await('T'); /* its handler is installed, dispatch does not watch yet */
        usleep(round ? random_below(20000) : 0);
        kill(process.pid, SIGTERM);
        await_exit(0);
        CHECK(!process.count && !exists("service-result.json"));
    }
    vm_lifecycle_lock_release(&lock);
    expect_next_wake_serves(client); /* it is still in the backlog */
}

static void a_new_definition_gets_a_new_process(void)
{
    struct vm_lifecycle_lock lock;
    begin("the definition is replaced during the wait for the lock");
    CHECK(vm_lifecycle_lock_acquire("web", &lock) == 0);
    int client = request();
    launch(0, DEFAULT_LIMITS);
    await('T'); /* it has read the old one */
    define(11, "");
    vm_lifecycle_lock_release(&lock);
    await_exit(0);
    CHECK(!process.count && !exists("service-result.json"));
    expect_clean();
    expect_next_wake_serves(client);
}

static void a_refusal_is_judged_again(void)
{
    begin("admission refuses");
    int client = request();
    launch(REFUSE, "15000,15000,15000,15000,10000");
    expect_unavailable(client);
    await_free("web.lock");
    struct service_outcome found = outcome(
        SERVICE_RESULT_REFUSED, SERVICE_REASON_ADMISSION, "too much memory");
    CHECK(found.refusal &&
          strcmp(found.refusal, "{\"admission\":\"refused\"}") == 0 &&
          !found.failures);
    service_outcome_free(&found);
    command('m', 0, -1);
    client = request();
    int control = boot_ready();
    serve(take_dial(), client,
          "HTTP/1.1 200 OK\r\n\r\nroom");
    power_off(control);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_READY, SERVICE_REASON_NONE, "", 0);
}

static void failures_wait_longer(void)
{
    begin("a wake after failures");
    struct service_outcome last = { .result = SERVICE_RESULT_FAILED,
                                    .reason = SERVICE_REASON_VM,
                                    .failures = 6 };
    last.time_ms = (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000);
    CHECK(service_process_self(&last.process) == 0 &&
          service_outcome_write(at(""), &last, 1) == 0);
    int client = request();
    launch(0, DEFAULT_LIMITS);
    expect_unavailable(client);
    client = request();
    expect_unavailable(client);
    await_exit(0);
    CHECK(!seen('A') && !seen('C'));
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_VM, "", 6);

    /* What a vm start does before its request. */
    CHECK(service_outcome_reset(at("")) == 0);
    expect_next_wake_serves(request());
}

static void a_start_that_fails(void)
{
    begin("the VM does not start");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    await('S');
    command('e', 0, -1);
    expect_unavailable(client);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_VM,
                   "no hypervisor today", 1);

    begin("the guest never says hello");
    client = request();
    launch(0, "15000,300,15000,15000,300");
    await('S');
    command('s', 0, -1);
    await('F');
    command('f', 0, -1);
    expect_unavailable(client);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_NOT_READY, "hello",
                   1);

    begin("the service never listens on its port");
    client = request();
    launch(0, "15000,600,15000,15000,300");
    int control = boot(NULL, 0);
    expect_line(control, "{\"type\":\"ports\"}");
    say(control, "{\"type\":\"ports\",\"listening\":[3000,9229]}\n");
    power_off(control);
    expect_unavailable(client);
    await_exit(0);
    expect_clean();
    struct service_outcome found = outcome(SERVICE_RESULT_FAILED,
                                           SERVICE_REASON_NOT_READY, "8080");
    CHECK(found.listening_count == 2 && found.listening[0] == 3000 &&
          found.listening[1] == 9229);
    service_outcome_free(&found);

    begin("the guest never powers off");
    client = request();
    launch(0, "15000,600,300,300,300");
    control = boot(NULL, 0);
    await('F'); /* and even that is not answered */
    await_exit(0);
    close(control);
    CHECK(!seen('R'));
    expect_owner(VM_PROCESS_STALE);
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_NOT_READY, "8080", 1);
    CHECK(service_outcome_reset(at("")) == 0);
    /* Over the files that are left, for the client that still waits. */
    expect_next_wake_serves(client);
}

/* What a guest may say wrongly, after hello and the configuration unless the
 * line is said first. */
static void a_guest_is_not_trusted(void)
{
#define FAILED(detail)                                                      \
    "{\"type\":\"failed\",\"stage\":\"exec\",\"detail\":\"" detail "\"}\n"
#define TEN "0123456789"
#define FIFTY TEN TEN TEN TEN TEN
    enum { AFTER_HELLO, INSTEAD_OF_HELLO, WITH_HELLO };
    static const struct {
        int first;
        const char *line, *detail;
    } cases[] = {
        { 1, "{\"type\":\"ready\"}\n", "begin with hello" },
        { 1, "{\"type\":\"hello\",\"protocol\":2}\n", "wrong member" },
        /* This service has no targets. */
        { 0, "{\"type\":\"refused\",\"connects\":[{\"name\":\"db\","
             "\"count\":1,\"reason\":\"busy\"}]}\n", "wrong member" },
        { 0, "{\"type\":\"hello\",\"protocol\":1}\n", "hello again" },
        { 0, "{\"type\":\"ports\",\"listening\":[]}\n", "without a question" },
        { 0, "nonsense\n", "no message" },
        { 0, NULL, "too long" },
        { 0, "{\"type\":\"failed\",\"stage\":\"mount\",\"detail\":\"no vda\"}\n",
          "(mount): no vda" },
        /* Before it can have read the configuration. */
        { WITH_HELLO, "{\"type\":\"hello\",\"protocol\":1}\n"
          "{\"type\":\"ready\"}\n", "ready at a wrong time" },
        { AFTER_HELLO, FAILED("no file /" SECRET "/x"),
          "(exec): no file /[redacted]/x" },
        /* init cuts its text after 200 bytes, here within the secret. */
        { AFTER_HELLO, FAILED(FIFTY FIFTY FIFTY TEN TEN TEN TEN " s3cret-va"),
          TEN " [redacted]" },
        { 0, "", "closed its control connection" },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        begin(cases[i].detail);
        int client = request();
        launch(0, DEFAULT_LIMITS);
        int control;
        if (cases[i].first) {
            await('S');
            command('s', 0, -1);
            control = guest_connects('c');
        } else {
            control = boot(NULL, 0);
        }
        if (cases[i].line) {
            say(control, cases[i].line);
        } else {
            char flood[SERVICE_GUEST_LINE_MAX + 2];
            memset(flood, ' ', sizeof(flood) - 1);
            flood[sizeof(flood) - 1] = '\0';
            say(control, flood);
        }
        if (cases[i].line && !cases[i].line[0])
            shutdown(control, SHUT_WR);
        if (cases[i].first == INSTEAD_OF_HELLO) {
            await('F');
            command('f', 0, -1);
        } else {
            command('o', 0, -1);
        }
        expect_unavailable(client);
        close(control);
        await_exit(0);
        expect_clean();
        expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_GUEST,
                       cases[i].detail, 1);
        char *log = read_all(at("logs/service-run.log"));
        CHECK(!strstr(log, "s3cret-va"));
        free(log);
    }
#undef FIFTY
#undef TEN
#undef FAILED
}

static void a_running_service_ends(void)
{
    begin("the service ends by itself");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    int guest = take_dial();
    say(control,
        "{\"type\":\"exited\",\"code\":3,\"signal\":0,\"oom\":true}\n");
    close(guest);
    command('o', 0, -1); /* right behind the line, which must not get lost */
    CHECK(strcmp(read_to_end(client), "") == 0);
    expect_unavailable(request()); /* in the wait of 1 s */
    close(control);
    await_exit(0);
    expect_clean();
    struct service_outcome found = outcome(SERVICE_RESULT_FAILED,
                                           SERVICE_REASON_EXITED, "");
    CHECK(found.exited && found.exit_code == 3 && !found.exit_signal &&
          found.oom && found.failures == 1 && !found.detail[0]);
    service_outcome_free(&found);

    begin("the kernel panics");
    client = request();
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    guest = take_dial();
    command('b', 0, -1);
    await('F');
    CHECK(strcmp(read_to_end(client), "") == 0);
    command('f', 0, -1);
    await('R');
    close(guest);
    close(control);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PANIC, "test panic",
                   1);

    for (int cut = 0; cut < 2; cut++) {
        begin(cut ? "the kernel's last line ends within a secret" :
              "the kernel panics with a secret in its reason");
        client = request();
        launch(0, DEFAULT_LIMITS);
        control = boot_ready();
        guest = take_dial();
        command('b', 1 + cut, -1);
        await('F');
        CHECK(strcmp(read_to_end(client), "") == 0);
        command('f', 0, -1);
        await('R');
        close(guest);
        close(control);
        await_exit(0);
        expect_clean();
        expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_PANIC,
                       "panicked: lost [redacted]", 1);
        char *printed = read_all(at("logs/serial.log"));
        CHECK(strstr(printed, "lost [redacted]") && !strstr(printed, "s3cret"));
        free(printed);
    }

    begin("the VM process crashes");
    client = request();
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    guest = take_dial();
    command('x', 0, -1);
    await('R');
    close(guest);
    close(control);
    CHECK(strcmp(read_to_end(client), "") == 0);
    await_exit(0);
    expect_clean();
    expect_outcome(SERVICE_RESULT_FAILED, SERVICE_REASON_VM, "crashed", 1);
}

/* A client that connected to the control socket of one VM and speaks only
 * when the process has the next one. */
static void a_stop_for_one_vm_spares_the_next(void)
{
    begin("a late stop");
    close(request());
    launch(0, "15000,15000,15000,15000,15000");
    int control = boot_ready();
    close(await('D')); /* for the client that woke it and is gone */
    int late = connect_unix(at("vmrun.sock"));
    say(control,
        "{\"type\":\"exited\",\"code\":1,\"signal\":0,\"oom\":false}\n");
    command('o', 0, -1);
    await('R');
    close(control);
    int client;
    for (;;) { /* until the wait after the failure is over */
        client = request();
        struct pollfd ready[2] = {
            { .fd = client, .events = POLLIN },
            { .fd = process.channel, .events = POLLIN },
        };
        CHECK(poll(ready, 2, FAILURE_DEADLINE_MS) > 0);
        if (ready[1].revents)
            break;
        expect_unavailable(client);
    }
    control = boot_ready();
    int guest = take_dial();
    (void)write(late, "{\"cmd\":\"stop\"}\n", 15); /* EPIPE is fine too */
    CHECK(strcmp(read_to_end(late), "") == 0);
    expect_owner(VM_PROCESS_VERIFIED);
    serve(guest, client,
          "HTTP/1.1 200 OK\r\n\r\nstays");
    power_off(control);
    await_exit(0);
    expect_clean();

    begin("a stop on the control socket");
    client = request();
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    guest = take_dial();
    int asker = connect_unix(at("vmrun.sock"));
    say(asker, "{\"cmd\":\"stop\"}\n");
    CHECK(strstr(read_to_end(asker), "ok"));
    power_off(control);
    close(guest);
    close(client);
    await_exit(0);
    expect_clean();
}

/* Brings the process into one phase of a wake, a run or a stop. */
static int reach(int phase, int *client, int *guest)
{
    static const struct {
        int set;
        char event;
    } held[] = {
        { HOLD_KIT, 'P' },
        { HOLD_ADMIT, 'A' },
        { HOLD_IDENTITY, 'I' },
        { 0, 'S' },
    };
    int control = -1;
    *client = request();
    *guest = -1;
    if (phase < 4) {
        launch(held[phase].set, DEFAULT_LIMITS);
        await(held[phase].event);
        return -1;
    }
    launch(phase == 6 ? HOLD_RECORD : 0, DEFAULT_LIMITS);
    if (phase == 4) {
        await('S');
        command('s', 0, -1);
        return -1;
    }
    control = boot(NULL, 0);
    if (phase == 5)
        return control;
    say(control, "{\"type\":\"ready\"}\n");
    if (phase == 6) {
        await('N');
        *guest = await('D'); /* accepted, and not answered yet */
        return control;
    }
    *guest = take_dial();
    if (phase == 7)
        return control;
    /* The guest was told to stop: the service is unused. */
    serve(*guest, *client,
          "HTTP/1.1 200 OK\r\n\r\ndone");
    *client = *guest = -1;
    expect_line(control, "{\"type\":\"stop\"}");
    return control;
}
#define PHASES 9

static const char *const phases[PHASES] = {
    "PREPARE", "ADMIT", "the identity files", "the start of the VM",
    "BOOTING", "CONFIGURED", "the result", "RUNNING", "STOPPING",
};

static void sigterm_in_every_phase(void)
{
    for (int phase = 0; phase < PHASES; phase++) {
        char name[64];
        int client, guest;
        snprintf(name, sizeof(name), "SIGTERM in %s", phases[phase]);
        begin(name);
        int control = reach(phase, &client, &guest);
        kill(process.pid, SIGTERM);
        if (phase == 2 || phase == 6)
            command('m', 0, -1);
        if (phase == 2 || phase == 3 || phase == 4) {
            await('F');
            command('f', 0, -1);
        } else if (phase == 8) {
            say(control, "{\"type\":\"exited\",\"code\":0,\"signal\":15,"
                         "\"oom\":false}\n");
            command('o', 0, -1);
            close(control);
        } else if (phase >= 5) {
            power_off(control);
        }
        if (guest >= 0)
            close(guest);
        await_exit(0);
        if (phase == 0 || phase == 1) /* it did not wait for the worker */
            CHECK(!seen('C'));
        expect_clean();
        if (client >= 0 && phase < 6)
            expect_next_wake_serves(client);
        else if (client >= 0)
            close(client);
    }
}

static void sigkill_in_every_phase(void)
{
    for (int phase = 0; phase < PHASES; phase++) {
        char name[64];
        int client, guest;
        snprintf(name, sizeof(name), "SIGKILL in %s", phases[phase]);
        begin(name);
        int control = reach(phase, &client, &guest);
        kill(process.pid, SIGKILL);
        await_exit(1);
        if (control >= 0)
            close(control);
        if (guest >= 0)
            close(guest);
        if (phase == 6 || phase == 7) { /* its connection was accepted */
            CHECK(strcmp(read_to_end(client), "") == 0);
            client = -1;
        }
        expect_next_wake_serves(client >= 0 ? client : request());
    }
}

static void connections_have_a_limit(void)
{
    enum { CLIENTS = SERVICE_VM_CONNECTIONS };
    static int clients[CLIENTS + 1], guests[CLIENTS];
    int values[16];
    begin("200 connections, 16 at once");
    clients[0] = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    guests[0] = take_dial();
    for (int i = 1; i <= 16; i++)
        clients[i] = request();
    for (int i = 0; i < 16; i++) {
        guests[i + 1] = await('D');
        values[i] = process.last_value;
    }
    /* A 17th waits until one of them is answered. */
    clients[17] = request();
    struct pollfd ready = { .fd = process.channel, .events = POLLIN };
    CHECK(poll(&ready, 1, 200) == 0);
    for (int i = 0; i < 16; i++)
        command('d', values[i], -1);
    guests[17] = take_dial();
    for (int i = 18; i < CLIENTS; i++) {
        clients[i] = request();
        guests[i] = take_dial();
    }
    expect_unavailable(request());
    /* One that ends makes room for another. */
    serve(guests[0], clients[0],
          "HTTP/1.1 200 OK\r\n\r\nfirst");
    char reply[4096];
    do
        CHECK(ctlsock_query_service(at("vmrun.sock"), reply, sizeof(reply),
                                    FAILURE_DEADLINE_MS) == CTLSOCK_QUERY_OK);
    while (strstr(reply, "\"openConnections\":200"));
    clients[0] = request();
    guests[0] = take_dial();
    for (int i = 0; i < CLIENTS; i++) {
        serve(guests[i], clients[i],
              "HTTP/1.1 200 OK\r\n\r\nall");
    }
    power_off(control);
    await_exit(0);
    expect_clean();
}

static void a_guest_that_takes_no_connection(void)
{
    begin("the guest refuses a connection");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    close(await('D'));
    command('n', process.last_value, -1);
    expect_unavailable(client);

    case_name = "the guest does not answer a connection";
    client = request();
    int guest = await('D'), index = process.last_value;
    expect_unavailable(client); /* after SERVICE_FORWARD_OPEN_MS */
    command('d', index, -1);    /* too late: the descriptor is closed */
    char byte;
    CHECK(read_some(guest, &byte, 1) == 0);
    close(guest);
    power_off(control);
    await_exit(0);
    expect_clean();

    begin("a VM that ends under a connection on its way");
    client = request();
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    close(await('D'));
    command('x', 0, -1);
    expect_unavailable(client);
    await('R');
    close(control);
    await_exit(0);
    expect_clean();
}

static int accept_one(int fd)
{
    struct pollfd ready = { .fd = fd, .events = POLLIN };
    if (poll(&ready, 1, FAILURE_DEADLINE_MS) != 1)
        fail_case("nobody connects");
    return accept(fd, NULL, NULL);
}

/* Another service whose definition says that it connects to web. */
static void define_other(const char *name, const char *extra)
{
    char dir[PATH_MAX], file[PATH_MAX + 16], text[2048];
    snprintf(dir, sizeof(dir), "%s/.hamn/%s", home, name);
    snprintf(file, sizeof(file), "%s/config.yaml", dir);
    char *own = read_all(at("config.yaml"));
    char *listen = strstr(own, "listen:");
    CHECK(fs_mkdirs(dir, 0700) == 0 && listen);
    char *after = strstr(strchr(listen, '\n') + 1, "\n") + 1; /* protocol */
    *listen = '\0';
    snprintf(text, sizeof(text), "%s%s%s", own, extra, after);
    char *number = strstr(text, "port: 8080");
    memcpy(number, "port: 5432", 10);
    write_text(file, text);
    free(own);
}

static void services_connect_to_each_other(void)
{
    char config[4096], reply[4096], path[PATH_MAX];
    begin("a connection to another service");
    define_other("db", "");
    define(10, "  connects: [db]\n");
    struct sockaddr_un address = { .sun_family = AF_UNIX };
    snprintf(path, sizeof(path), "%s/.hamn/db/mesh.sock", home);
    snprintf(address.sun_path, sizeof(address.sun_path), "%s", path);
    int db = socket(AF_UNIX, SOCK_STREAM, 0);
    fcntl(db, F_SETFD, FD_CLOEXEC);
    CHECK(bind(db, (struct sockaddr *)&address, sizeof(address)) == 0 &&
          listen(db, 16) == 0);
    int client = request();
    launch(0, "15000,1500,15000,15000,300");
    int control = boot(config, sizeof(config));
    CHECK(strstr(config, "\"connects\":[{\"name\":\"db\",\"port\":5432}]"));

    /* The name can be anything that a process in the guest knows. The first
     * refusal is the one that is logged. */
    int refused = guest_connects('6');
    say(refused, "{\"connect\":\"" SECRET "\"}\n");
    expect_line(refused, "{\"ok\":false,\"reason\":\"notAllowed\"}");
    close(refused);
    refused = guest_connects('6');
    say(refused, "{\"connect\":\"mail\"}\n");
    expect_line(refused, "{\"ok\":false,\"reason\":\"notAllowed\"}");
    close(refused);

    /* The deadline to be ready stands still while db wakes. */
    /* What its init refused is in the numbers too. */
    say(control, "{\"type\":\"refused\",\"connects\":[{\"name\":\"db\","
                 "\"count\":36,\"reason\":\"busy\"}]}\n");

    int out = guest_connects('6');
    say(out, "{\"connect\":\"db\"}\n");
    int peer = accept_one(db);
    expect_line(peer, "{\"from\":\"web\"}");
    struct pollfd ready = { .fd = control, .events = POLLIN };
    CHECK(poll(&ready, 1, 2500) == 0);
    say(peer, "{\"ok\":true}\n");
    expect_line(out, "{\"ok\":true}");
    CHECK(write(out, "\1\0\0\4ping", 8) == 8);
    char bytes[8];
    CHECK(read_some(peer, bytes, 4) == 4 && memcmp(bytes, "ping", 4) == 0);
    say(control, "{\"type\":\"ready\"}\n");
    int guest = take_dial();
    CHECK(ctlsock_query_service(at("vmrun.sock"), reply, sizeof(reply),
                                FAILURE_DEADLINE_MS) == CTLSOCK_QUERY_OK);
    CHECK(strstr(reply, "\"name\":\"db\",\"open\":1,\"total\":37,"
                        "\"failed\":36,") &&
          strstr(reply, "\"lastFailure\":\"busy\""));
    serve(guest, client,
          "HTTP/1.1 200 OK\r\n\r\nboth");
    /* An outgoing connection keeps nobody awake. */
    power_off(control);
    close(out);
    CHECK(read_some(peer, bytes, 1) == 0); /* and it ends with the VM */
    close(peer);
    close(db);
    await_exit(0);
    expect_clean();

    begin("a connection from another service");
    define_other("api", "connects: [web]\n");
    define_other("eve", "");
    peer = connect_unix(at("mesh.sock"));
    say(peer, "{\"from\":\"api\"}\n");
    launch(0, DEFAULT_LIMITS);
    control = boot_ready();
    guest = take_dial();
    expect_line(peer, "{\"ok\":true}");
    CHECK(ctlsock_query_service(at("vmrun.sock"), reply, sizeof(reply),
                                FAILURE_DEADLINE_MS) == CTLSOCK_QUERY_OK);
    CHECK(strstr(reply, "\"openConnections\":1") &&
          strstr(reply, "\"from\":[{\"name\":\"api\",\"open\":1}]"));
    int eve = connect_unix(at("mesh.sock"));
    say(eve, "{\"from\":\"eve\"}\n");
    expect_line(eve, "{\"ok\":false,\"reason\":\"notAllowed\"}");
    close(eve);
    say(peer, "GET / HTTP/1.1\r\n\r\n");
    serve(guest, peer,
          "from web");
    power_off(control);
    await_exit(0);
    expect_clean();

    begin("a connection from another service that is refused");
    peer = connect_unix(at("mesh.sock"));
    launch(REFUSE, DEFAULT_LIMITS);
    expect_line(peer, "{\"ok\":false,\"reason\":\"refused\"}");
    close(peer);
    await_exit(0);
}

/* Lines that are in order each, but without end. */
static void a_guest_that_never_stops_speaking(void)
{
    static const char line[] = "{\"type\":\"refused\",\"connects\":[{"
        "\"name\":\"db\",\"count\":1000000,\"reason\":\"failed\"}]}\n";
    char reply[4096];
    begin("a guest that never stops speaking");
    define_other("db", "");
    define(10, "  connects: [db]\n");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    int guest = take_dial();
    fcntl(control, F_SETFL, fcntl(control, F_GETFL) & ~O_NONBLOCK);
    pid_t speaker = fork();
    if (speaker == 0) {
        /* Or the other connections would not end when this process closes
         * them. */
        for (int fd = 3; fd < 256; fd++)
            if (fd != control)
                close(fd);
        while (write(control, line, sizeof(line) - 1) > 0)
            ;
        _exit(0);
    }
    serve(guest, client,
          "HTTP/1.1 200 OK\r\n\r\nall the same");
    CHECK(ctlsock_query_service(at("vmrun.sock"), reply, sizeof(reply),
                                FAILURE_DEADLINE_MS) == CTLSOCK_QUERY_OK);
    CHECK(strstr(reply, "\"lastFailure\":\"failed\""));
    kill(process.pid, SIGTERM);
    expect_line(control, "{\"type\":\"stop\"}");
    kill(speaker, SIGKILL);
    waitpid(speaker, NULL, 0);
    close(control); /* perhaps in the middle of a line */
    command('o', 0, -1);
    await('R');
    await_exit(0);
    expect_clean();
    char *log = read_all(at("logs/service-run.log"));
    CHECK(strstr(log, "to db were refused in the VM: failed") &&
          strlen(log) < 4096);
    free(log);
}

static void a_tcp_service(void)
{
    protocol = "tcp";
    begin("a tcp service");
    int client = request();
    launch(0, DEFAULT_LIMITS);
    int control = boot_ready();
    serve(take_dial(), client, "any bytes\r\n");
    power_off(control);
    await_exit(0);
    expect_clean();

    begin("a tcp service that is refused");
    client = request();
    launch(REFUSE, DEFAULT_LIMITS);
    CHECK(strcmp(read_to_end(client), "") == 0); /* closed without a word */
    await_exit(0);
    expect_clean();
    protocol = "http";
}

static void the_sockets_cannot_be_taken(void)
{
    char token[SERVICE_START_TOKEN_CAP];
    begin("launchd does not have the port");
    CHECK(service_start_request_write(at(""), token) == 0);
    uint64_t start = awake_ms();
    launch(FAIL_SOCKETS, DEFAULT_LIMITS);
    await_exit(0);
    CHECK(awake_ms() - start >= 500); /* SERVICE_RUN_LINGER_MS */
    struct service_outcome found = outcome(
        SERVICE_RESULT_FAILED, SERVICE_REASON_PREPARE, "had the port");
    CHECK(strcmp(found.request, token) == 0 && !found.failures);
    service_outcome_free(&found);
    expect_clean();
}

static void what_a_wake_can_do_without(void)
{
    begin("the result cannot be written");
    int client = request();
    launch(FAIL_RECORD, DEFAULT_LIMITS);
    int control = boot_ready();
    serve(take_dial(), client,
          "HTTP/1.1 200 OK\r\n\r\nanyway");
    power_off(control);
    await_exit(0);
    CHECK(!exists("service-result.json"));
    expect_clean();

    begin("a log that is too large is begun anew");
    int log = open(at("logs/service-run.log"), O_CREAT | O_WRONLY, 0644);
    CHECK(ftruncate(log, (1 << 20) + 1) == 0 && close(log) == 0);
    write_text(at("service-result.json"), "{\"damaged\":1}");
    write_text(at("service-start.json"), "damaged");
    expect_next_wake_serves(request());
    char *text = read_all(at("logs/service-run.log"));
    CHECK(strlen(text) > 0 && strlen(text) < 4096 &&
          strstr(text, "cannot read the last result"));
    free(text);
    CHECK(!exists("service-start.json"));
}

/* ---- The guest's lines and the configuration ---- */

static void lines_of_the_guest(void)
{
#define REFUSED(entry) "{\"type\":\"refused\",\"connects\":[{" entry "}]}"
    static const char *const good[] = {
        "{\"type\":\"hello\",\"protocol\":1}",
        "{\"type\":\"ready\"}",
        "{\"type\":\"failed\",\"stage\":\"exec\",\"detail\":\"a \\\"b\\\"\"}",
        "{\"type\":\"ports\",\"listening\":[1,65535]}",
        "{\"type\":\"exited\",\"code\":255,\"signal\":64,\"oom\":true}",
        "{\"type\":\"refused\",\"connects\":["
            "{\"name\":\"db\",\"count\":1000000,\"reason\":\"busy\"},"
            "{\"name\":\"api\",\"count\":1,\"reason\":\"failed\"}]}",
    };
    static char *names[] = { "api", "db" };
    const struct service_list connects = { names, 2 };
    static const char *const bad[] = {
        "", "{}", "[]", "null", "{\"type\":1}", "{\"type\":\"ready\"} x",
        "{\"type\":\"ready\",\"type\":\"ready\"}",
        "{\"type\":\"ready\",\"x\":1}", "{\"type\":\"config\"}",
        "{\"type\":\"ready\\u0000x\"}", "{\"type\\u0000x\":\"ready\"}",
        "{\"type\":\"hello\"}", "{\"type\":\"hello\",\"protocol\":\"1\"}",
        "{\"type\":\"failed\",\"stage\":\"other\",\"detail\":\"\"}",
        "{\"type\":\"failed\",\"stage\":\"exec\",\"detail\":\"\\u0007\"}",
        "{\"type\":\"failed\",\"stage\":\"exec\",\"detail\":1}",
        "{\"type\":\"ports\",\"listening\":[0]}",
        "{\"type\":\"ports\",\"listening\":[65536]}",
        "{\"type\":\"ports\",\"listening\":[1.5]}",
        "{\"type\":\"ports\",\"listening\":{}}",
        "{\"type\":\"exited\",\"code\":256,\"signal\":0,\"oom\":false}",
        "{\"type\":\"exited\",\"code\":-1,\"signal\":0,\"oom\":false}",
        "{\"type\":\"exited\",\"code\":0,\"signal\":65,\"oom\":false}",
        "{\"type\":\"exited\",\"code\":0,\"signal\":0,\"oom\":0}",
        "{\"type\":\"refused\"}", "{\"type\":\"refused\",\"connects\":[]}",
        "{\"type\":\"refused\",\"connects\":{}}",
        "{\"type\":\"refused\",\"connects\":[1]}",
        REFUSED("\"name\":\"mail\",\"count\":1,\"reason\":\"busy\""),
        REFUSED("\"name\":\"DB\",\"count\":1,\"reason\":\"busy\""),
        REFUSED("\"name\":1,\"count\":1,\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":0,\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":-1,\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":1000001,\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":1.5,\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":\"1\",\"reason\":\"busy\""),
        REFUSED("\"name\":\"db\",\"count\":1,\"reason\":\"stopped\""),
        REFUSED("\"name\":\"db\",\"count\":1,\"reason\":null"),
        REFUSED("\"name\":\"db\",\"count\":1"),
        REFUSED("\"name\":\"db\",\"count\":1,\"count\":1"),
        REFUSED("\"name\":\"db\",\"count\":1,\"reason\":\"busy\",\"x\":1"),
        REFUSED("\"name\":\"db\",\"count\":1,\"reason\":\"busy\"},"
                "{\"name\":\"db\",\"count\":1,\"reason\":\"busy\""),
        ("{\"type\":\"refused\",\"x\":1,\"connects\":[{\"name\":\"db\","
         "\"count\":1,\"reason\":\"busy\"}]}"),
    };
#undef REFUSED
    struct service_guest_message message;
    const char *reason;
    case_name = "the guest's lines";
    for (size_t i = 0; i < sizeof(good) / sizeof(good[0]); i++) {
        CHECK(service_guest_parse(good[i], strlen(good[i]), &connects, &message,
                                  &reason) == 0 &&
              message.type == (enum service_guest_type)i);
        for (size_t cut = 0; cut < strlen(good[i]); cut++)
            CHECK(service_guest_parse(good[i], cut, &connects, &message,
                                      &reason) == -1);
    }
    static const char escaped[] = "{\"type\":\"failed\",\"stage\":\"exec\","
                                  "\"detail\":\"\\\\u0041\"}";
    CHECK(service_guest_parse(escaped, sizeof(escaped) - 1, &connects,
                              &message, &reason) == 0 &&
          strcmp(message.detail, "\\u0041") == 0);
    CHECK(service_guest_parse(good[5], strlen(good[5]), &connects, &message,
                              &reason) == 0);
    CHECK(message.refused_count == 2 && message.refused[0].target == 1 &&
          message.refused[0].count == 1000000 &&
          message.refused[0].reason == SERVICE_RELAY_BUSY &&
          message.refused[1].target == 0 && message.refused[1].count == 1 &&
          message.refused[1].reason == SERVICE_RELAY_FAILED);
    for (size_t i = 0; i < sizeof(bad) / sizeof(bad[0]); i++)
        if (service_guest_parse(bad[i], strlen(bad[i]), &connects, &message,
                                &reason) == 0)
            fail_case("accepted %s", bad[i]);
    char many[400] = "{\"type\":\"ports\",\"listening\":[1";
    for (int i = 1; i < 33; i++)
        strcat(many, ",1");
    strcat(many, "]}");
    CHECK(service_guest_parse(many, strlen(many), &connects, &message,
                              &reason) == -1);

    /* All targets with the longest names and numbers fit one line. */
    static char long_names[32][PROFILE_NAME_CAP], all[SERVICE_GUEST_LINE_MAX];
    char *longest[32];
    const struct service_list most = { longest, 32 };
    strcpy(all, "{\"type\":\"refused\",\"connects\":[");
    for (int i = 0; i < 32; i++) {
        size_t used = strlen(all);
        snprintf(long_names[i], sizeof(long_names[i]), "%063d", i);
        longest[i] = long_names[i];
        CHECK((size_t)snprintf(all + used, sizeof(all) - used,
                               "%s{\"name\":\"%s\",\"count\":1000000,"
                               "\"reason\":\"failed\"}", i ? "," : "",
                               longest[i]) < sizeof(all) - used - 2);
    }
    strcat(all, "]}");
    CHECK(service_guest_parse(all, strlen(all), &most, &message, &reason) == 0 &&
          message.refused_count == 32 && message.refused[31].target == 31);

    /* No input may do more than be refused, and what is taken is in range. */
    for (int round = 0; round < 200000; round++) {
        char line[256];
        const char *from =
            good[random_below(sizeof(good) / sizeof(good[0]))];
        size_t length = strlen(from);
        memcpy(line, from, length);
        for (uint32_t changes = 1 + random_below(3); changes > 0; changes--)
            line[random_below((uint32_t)length)] = (char)random_below(256);
        if (service_guest_parse(line, length, &connects, &message,
                                &reason) != 0)
            continue;
        CHECK(message.refused_count <= 2);
        for (size_t i = 0; i < message.refused_count; i++)
            CHECK(message.refused[i].target < 2 &&
                  message.refused[i].count >= 1 &&
                  message.refused[i].count <= SERVICE_GUEST_REFUSED_MAX);
        CHECK(message.port_count <= SERVICE_GUEST_PORTS_MAX &&
                  message.code >= 0 && message.code <= 255 &&
                  message.signal >= 0 && message.signal <= 64 &&
                  strlen(message.detail) <= SERVICE_GUEST_DETAIL_MAX);
    }
}

static void configurations(void)
{
    static const struct {
        const char *text;
        int number; /* of Linux on arm64; -1: refused */
    } signals[] = {
        { "", 0 },         { "SIGTERM", 15 },  { "TERM", 15 },
        { "sigquit", 3 },  { "9", 9 },         { "SIGUSR1", 10 },
        { "SIGUSR2", 12 }, { "SIGCHLD", 17 },  { "SIGWINCH", 28 },
        { "SIGPWR", 30 },  { "SIGSYS", 31 },   { "SIGRTMIN", 34 },
        { "RTMIN+3", 37 }, { "SIGRTMAX-1", 63 }, { "64", 64 },
        { "65", -1 },      { "0", -1 },        { "SIGFOO", -1 },
        { "RTMIN-1", -1 }, { "RTMIN+31", -1 }, { "15x", -1 },
        { "RTMIN+", -1 },
    };
    char reason[SERVICE_REASON_CAP], *text;
    char *argv[] = { "/web" };
    struct service_definition definition = { .name = "web", .port = 80,
                                             .command = { argv, 1 } };
    case_name = "STOPSIGNAL";
    for (size_t i = 0; i < sizeof(signals) / sizeof(signals[0]); i++) {
        struct service_image image = { .stop_signal = (char *)signals[i].text };
        char expected[64];
        int rc = service_guest_config(&definition, &image, NULL, &text, reason);
        snprintf(expected, sizeof(expected), "\"stopSignal\":%d,",
                 signals[i].number);
        if (rc != (signals[i].number < 0 ? -1 : 0) ||
            (rc == 0 && (signals[i].number ? !strstr(text, expected)
                                           : strstr(text, "stopSignal") != NULL)))
            fail_case("'%s' gives %d, %s", signals[i].text, rc,
                      rc ? reason : text);
        free(text);
    }

    case_name = "the size of a configuration";
    char *large = malloc(SERVICE_GUEST_CONFIG_MAX);
    char *arguments[] = { "/web", large };
    struct service_image image = { 0 };
    definition.command = (struct service_list){ arguments, 2 };
    memset(large, 'x', SERVICE_GUEST_CONFIG_MAX);
    large[0] = '\0';
    CHECK(service_guest_config(&definition, &image, NULL, &text, reason) == 0);
    size_t room = SERVICE_GUEST_CONFIG_MAX -
                  (strlen(text) + strlen(",\"timeMs\":253402300799999}"));
    free(text);
    memset(large, 'x', room);
    large[room] = '\0';
    CHECK(service_guest_config(&definition, &image, NULL, &text, reason) == 0);
    free(text);
    large[room] = 'x';
    large[room + 1] = '\0';
    CHECK(service_guest_config(&definition, &image, NULL, &text, reason) == -1 &&
          errno == EMSGSIZE && strstr(reason, "262144") && !text);
    free(large);
}

static void clean_up(void)
{
    if (process.pid > 0 && waitpid(process.pid, NULL, WNOHANG) == 0)
        kill(process.pid, SIGKILL);
    remove_home();
}

#define CASE(name) { #name, name }
static const struct {
    const char *name;
    void (*run)(void);
} cases[] = {
    CASE(lines_of_the_guest),
    CASE(configurations),
    CASE(a_process_without_work_ends),
    CASE(a_connection_wakes_and_quiet_ends),
    CASE(the_secrets_of_the_version_before_are_hidden),
    CASE(a_connection_during_the_sleep_is_not_lost),
    CASE(a_service_that_connects_during_the_sleep_is_not_lost),
    CASE(one_that_never_sleeps_wakes_by_itself),
    CASE(failures_are_told_and_leave_nothing),
    CASE(what_is_wrong_on_disk_is_told),
    CASE(a_log_that_is_another_file_is_left_alone),
    CASE(a_link_in_place_of_the_folder_is_not_followed),
    CASE(a_disk_in_use_is_waited_for),
    CASE(the_lock_is_waited_for),
    CASE(a_new_definition_gets_a_new_process),
    CASE(a_refusal_is_judged_again),
    CASE(failures_wait_longer),
    CASE(a_start_that_fails),
    CASE(a_guest_is_not_trusted),
    CASE(a_running_service_ends),
    CASE(a_stop_for_one_vm_spares_the_next),
    CASE(sigterm_in_every_phase),
    CASE(sigkill_in_every_phase),
    CASE(connections_have_a_limit),
    CASE(a_guest_that_takes_no_connection),
    CASE(services_connect_to_each_other),
    CASE(a_guest_that_never_stops_speaking),
    CASE(a_tcp_service),
    CASE(the_sockets_cannot_be_taken),
    CASE(what_a_wake_can_do_without),
};

/* Arguments: a seed, and the name of the only case to run. */
int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "service-run") == 0)
        return be_service_run(argc - 1, argv + 1);

    uint32_t size = sizeof(executable);
    signal(SIGPIPE, SIG_IGN);
    assert(_NSGetExecutablePath(executable, &size) == 0 && mkdtemp(home));
    setenv("HOME", home, 1);
    atexit(clean_up);
    seed = argc > 1 ? (uint32_t)strtoul(argv[1], NULL, 10)
                    : (uint32_t)time(NULL);
    fprintf(stderr, "seed %u\n", seed);
    int ran = 0;
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++)
        if (argc < 3 || strcmp(argv[2], cases[i].name) == 0) {
            cases[i].run();
            ran++;
        }
    if (ran == 0) {
        fprintf(stderr, "no case is named %s\n", argv[2]);
        return 2;
    }
    printf("PASS: a service wakes, sleeps and ends, whatever fails\n");
    return 0;
}
