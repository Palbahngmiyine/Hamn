/*
 * vm apply of a service (host/core/apply.h). The Makefile compiles
 * host/core/apply.c into this test with its calls of service_definition_save
 * and vm_process_probe renamed to the two functions below, which fail or answer
 * on request.
 */
#undef service_definition_save
#undef vm_process_probe

#include <CommonCrypto/CommonDigest.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/apply.h"
#include "core/control.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "core/profile.h"
#include "service/definition.h"
#include "util/proc.h"

/* vm apply without --start. */
static int apply_file(const char *profile, const char *path, int dry_run,
                      char **result)
{
    return hamn_control_apply(&(struct hamn_control_apply_request){
        .profile = profile, .path = path, .dry_run = dry_run }, result);
}

static char home[64];
static char definition_path[96];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; last error: %s\n",          \
                    __FILE__, __LINE__, #condition, strerror(errno),          \
                    log_last_error());                                        \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* The return values of core/control.h. */
enum { OK = 0, FAILED = 1, INVALID = 2, CONFLICT = 4, UNCONFIRMED = 5,
       CANCELLED = 130 };

#define ID(digit) "sha256:" digit digit digit digit digit digit digit digit \
    digit digit digit digit digit digit digit digit
#define IMAGE ID("0011")
#define NEW_IMAGE ID("ffee")
#define MIB (1024 * 1024ll)

/* ---- The world around service_apply ---- */

static enum { SAVE_WORKS, SAVE_FAILS_BEFORE, SAVE_FAILS_AFTER } save_fault;
static enum vm_process_state vm_state;

int fault_service_definition_save(const struct service_definition *definition,
                                  char version[SERVICE_VERSION_CAP],
                                  char reason[SERVICE_REASON_CAP])
{
    if (save_fault == SAVE_FAILS_BEFORE) {
        snprintf(reason, SERVICE_REASON_CAP, "injected");
        errno = EIO;
        return -1;
    }
    int rc = service_definition_save(definition, version, reason);
    if (rc == 0 && save_fault == SAVE_FAILS_AFTER) {
        version[0] = '\0';
        snprintf(reason, SERVICE_REASON_CAP, "injected");
        errno = EIO;
        return -1;
    }
    return rc;
}

enum vm_process_state fault_vm_process_probe(const struct profile *profile,
                                             int *pid)
{
    (void)pid;
    REQUIRE(profile->kind == PROFILE_KIND_SERVICE && profile->dir[0]);
    return vm_state;
}

/* What the functions of a test do and what they were asked. */
static struct world {
    int registered;
    int prepare_fails;
    int cancel_in_prepare;
    int register_in_prepare; /* vm start, while the image is converted */
    int run_in_prepare;      /* the same, but only its VM can be seen */
    const char *change_in_prepare; /* text for config.yaml of the service */
    int lifecycle_is_held;         /* by the test itself */
    int marker_is_stuck;           /* the mark `deleted` cannot be removed */
    int prepares, sweeps, unconfirmed; /* no sweep after the last ones */
    int had_current;
    int resolves;          /* requests without an image that asked for one */
    int resolve_result;    /* what resolve returns */
    const char *change_in_resolve; /* text for the definition file */
    enum { NO_WAKE, WAKE_WRITES, WAKE_ENDS } wake_in_prepare;
    unsigned next_disk;
} world;

/* Of the next requests. */
static const struct service_registration_lock *callers_lock;

static const char *in_hamn(const char *file)
{
    static char paths[4][256];
    static int next;
    next = (next + 1) % 4;
    snprintf(paths[next], sizeof(paths[next]), "%s/.hamn/%s", home, file);
    return paths[next];
}

static void write_path(const char *path, const char *text)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0 && write(fd, text, strlen(text)) == (ssize_t)strlen(text) &&
            close(fd) == 0);
}

static int exists(const char *path)
{
    struct stat status;
    return lstat(path, &status) == 0;
}

/* Whether another open file of the lock would have to wait. */
static int is_locked(const char *file)
{
    int fd = open(in_hamn(file), O_RDWR);
    if (fd < 0)
        return 0;
    int held = flock(fd, LOCK_EX | LOCK_NB) != 0;
    close(fd);
    return held;
}

static int is_registered(void *context, const char *name)
{
    REQUIRE(context == &world && profile_name_valid(name));
    return world.registered;
}

static int resolve(void *context, const struct service_definition *desired,
                   char image_id[SERVICE_IMAGE_ID_CAP])
{
    REQUIRE(context == &world && !desired->image_id && desired->dir[0] &&
            strcmp(desired->image_reference, "nginx") == 0);
    REQUIRE(callers_lock || !is_locked(".locks/.services.lock"));
    world.resolves++;
    if (world.resolve_result != OK)
        logerr("injected");
    if (world.change_in_resolve)
        write_path(definition_path, world.change_in_resolve);
    snprintf(image_id, SERVICE_IMAGE_ID_CAP, "%s", NEW_IMAGE);
    return world.resolve_result;
}

