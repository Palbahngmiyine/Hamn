/*
 * hamn vmrun — VM을 소유하는 포그라운드 프로세스.
 *
 * Virtualization.framework의 VZVirtualMachine은 살아있는 프로세스가 소유해야
 * 하므로, hamn start(M1)는 이 커맨드를 데몬으로 spawn한다. M0에서는 부팅
 * 스파이크(S2) 검증을 위해 직접 실행한다.
 *
 * SIGINT/SIGTERM: 게스트에 graceful stop 요청 후 15초 내 미종료 시 강제 종료.
 *
 * vmrun/owner.h has the parts that show this process as the VM's owner: the
 * identity files, the control socket, and the guest console with its panic
 * watch. This file has vmrun's own order of them, its stop sequence and the
 * spawn guard that `vm start` hands over.
 *
 * Guest kernel panic: the guest console (hvc0) passes through the console
 * relay on its way to --serial-log. When the kernel's panic banner appears
 * there, vmrun stops the VM once the panic report has ended, or shortly after
 * the banner (vm_owner_open_console), and exits 1. Before the stop the
 * panic's reason is written to --panic-record (core/guest_panic.h), which
 * `vm status` reports until the next start removes it. The guest image
 * boots with `panic=0`, so the panicked kernel waits for this instead of
 * rebooting inside the VM, which Virtualization.framework would allow
 * without telling vmrun.
 *
 * Workspace: with --profile naming an ephemeral profile (core/workspace.h),
 * vmrun checks every WORKSPACE_CHECK_MS that the profile's workspace path is
 * still there. The first check that finds it absent stops the VM as SIGTERM
 * does, and at exit, once its identity files and control socket are gone,
 * vmrun starts "hamn workspace-reclaim <record>" detached to purge the
 * profile. A profile without a record is not watched.
 */

#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <limits.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#include <dispatch/dispatch.h>

#include "cli.h"
#include "core/log.h"
#include "core/profile.h"
#include "core/workspace.h"
#include "util/proc.h"
#include "vmrun/owner.h"
#include "vz/vz_shim.h"

#define STOP_GRACE_SEC 15
/* A test build sets a shorter interval. */
#ifndef WORKSPACE_CHECK_MS
#define WORKSPACE_CHECK_MS 10000
#endif

static vz_vm *g_vm;
static struct vm_owner g_owner = { .name = "vmrun" };
static const char *g_spawn_guard_path;
static const char *g_spawn_token;
static int g_spawn_guard_fd = -1;
static dev_t g_spawn_guard_dev;
static ino_t g_spawn_guard_ino;
static int g_spawn_guard_owned;
static int g_stop_requested;
static struct workspace g_watched; /* its path is empty when not watched */
static dispatch_source_t g_watch_timer;
static int g_reclaiming;
static char g_reclaim_log[PROFILE_PATH_CAP];

static int path_is_inode(const char *path, dev_t dev, ino_t ino,
                         mode_t type)
{
    struct stat sb;
    return path && lstat(path, &sb) == 0 && (sb.st_mode & S_IFMT) == type &&
           sb.st_dev == dev && sb.st_ino == ino;
}

static int sync_parent_dir(const char *path)
{
    char dir[PATH_MAX];
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof(dir))
        return -1;
    memcpy(dir, path, len + 1);
    char *slash = strrchr(dir, '/');
    if (!slash)
        snprintf(dir, sizeof(dir), ".");
    else if (slash == dir)
        slash[1] = '\0';
    else
        *slash = '\0';
    int fd = open(dir, O_RDONLY | O_DIRECTORY);
    if (fd < 0)
        return -1;
    int rc = fsync(fd);
    close(fd);
    return rc;
}

static void cleanup_files(void)
{
    vm_owner_release(&g_owner);
    if (g_spawn_guard_owned && g_spawn_guard_fd >= 0 &&
        path_is_inode(g_spawn_guard_path, g_spawn_guard_dev,
                      g_spawn_guard_ino, S_IFREG))
        (void)unlink(g_spawn_guard_path);
    if (g_spawn_guard_fd >= 0) {
        close(g_spawn_guard_fd);
        g_spawn_guard_fd = -1;
    }
    const char *test_ready = getenv("HAMN_TEST_VMRUN_CLEANUP_READY_FIFO");
    if (test_ready && test_ready[0]) {
        FILE *ready = fopen(test_ready, "w");
        if (ready) {
            (void)fprintf(ready, "cleaned\n");
            (void)fclose(ready);
        }
    }
}

