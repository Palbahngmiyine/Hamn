#include "service/run_steps.h"

#include <CommonCrypto/CommonDigest.h>
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <time.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/log.h"
#include "service/image.h"
#include "service/launchd.h"
#include "service/record.h"
#include "service/redact.h"
#include "service/run_guest.h"
#include "util/proc.h"

#define POLL_US 20000

static uint64_t awake_ms(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000;
}

static int fail(char *reason, const char *format, ...)
    __attribute__((format(printf, 2, 3)));

static int fail(char *reason, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(reason, SERVICE_REASON_CAP, format, arguments);
    va_end(arguments);
    return -1;
}

void service_boot_free(struct service_boot *boot)
{
    if (boot) {
        free(boot->config);
        service_redactor_free(boot->redactor);
        service_redactor_free(boot->console_redactor);
        service_redactor_free(boot->text_redactor);
    }
    free(boot);
}

/* ---- Locks ---- */

int service_steps_lock(struct service_steps *steps, int timeout_ms,
                       int (*cancelled)(void *context), void *context,
                       unsigned *failures, int64_t *age_ms,
                       char reason[SERVICE_REASON_CAP])
{
    struct vm_wait wait = { timeout_ms, cancelled, context };
    steps->request[0] = '\0';
    *failures = 0;
    *age_ms = 0;
    if (vm_lifecycle_lock_acquire_within(steps->profile.name, &steps->lock,
                                         &wait) != 0)
        return fail(reason, "another hamn command holds the lock of this "
                    "service: %s", strerror(errno));
    steps->locked = 1;
    if (service_start_request_take(steps->profile.dir, steps->request) < 0)
        logmsg("service-run: the start request is damaged and was not used");
    struct service_outcome outcome;
    char problem[SERVICE_REASON_CAP];
    int found = service_outcome_read(steps->profile.dir, &outcome, problem);
    if (found < 0)
        logmsg("service-run: cannot read the last result, starting without "
               "it: %s", problem);
    if (found == 1) {
        *failures = outcome.failures;
        *age_ms = (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000) -
                  outcome.last_failure_ms;
        service_outcome_free(&outcome);
    }
    return 0;
}

void service_steps_unlock(struct service_steps *steps)
{
    service_steps_admitted(steps);
    if (steps->locked)
        vm_lifecycle_lock_release(&steps->lock);
    steps->locked = 0;
}

/* ---- What an earlier VM left ---- */

static int remove_leftovers(const struct profile *profile, char *reason)
{
    uint64_t end = awake_ms() + SERVICE_LEFTOVER_MS;
    for (;;) {
        uint64_t now = awake_ms();
        struct vm_wait wait = { .timeout_ms = now < end ? (int)(end - now)
                                                        : 0 };
        if (vm_process_wait_gone(profile, &wait) != 0)
            return fail(reason, "a process still owns the VM of this service, "
                        "or may own it: %s", strerror(errno));
        /* A look of another process at the files can be under way, which
         * makes one attempt fail and not the next. */
        if (vm_cleanup_stale_service(profile) == 0)
            return 0;
        if (awake_ms() >= end || proc_cancelled())
            return fail(reason, "cannot remove what the last VM left: %s",
                        log_last_error());
        usleep(POLL_US);
    }
}

int service_disk_wait_free(const char *path, int timeout_ms,
                           char reason[SERVICE_REASON_CAP])
{
    uint64_t end = awake_ms() + (uint64_t)timeout_ms;
    const char *name = strrchr(path, '/') + 1;
    int fd = open(path, O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK);
    if (fd < 0) {
        int saved = errno;
        fail(reason, "cannot open the disk %s: %s", name, strerror(saved));
        errno = saved;
        return -1;
    }
    int rc;
    while ((rc = flock(fd, LOCK_EX | LOCK_NB)) != 0 && errno == EWOULDBLOCK &&
           awake_ms() < end && !proc_cancelled())
        usleep(POLL_US);
    int saved = errno;
    close(fd);
    if (rc != 0)
        fail(reason, "the disk %s is still in use: %s", name, strerror(saved));
    errno = saved;
    return rc;
}

/* A VM could not start before that, which would count as a failure of the
 * service. */
static int wait_for_disk(const char *path, char *reason)
{
    return service_disk_wait_free(path, SERVICE_LEFTOVER_MS, reason);
}