static int prepare(void *context, const struct service_definition *desired,
                   const struct service_definition *current,
                   char root_disk[128])
{
    REQUIRE(context == &world && desired->image_id && desired->dir[0]);
    REQUIRE(exists(desired->dir));
    /* A wake of this service, or a start of another, does not wait for a
     * conversion; another registration does. */
    REQUIRE(is_locked(".locks/.services.lock"));
    char lock[128];
    snprintf(lock, sizeof(lock), ".locks/%s.lock", desired->name);
    REQUIRE(world.lifecycle_is_held || !is_locked(lock));
    world.prepares++;
    world.had_current = current != NULL;
    snprintf(root_disk, 128, "root-%u.img", ++world.next_disk);
    char path[PROFILE_PATH_CAP + 128];
    snprintf(path, sizeof(path), "%s/%s", desired->dir, root_disk);
    write_path(path, "disk");
    snprintf(path, sizeof(path), "%s/data.img", desired->dir);
    if (desired->data_mount_point && !exists(path)) {
        write_path(path, "new");
        REQUIRE(truncate(path, desired->data_gib * 1024 * MIB) == 0);
    }
    snprintf(path, sizeof(path), "%s/config.yaml", desired->dir);
    if (world.change_in_prepare)
        write_path(path, world.change_in_prepare);
    if (world.marker_is_stuck) {
        snprintf(path, sizeof(path), "%s/deleted", desired->dir);
        REQUIRE(unlink(path) == 0 && mkdir(path, 0700) == 0);
    }
    if (world.cancel_in_prepare)
        proc_request_cancel();
    if (world.register_in_prepare)
        world.registered = 1;
    if (world.run_in_prepare)
        vm_state = VM_PROCESS_VERIFIED;
    /* It runs and has stopped again before the lifecycle lock is taken. */
    if (world.wake_in_prepare == WAKE_WRITES) {
        int disk;
        snprintf(path, sizeof(path), "%s/%s", desired->dir, current->root_disk);
        REQUIRE((disk = open(path, O_WRONLY)) >= 0 &&
                pwrite(disk, "D", 1, 0) == 1 && close(disk) == 0);
    } else if (world.wake_in_prepare == WAKE_ENDS) {
        snprintf(path, sizeof(path), "%s/service-result.json", desired->dir);
        write_path(path, "{}");
    }
    return world.prepare_fails || world.cancel_in_prepare ? -1 : 0;
}

/* Removes the root disks that no definition names, as the image module does.
 * It must run after the write and under the lock. */
static void sweep(void *context)
{
    REQUIRE(context == &world && is_locked(".locks/.services.lock"));
    REQUIRE(!proc_cancelled()); /* or its work would end at once */
    world.sweeps++;
    struct service_set set;
    char reason[SERVICE_REASON_CAP], path[256];
    REQUIRE(service_set_read(&set, reason) == 0);
    for (unsigned disk = 1; disk <= world.next_disk; disk++) {
        static const char *const names[] = { "web", "db", "a", "b" };
        for (size_t index = 0; index < 4; index++) {
            int used = 0;
            char file[32];
            snprintf(file, sizeof(file), "root-%u.img", disk);
            for (size_t at = 0; at < set.count; at++)
                used |= strcmp(set.entries[at].name, names[index]) == 0 &&
                    set.entries[at].state == SERVICE_ENTRY_SERVICE &&
                    strcmp(set.entries[at].definition.root_disk, file) == 0;
            snprintf(path, sizeof(path), "%s/%s", in_hamn(names[index]), file);
            if (!used)
                (void)unlink(path);
        }
    }
    service_set_free(&set);
}

static const struct service_apply_ops ops = {
    .context = &world,
    .resolve = resolve,
    .registered = is_registered,
    .prepare = prepare,
    .sweep = sweep,
};

/* ---- Requests ---- */

/* A definition of name whose remaining keys are extra ("  key: value\n"). */
static void define(const char *name, const char *extra)
{
    char text[4096];
    snprintf(text, sizeof(text),
             "apiVersion: hamn/v1\nmetadata: {name: %s}\nspec:\n"
             "  image: {profile: default, reference: nginx}\n"
             "  port: 80\n  cpus: 1\n%s  rootGiB: 1\n%skind: Service\n", name,
             strstr(extra, "memoryMiB") ? "" : "  memoryMiB: 128\n", extra);
    write_path(definition_path, text);
}

static char *result;
static const char *definition_version; /* for the next requests */

static void has_no_secret(const char *text)
{
    REQUIRE(!strstr(text, "marker"));
}

static int apply_as(const char *profile, const char *image, int dry_run,
                    const char *version)
{
    struct service_apply_request request = {
        .profile = profile, .path = definition_path, .dry_run = dry_run,
        .image_id = image, .expected_version = version,
        .definition_version = definition_version,
        .registration = callers_lock };
    hamn_control_free(result);
    result = NULL;
    int rc = service_apply(&request, dry_run ? NULL : &ops, &result);
    has_no_secret(log_last_error());
    REQUIRE((rc == OK) == (result != NULL));
    if (result)
        has_no_secret(result);
    else
        REQUIRE(log_last_error()[0]);
    /* No lock is left behind, and that of the caller stays. */
    REQUIRE(is_locked(".locks/.services.lock") == (callers_lock != NULL));
    return rc;
}

static int apply(const char *profile)
{
    return apply_as(profile, IMAGE, 0, NULL);
}

/* The result of the last call: its action, and exactly these changes. */
static void result_is(const char *action, const char *changes)
{
    cJSON *value = cJSON_Parse(result);
    char *text = cJSON_PrintUnformatted(
        cJSON_GetObjectItemCaseSensitive(value, "changes"));
    const char *found = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(value, "action"));
    int dry_run = cJSON_IsTrue(cJSON_GetObjectItemCaseSensitive(value,
                                                                "dryRun"));
    if (!found || strcmp(found, action) != 0 || !text ||
        strcmp(text, changes) != 0 ||
        cJSON_GetArraySize(value) != (dry_run ? 8 : 6) ||
        strcmp(cJSON_GetStringValue(cJSON_GetObjectItemCaseSensitive(
                   value, "kind")), "Service") != 0) {
        fprintf(stderr, "result %s instead of %s %s\n", result, action,
                changes);
        REQUIRE(!"the expected result");
    }
    cJSON_free(text);
    cJSON_Delete(value);
}