static int spawn_guard_validate(void)
{
    if (g_spawn_guard_fd < 3 || !g_spawn_guard_path ||
        !g_spawn_guard_path[0] || !g_spawn_token ||
        strlen(g_spawn_token) != 32)
        return -1;
    for (int i = 0; i < 32; i++) {
        char ch = g_spawn_token[i];
        if (!((ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f')))
            return -1;
    }

    struct stat fd_sb, path_sb;
    if (fstat(g_spawn_guard_fd, &fd_sb) != 0 ||
        !S_ISREG(fd_sb.st_mode) || fd_sb.st_uid != geteuid() ||
        (fd_sb.st_mode & 077) != 0 || fd_sb.st_nlink != 1 ||
        lstat(g_spawn_guard_path, &path_sb) != 0 ||
        !S_ISREG(path_sb.st_mode) || fd_sb.st_dev != path_sb.st_dev ||
        fd_sb.st_ino != path_sb.st_ino)
        return -1;
    char expected[34], actual[35];
    int expected_len = snprintf(expected, sizeof(expected), "%s\n",
                                g_spawn_token);
    ssize_t n = pread(g_spawn_guard_fd, actual, sizeof(actual), 0);
    if (expected_len != 33 || n != expected_len ||
        memcmp(actual, expected, (size_t)expected_len) != 0 ||
        flock(g_spawn_guard_fd, LOCK_EX | LOCK_NB) != 0)
        return -1;
    g_spawn_guard_dev = fd_sb.st_dev;
    g_spawn_guard_ino = fd_sb.st_ino;
    g_spawn_guard_owned = 1;
    return 0;
}

static int spawn_guard_complete(void)
{
    if (!g_spawn_guard_owned || g_spawn_guard_fd < 0)
        return 0;
    if (!path_is_inode(g_spawn_guard_path, g_spawn_guard_dev,
                       g_spawn_guard_ino, S_IFREG) ||
        unlink(g_spawn_guard_path) != 0 ||
        sync_parent_dir(g_spawn_guard_path) != 0)
        return -1;
    g_spawn_guard_owned = 0;
    int fd = g_spawn_guard_fd;
    g_spawn_guard_fd = -1;
    return close(fd);
}

static int test_barrier(const char *ready_env, const char *release_env)
{
    const char *ready_path = getenv(ready_env);
    const char *release_path = getenv(release_env);
    if ((!ready_path || !ready_path[0]) &&
        (!release_path || !release_path[0]))
        return 0;
    if (!ready_path || !ready_path[0] || !release_path || !release_path[0])
        return -1;

    FILE *ready = fopen(ready_path, "w");
    if (!ready)
        return -1;
    int failed = fprintf(ready, "%d\n", getpid()) < 0;
    if (fclose(ready) != 0)
        failed = 1;
    if (failed)
        return -1;

    FILE *release = fopen(release_path, "r");
    if (!release)
        return -1;
    char line[32];
    int ok = fgets(line, sizeof(line), release) != NULL &&
             strcmp(line, "release\n") == 0;
    fclose(release);
    return ok ? 0 : -1;
}

static void on_state(void *ud, enum vz_state st)
{
    (void)ud;
    switch (st) {
    case VZ_ST_STOPPED:
        logmsg("vmrun: guest stopped");
        exit(0);
    case VZ_ST_ERROR:
        logerr("vmrun: vm entered error state");
        exit(1);
    default:
        break;
    }
}

static void handle_stop_signal(void)
{
    char *err = NULL;

    if (g_stop_requested) {
        logmsg("vmrun: force stopping");
        vz_vm_force_stop(g_vm, &err);
        exit(0);
    }
    g_stop_requested = 1;

    logmsg("vmrun: requesting guest stop");
    if (vz_vm_request_stop(g_vm, &err) != 0) {
        logerr("vmrun: %s; force stopping", err ? err : "request failed");
        free(err);
        err = NULL;
        vz_vm_force_stop(g_vm, &err);
        exit(0);
    }
    /* 유예 시간 내에 게스트가 멈추지 않으면 강제 종료 */
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW,
                                 STOP_GRACE_SEC * NSEC_PER_SEC),
                   dispatch_get_main_queue(), ^{
                       logmsg("vmrun: stop grace period expired, forcing");
                       char *e = NULL;
                       vz_vm_force_stop(g_vm, &e);
                       exit(0);
                   });
}

/* The control socket's answers: the VM's own state, whatever runs in it. */
static const char *control_state(void *context)
{
    (void)context;
    switch (vz_vm_state(g_vm)) {
    case VZ_ST_STOPPED:  return "stopped";
    case VZ_ST_RUNNING:  return "running";
    case VZ_ST_PAUSED:   return "paused";
    case VZ_ST_ERROR:    return "error";
    case VZ_ST_STARTING: return "starting";
    case VZ_ST_STOPPING: return "stopping";
    default:             return "unknown";
    }
}

static void control_stop(void *context)
{
    (void)context;
    handle_stop_signal();
}

static const struct ctlsock_handlers control_handlers = {
    .state = control_state,
    .stop = control_stop,
};

/* Main queue only, like handle_stop_signal: the first check that finds the
 * workspace absent stops the VM, unless a stop was already asked for, which
 * ends vmrun all the same. */
static void check_workspace(void)
{
    if (workspace_presence(g_watched.path) != WORKSPACE_ABSENT)
        return;
    dispatch_source_cancel(g_watch_timer);
    g_reclaiming = 1;
    logmsg("vmrun: workspace %s no longer exists; stopping the VM to delete "
           "profile %s", g_watched.path, g_watched.profile);
    if (!g_stop_requested)
        handle_stop_signal();
}

static void watch_workspace(void)
{
    g_watch_timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
                                           dispatch_get_main_queue());
    if (!g_watch_timer)
        die("vmrun: cannot create the workspace timer");
    dispatch_source_set_timer(
        g_watch_timer,
        dispatch_time(DISPATCH_TIME_NOW, WORKSPACE_CHECK_MS * NSEC_PER_MSEC),
        WORKSPACE_CHECK_MS * NSEC_PER_MSEC,
        WORKSPACE_CHECK_MS * NSEC_PER_MSEC / 10);
    dispatch_source_set_event_handler(g_watch_timer, ^{
        check_workspace();
    });
    dispatch_resume(g_watch_timer);
}

