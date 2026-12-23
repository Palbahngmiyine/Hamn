/*
 * hamn start — 부팅 오케스트레이션 (멱등).
 *
 * 이미지 캐시 → 디스크 준비 → ssh 키 → seed ISO → vmrun spawn →
 * DHCP IP 발견 → ssh master 기동 순서로 진행하며, 각 단계는 이미
 * 완료되어 있으면 건너뛴다.
 */

#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include "cli.h"
#include "core/admission.h"
#include "core/control.h"
#include "core/control_locked.h"
#include "core/guest_deployment.h"
#include "core/guest_filesystem.h"
#include "core/guest_panic.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/operation.h"
#include "core/remote_mutation.h"
#include "core/mutation_lock.h"
#include "core/profile.h"
#include "core/provision.h"
#include "core/state.h"
#include "fwd/docker_observer.h"
#include "fwd/mount_inotify.h"
#include "image/disk.h"
#include "image/fetch.h"
#include "seed/cloudinit.h"
#include "service/control.h"
#include "service/start.h"
#include "sshmgr/ssh.h"
#include "util/dhcp_leases.h"
#include "util/fs.h"
#include "util/proc.h"
#include "vmrun/ctlsock.h"
#include "vz/vz_shim.h"

#define START_REEXEC_AFTER_SIGNED_UPDATE OPERATION_RESTART_REQUIRED

static int mac_ensure(const struct profile *p, char *mac, size_t cap)
{
    char path[1024];
    profile_path(p, "mac-addr", path, sizeof(path));

    FILE *f = fopen(path, "r");
    if (f) {
        int ok = fgets(mac, (int)cap, f) != NULL;
        fclose(f);
        if (ok) {
            mac[strcspn(mac, "\r\n")] = '\0';
            if (strlen(mac) == 17)
                return 0;
        }
    }
    /* locally administered, QEMU/KVM 관례 prefix 52:54:00 */
    snprintf(mac, cap, "52:54:00:%02x:%02x:%02x",
             (unsigned)arc4random_uniform(256),
             (unsigned)arc4random_uniform(256),
             (unsigned)arc4random_uniform(256));
    f = fopen(path, "w");
    if (!f)
        return -1;
    fprintf(f, "%s\n", mac);
    fclose(f);
    return 0;
}

static int append_vm_share(char entries[VZ_MAX_SHARES][PATH_MAX + 32],
                           int read_only[VZ_MAX_SHARES], size_t *count,
                           const char *tag, const char *host_path,
                           int is_read_only)
{
    if (*count == VZ_MAX_SHARES)
        return -1;
    int written = snprintf(entries[*count], PATH_MAX + 32, "%s=%s", tag,
                           host_path);
    if (written < 0 || written >= PATH_MAX + 32)
        return -1;
    read_only[*count] = is_read_only;
    (*count)++;
    return 0;
}

/* The directories the VM shares: HOME when mountHome is set, then each
 * custom mount. A mount must be an owned directory whose path is already
 * canonical, and a writable one must lie beneath the resolved HOME. Reads
 * the host filesystem only and changes nothing. Returns -1 after logging
 * the reason. */
static int prepare_vm_shares(const struct profile *p,
                             char entries[VZ_MAX_SHARES][PATH_MAX + 32],
                             int read_only[VZ_MAX_SHARES], size_t *count)
{
    char home_real[PATH_MAX];
    *count = 0;
    const char *home = getenv("HOME");
    if (!home) {
        logerr("HOME is not set");
        return -1;
    }
    if (p->mount_home) {
        if (profile_home_source(home, home_real) != 0 ||
            append_vm_share(entries, read_only, count, "home", home_real,
                            p->home_read_only) != 0) {
            logerr("cannot prepare the home mount: %s", strerror(errno));
            return -1;
        }
    } else if (!realpath(home, home_real)) {
        logerr("cannot resolve HOME: %s", strerror(errno));
        return -1;
    }
    for (size_t index = 0; index < p->mount_count; index++) {
        char source[PATH_MAX], tag[32];
        const struct profile_mount *mount = &p->mounts[index];
        if (profile_mount_source(mount, home_real, source) != 0) {
            logerr("mount %s must be an owned non-symlink directory%s",
                   mount->location, mount->writable ? " beneath HOME" : "");
            return -1;
        }
        int written = snprintf(tag, sizeof(tag), "mount%zu", index);
        if (written < 0 || written >= (int)sizeof(tag) ||
            append_vm_share(entries, read_only, count, tag, source,
                            !mount->writable) != 0) {
            logerr("cannot prepare custom mount %s", mount->location);
            return -1;
        }
    }
    return 0;
}

static int append_vm_argument(const char **arguments, size_t *count,
                              size_t capacity, const char *argument)
{
    if (!argument || *count + 1 >= capacity)
        return -1;
    arguments[(*count)++] = argument;
    return 0;
}