static char *contents(const char *path)
{
    static char texts[2][PROFILE_DEFINITION_CAP + 1];
    static int next;
    next = !next;
    int fd = open(path, O_RDONLY);
    REQUIRE(fd >= 0);
    ssize_t length = read(fd, texts[next], PROFILE_DEFINITION_CAP);
    REQUIRE(length >= 0 && close(fd) == 0);
    texts[next][length] = '\0';
    return texts[next];
}

static void stored(const char *name, struct service_definition *definition,
                   char version[SERVICE_VERSION_CAP])
{
    char reason[SERVICE_REASON_CAP];
    REQUIRE(service_definition_read(name, definition, version, reason) == 0);
}

/* Refused with rc and a reason that contains mention, and web unchanged. */
static void web_refuses(int rc, const char *mention)
{
    char before[8192];
    snprintf(before, sizeof(before), "%s",
             contents(in_hamn("web/config.yaml")));
    int found = apply("web");
    if (found != rc || !strstr(log_last_error(), mention)) {
        fprintf(stderr, "%d (%s) instead of %d (%s)\n", found,
                log_last_error(), rc, mention);
        REQUIRE(!"the expected refusal");
    }
    REQUIRE(strcmp(before, contents(in_hamn("web/config.yaml"))) == 0);
    REQUIRE(world.prepares == world.sweeps + world.unconfirmed);
}

static void reset_world(void)
{
    unsigned disk = world.next_disk;
    memset(&world, 0, sizeof(world));
    world.next_disk = disk;
    save_fault = SAVE_WORKS;
    vm_state = VM_PROCESS_STALE;
}

/* The hex SHA-256 of the definition file as it is now. */
static const char *definition_digest(void)
{
    static char text[2 * CC_SHA256_DIGEST_LENGTH + 1];
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    const char *file = contents(definition_path);
    CC_SHA256(file, (CC_LONG)strlen(file), digest);
    for (size_t index = 0; index < sizeof(digest); index++)
        snprintf(text + 2 * index, 3, "%02x", digest[index]);
    return text;
}

/* ---- Cases ---- */

static void refusals_and_dry_runs_create_nothing(void)
{
    define("web", "");
    REQUIRE(apply("other") == INVALID &&
            strstr(log_last_error(), "names profile web"));
    REQUIRE(apply("a/b") == INVALID);
    define("web", "  listen: 0.0.0.0:80\n");
    REQUIRE(apply("web") == INVALID);
    define("web", "  secretEnv: [API_KEY]\n");
    unsetenv("API_KEY");
    REQUIRE(apply("web") == INVALID &&
            strstr(log_last_error(), "API_KEY has no stored value"));
    REQUIRE(setenv("API_KEY", "\xff", 1) == 0);
    REQUIRE(apply("web") == INVALID &&
            strstr(log_last_error(), "not UTF-8"));
    unsetenv("API_KEY");
    define("web", "  connects: [db]\n");
    REQUIRE(apply("web") == CONFLICT &&
            strstr(log_last_error(), "no service db"));
    define("web", "  connects: [db]\n  listen: 127.0.0.1:1\n");
    REQUIRE(apply("web") == INVALID); /* no protocol */
    char name[PROFILE_NAME_CAP];
    memset(name, 'n', sizeof(name) - 1);
    name[sizeof(name) - 1] = '\0'; /* HOME, /.hamn/ and 63 bytes: too long */
    define(name, "");
    REQUIRE(apply(name) == INVALID && strstr(log_last_error(), "Unix sockets"));
    define("web", "");
    REQUIRE(apply_as("web", IMAGE, 0, "0123") == CONFLICT);
    REQUIRE(world.resolves == 0);
    static const int refusals[] = { FAILED, INVALID, CANCELLED };
    for (int index = 0; index < 3; index++) {
        world.resolve_result = refusals[index];
        REQUIRE(apply_as("web", NULL, 0, NULL) == refusals[index] &&
                strcmp(log_last_error(), "injected") == 0);
    }
    REQUIRE(world.resolves == 3);
    world.resolve_result = OK;

    REQUIRE(apply_as("web", NULL, 1, NULL) == OK);
    result_is("create", "[]");
    REQUIRE(strstr(result, "\"version\":null") &&
            strstr(result, "\"definition\":{\"name\":\"web\",\"image\":"
                           "{\"profile\":\"default\",\"reference\":\"nginx\"}"));
    /* Its image takes minutes to build. When the file is another one by then,
     * even one that cannot be read, no lock is taken for it. */
    char member[128];
    snprintf(member, sizeof(member), "\"definitionVersion\":\"%s\"",
             definition_digest());
    REQUIRE(strstr(result, member));
    char version[65];
    snprintf(version, sizeof(version), "%s", definition_digest());
    definition_version = version;
    define("web", "  args: [other]\n");
    REQUIRE(apply("web") == CONFLICT &&
            strstr(log_last_error(), "definition file was changed"));
    write_path(definition_path, "kind: Serv");
    REQUIRE(apply("web") == CONFLICT);
    REQUIRE(apply_as("web", NULL, 1, NULL) == CONFLICT);
    definition_version = NULL;
    define("web", "");
    /* The command that everyone uses reads the same files. */
    char *text;
    REQUIRE(apply_file("web", definition_path, 1, &text) == 0 &&
            strstr(text, "\"kind\":\"Service\""));
    hamn_control_free(text);
    REQUIRE(apply_file("web", definition_path, 0, &text) == FAILED);
    REQUIRE(!exists(in_hamn("")) && world.prepares == 0);
    REQUIRE(mkdir(in_hamn(""), 0700) == 0);
    REQUIRE(apply_as("web", NULL, 1, NULL) == OK &&
            !exists(in_hamn(".locks")) && !exists(in_hamn("web")));
}