/* At exit, after cleanup_files: with the identity files and the control
 * socket gone, the purge finds the VM known to be stopped. When this fails,
 * the next vm list or vm up purges the profile. */
static void reclaim_after_exit(void)
{
    if (!g_reclaiming)
        return;
    char self[PATH_MAX], record[WORKSPACE_RECORD_CAP];
    if (!proc_self_path(self, sizeof(self)) ||
        workspace_record_format(&g_watched, record) < 0) {
        logerr("vmrun: cannot start the deletion of profile %s; vm list or "
               "vm up deletes it", g_watched.profile);
        return;
    }
    const char *argv[] = { self, "workspace-reclaim", record, NULL };
    pid_t pid = proc_spawn_daemon(argv, g_reclaim_log);
    if (pid < 0)
        logerr("vmrun: cannot start the deletion of profile %s: %s; vm list "
               "or vm up deletes it", g_watched.profile, strerror(errno));
    else
        logmsg("vmrun: deleting profile %s in process %d", g_watched.profile,
               (int)pid);
}

/* Reads the record of profile to watch its workspace; a profile without one
 * is not watched. */
static void workspace_watch_open(const char *name)
{
    struct profile profile;
    memset(&profile, 0, sizeof(profile));
    snprintf(profile.name, sizeof(profile.name), "%s", name);
    if (!profile_name_valid(name) || profile_locate(&profile) != 0)
        die("vmrun: invalid --profile %s", name);
    int found = workspace_record_read(&profile, &g_watched);
    if (found < 0)
        die("vmrun: cannot read the workspace record of profile %s", name);
    if (!found)
        return;
    if (!profile_path(&profile, "logs/vmrun.log", g_reclaim_log,
                      sizeof(g_reclaim_log)))
        die("vmrun: the log path of profile %s is too long", name);
}

/* Main queue, once: the panic is recorded; stops the VM and ends vmrun. */
static void stop_after_panic(const char *reason, void *context)
{
    (void)context;
    logmsg("vmrun: stopping the VM after a guest kernel panic (%s); the "
           "panic report is in the serial log",
           reason[0] ? reason : "no reason printed");
    char *err = NULL;
    if (vz_vm_force_stop(g_vm, &err) != 0) {
        logerr("vmrun: %s", err ? err : "force stop failed");
        free(err);
    }
    exit(1);
}

static void watch_signal(int sig)
{
    signal(sig, SIG_IGN);
    dispatch_source_t src = dispatch_source_create(
        DISPATCH_SOURCE_TYPE_SIGNAL, (uintptr_t)sig, 0,
        dispatch_get_main_queue());
    dispatch_source_set_event_handler(src, ^{
        handle_stop_signal();
    });
    dispatch_resume(src);
    /* dispatch source는 프로세스 수명 동안 유지 (의도적 누수) */
}