/* PID만 살아 있는 중간 실패 상태를 정상 start로 오인하지 않는다. */
static int running_start_ready(const struct profile *p)
{
    struct vm_state st;
    if (state_load(p, &st) != 0 || strcmp(st.state, "running") != 0 ||
        !st.ip[0] || ssh_master_alive(p) != 0)
        return 0;

    return guest_deployment_runtime_ready(
        p, st.ip, GUEST_DEPLOYMENT_RUNNING_READY_TIMEOUT_SEC) == 0;
}

#define HOST_FREE_WARNING_MIB (10ULL * 1024ULL)

/* The VM disk is a sparse file that grows with the guest's writes, and the
 * guest's Docker store fails with I/O errors once the host volume is full.
 * A start is not refused for it: it may be the way to free space in the VM. */
static void warn_if_host_volume_is_low(const struct profile *p)
{
    unsigned long long free_mib = 0;
    const char *injected = getenv("HAMN_TEST_HOST_FREE_MIB");
    if (injected)
        free_mib = strtoull(injected, NULL, 10);
    else if (fs_free_mib(p->dir, &free_mib) != 0)
        return;
    if (free_mib < HOST_FREE_WARNING_MIB)
        logmsg("warning: %llu MiB free on the volume holding %s; the VM disk "
               "can grow to %u GiB, and the guest fails with I/O errors when "
               "the volume is full", free_mib, p->dir, p->disk_gib);
}

static int rollback_incomplete_start(const struct profile *p)
{
    logmsg("rolling back incomplete start ...");
    if (vm_stop(p, NULL) != 0) {
        logerr("cannot completely roll back failed start");
        return -1;
    }
    return 0;
}