static void a_definition_creates_changes_or_does_nothing(void)
{
    struct service_definition web;
    struct stat status;
    char version[SERVICE_VERSION_CAP], first[SERVICE_VERSION_CAP];
    reset_world();
    define("web", "  secretEnv: [API_KEY, EMPTY]\n");
    REQUIRE(setenv("API_KEY", "marker-1", 1) == 0 &&
            setenv("EMPTY", "", 1) == 0);
    REQUIRE(apply("web") == OK);
    result_is("create", "[]");
    REQUIRE(world.prepares == 1 && world.sweeps == 1 && !world.had_current);
    stored("web", &web, version);
    REQUIRE(strstr(result, version));
    REQUIRE(strcmp(web.image_id, IMAGE) == 0 &&
            strcmp(service_map_get(&web.secrets, "API_KEY"), "marker-1") == 0 &&
            strcmp(service_map_get(&web.secrets, "EMPTY"), "") == 0);
    REQUIRE(lstat(in_hamn("web"), &status) == 0 &&
            (status.st_mode & 0777) == 0700);
    REQUIRE(lstat(in_hamn("web/config.yaml"), &status) == 0 &&
            (status.st_mode & 0777) == 0600);
    char disk[64];
    snprintf(disk, sizeof(disk), "web/%s", web.root_disk);
    REQUIRE(exists(in_hamn(disk))); /* the sweep saw the new definition */
    service_definition_free(&web);

    /* The same again needs neither a stop nor an image, nor the values. */
    unsetenv("API_KEY");
    unsetenv("EMPTY");
    world.registered = 1;
    vm_state = VM_PROCESS_VERIFIED;
    REQUIRE(apply("web") == OK);
    result_is("none", "[]");
    REQUIRE(strstr(result, version) && world.prepares == 1);

    /* A change needs a stopped service, whoever may start it. */
    define("web", "  secretEnv: [API_KEY, EMPTY]\n  memoryMiB: 256\n");
    web_refuses(CONFLICT, "is not stopped");
    vm_state = VM_PROCESS_STALE;
    web_refuses(CONFLICT, "is not stopped");
    world.registered = -1;
    web_refuses(FAILED, "cannot tell whether");
    world.registered = 0;
    vm_state = VM_PROCESS_VERIFIED;
    web_refuses(CONFLICT, "is not stopped");
    vm_state = VM_PROCESS_UNVERIFIED;
    web_refuses(FAILED, "cannot tell whether");
    REQUIRE(world.prepares == 1);
    vm_state = VM_PROCESS_STALE;

    /* A dry run says the same while it runs, and changes nothing. */
    world.registered = 1;
    memcpy(first, version, sizeof(first));
    REQUIRE(apply_as("web", NULL, 1, NULL) == OK);
    result_is("configure",
              "[{\"key\":\"memoryMiB\",\"from\":128,\"to\":256}]");
    REQUIRE(strstr(result, first));
    REQUIRE(apply_as("web", NEW_IMAGE, 1, first) == OK);
    result_is("configure",
              "[{\"key\":\"memoryMiB\",\"from\":128,\"to\":256},"
              "{\"key\":\"image.id\",\"from\":\"" IMAGE "\",\"to\":\""
              NEW_IMAGE "\"}]");
    world.registered = 0;

    /* New values: only the names are shown. The one that is not given stays,
     * the one that is not named any more goes. */
    REQUIRE(setenv("API_KEY", "marker-2", 1) == 0);
    REQUIRE(apply_as("web", NEW_IMAGE, 0, first) == OK);
    result_is("configure",
              "[{\"key\":\"memoryMiB\",\"from\":128,\"to\":256},"
              "{\"key\":\"secretEnv\",\"names\":[\"API_KEY\"]},"
              "{\"key\":\"image.id\",\"from\":\"" IMAGE "\",\"to\":\""
              NEW_IMAGE "\"}]");
    REQUIRE(world.prepares == 2 && world.sweeps == 2 && world.had_current);
    unsetenv("API_KEY");
    REQUIRE(apply_as("web", NEW_IMAGE, 0, first) == CONFLICT &&
            strstr(log_last_error(), "changed by another command"));
    define("web", "  secretEnv: [API_KEY]\n  memoryMiB: 256\n");
    REQUIRE(apply_as("web", NEW_IMAGE, 0, NULL) == OK);
    result_is("configure", "[{\"key\":\"secretEnv\",\"names\":[\"EMPTY\"]}]");
    stored("web", &web, version);
    REQUIRE(web.secrets.count == 1 &&
            strcmp(service_map_get(&web.secrets, "API_KEY"), "marker-2") == 0);
    service_definition_free(&web);
}