static int vmrun_usage(void)
{
    fprintf(stderr,
            "usage: hamn vmrun --disk <raw> [options]\n"
            "  --disk <path>         raw disk image (required, rw)\n"
            "  --seed <path>         cloud-init seed ISO (ro)\n"
            "  --serial-log <path>   serial console log file; a guest kernel\n"
            "                        panic there stops the VM\n"
            "  --panic-record <path> where that panic's reason is recorded\n"
            "  --profile <name>      the profile; an ephemeral one's VM stops\n"
            "                        and is deleted once its workspace is gone\n"
            "  --efi-vars <path>     EFI variable store (default: <disk>.efivars)\n"
            "  --machine-id <path>   persisted machine identifier\n"
            "  --mac <addr>          fixed MAC address\n"
            "  --cpus <n>            vCPU count (default 4)\n"
            "  --mem-mib <n>         memory in MiB (default 4096)\n"
            "  --nested-virtualization BOOL enable supported nested VZ\n"
            "  --share <tag>=<path>  writable virtiofs share (repeatable)\n"
            "  --share-ro <tag>=<path> read-only virtiofs share (repeatable, max %d)\n",
            VZ_MAX_SHARES);
    return 1;
}

static int parse_bool_option(const char *text, int *output)
{
    if (strcmp(text, "true") == 0) {
        *output = 1;
        return 0;
    }
    if (strcmp(text, "false") == 0) {
        *output = 0;
        return 0;
    }
    return -1;
}