/* ---- What the VM is made of ---- */

static int check_address(const struct service_steps *steps,
                         const struct service_definition *definition,
                         char *reason)
{
    struct service_address wanted = { 0 };
    const struct service_address *have = &steps->listen_address;
    if (definition->listen &&
        service_address_parse(definition->listen, &wanted) != 0)
        return fail(reason, "the listen address cannot be read");
    if (wanted.family == have->family && wanted.port == have->port &&
        strcmp(wanted.host, have->host) == 0)
        return 0;
    return fail(reason, "launchd holds another address open than the "
                "definition says; run hamn vm stop and hamn vm start");
}

static int read_target_ports(const struct service_list *connects,
                             uint16_t *ports, char *reason)
{
    for (size_t i = 0; i < connects->count; i++) {
        struct service_definition target;
        char problem[SERVICE_REASON_CAP];
        int rc = service_definition_read(connects->items[i], &target, NULL,
                                         problem);
        ports[i] = (uint16_t)target.port;
        service_definition_free(&target);
        if (rc != 0)
            return fail(reason, "cannot read the port of service %s: %.1500s",
                        connects->items[i], problem);
    }
    return 0;
}

/* The same at every boot, so that a service does not use up the addresses of
 * macOS's DHCP server, and another one for each service. */
static int choose_mac(const char *name, char mac[18])
{
    char hash[SERVICE_HOME_HASH_CAP], text[SERVICE_HOME_HASH_CAP +
                                           PROFILE_NAME_CAP];
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    if (service_home_hash(hash) != 0)
        return -1;
    int length = snprintf(text, sizeof(text), "%s/%s", hash, name);
    CC_SHA256(text, (CC_LONG)length, digest);
    snprintf(mac, 18, "52:54:00:%02x:%02x:%02x", digest[0], digest[1],
             digest[2]);
    return 0;
}

static int disk_path(const struct service_definition *definition,
                     const char *file, char path[PATH_MAX])
{
    int length = snprintf(path, PATH_MAX, "%s/%s", definition->dir, file);
    return length > 0 && length < PATH_MAX ? 0 : -1;
}

static int read_config(const struct service_definition *definition,
                       struct service_boot *boot, char *reason)
{
    struct service_image image;
    uint16_t *ports = calloc(definition->connects.count + 1, sizeof(*ports));
    if (!ports)
        return fail(reason, "out of memory");
    int rc = read_target_ports(&definition->connects, ports, reason);
    if (rc == 0 &&
        service_image_load(definition->image_id, definition->root_gib, &image,
                           reason, SERVICE_REASON_CAP) != SERVICE_IMAGE_OK) {
        rc = -1;
    } else if (rc == 0) {
        rc = service_guest_config(definition, &image, ports, &boot->config,
                                  reason);
        service_image_free(&image);
    }
    free(ports);
    return rc;
}

/* What the service prints is looked through for the secrets of definition, and
 * of the version that it replaces, whose values its data disk can have. A record
 * that is damaged has none to tell, and keeps no service from its start; one
 * that cannot be read now may be read at the next. */
static int fill_redactors(const struct service_definition *definition,
                          struct service_boot *boot, char *reason)
{
    struct service_replacement replaced;
    char why[SERVICE_REASON_CAP];
    int found = service_replacement_read(definition->name, &replaced, why);
    if (found < 0 && errno != EINVAL)
        return fail(reason, "cannot read service-replacement.json, for the "
                    "secrets to hide: %.1000s", why);
    const struct service_map *const secrets[] = {
        &definition->secrets, &replaced.previous.secrets };
    size_t count = found == 1 ? 2 : 1;
    boot->redactor = service_redactor_create(secrets, count);
    boot->console_redactor = service_redactor_create(secrets, count);
    boot->text_redactor = service_redactor_create(secrets, count);
    service_replacement_free(&replaced);
    if (!boot->redactor || !boot->console_redactor || !boot->text_redactor)
        return fail(reason, "out of memory");
    service_redactor_ascii(boot->text_redactor); /* init and the scan do that */
    return 0;
}