static void a_profile_keeps_its_kind(void)
{
    char *text;
    reset_world();
    REQUIRE(mkdir(in_hamn("docker"), 0700) == 0);
    write_path(in_hamn("docker/config.yaml"), "cpus: 2\n");
    define("docker", "");
    for (int deleted = 0; deleted < 2; deleted++) {
        REQUIRE(apply("docker") == CONFLICT &&
                strstr(log_last_error(), "is a Docker VM"));
        REQUIRE(apply_as("docker", NULL, 1, NULL) == CONFLICT);
        write_path(in_hamn("docker/deleted"), "x");
    }
    REQUIRE(strcmp(contents(in_hamn("docker/config.yaml")), "cpus: 2\n") == 0);

    write_path(definition_path, "apiVersion: hamn/v1\nkind: Profile\n"
               "metadata: {name: web}\nspec: {}\n");
    char before[8192];
    snprintf(before, sizeof(before), "%s", contents(in_hamn("web/config.yaml")));
    for (int deleted = 0; deleted < 2; deleted++) {
        for (int dry_run = 0; dry_run < 2; dry_run++) {
            REQUIRE(apply_file("web", definition_path, dry_run, &text) == CONFLICT && !text &&
                    strstr(log_last_error(), "is a service"));
        }
        write_path(in_hamn("web/deleted"), "x");
    }
    REQUIRE(strcmp(before, contents(in_hamn("web/config.yaml"))) == 0);
    REQUIRE(unlink(in_hamn("web/deleted")) == 0 && world.prepares == 0);
}

static void the_data_disk_outlives_the_service(void)
{
    struct service_definition web;
    char version[SERVICE_VERSION_CAP];
    reset_world();
    /* A new service finds a data disk of an earlier, unfinished apply. */
    define("web", "  data: {mountPoint: /data, sizeGiB: 1}\n");
    write_path(in_hamn("web/data.img"), "keep");
    REQUIRE(truncate(in_hamn("web/data.img"), 1024 * MIB) == 0);
    REQUIRE(apply("web") == OK);
    define("web", "  data: {mountPoint: /data, sizeGiB: 2}\n");
    web_refuses(CONFLICT, "size of a data disk cannot change");
    /* Deleted: its definition is kept, its root disk is not. */
    write_path(in_hamn("web/deleted"), "soft-deleted\n");
    web_refuses(CONFLICT, "size of a data disk cannot change");
    define("web", "  data: {mountPoint: /data, sizeGiB: 1}\n");
    REQUIRE(apply_as("web", NULL, 1, NULL) == OK);
    result_is("create", "[]");
    REQUIRE(exists(in_hamn("web/deleted")));
    /* The mark goes last. When it cannot, the service is still deleted. */
    world.marker_is_stuck = 1;
    REQUIRE(apply("web") == UNCONFIRMED &&
            strstr(log_last_error(), "still counts as deleted"));
    world.unconfirmed++;
    REQUIRE(rmdir(in_hamn("web/deleted")) == 0);
    write_path(in_hamn("web/deleted"), "soft-deleted\n");
    world.marker_is_stuck = 0;
    REQUIRE(apply("web") == OK);
    result_is("create", "[]");
    REQUIRE(world.had_current && !exists(in_hamn("web/deleted")));
    REQUIRE(strncmp(contents(in_hamn("web/data.img")), "keep", 4) == 0);
    stored("web", &web, version);
    REQUIRE(web.data_gib == 1);
    service_definition_free(&web);
    /* Left out for a while, the disk stays and still counts. */
    define("web", "");
    REQUIRE(apply("web") == OK && exists(in_hamn("web/data.img")));
    define("web", "  data: {mountPoint: /data, sizeGiB: 3}\n");
    web_refuses(CONFLICT, "size of a data disk cannot change");
}

static void has_data_disk(const char *path, int gib)
{
    struct stat status;
    REQUIRE(lstat(in_hamn(path), &status) == 0 &&
            status.st_size == gib * 1024 * MIB);
}

/* A data disk that no service had must not fix the size for the next try. */
static void a_failure_takes_back_a_new_data_disk(void)
{
    reset_world();
    define("a", "  data: {mountPoint: /data, sizeGiB: 1}\n");
    world.prepare_fails = 1;
    REQUIRE(apply("a") == FAILED && !exists(in_hamn("a")));
    world.prepare_fails = 0;
    save_fault = SAVE_FAILS_BEFORE;
    REQUIRE(apply("a") == FAILED && !exists(in_hamn("a")));
    save_fault = SAVE_WORKS;
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        world.cancel_in_prepare = 1;
        _exit(proc_cancel_install() == 0 ? apply("a") : 99);
    }
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
            WEXITSTATUS(status) == CANCELLED && !exists(in_hamn("a")));
    /* The definition may be stored, and then it needs the disk. */
    define("a", "  data: {mountPoint: /data, sizeGiB: 2}\n");
    save_fault = SAVE_FAILS_AFTER;
    REQUIRE(apply("a") == UNCONFIRMED);
    has_data_disk("a/data.img", 2);
    save_fault = SAVE_WORKS;
    REQUIRE(apply("a") == OK);
    result_is("none", "[]");

    /* One that was there is never touched. */
    define("a", "  data: {mountPoint: /data, sizeGiB: 2}\n  memoryMiB: 256\n");
    world.prepare_fails = 1;
    REQUIRE(apply("a") == FAILED);
    has_data_disk("a/data.img", 2);
    /* The user lost it, and prepare makes another; the service, whose stored
     * definition names it, starts meanwhile and may write to it. */
    REQUIRE(unlink(in_hamn("a/data.img")) == 0);
    world.prepare_fails = 0;
    world.register_in_prepare = 1;
    REQUIRE(apply("a") == CONFLICT);
    has_data_disk("a/data.img", 2);
    /* Nothing starts a deleted one. */
    REQUIRE(unlink(in_hamn("a/data.img")) == 0);
    write_path(in_hamn("a/deleted"), "soft-deleted\n");
    reset_world();
    world.prepare_fails = 1;
    REQUIRE(apply("a") == FAILED && !exists(in_hamn("a/data.img")));
    world.prepare_fails = 0;
    define("a", "  data: {mountPoint: /data, sizeGiB: 3}\n");
    REQUIRE(apply("a") == OK);
    has_data_disk("a/data.img", 3);

    /* A stored service gets data, but starts with its old definition. */
    define("b", "");
    REQUIRE(apply("b") == OK);
    define("b", "  data: {mountPoint: /data, sizeGiB: 1}\n");
    world.register_in_prepare = 1;
    REQUIRE(apply("b") == CONFLICT && !exists(in_hamn("b/data.img")) &&
            exists(in_hamn("b/config.yaml")));
    reset_world();
    define("b", "  data: {mountPoint: /data, sizeGiB: 2}\n");
    REQUIRE(apply("b") == OK);
    has_data_disk("b/data.img", 2);
}