static long long monotonic_milliseconds(void)
{
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return -1;
    return (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

/* What is left of the wait until deadline for one status query, at most
 * 300 ms: at least 1, 0 once the deadline has passed, or -1 if the clock
 * fails. */
static int vmrun_query_ms(long long deadline)
{
    long long now = monotonic_milliseconds();
    if (now < 0)
        return -1;
    long long left = deadline - now;
    if (left <= 0)
        return 0;
    return left < 300 ? (int)left : 300;
}

/* Polls vmrun's control socket every half second until timeout_sec (at
 * least 1) has passed on the monotonic clock. Each status query, and the one
 * that verifies vmrun's process once it reports running, ends within what
 * is left of the wait, at most 300 ms, including any connection it opens
 * again after an unanswered close (ctlsock_query_status_within()). So a
 * vmrun that never answers, stops answering right after it reported
 * running, or closes the connections unanswered ends the wait at its
 * deadline. After the reply, verifying the process also reads process
 * information and the profile's identity files; the deadline does not bound
 * those. 0 once vmrun reports
 * running and its process is verified; -1 with errno ETIMEDOUT when the time
 * is up, ECANCELED at the next poll after the operation is cancelled outside
 * cleanup, or EINVAL for a timeout_sec below 1. */
static int wait_vmrun_running(const struct profile *p, const char *ctl,
                              int timeout_sec)
{
    if (timeout_sec < 1) {
        errno = EINVAL;
        return -1;
    }
    long long now = monotonic_milliseconds();
    if (now < 0)
        return -1;
    long long deadline = now + (long long)timeout_sec * 1000;
    char resp[256];
    for (;;) {
        if (proc_cancelled()) {
            errno = ECANCELED;
            return -1;
        }
        int query_ms = vmrun_query_ms(deadline);
        if (query_ms < 0)
            return -1;
        if (query_ms == 0) {
            errno = ETIMEDOUT;
            return -1;
        }
        if (ctlsock_query_status_within(ctl, resp, sizeof(resp),
                                        query_ms) == 0 &&
            strstr(resp, "\"running\"")) {
            query_ms = vmrun_query_ms(deadline);
            if (query_ms < 0)
                return -1;
            if (query_ms > 0 && vm_running_pid(p, query_ms) > 0)
                return 0;
        }
        now = monotonic_milliseconds();
        if (now < 0)
            return -1;
        long long left = deadline - now;
        if (left > 0) /* a cancellation signal ends the sleep early */
            usleep((useconds_t)(left < 500 ? left : 500) * 1000);
    }
}

static int test_identity_timeout_dsec(void)
{
    const char *value = getenv("HAMN_TEST_VMRUN_IDENTITY_TIMEOUT_DSEC");
    if (!value || !value[0])
        return 50;
    char *end = NULL;
    long timeout = strtol(value, &end, 10);
    if (!end || *end != '\0' || timeout < 1 || timeout > 50)
        return -1;
    return (int)timeout;
}

static int test_pre_capture_barrier(pid_t pid)
{
    const char *ready_path =
        getenv("HAMN_TEST_START_PRE_CAPTURE_READY_FIFO");
    const char *release_path =
        getenv("HAMN_TEST_START_PRE_CAPTURE_RELEASE_FIFO");
    if ((!ready_path || !ready_path[0]) &&
        (!release_path || !release_path[0]))
        return 0;
    if (!ready_path || !ready_path[0] || !release_path || !release_path[0])
        return -1;
    FILE *ready = fopen(ready_path, "w");
    if (!ready)
        return -1;
    int failed = fprintf(ready, "%d\n", pid) < 0;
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

struct start_trace {
    int enabled;
    long long started_ms;
    long long previous_ms;
};

static void start_trace_init(struct start_trace *trace)
{
    memset(trace, 0, sizeof(*trace));
    const char *enabled = getenv("HAMN_START_TRACE");
    if (!enabled || strcmp(enabled, "1") != 0)
        return;
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return;
    trace->enabled = 1;
    trace->started_ms = (long long)now.tv_sec * 1000 +
        now.tv_nsec / 1000000;
    trace->previous_ms = trace->started_ms;
}

static void start_trace_stage(struct start_trace *trace, const char *stage)
{
    if (operation_phase(stage) != 0) proc_request_cancel();
    if (!trace->enabled)
        return;
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
        return;
    long long current_ms = (long long)now.tv_sec * 1000 +
        now.tv_nsec / 1000000;
    logmsg("trace: hamn-start stage=%s elapsed_ms=%lld delta_ms=%lld",
           stage, current_ms - trace->started_ms,
           current_ms - trace->previous_ms);
    trace->previous_ms = current_ms;
}

/* Requested resources; zero keeps the profile's current value. */
struct start_options {
    unsigned cpus;
    unsigned memory_gib;
    unsigned disk_gib;
};

/* A released installation already selects its signed guest image during
 * installation.  This recovery path covers a missing local selection (for
 * example, after an interrupted cache cleanup) without ever accepting a
 * stock or unsigned image.  The managed `hamn upgrade` command verifies the
 * release manifest, both artifacts, and installs the selection atomically.
 */
static int ensure_signed_guest_image(char *image, size_t capacity,
                                     int *updated)
{
    if (!updated) {
        errno = EINVAL;
        return -1;
    }
    *updated = 0;
    if (fetch_image_ensure(image, capacity) == 0)
        return 0;
    if (errno != ENOENT)
        return -1;

    const char *invocation = cli_invocation_path();
    if (!invocation || !invocation[0]) {
        logerr("cannot prepare the signed guest image: Hamn invocation is unavailable");
        return -1;
    }

    logmsg("preparing the signed Hamn guest image (first start only) ...");
    const char *command[] = { invocation, "--headless", "system", "upgrade", "--yes", NULL };
    if (proc_run(command) != 0) {
        logerr("cannot prepare the signed guest image; run 'hamn upgrade' to see the verification error");
        return -1;
    }
    if (fetch_image_ensure(image, capacity) != 0) {
        logerr("the signed update completed without selecting a usable guest image");
        return -1;
    }
    *updated = 1;
    return 0;
}

#ifdef HAMN_TEST
int hamn_test_start_ensure_signed_guest_image(char *image, size_t capacity,
                                              int *updated)
{
    return ensure_signed_guest_image(image, capacity, updated);
}

int hamn_test_start_wait_vmrun_running(const struct profile *p,
                                       const char *ctl, int timeout_sec)
{
    return wait_vmrun_running(p, ctl, timeout_sec);
}
#endif

static int start_spawned, start_restored, start_unchanged, start_guest_damaged,
    start_refused;
/* Held from the admission of a start that launches a VM until that VM is
 * visible to other starts or the start fails. */
static struct admission_lock start_admission = { .fd = -1 };
static char *start_refusal;

/* Removes the marker of vm delete, so that vm list shows the profile again. */
static int start_reactivate(const struct profile *p)
{
    char marker[PROFILE_PATH_CAP];
    if (!profile_path(p, "deleted", marker, sizeof(marker)) ||
        fs_unlink_if_exists(marker) != 0) {
        logerr("cannot reactivate profile data: %s", strerror(errno));
        return -1;
    }
    return 0;
}

/* Admission before a start that launches a VM changes the VM, its
 * configuration or its disk. A refusal or a failure leaves them as they
 * were: a stopped VM stays stopped, a deleted profile stays deleted, and a
 * running VM that is not ready keeps running, after the guest recovery that
 * came before. */
static int start_admit(const struct profile *p)
{
    struct admission_request request = {
        .cpus = p->cpus, .memory_mib = p->mem_mib,
    };
    struct admission_limits limits;
    if (admission_limits_read(&limits) != 0)
        return -1;
    int rc = admission_admit(p->name, &request, &limits, &start_admission,
                             &start_refusal);
    if (rc == 0)
        return start_reactivate(p);
    start_refused = rc == ADMISSION_REFUSED;
    return -1;
}

#define GUEST_FILESYSTEM_CHECK_MS 15000

/* The first guest command of a start, before any guest write. A damaged
 * guest root filesystem fails every later step in a way a start cannot
 * repair: the deployment's writes fail, and so does their fencing, which
 * leaves only an unknown outcome. Reporting it as itself, before those
 * steps, keeps the outcome known. A check that cannot tell lets the start
 * go on. Returns -1 when the filesystem is damaged. */
static int check_guest_filesystem(const struct profile *p, const char *ip)
{
    struct guest_filesystem_check check;
    guest_filesystem_probe(p, ip, GUEST_FILESYSTEM_CHECK_MS, &check);
    if (guest_filesystem_damaged(&check)) {
        start_guest_damaged = 1;
        if (guest_filesystem_record(p, &check) != 0)
            logmsg("warning: cannot record the damaged guest filesystem "
                   "for vm status: %s", strerror(errno));
        logerr("the guest root filesystem of profile %s is damaged: %s; "
               "starting the VM cannot repair it, and vm reset --profile %s "
               "--yes deletes the disk and everything in the VM so that the "
               "next start creates a new one", p->name, check.detail,
               p->name);
        return -1;
    }
    if (check.state == GUEST_FILESYSTEM_UNKNOWN)
        logmsg("warning: cannot check the guest root filesystem: %s",
               check.detail);
    else if (guest_filesystem_forget(p) != 0)
        logmsg("warning: cannot remove the earlier record of a damaged "
               "guest filesystem: %s", strerror(errno));
    return 0;
}

static int cmd_start_execute(const struct start_options *options,
                            const char *profile_name)
{
    struct start_trace trace;
    start_trace_init(&trace);
    struct profile p;
    char failure[PROFILE_FAILURE_CAP];
    if (profile_load_explained(&p, profile_name, failure) != 0) {
        /* Nothing of the profile was changed yet: the caller is told so
         * with a result, which a process that ends here could not give. */
        logerr("%s", failure);
        return 1;
    }
    if (p.rosetta) {
        logerr(PROFILE_ROSETTA_REMOVED_FORMAT, p.name, p.name);
        return 1;
    }
    int mutation_fd = profile_mutation_lock(&p);
    if (mutation_fd < 0) {
        logerr("another %s profile mutation is running", p.name);
        return 1;
    }
    if (operation_begin(&p, "vm start") != 0) {
        profile_mutation_unlock(mutation_fd);
        return 1;
    }
    warn_if_host_volume_is_low(&p);
    if (vm_process_wait_spawn_transition(&p, 50) != 0) {
        logerr("an existing vmrun spawn is still in progress or uncertain");
        goto out;
    }
    struct profile running_profile = p;
    enum vm_process_state process_state = vm_process_probe(&p, NULL);
    if (process_state == VM_PROCESS_UNVERIFIED) {
        logerr("cannot verify the existing vmrun process; refusing to "
               "start or signal it");
        goto out;
    }
    int already_running = process_state == VM_PROCESS_VERIFIED;
    if (options->disk_gib && options->disk_gib < p.disk_gib) {
        start_unchanged = 1;
        logerr("disk size cannot shrink (current: %u GiB)", p.disk_gib);
        goto out;
    }
    if (options->cpus)
        p.cpus = options->cpus;
    if (options->memory_gib)
        p.mem_mib = options->memory_gib * 1024;
    if (options->disk_gib)
        p.disk_gib = options->disk_gib;
    int deployment_current = guest_deployment_is_current(&p);
    if (deployment_current < 0) {
        logerr("cannot validate guest deployment marker: %s",
               strerror(errno));
        goto out;
    }
    start_trace_stage(&trace, "profile-ready");
    char vm_shares[VZ_MAX_SHARES][PATH_MAX + 32];
    int vm_share_read_only[VZ_MAX_SHARES] = {0};
    size_t vm_share_count = 0;
    if (already_running) {
        if (running_profile.cpus != p.cpus ||
            running_profile.mem_mib != p.mem_mib ||
            running_profile.disk_gib != p.disk_gib) {
            start_unchanged = 1;
            logerr("resource change requires a stopped VM; run: hamn stop");
            goto out;
        }
        struct vm_state running_state;
        if (state_load(&p, &running_state) != 0) {
            logerr("cannot load the running VM state");
            goto out;
        }
        if (running_state.ip[0]) {
            /* A healthy socket does not prove an interrupted transaction was
             * committed. Validate and recover its backup before early success. */
            if (ssh_master_start(&p, running_state.ip, 15) != 0)
                goto out;
            start_trace_stage(&trace, "checking-guest-filesystem");
            if (check_guest_filesystem(&p, running_state.ip) != 0) {
                /* The check wrote nothing in the guest; the VM keeps
                 * running as it was. */
                start_unchanged = 1;
                goto out;
            }
            start_trace_stage(&trace, "recovering-deployment");
            if (guest_deployment_recover(&p, running_state.ip) != 0)
                goto out;
            if (deployment_current == 0 &&
                guest_deployment_refresh_locked(&p, &running_state) != 0) {
                logerr("cannot refresh the running VM guest deployment");
                goto out;
            }
            /* A rolled back or discarded backup leaves a runtime the marker
             * does not vouch for: an interrupted cold start's reconciliation
             * rolls back to the previous boot's Docker settings. Apply the
             * whole runtime before reporting a running VM. If that fails, the
             * guest keeps its record of the recovery, so the next start asks
             * for the whole runtime again. */
            if (deployment_current == 1 && guest_deployment_recovered_backup()) {
                start_trace_stage(&trace, "reapplying-deployment");
                if (guest_deployment_reapply_runtime_locked(
                        &p, &running_state) != 0) {
                    logerr("cannot apply the running VM guest runtime again");
                    goto out;
                }
            }
            if (!running_start_ready(&running_profile) && !proc_cancelled()) {
                start_trace_stage(&trace, "repairing-forwarding");
                if (guest_deployment_forward_sockets(&p, running_state.ip) != 0)
                    logerr("cannot restore the running VM socket forwards");
            }
            if (running_start_ready(&running_profile) && !proc_cancelled()) {
                if (docker_observer_start(&p, &running_state) != 0) {
                    logerr("cannot start the Docker port observer");
                    goto out;
                }
                if (mount_inotify_start(&p) != 0) {
                    logerr("cannot start the experimental mountInotify bridge");
                    goto out;
                }
                if (start_reactivate(&p) != 0)
                    goto out;
                start_trace_stage(&trace, "already-running");
                logmsg("hamn is already running (profile %s)", p.name);
                profile_mutation_unlock(mutation_fd);
                return 0;
            }
        }
        logmsg("running VM is not ready; recovering the incomplete start");
        if (proc_cancelled()) goto out;
        if (start_admit(&p) != 0)
            goto out;
        if (rollback_incomplete_start(&running_profile) != 0)
            goto out;
    } else {
        /* A stopped VM's start refuses an unusable share before its first
         * change, so the refusal is a known failure that changed nothing.
         * The shares are prepared again just before the spawn. */
        if (prepare_vm_shares(&p, vm_shares, vm_share_read_only,
                              &vm_share_count) != 0) {
            start_unchanged = 1;
            goto out;
        }
        if (start_admit(&p) != 0) {
            start_unchanged = 1;
            goto out;
        }
        if (vm_cleanup_stale(&running_profile) != 0) {
            logerr("cannot clean stale VM state before start");
            goto out;
        }
    }
    if (profile_save(&p) != 0)
        die("cannot save profile config: %s", strerror(errno));

    /* 1. 이미지 + 디스크 */
    char cache_img[1024];
    int signed_image_updated = 0;
    if (ensure_signed_guest_image(cache_img, sizeof(cache_img),
                                  &signed_image_updated) != 0)
        goto out;
    if (signed_image_updated) {
        logmsg("signed guest image is ready; restarting start with the installed Hamn version");
        profile_mutation_unlock(mutation_fd);
        return START_REEXEC_AFTER_SIGNED_UPDATE;
    }
    if (disk_prepare(&p, cache_img) != 0)
        goto out;
    start_trace_stage(&trace, "storage-ready");

    /* 2. ssh 키 + MAC */
    if (ssh_keys_ensure(&p) != 0)
        goto out;
    char mac[32];
    if (mac_ensure(&p, mac, sizeof(mac)) != 0)
        goto out;
    /* 3. 공유/로그 디렉토리. Guest runtime itself is image-owned. The shares
     * are checked again here, the closest point to the spawn that uses them. */
    char logs[PATH_MAX];
    profile_path(&p, "logs", logs, sizeof(logs));
    if (fs_mkdirs(logs, 0755) != 0)
        goto out;
    if (prepare_vm_shares(&p, vm_shares, vm_share_read_only,
                          &vm_share_count) != 0)
        goto out;
    if (cloudinit_seed_ensure(&p, 0) != 0)
        goto out;
    start_trace_stage(&trace, deployment_current == 1 ?
                      "guest-image-configuration-reused" :
                      "guest-image-configuration-required");

    /* 4. vmrun spawn */
    char self[PATH_MAX];
    if (!proc_self_path(self, sizeof(self)))
        die("cannot resolve own executable path");

    char disk[1024], seed[1024], serial[1024], efivars[1024], mid[1024];
    char panic_record[1024];
    char pidf[1024], identity[1024], spawning[1024], ctl[1024], vmlog[1024];
    char cpus_s[16], mem_s[16], guard_fd_s[16];
    const char *nested_virtualization = p.nested_virtualization ? "true" :
        "false";
    char spawn_token[VM_SPAWN_TOKEN_HEX_SIZE];

    profile_path(&p, "disk.img", disk, sizeof(disk));
    profile_path(&p, "seed.iso", seed, sizeof(seed));
    profile_path(&p, "logs/serial.log", serial, sizeof(serial));
    profile_path(&p, GUEST_PANIC_RECORD_NAME, panic_record,
                 sizeof(panic_record));
    profile_path(&p, "efi-vars.bin", efivars, sizeof(efivars));
    profile_path(&p, "machine-id.bin", mid, sizeof(mid));
    profile_path(&p, "vmrun.pid", pidf, sizeof(pidf));
    profile_path(&p, "vmrun.identity", identity, sizeof(identity));
    profile_path(&p, "vmrun.spawning", spawning, sizeof(spawning));
    profile_path(&p, "vmrun.sock", ctl, sizeof(ctl));
    profile_path(&p, "logs/vmrun.log", vmlog, sizeof(vmlog));
    snprintf(cpus_s, sizeof(cpus_s), "%u", p.cpus);
    snprintf(mem_s, sizeof(mem_s), "%u", p.mem_mib);

    struct vm_state starting_state;
    if (state_load(&p, &starting_state) != 0) {
        logerr("cannot load VM state before startup");
        goto rollback;
    }
    snprintf(starting_state.state, sizeof(starting_state.state), "starting");
    starting_state.ip[0] = '\0';
    starting_state.started_at = 0;
    if (state_save(&p, &starting_state) != 0) {
        logerr("cannot persist starting VM state");
        goto rollback;
    }
    /* The record describes the last run; left in place, it would describe
     * the run this start launches as panicked. */
    if (guest_panic_forget(&p) != 0) {
        logerr("cannot remove the record of the last guest kernel panic "
               "(%s): %s", GUEST_PANIC_RECORD_NAME, strerror(errno));
        goto rollback;
    }

    int spawn_guard_fd = -1;
    if (vm_spawn_guard_create(&p, &spawn_guard_fd, spawn_token) != 0) {
        logerr("cannot persist vmrun spawn guard");
        goto rollback;
    }
    snprintf(guard_fd_s, sizeof(guard_fd_s), "%d", spawn_guard_fd);

    const char *vmargv[60 + VZ_MAX_SHARES * 2];
    size_t vmargc = 0;
    const char *const vm_prefix[] = {
        self, "vmrun", "--disk", disk, "--seed", seed,
        "--serial-log", serial, "--panic-record", panic_record,
        "--efi-vars", efivars,
        "--machine-id", mid, "--mac", mac, "--cpus", cpus_s,
        "--mem-mib", mem_s,
        "--nested-virtualization", nested_virtualization, NULL,
    };
    for (size_t index = 0; vm_prefix[index]; index++) {
        if (append_vm_argument(vmargv, &vmargc,
                               sizeof(vmargv) / sizeof(vmargv[0]),
                               vm_prefix[index]) != 0)
            die("cannot construct vmrun command");
    }
    for (size_t index = 0; index < vm_share_count; index++) {
        if (append_vm_argument(vmargv, &vmargc,
                               sizeof(vmargv) / sizeof(vmargv[0]),
                               vm_share_read_only[index] ? "--share-ro" : "--share") != 0 ||
            append_vm_argument(vmargv, &vmargc,
                               sizeof(vmargv) / sizeof(vmargv[0]),
                               vm_shares[index]) != 0)
            die("cannot construct vmrun mount arguments");
    }
    const char *const vm_suffix[] = {
        "--pidfile", pidf, "--identity-file", identity,
        "--spawn-guard", spawning, "--spawn-guard-fd", guard_fd_s,
        "--spawn-token", spawn_token, "--ctl-sock", ctl, "--profile", p.name,
        NULL,
    };
    for (size_t index = 0; vm_suffix[index]; index++) {
        if (append_vm_argument(vmargv, &vmargc,
                               sizeof(vmargv) / sizeof(vmargv[0]),
                               vm_suffix[index]) != 0)
            die("cannot construct vmrun command");
    }
    vmargv[vmargc] = NULL;

    /* vmrun truncates the serial log. Keep the last boot's console, which
     * is what explains a start that failed before this one. */
    char serial_previous[1024];
    profile_path(&p, "logs/serial.previous.log", serial_previous,
                 sizeof(serial_previous));
    if (fs_keep_previous(serial, serial_previous) != 0)
        logmsg("warning: cannot keep the previous serial log as %s: %s",
               serial_previous, strerror(errno));
    logmsg("starting vm (cpus=%u memory=%uMiB disk=%uGiB) ...", p.cpus,
           p.mem_mib, p.disk_gib);
    pid_t vmrun_pid = proc_spawn_daemon(vmargv, vmlog);
    if (vmrun_pid < 0) {
        logerr("cannot spawn vmrun");
        (void)vm_spawn_guard_release(&p, spawn_guard_fd, 1);
        spawn_guard_fd = -1;
        goto rollback;
    }
    start_spawned = 1;
    operation_started_vm();
    if (vm_spawn_guard_release(&p, spawn_guard_fd, 0) != 0) {
        logerr("cannot hand off vmrun spawn guard");
        spawn_guard_fd = -1;
        goto out;
    }
    spawn_guard_fd = -1;
    const char *test_exit_before_identity =
        getenv("HAMN_TEST_VMRUN_EXIT_BEFORE_IDENTITY");
    if (test_exit_before_identity &&
        strcmp(test_exit_before_identity, "1") == 0 &&
        vm_process_wait_spawn_transition(&p, 50) != 0) {
        logerr("test vmrun did not exit before child identity capture");
        goto out;
    }
    if (test_pre_capture_barrier(vmrun_pid) != 0) {
        logerr("vmrun pre-capture test barrier failed; preserving state");
        goto out;
    }
    struct vm_spawned_process spawned;
    enum vm_spawn_process_result spawn_result =
        vm_process_capture_spawned((int)vmrun_pid, &spawned);
    if (spawn_result == VM_SPAWN_PROCESS_EXITED) {
        logerr("vmrun exited before persisting its startup identity");
        goto rollback;
    }
    if (spawn_result != VM_SPAWN_PROCESS_READY) {
        logerr("cannot capture exact vmrun child identity; preserving state");
        goto out;
    }
    int identity_timeout = test_identity_timeout_dsec();
    if (identity_timeout < 0) {
        logerr("invalid HAMN_TEST_VMRUN_IDENTITY_TIMEOUT_DSEC");
        if (vm_process_abort_spawned(&spawned, 30) != 0)
            goto out;
        goto rollback;
    }
    spawn_result = vm_process_wait_spawned(&p, &spawned,
                                           identity_timeout);
    if (spawn_result == VM_SPAWN_PROCESS_EXITED) {
        logerr("vmrun exited before persisting its startup identity");
        goto rollback;
    }
    if (spawn_result != VM_SPAWN_PROCESS_READY) {
        logerr("vmrun did not persist its startup process identity");
        if (vm_process_abort_spawned(&spawned, 30) != 0) {
            logerr("cannot confirm failed vmrun child termination; "
                   "preserving startup state");
            goto out;
        }
        goto rollback;
    }

    /* The VM is visible to vm_process_probe now, so the next admission
     * counts it. */
    admission_lock_release(&start_admission);
    if (wait_vmrun_running(&p, ctl, 20) != 0) {
        if (proc_cancelled())
            logerr("cancelled while waiting for the vm to run");
        else
            logerr("vm did not start; check %s", vmlog);
        goto rollback;
    }
    start_trace_stage(&trace, "vm-running");

    /* 5. 게스트 IP */
    logmsg("waiting for guest ip ...");
    char ip[64];
    int ip_ready = dhcp_wait_ip(mac, 120, ip, sizeof(ip));
    if (ip_ready != 0) {
        if (proc_cancelled())
            logerr("cancelled while waiting for the guest's dhcp lease");
        else
            logerr("timed out waiting for dhcp lease; check %s", serial);
        goto rollback;
    }
    logmsg("guest ip: %s", ip);
    start_trace_stage(&trace, "guest-ip-ready");

    struct vm_state st;
    if (state_load(&p, &st) != 0) {
        logerr("cannot load VM state after start");
        goto rollback;
    }
    snprintf(st.state, sizeof(st.state), "running");
    snprintf(st.ip, sizeof(st.ip), "%s", ip);
    st.started_at = (long long)time(NULL);
    if (state_save(&p, &st) != 0) {
        logerr("cannot persist running VM state");
        goto rollback;
    }

    /* 6. ssh (첫 부팅은 cloud-init 사용자 생성까지 대기) */
    logmsg("waiting for ssh ...");
    if (ssh_master_start(&p, ip, 180) != 0) {
        logerr("ssh did not come up; check %s (the next start keeps it as "
               "serial.previous.log)", serial);
        goto rollback;
    }
    start_trace_stage(&trace, "ssh-ready");
    start_trace_stage(&trace, "checking-guest-filesystem");
    if (check_guest_filesystem(&p, ip) != 0)
        goto rollback;

    if (provision_run_stage(&p, ip, "system") != 0 ||
        provision_run_stage(&p, ip, "user") != 0)
        goto rollback;

    /* 7. stale 배포의 cloud-init 대기는 refresh transaction이 담당한다. */
    start_trace_stage(&trace, deployment_current == 1 ?
                      "guest-deployment-reused" :
                      "guest-deployment-refresh-required");

    /* 8. 동일 fingerprint도 현재 guest gateway와 Docker 설정을 원자적으로
     * 재확인한다. DHCP 주소가 바뀌어도 host.docker.internal과 Docker의
     * host-gateway가 이전 boot 값을 유지하지 않게 한다. */
    if (deployment_current == 1) {
        if (guest_deployment_reconcile_runtime_locked(&p, &st) == 0) {
            logmsg("warm start reused current guest deployment");
        } else {
            logmsg("warm start reconciliation failed; repairing guest deployment");
            if (guest_deployment_repair_locked(&p, &st) != 0)
                goto rollback;
        }
    } else if (guest_deployment_refresh_locked(&p, &st) != 0) {
        goto rollback;
    }
    start_trace_stage(&trace, "runtime-ready");

    if (provision_run_stage(&p, ip, "after-boot") != 0 ||
        provision_run_stage(&p, ip, "ready") != 0)
        goto rollback;

    char agent_sock[1024];
    profile_path(&p, "agent.sock", agent_sock, sizeof(agent_sock));
    logmsg("agent is up: %s", agent_sock);

    /* 9. Public Docker API socket; external tools select their own context. */
    char dsock[1024];
    profile_path(&p, "docker.sock", dsock, sizeof(dsock));
    logmsg("Docker API is up: %s", dsock);
    logmsg("external Docker tools reach it with: export DOCKER_HOST=unix://%s",
           dsock);
    if (docker_observer_start(&p, &st) != 0) {
        logerr("cannot start the Docker port observer");
        goto rollback;
    }
    if (mount_inotify_start(&p) != 0) {
        logerr("cannot start the experimental mountInotify bridge");
        goto rollback;
    }
    profile_mutation_unlock(mutation_fd);
    start_trace_stage(&trace, "complete");
    logmsg("done");
    return 0;

rollback:
    admission_lock_release(&start_admission);
    proc_cleanup_begin();
    if (start_spawned && !guest_deployment_cleanup_pending() &&
        !remote_mutation_cleanup_pending()) {
        /* Stopping the VM logs its own progress and failures. The reported
         * error stays the reason the start failed, followed by the fact that
         * the VM no longer runs: a caller must not wait for it to finish
         * booting. */
        char reason[2048];
        snprintf(reason, sizeof(reason), "%s", log_last_error());
        start_restored = rollback_incomplete_start(&p) == 0;
        if (start_restored) {
            logmsg("the failed start was rolled back; the VM is stopped");
            log_set_error("%s; the failed start was rolled back and the VM "
                          "is stopped", reason[0] ? reason : "start failed");
        }
    }
    proc_cleanup_end();
out:
    profile_mutation_unlock(mutation_fd);
    return 1;
}

static int start_finish(int rc)
{
    if (rc == START_REEXEC_AFTER_SIGNED_UPDATE) return operation_restart_required();
    /* The damage is the result only while this start's own effect is known:
     * it changed nothing, or it stopped again the VM it booted. */
    if (rc != 0 && start_guest_damaged && (start_unchanged || start_restored))
        rc = HAMN_CONTROL_GUEST_FILESYSTEM_DAMAGED;
    if (rc != 0 && start_refused)
        rc = HAMN_CONTROL_ADMISSION_REFUSED;
    if (start_unchanged) return operation_finish_unchanged(rc);
    return operation_finish(rc, !remote_mutation_cleanup_pending() &&
        (start_restored || (!start_spawned &&
         guest_deployment_recovery_complete())));
}

int control_start_locked(const char *profile, unsigned cpus,
                         unsigned memory_gib, unsigned disk_gib,
                         char **refusal)
{
    *refusal = NULL;
    struct start_options options = {
        .cpus = cpus, .memory_gib = memory_gib, .disk_gib = disk_gib,
    };
    start_spawned = start_restored = start_unchanged = start_guest_damaged =
        start_refused = 0;
    int rc = cmd_start_execute(&options, profile);
    admission_lock_release(&start_admission);
    rc = start_finish(rc);
    if (rc == HAMN_CONTROL_ADMISSION_REFUSED)
        *refusal = start_refusal;
    else
        hamn_control_free(start_refusal);
    start_refusal = NULL;
    return rc;
}

/* What the start of a service had to say: added to the status after a success
 * and to the refusal after one, and alone after another failure. NULL when
 * there is nothing, or it cannot be told. */
static char *service_start_text(const char *name, int rc,
                                struct service_start_report *report)
{
    char *text = report->refusal;
    report->refusal = NULL;
    if ((!report->targets && !report->warnings) ||
        (rc == 0 && hamn_control_query(name, &text) != 0))
        return text;
    cJSON *value = text ? cJSON_Parse(text) : cJSON_CreateObject();
    if (value && report->targets &&
        cJSON_AddItemToObject(value, "startedTargets", report->targets))
        report->targets = NULL;
    if (value && report->warnings &&
        cJSON_AddItemToObject(value, "warnings", report->warnings))
        report->warnings = NULL;
    char *whole = value ? cJSON_PrintUnformatted(value) : NULL;
    cJSON_Delete(value);
    if (!whole)
        return text;
    hamn_control_free(text);
    return whole;
}

static int start_service(const char *name, char **output)
{
    struct service_start_report report = { 0 };
    int rc = service_control_start(name, NULL, &report);
    *output = service_start_text(name, rc, &report);
    service_start_report_release(&report);
    return rc;
}

int hamn_control_start(const char *profile, unsigned cpus,
                       unsigned memory_gib, unsigned disk_gib,
                       char **refusal)
{
    *refusal = NULL;
    if (!profile_name_valid(profile) || memory_gib > UINT_MAX / 1024U) {
        logerr("invalid VM resource request");
        return 2;
    }
    if (service_control_applies(profile)) {
        if (!cpus && !memory_gib && !disk_gib)
            return start_service(profile, refusal);
        logerr(PROFILE_IS_SERVICE_FORMAT, profile);
        return 1;
    }
    struct vm_lifecycle_lock lock;
    if (vm_lifecycle_lock_acquire(profile, &lock) != 0) {
        logerr("cannot lock the %s profile lifecycle", profile);
        return 1;
    }
    int rc = control_start_locked(profile, cpus, memory_gib, disk_gib,
                                  refusal);
    vm_lifecycle_lock_release(&lock);
    return rc;
}