static int fill_boot(const struct service_steps *steps,
                     const struct service_definition *definition,
                     struct service_boot *boot, char *reason)
{
    boot->cpus = definition->cpus;
    boot->mem_mib = definition->mem_mib;
    boot->port = definition->port;
    boot->idle_seconds = definition->idle_seconds;
    if (fill_redactors(definition, boot, reason) != 0)
        return -1;
    if (check_address(steps, definition, reason) != 0)
        return -1;
    if (!definition->image_id || !definition->root_disk)
        return fail(reason, "the service has no root disk; run hamn vm apply");
    if (disk_path(definition, definition->root_disk, boot->root_disk) != 0 ||
        (definition->data_mount_point &&
         disk_path(definition, SERVICE_DATA_DISK, boot->data_disk) != 0))
        return fail(reason, "the path of a disk is too long");
    if (choose_mac(definition->name, boot->mac) != 0)
        return fail(reason, "cannot read HOME: %s", strerror(errno));
    if (read_config(definition, boot, reason) != 0 ||
        wait_for_disk(boot->root_disk, reason) != 0 ||
        (boot->data_disk[0] && wait_for_disk(boot->data_disk, reason) != 0))
        return -1;
    return service_bootkit_prepare(&boot->kit, reason, SERVICE_REASON_CAP) ==
                   SERVICE_BOOTKIT_READY ? 0 : -1;
}

int service_steps_prepare(struct service_steps *steps, dispatch_group_t logs,
                          struct service_boot **out, int *replaced,
                          char reason[SERVICE_REASON_CAP])
{
    *out = NULL;
    *replaced = 0;
    if (dispatch_group_wait(logs, dispatch_time(DISPATCH_TIME_NOW,
                                                SERVICE_LEFTOVER_MS *
                                                    NSEC_PER_MSEC)) != 0)
        return fail(reason, "macOS did not let go of the last VM in time");
    if (remove_leftovers(&steps->profile, reason) != 0)
        return -1;
    struct service_definition definition;
    char version[SERVICE_VERSION_CAP];
    if (service_definition_read(steps->profile.name, &definition, version,
                                reason) != 0) {
        service_definition_free(&definition);
        return -1;
    }
    struct service_boot *boot = NULL;
    int rc = -1;
    if (strcmp(version, steps->version) != 0) {
        *replaced = 1;
        fail(reason, "the definition changed after this process began");
    } else if (!(boot = calloc(1, sizeof(*boot)))) {
        fail(reason, "out of memory");
    } else {
        rc = fill_boot(steps, &definition, boot, reason);
    }
    service_definition_free(&definition);
    if (rc != 0)
        service_boot_free(boot);
    else
        *out = boot;
    return rc;
}

/* ---- Admission, identity, result ---- */

int service_steps_admit(struct service_steps *steps, unsigned cpus,
                        unsigned mem_mib, char **refusal,
                        char reason[SERVICE_REASON_CAP])
{
    struct service_admission stored;
    struct admission_limits limits;
    struct admission_request request = { cpus, mem_mib };
    char problem[SERVICE_REASON_CAP];
    *refusal = NULL;
    if (service_admission_load(steps->profile.dir, &stored, problem) < 0)
        return fail(reason, "cannot read the admission limits of the last vm "
                    "start: %.1500s", problem);
    log_clear_error();
    if (admission_limits_parse(&stored.settings, &limits) != 0)
        return fail(reason, "%s", log_last_error());
    int rc = admission_admit(steps->profile.name, &request, &limits,
                             &steps->admission, refusal);
    if (rc != 0)
        fail(reason, "%s", log_last_error());
    return rc;
}

void service_steps_admitted(struct service_steps *steps)
{
    admission_lock_release(&steps->admission);
    steps->admission.fd = -1;
}

int service_steps_identify(struct vm_owner *owner, const char *pidfile,
                           const char *identity_file,
                           char reason[SERVICE_REASON_CAP])
{
    if (vm_owner_write_identity(owner, pidfile, identity_file) == 0)
        return 0;
    return fail(reason, "cannot write the identity files of the VM: %s",
                strerror(errno));
}

void service_steps_record(struct service_steps *steps,
                          struct service_outcome *outcome,
                          int failures_changed)
{
    memcpy(outcome->request, steps->request, sizeof(outcome->request));
    outcome->time_ms =
        (int64_t)(clock_gettime_nsec_np(CLOCK_REALTIME) / 1000000);
    if (service_process_self(&outcome->process) != 0 ||
        service_outcome_write(steps->profile.dir, outcome,
                              failures_changed) != 0)
        logmsg("service-run: cannot record how the wake ended: %s",
               strerror(errno));
}