/* The service is stopped when apply looks first, and not when it would
 * write. */
static void a_start_during_the_conversion_wins(void)
{
    struct service_definition web;
    char version[SERVICE_VERSION_CAP], disk[64];
    stored("web", &web, version);
    snprintf(disk, sizeof(disk), "web/%s", web.root_disk);
    service_definition_free(&web);
    define("web", "  memoryMiB: 710\n");
    for (int run = 0; run < 2; run++) {
        reset_world();
        world.register_in_prepare = !run;
        world.run_in_prepare = run;
        web_refuses(CONFLICT, "is not stopped");
        REQUIRE(world.prepares == 1 && world.sweeps == 1);
        REQUIRE(exists(in_hamn(disk)));
    }
    reset_world();
    REQUIRE(apply("web") == OK);
}

/* The copy of the root disk is torn, or older than what the service wrote,
 * and nothing can be seen of its VM any more. */
static void a_service_that_ran_during_the_copy_is_not_replaced(void)
{
    define("web", "  memoryMiB: 711\n");
    for (int wake = WAKE_WRITES; wake <= WAKE_ENDS; wake++) {
        reset_world();
        world.wake_in_prepare = wake;
        web_refuses(CONFLICT, "ran while its root disk was copied");
        REQUIRE(world.prepares == 1 && world.sweeps == 1);
    }
    reset_world();
    REQUIRE(apply("web") == OK);
    REQUIRE(unlink(in_hamn("web/service-result.json")) == 0);
    define("web", "  memoryMiB: 710\n");
    REQUIRE(apply("web") == OK);
}

/* A request without an image: the one that the reference means now counts. */
static void the_reference_is_resolved_once(void)
{
    struct service_definition web;
    char version[SERVICE_VERSION_CAP];
    reset_world();
    REQUIRE(apply_as("web", NULL, 1, NULL) == OK && world.resolves == 0);
    REQUIRE(apply_as("web", NULL, 0, NULL) == OK && world.resolves == 1);
    result_is("configure", "[{\"key\":\"image.id\",\"from\":\"" IMAGE
              "\",\"to\":\"" NEW_IMAGE "\"}]");
    stored("web", &web, version);
    REQUIRE(strcmp(web.image_id, NEW_IMAGE) == 0);
    service_definition_free(&web);
    REQUIRE(apply_as("web", NULL, 0, NULL) == OK && world.resolves == 2);
    result_is("none", "[]");
    REQUIRE(world.prepares == 1);
    /* What was read before the image was looked up is what is applied. */
    char later[4096];
    define("web", "  memoryMiB: 999\n");
    snprintf(later, sizeof(later), "%s", contents(definition_path));
    define("web", "  memoryMiB: 712\n");
    world.change_in_resolve = later;
    REQUIRE(apply_as("web", NULL, 0, NULL) == OK);
    world.change_in_resolve = NULL;
    stored("web", &web, version);
    REQUIRE(web.mem_mib == 712);
    service_definition_free(&web);
    define("web", "  memoryMiB: 710\n");
    REQUIRE(apply("web") == OK);
}

static void the_file_of_the_dry_run_is_applied(void)
{
    char version[65];
    reset_world();
    define("web", "  memoryMiB: 720\n");
    REQUIRE(apply_as("web", NEW_IMAGE, 1, NULL) == OK);
    snprintf(version, sizeof(version), "%s", definition_digest());
    definition_version = version;
    define("web", "  memoryMiB: 721\n");
    web_refuses(CONFLICT, "definition file was changed");
    REQUIRE(world.prepares == 0);
    define("web", "  memoryMiB: 720\n");
    REQUIRE(apply("web") == OK);
    result_is("configure",
              "[{\"key\":\"memoryMiB\",\"from\":710,\"to\":720}]");
    definition_version = NULL;
    /* Also when the file is of another kind by the time the image is built. */
    for (int start = 0; start < 2; start++) {
        char *text;
        write_path(definition_path, "apiVersion: hamn/v1\nkind: Profile\n"
                   "metadata: {name: fresh}\nspec: {}\n");
        REQUIRE(hamn_control_apply(&(struct hamn_control_apply_request){
                    .profile = "fresh", .path = definition_path,
                    .start = start, .image_id = NEW_IMAGE,
                    .expected_version = "", .definition_version = version },
                &text) == CONFLICT && !text);
        REQUIRE(strstr(log_last_error(), "definition file was changed") &&
                !exists(in_hamn("fresh")));
    }
}