int cmd_vmrun(int argc, char **argv)
{
    vz_vm_spec spec = {
        .cpus = 4,
        .mem_bytes = 4096ULL << 20,
        .serial_fd = -1,
    };
    const char *serial_log = NULL;
    const char *pidfile = NULL;
    const char *identity_file = NULL;
    const char *ctl_sock = NULL;
    const char *panic_record = NULL;
    const char *profile_name = NULL;
    char efi_default[1024];

    static const struct option opts[] = {
        { "disk", required_argument, NULL, 'd' },
        { "seed", required_argument, NULL, 's' },
        { "serial-log", required_argument, NULL, 'l' },
        { "efi-vars", required_argument, NULL, 'e' },
        { "machine-id", required_argument, NULL, 'i' },
        { "mac", required_argument, NULL, 'm' },
        { "cpus", required_argument, NULL, 'c' },
        { "mem-mib", required_argument, NULL, 'M' },
        { "share", required_argument, NULL, 'S' },
        { "share-ro", required_argument, NULL, 'R' },
        { "nested-virtualization", required_argument, NULL, 'v' },
        { "pidfile", required_argument, NULL, 'p' },
        { "identity-file", required_argument, NULL, 'I' },
        { "spawn-guard", required_argument, NULL, 'G' },
        { "spawn-guard-fd", required_argument, NULL, 'F' },
        { "spawn-token", required_argument, NULL, 'T' },
        { "ctl-sock", required_argument, NULL, 'k' },
        { "panic-record", required_argument, NULL, 'P' },
        { "profile", required_argument, NULL, 'W' },
        { 0 },
    };

    optind = 1;
    optreset = 1;
    int ch;
    while ((ch = getopt_long(argc, argv, "", opts, NULL)) != -1) {
        switch (ch) {
        case 'd':
            spec.disk_img = optarg;
            break;
        case 's':
            spec.seed_iso = optarg;
            break;
        case 'l':
            serial_log = optarg;
            break;
        case 'e':
            spec.efi_vars = optarg;
            break;
        case 'i':
            spec.machine_id_file = optarg;
            break;
        case 'm':
            spec.mac_addr = optarg;
            break;
        case 'c':
            spec.cpus = (unsigned)atoi(optarg);
            break;
        case 'M':
            spec.mem_bytes = (uint64_t)atoll(optarg) << 20;
            break;
        case 'p':
            pidfile = optarg;
            break;
        case 'I':
            identity_file = optarg;
            break;
        case 'G':
            g_spawn_guard_path = optarg;
            break;
        case 'F': {
            char *end = NULL;
            long fd = strtol(optarg, &end, 10);
            if (!end || *end != '\0' || fd < 3 || fd > INT_MAX)
                die("vmrun: invalid --spawn-guard-fd");
            g_spawn_guard_fd = (int)fd;
            break;
        }
        case 'T':
            g_spawn_token = optarg;
            break;
        case 'k':
            ctl_sock = optarg;
            break;
        case 'P':
            panic_record = optarg;
            break;
        case 'W':
            profile_name = optarg;
            break;
        case 'S':
        case 'R': {
            if (spec.nshares >= VZ_MAX_SHARES)
                die("vmrun: too many shares (max %d)", VZ_MAX_SHARES);
            char *eq = strchr(optarg, '=');
            if (!eq || eq == optarg || !eq[1])
                die("vmrun: --share must be <tag>=<path>");
            *eq = '\0';
            spec.shares[spec.nshares].tag = optarg;
            spec.shares[spec.nshares].host_path = eq + 1;
            spec.shares[spec.nshares].read_only = ch == 'R';
            spec.nshares++;
            break;
        }
        case 'v':
            if (parse_bool_option(optarg, &spec.nested_virtualization) != 0)
                die("vmrun: --nested-virtualization must be true or false");
            break;
        default:
            return vmrun_usage();
        }
    }
    if (!spec.disk_img)
        return vmrun_usage();
    if (!!pidfile != !!identity_file) {
        logerr("vmrun: --pidfile and --identity-file must be used together");
        return 1;
    }
    int guard_args = !!g_spawn_guard_path + (g_spawn_guard_fd >= 0) +
                     !!g_spawn_token;
    if (guard_args != 0 && guard_args != 3) {
        logerr("vmrun: spawn guard path, fd, and token must be used together");
        return 1;
    }
    if (guard_args && !pidfile) {
        logerr("vmrun: spawn guard requires process identity files");
        return 1;
    }
    if (!spec.efi_vars) {
        snprintf(efi_default, sizeof(efi_default), "%s.efivars",
                 spec.disk_img);
        spec.efi_vars = efi_default;
    }

    /* Exit handlers run in reverse: the reclaim starts after the cleanup. */
    atexit(reclaim_after_exit);
    atexit(cleanup_files);
    if (guard_args && spawn_guard_validate() != 0)
        die("vmrun: cannot validate inherited spawn guard");
    if (profile_name)
        workspace_watch_open(profile_name);
    const char *test_exit =
        getenv("HAMN_TEST_VMRUN_EXIT_BEFORE_IDENTITY");
    if (test_exit && strcmp(test_exit, "1") == 0)
        _exit(86);
    if (test_barrier("HAMN_TEST_VMRUN_PRE_IDENTITY_READY_FIFO",
                     "HAMN_TEST_VMRUN_PRE_IDENTITY_RELEASE_FIFO") != 0)
        die("vmrun: pre-identity startup test barrier failed");
    if (pidfile &&
        vm_owner_write_identity(&g_owner, pidfile, identity_file) != 0)
        die("vmrun: cannot persist process identity");
    if (spawn_guard_complete() != 0)
        die("vmrun: cannot complete process identity handoff");
    if (test_barrier("HAMN_TEST_VMRUN_PRE_CTL_READY_FIFO",
                     "HAMN_TEST_VMRUN_PRE_CTL_RELEASE_FIFO") != 0)
        die("vmrun: pre-control startup test barrier failed");

    char *err = NULL;
    if (serial_log) {
        spec.serial_fd = vm_owner_open_console(&g_owner, serial_log,
                                               panic_record, stop_after_panic,
                                               NULL, &err);
        if (spec.serial_fd < 0)
            die("vmrun: %s", err ? err : "cannot open the guest console");
    }
    g_vm = vz_vm_create(&spec, on_state, NULL, &err);
    if (!g_vm)
        die("vmrun: %s", err ? err : "vm creation failed");
    /* The VM holds its own duplicate; the relay sees end of input when the
     * VM releases it. */
    if (spec.serial_fd > 0)
        close(spec.serial_fd);

    if (vz_vm_start(g_vm, &err) != 0)
        die("vmrun: %s", err ? err : "vm start failed");

    logmsg("vmrun: vm started (cpus=%u mem=%lluMiB disk=%s)", spec.cpus,
           (unsigned long long)(spec.mem_bytes >> 20), spec.disk_img);

    if (ctl_sock && vm_owner_serve_control(&g_owner, ctl_sock,
                                           &control_handlers) != 0)
        die("vmrun: cannot serve control socket %s", ctl_sock);

    watch_signal(SIGINT);
    watch_signal(SIGTERM);
    if (g_watched.path[0])
        watch_workspace();
    vz_runloop();
}