static void a_failure_leaves_the_definition(void)
{
    char before[8192], other[8192];
    reset_world();
    define("web", "  memoryMiB: 512\n");
    world.prepare_fails = 1;
    /* prepare says why by itself. */
    web_refuses(FAILED, "");
    REQUIRE(world.prepares == 1);
    world.prepare_fails = 0;
    save_fault = SAVE_FAILS_BEFORE;
    web_refuses(FAILED, "cannot save the definition: injected");

    /* Somebody wrote the file while the image was converted. */
    snprintf(before, sizeof(before), "%s", contents(in_hamn("web/config.yaml")));
    snprintf(other, sizeof(other), "%s", before);
    char *port = strstr(other, "port: 80");
    REQUIRE(port);
    port[6] = '9';
    save_fault = SAVE_WORKS;
    world.change_in_prepare = other;
    REQUIRE(apply("web") == FAILED &&
            strstr(log_last_error(), "is being changed"));
    REQUIRE(strcmp(contents(in_hamn("web/config.yaml")), other) == 0);
    world.change_in_prepare = NULL;
    write_path(in_hamn("web/config.yaml"), before);
    REQUIRE(world.prepares == world.sweeps);

    /* The new file is there, but perhaps not after a power cut: the disk of
     * the old one stays until it is certain. */
    struct service_definition web;
    char version[SERVICE_VERSION_CAP], old_disk[64], new_disk[64];
    stored("web", &web, version);
    snprintf(old_disk, sizeof(old_disk), "web/%s", web.root_disk);
    service_definition_free(&web);
    write_path(in_hamn(old_disk), "disk"); /* swept with the foreign write */
    save_fault = SAVE_FAILS_AFTER;
    REQUIRE(apply("web") == UNCONFIRMED &&
            strstr(log_last_error(), "not confirmed durable"));
    world.unconfirmed++;
    stored("web", &web, version);
    snprintf(new_disk, sizeof(new_disk), "web/%s", web.root_disk);
    service_definition_free(&web);
    REQUIRE(strcmp(old_disk, new_disk) != 0 && exists(in_hamn(old_disk)) &&
            exists(in_hamn(new_disk)));
    save_fault = SAVE_WORKS;
    REQUIRE(apply("web") == OK);
    result_is("none", "[]");

    /* A first apply that fails leaves no profile, and one that was killed
     * does not stand in the way of the next. */
    define("db", "");
    world.prepare_fails = 1;
    REQUIRE(apply("db") == FAILED && !exists(in_hamn("db")));
    /* Any later sweep takes the disk that was kept above. */
    REQUIRE(!exists(in_hamn(old_disk)) && exists(in_hamn(new_disk)));
    REQUIRE(mkdir(in_hamn("db"), 0700) == 0);
    /* Stages of the image module and of an atomic write, too. */
    static const char *const left[] = { "db/root-99.img", "db/data.img",
        "db/root-0123456789abcdef.img.stage", "db/data.img.stage",
        "db/service.plist.tmp.1.2", "db/service-result.json.tmp.1.2" };
    for (size_t index = 0; index < sizeof(left) / sizeof(left[0]); index++)
        write_path(in_hamn(left[index]), "");
    write_path(in_hamn("db/photo.jpg"), "x");
    world.prepare_fails = 0;
    int prepares = world.prepares;
    REQUIRE(apply("db") != OK && strstr(log_last_error(), "not adopted") &&
            world.prepares == prepares);
    REQUIRE(unlink(in_hamn("db/photo.jpg")) == 0);
    REQUIRE(apply("db") == OK);
    result_is("create", "[]");

    /* A file that cannot be read is not replaced. */
    write_path(in_hamn("db/config.yaml"), "kind: Service\ncpus: x\n");
    REQUIRE(apply("db") == FAILED);
    REQUIRE(strcmp(contents(in_hamn("db/config.yaml")),
                   "kind: Service\ncpus: x\n") == 0);
    /* It also stops every other change, since it may connect to anything. */
    define("web", "  memoryMiB: 640\n");
    web_refuses(CONFLICT, "profile db may be a service");
    REQUIRE(unlink(in_hamn("db/config.yaml")) == 0);
    define("db", "");
    REQUIRE(apply("db") == OK);
}

static void a_replacement_applies_under_the_lock_it_holds(void)
{
    struct service_registration_lock lock;
    reset_world();
    REQUIRE(service_registration_lock_acquire(&lock) == 0);
    callers_lock = &lock;
    define("web", "  memoryMiB: 700\n");
    REQUIRE(apply("web") == OK);
    result_is("configure",
              "[{\"key\":\"memoryMiB\",\"from\":512,\"to\":700}]");
    world.prepare_fails = 1;
    define("web", "  memoryMiB: 701\n");
    REQUIRE(apply("web") == FAILED);
    callers_lock = NULL;
    service_registration_lock_release(&lock);
}

static void a_name_has_one_spelling(void)
{
    reset_world();
    if (!exists(in_hamn("WEB"))) /* a volume that tells them apart */
        return;
    define("WEB", "");
    REQUIRE(apply("WEB") == CONFLICT &&
            strstr(log_last_error(), "differs only in case"));
}

/* ---- Several processes ---- */

static int wait_for(pid_t child)
{
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && WIFEXITED(status));
    return WEXITSTATUS(status);
}

/* Runs the apply of web in a child while lock is held here, waits until
 * nothing but the lock can hold it up, cancels it, and gives its result. */
static int cancelled_while_waiting(const char *lock, const char *message)
{
    int output[2];
    char line[4096];
    size_t used = 0;
    int held = vm_lock_file_open(lock);
    REQUIRE(held >= 0 && flock(held, LOCK_EX) == 0 && pipe(output) == 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        alarm(60);
        close(held);
        /* The lines of the log, and what prepare writes, show the way. */
        if (dup2(output[1], 1) < 0 || proc_cancel_install() != 0)
            _exit(99);
        close(output[0]);
        close(output[1]);
        struct service_apply_request request = {
            .profile = "web", .path = definition_path, .image_id = IMAGE };
        char *text;
        _exit(service_apply(&request, &ops, &text));
    }
    close(output[1]);
    if (message) {
        do {
            ssize_t count = read(output[0], line + used,
                                 sizeof(line) - 1 - used);
            REQUIRE(count > 0);
            used += (size_t)count;
            line[used] = '\0';
        } while (!strstr(line, message));
    } else {
        /* The registration lock is taken, and prepare left its disk: then
         * the lifecycle lock is what comes next. */
        char disk[64];
        snprintf(disk, sizeof(disk), "web/root-%u.img", world.next_disk + 1);
        for (int round = 0; !exists(in_hamn(disk)); round++) {
            REQUIRE(round < 6000);
            usleep(10 * 1000);
        }
    }
    REQUIRE(kill(child, SIGTERM) == 0);
    int rc = wait_for(child);
    close(output[0]);
    close(held);
    return rc;
}

static void waiting_for_a_lock_can_be_cancelled(void)
{
    char before[8192];
    reset_world();
    define("web", "  memoryMiB: 768\n");
    snprintf(before, sizeof(before), "%s", contents(in_hamn("web/config.yaml")));
    REQUIRE(cancelled_while_waiting(".services.lock", "waiting for another") ==
            CANCELLED);
    world.lifecycle_is_held = 1;
    REQUIRE(cancelled_while_waiting("web.lock", NULL) == CANCELLED);
    world.lifecycle_is_held = 0;
    /* An interrupted conversion is no failure of its own. */
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        world.cancel_in_prepare = 1;
        _exit(proc_cancel_install() == 0 ? apply("web") : 99);
    }
    REQUIRE(wait_for(child) == CANCELLED);
    REQUIRE(strcmp(before, contents(in_hamn("web/config.yaml"))) == 0);
}

/* Two definitions that are fine one by one: the first one stored wins. */
static void overlapping_registrations_do_not_make_a_cycle(void)
{
    reset_world();
    define("a", "");
    REQUIRE(apply("a") == OK);
    define("b", "");
    REQUIRE(apply("b") == OK);
    for (int round = 0; round < 8; round++) {
        int gate[2];
        pid_t children[2];
        REQUIRE(pipe(gate) == 0);
        for (int index = 0; index < 2; index++) {
            children[index] = fork();
            REQUIRE(children[index] >= 0);
            if (children[index] == 0) {
                char byte;
                close(gate[1]);
                alarm(60);
                snprintf(definition_path, sizeof(definition_path),
                         "%s/%d.yaml", home, index);
                define(index ? "b" : "a",
                       index ? "  connects: [a]\n" : "  connects: [b]\n");
                if (read(gate[0], &byte, 1) != 0)
                    _exit(99);
                struct service_apply_request request = {
                    .profile = index ? "b" : "a", .path = definition_path,
                    .image_id = IMAGE };
                char *text;
                _exit(service_apply(&request, &ops, &text));
            }
        }
        close(gate[0]);
        close(gate[1]);
        int first = wait_for(children[0]), second = wait_for(children[1]);
        world.next_disk++; /* the children took this name */
        REQUIRE((first == OK && second == CONFLICT) ||
                (first == CONFLICT && second == OK));
        define(first == OK ? "a" : "b", "");
        REQUIRE(apply(first == OK ? "a" : "b") == OK);
    }
}

int main(void)
{
    snprintf(home, sizeof(home), "%s", "/tmp/hamn-service-apply-XXXXXX");
    REQUIRE(mkdtemp(home) && setenv("HOME", home, 1) == 0);
    snprintf(definition_path, sizeof(definition_path), "%s/service.yaml", home);
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        if (setpgid(0, 0) != 0)
            _exit(98);
        alarm(120);
        reset_world();
        refusals_and_dry_runs_create_nothing();
        a_definition_creates_changes_or_does_nothing();
        a_profile_keeps_its_kind();
        the_data_disk_outlives_the_service();
        a_failure_leaves_the_definition();
        a_replacement_applies_under_the_lock_it_holds();
        a_start_during_the_conversion_wins();
        a_service_that_ran_during_the_copy_is_not_replaced();
        the_reference_is_resolved_once();
        the_file_of_the_dry_run_is_applied();
        a_failure_takes_back_a_new_data_disk();
        a_name_has_one_spelling();
        waiting_for_a_lock_can_be_cancelled();
        overlapping_registrations_do_not_make_a_cycle();
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner);
    /* Nothing that a failed case left may write into HOME any more. */
    if (kill(-runner, SIGKILL) != 0)
        REQUIRE(errno == ESRCH);
    char command[128];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", home);
    int removed = system(command) == 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service apply (wait status %d)\n", status);
        return 1;
    }
    REQUIRE(removed);
    puts("PASS: a service definition is applied exactly, or refused without a "
         "change");
    return 0;
}
