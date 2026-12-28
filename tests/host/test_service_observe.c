/*
 * What vm list and vm status tell about services (host/service/observe.h,
 * core/control.h), through hamn_control_query with a HOME of its own, a fake
 * launchctl on PATH, and processes that own a VM as far as others can see:
 * their identity files and control socket are made by the product's code.
 *
 *   test_service_observe
 */
#include <arpa/inet.h>
#include <dirent.h>
#include <dispatch/dispatch.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/control.h"
#include "core/log.h"
#include "service/launchd.h"
#include "service/record.h"
#include "vmrun/ctlsock.h"
#include "vmrun/owner.h"

static char home[64];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; reason: %s\n", __FILE__,    \
                    __LINE__, #condition, strerror(errno), log_last_error()); \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* Values that must never appear in any answer. */
#define ENV_VALUE "canary-of-an-environment-value"
#define SECRET_VALUE "canary-of-a-stored-secret"
#define ARGUMENT_VALUE "canary-of-an-argument"
#define BUILD_VALUE "canary-of-a-build-argument"

#define DIGITS32 "00112233445566778899aabbccddeeff"
#define IMAGE_ID "sha256:" DIGITS32 DIGITS32

static const char *at(const char *file)
{
    static char paths[6][256];
    static int next;
    next = (next + 1) % 6;
    snprintf(paths[next], sizeof(paths[next]), "%s/%s", home, file);
    return paths[next];
}

static void write_file(const char *file, const char *text, mode_t mode)
{
    int fd = open(at(file), O_WRONLY | O_CREAT | O_TRUNC, mode);
    REQUIRE(fd >= 0 && fchmod(fd, mode) == 0 &&
            write(fd, text, strlen(text)) == (ssize_t)strlen(text) &&
            close(fd) == 0);
}

/* A stored service named name, with extra settings before `stored`. */
static void make_service(const char *name, const char *extra)
{
    char file[128], text[4096];
    snprintf(file, sizeof(file), ".hamn/%s", name);
    REQUIRE(mkdir(at(file), 0700) == 0 || errno == EEXIST);
    snprintf(file, sizeof(file), ".hamn/%s/config.yaml", name);
    snprintf(text, sizeof(text),
             "kind: Service\nimage:\n  profile: default\n"
             "  reference: \"nginx:1.27\"\nport: 8080\ncpus: 2\n"
             "memoryMiB: 256\nrootGiB: 4\n%s"
             "stored:\n  imageId: \"" IMAGE_ID "\"\n"
             "  rootDisk: \"root-a.img\"\n%s", extra,
             strstr(extra, "secretEnv") ?
             "  secrets:\n    \"API_KEY\": \"" SECRET_VALUE "\"\n" : "");
    write_file(file, text, 0600);
}

static void make_docker_profile(const char *name)
{
    REQUIRE(hamn_control_configure(name, 1, 1, 10, 1, -1) == 0);
}

/* ---- launchctl ---- */

/* Knows the services whose name is a file in HOME/registered, logs each call,
 * and fails like a broken one when HOME/launchctl-broken exists. */
static void make_launchctl(void)
{
    char text[1024];
    snprintf(text, sizeof(text),
             "#!/bin/sh\necho \"$*\" >> '%s/launchctl-calls'\n"
             "[ -e '%s/launchctl-broken' ] && exit 5\n"
             "[ \"$1\" = print ] || exit 1\n"
             "[ -e \"%s/registered/${2##*.}\" ] && exit 0\nexit 113\n",
             home, home, home);
    REQUIRE(mkdir(at("bin"), 0700) == 0 && mkdir(at("registered"), 0700) == 0);
    write_file("bin/launchctl", text, 0700);
    snprintf(text, sizeof(text), "%s/bin:/usr/bin:/bin", home);
    REQUIRE(setenv("PATH", text, 1) == 0);
}

static int launchctl_calls(void)
{
    FILE *file = fopen(at("launchctl-calls"), "r");
    int count = 0, byte;
    while (file && (byte = fgetc(file)) != EOF)
        count += byte == '\n';
    if (file)
        fclose(file);
    return count;
}

/* ---- A process with a VM ---- */

static const char *fake_state;
static char *fake_answer;

static const char *state_of_fake(void *context)
{
    (void)context;
    return fake_state;
}

static char *answer_of_fake(void *context)
{
    (void)context;
    return strdup(fake_answer);
}

/* A process that owns the VM of profile name, reports state, and answers the
 * "service" command with answer, or does not know it for NULL. */
static pid_t start_owner(const char *name, const char *state,
                         const char *answer)
{
    int ready[2];
    REQUIRE(pipe(ready) == 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        static struct vm_owner owner = { .name = "fake" };
        static char pid[256], identity[256], socket[256];
        struct ctlsock_handlers handlers = { .state = state_of_fake,
            .observe = answer ? answer_of_fake : NULL };
        close(ready[0]);
        alarm(120);
        fake_state = state;
        fake_answer = answer ? strdup(answer) : NULL;
        snprintf(pid, sizeof(pid), "%s/.hamn/%s/vmrun.pid", home, name);
        snprintf(identity, sizeof(identity), "%s/.hamn/%s/vmrun.identity",
                 home, name);
        snprintf(socket, sizeof(socket), "%s/.hamn/%s/vmrun.sock", home, name);
        REQUIRE(vm_owner_write_identity(&owner, pid, identity) == 0);
        REQUIRE(vm_owner_serve_control(&owner, socket, &handlers) == 0);
        REQUIRE(write(ready[1], "r", 1) == 1);
        dispatch_main();
    }
    char byte;
    close(ready[1]);
    REQUIRE(read(ready[0], &byte, 1) == 1);
    close(ready[0]);
    return child;
}

static void end_owner(const char *name, pid_t child)
{
    static const char *const files[] = { "vmrun.pid", "vmrun.identity",
                                         "vmrun.sock" };
    int status;
    REQUIRE(kill(child, SIGKILL) == 0 && waitpid(child, &status, 0) == child);
    for (size_t index = 0; index < 3; index++) {
        char file[128];
        snprintf(file, sizeof(file), ".hamn/%s/%s", name, files[index]);
        REQUIRE(unlink(at(file)) == 0);
    }
}

/* ---- Answers ---- */

static cJSON *query(const char *name)
{
    char *text = NULL;
    REQUIRE(hamn_control_query(name, &text) == 0);
    REQUIRE(!strstr(text, ENV_VALUE) && !strstr(text, SECRET_VALUE) &&
            !strstr(text, ARGUMENT_VALUE) && !strstr(text, BUILD_VALUE));
    cJSON *value = cJSON_Parse(text);
    REQUIRE(value);
    hamn_control_free(text);
    return value;
}

static const cJSON *row(const cJSON *list, const char *name)
{
    const cJSON *item;
    cJSON_ArrayForEach(item, list) {
        if (strcmp(cJSON_GetObjectItem(item, "name")->valuestring, name) == 0)
            return item;
    }
    return NULL;
}

/* The member at a path such as "wake.reasons.0", as printed JSON. */
static const char *shown(const cJSON *value, const char *path)
{
    static char text[8][2048];
    static int next;
    char part[64];
    while (*path) {
        size_t length = strcspn(path, ".");
        snprintf(part, sizeof(part), "%.*s", (int)length, path);
        value = cJSON_IsArray(value) ? cJSON_GetArrayItem(value, atoi(part)) :
            cJSON_GetObjectItemCaseSensitive(value, part);
        path += length + (path[length] == '.');
    }
    next = (next + 1) % 8;
    char *printed = value ? cJSON_PrintUnformatted(value) : NULL;
    snprintf(text[next], sizeof(text[next]), "%s",
             printed ? printed : "(absent)");
    cJSON_free(printed);
    return text[next];
}

#define SHOWS(value, path, expected)                                          \
    do {                                                                      \
        const char *actual = shown(value, path);                              \
        if (strcmp(actual, expected) != 0) {                                  \
            fprintf(stderr, "%s:%d: %s is %s, not %s\n", __FILE__, __LINE__,  \
                    path, actual, expected);                                  \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* When config.yaml of name was written, in seconds since 1970. */
static void defined_at(const char *name, time_t second)
{
    char file[128];
    struct timespec times[2] = { { second, 0 }, { second, 0 } };
    snprintf(file, sizeof(file), ".hamn/%s/config.yaml", name);
    REQUIRE(utimensat(AT_FDCWD, at(file), times, 0) == 0);
}

/* The end of a wake with the definition that is there. */
static void outcome(const char *name, struct service_outcome outcome)
{
    char file[64];
    snprintf(file, sizeof(file), ".hamn/%s", name);
    outcome.time_ms = 1797900000000;
    outcome.process = (struct service_process){ 4242, 1797900000, 1 };
    REQUIRE(service_outcome_write(at(file), &outcome, 1) == 0);
    defined_at(name, 1797900000 - 60);
}

/* ---- Cases ---- */

static void a_docker_profile_is_shown_as_before(void)
{
    static const char *const members[] = {
        "name", "state", "directory", "dockerSocket", "cpus", "memoryMiB",
        "diskGiB", "sharedDirectories", "mountHome", "homeReadOnly",
        "mountInotify", "rosetta", "fileEvents", "ip", "hostFreeMiB",
        "dockerStatus", "lastOperation", "portForwardFailures",
        "guestFilesystem", "guestKernelPanic" };
    make_docker_profile("default");
    char *alone = NULL, *beside = NULL;
    REQUIRE(hamn_control_access(NULL, NULL, &alone) == 0);
    cJSON *list = query(NULL);
    REQUIRE(cJSON_GetArraySize(list) == 1 && launchctl_calls() == 0);
    const cJSON *member = cJSON_GetArrayItem(list, 0)->child;
    for (size_t index = 0; index < sizeof(members) / sizeof(*members);
         index++, member = member->next)
        REQUIRE(member && strcmp(member->string, members[index]) == 0);
    REQUIRE(!member);
    cJSON_Delete(list);

    make_service("web", "");
    list = query(NULL);
    REQUIRE(cJSON_GetArraySize(list) == 2 && launchctl_calls() == 1);
    REQUIRE(cJSON_GetArraySize(row(list, "default")) ==
            sizeof(members) / sizeof(*members));
    cJSON_Delete(list);
    REQUIRE(hamn_control_access(NULL, NULL, &beside) == 0);
    REQUIRE(strcmp(alone, beside) == 0 && launchctl_calls() == 1);
    hamn_control_free(alone);
    hamn_control_free(beside);
    char *result = NULL;
    REQUIRE(hamn_control_access("web", NULL, &result) == 2 && !result &&
            strcmp(log_last_error(), "profile web is a service, and a service "
                   "VM has no Docker") == 0);
}

static void the_settings_are_shown_without_any_value(void)
{
    make_service("web", "listen: \"127.0.0.1:18080\"\nprotocol: http\n"
                 "idleSeconds: 600\natLogin: true\n"
                 "data:\n  mountPoint: \"/data\"\n  sizeGiB: 4\n"
                 "command:\n  - \"node\"\nargs:\n  - \"" ARGUMENT_VALUE "\"\n"
                 "env:\n  \"LEVEL\": \"" ENV_VALUE "\"\n"
                 "secretEnv:\n  - \"API_KEY\"\n");
    cJSON *list = query(NULL);
    const cJSON *web = row(list, "web");
    SHOWS(web, "kind", "\"Service\"");
    SHOWS(web, "address", "\"127.0.0.1:18080\"");
    SHOWS(web, "protocol", "\"http\"");
    SHOWS(web, "port", "8080");
    SHOWS(web, "image", "{\"profile\":\"default\",\"reference\":"
          "\"nginx:1.27\",\"id\":\"" IMAGE_ID "\"}");
    SHOWS(web, "cpus", "2");
    SHOWS(web, "memoryMiB", "256");
    SHOWS(web, "rootGiB", "4");
    SHOWS(web, "idleSeconds", "600");
    SHOWS(web, "atLogin", "true");
    SHOWS(web, "data.sizeGiB", "4");
    SHOWS(web, "data.mountPoint", "\"/data\"");
    char expected[256];
    snprintf(expected, sizeof(expected), "\"%s/.hamn/web/data.img\"", home);
    SHOWS(web, "data.path", expected);
    SHOWS(web, "lastResult", "null");
    SHOWS(web, "openConnections", "null");
    SHOWS(web, "dockerSocket", "(absent)");
    SHOWS(web, "dockerStatus", "(absent)");
    cJSON_Delete(list);
    cJSON *status = query("web");
    SHOWS(status, "definition.env", "[\"LEVEL\"]");
    SHOWS(status, "definition.secretEnv", "[\"API_KEY\"]");
    SHOWS(status, "definition.command", "(absent)");
    SHOWS(status, "definition.args", "(absent)");
    SHOWS(status, "lastOperation", "null");
    SHOWS(status, "replacement", "null");
    REQUIRE(cJSON_IsNumber(cJSON_GetObjectItem(status, "hostFreeMiB")));
    REQUIRE(strlen(cJSON_GetObjectItem(status, "definitionVersion")
                   ->valuestring) == 64);
    cJSON_Delete(status);

    /* A build shows its paths, and of its arguments the names. */
    REQUIRE(mkdir(at(".hamn/built"), 0700) == 0);
    write_file(".hamn/built/config.yaml",
               "kind: Service\nimage:\n  profile: default\n  build:\n"
               "    context: \"/src/app\"\n"
               "    dockerfile: \"/src/app/Dockerfile\"\n    args:\n"
               "      \"MODE\": \"" BUILD_VALUE "\"\n"
               "port: 80\ncpus: 1\nmemoryMiB: 128\nrootGiB: 1\n"
               "stored:\n  imageId: \"" IMAGE_ID "\"\n"
               "  rootDisk: \"root-a.img\"\n", 0600);
    status = query("built");
    SHOWS(status, "image.build", "{\"context\":\"/src/app\",\"dockerfile\":"
          "\"/src/app/Dockerfile\"}");
    SHOWS(status, "definition.image.build.args", "[\"MODE\"]");
    SHOWS(status, "address", "null");
    SHOWS(status, "idleSeconds", "null");
    SHOWS(status, "data", "null");
    cJSON_Delete(status);
}

static void every_state_is_told(void)
{
    static const char *const live[] = { "starting", "running", "stopping" };
    cJSON *value = query("web");
    SHOWS(value, "state", "\"stopped\"");
    cJSON_Delete(value);
    write_file("registered/web", "", 0600);
    value = query("web");
    SHOWS(value, "state", "\"asleep\"");
    cJSON_Delete(value);
    write_file("launchctl-broken", "", 0600);
    value = query("web");
    SHOWS(value, "state", "\"unknown\"");
    SHOWS(value, "wake", "null");
    cJSON_Delete(value);
    REQUIRE(unlink(at("launchctl-broken")) == 0);
    int calls = launchctl_calls();
    for (size_t index = 0; index < 3; index++) {
        pid_t owner = start_owner("web", live[index], NULL);
        value = query("web");
        char expected[32];
        snprintf(expected, sizeof(expected), "\"%s\"", live[index]);
        SHOWS(value, "state", expected);
        SHOWS(value, "wake", "null");
        SHOWS(value, "openConnections", "null");
        SHOWS(value, "from", "null");
        cJSON_Delete(value);
        end_owner("web", owner);
    }
    /* The process answered, so launchd had nothing to tell. */
    REQUIRE(launchctl_calls() == calls);
    pid_t owner = start_owner("web", "surprise", NULL);
    value = query("web");
    SHOWS(value, "state", "\"unknown\"");
    cJSON_Delete(value);
    end_owner("web", owner);
}

static void a_running_service_tells_why_it_is_awake(void)
{
    make_service("db", "");
    make_service("web", "connects:\n  - \"db\"\n  - \"gone\"\n");
    make_service("job", "connects:\n  - \"web\"\n");
    pid_t owner = start_owner("web", "running",
        "{\"state\":\"running\",\"openConnections\":2,"
        "\"lastActivityMs\":1797900000123,\"readySinceMs\":1797900000001,"
        "\"from\":[{\"name\":\"job\",\"open\":1},{\"name\":\"\\u001b[31m\","
        "\"open\":1},{\"name\":7}],"
        "\"connects\":[{\"name\":\"db\",\"open\":1,\"total\":5,\"failed\":1,"
        "\"lastActivityMs\":1797900000100,\"lastFailure\":\"refused\"},"
        "{\"name\":\"gone\",\"open\":-1,\"total\":1.5,\"failed\":\"3\","
        "\"lastActivityMs\":null,\"lastFailure\":\"\\u001b[31mboo\"}]}");
    cJSON *value = query("web");
    SHOWS(value, "openConnections", "2");
    SHOWS(value, "lastActivityMs", "1797900000123");
    SHOWS(value, "readySinceMs", "1797900000001");
    SHOWS(value, "from", "[{\"name\":\"job\",\"openConnections\":1}]");
    SHOWS(value, "targets.0", "{\"name\":\"db\",\"state\":\"stopped\","
          "\"address\":null,\"openConnections\":1,\"totalConnections\":5,"
          "\"failedConnections\":1,\"lastActivityMs\":1797900000100,"
          "\"lastFailure\":\"refused\"}");
    SHOWS(value, "targets.1", "{\"name\":\"gone\",\"state\":\"missing\","
          "\"address\":null,\"openConnections\":null,"
          "\"totalConnections\":null,\"failedConnections\":null,"
          "\"lastActivityMs\":null,\"lastFailure\":null}");
    SHOWS(value, "usedBy", "[\"job\"]");
    cJSON_Delete(value);
    end_owner("web", owner);

    /* Not an object, and an owner that is stuck: the state is still told or
     * unknown, and nothing hangs. */
    owner = start_owner("web", "running", "[1]");
    value = query("web");
    SHOWS(value, "state", "\"running\"");
    SHOWS(value, "openConnections", "null");
    cJSON_Delete(value);
    REQUIRE(kill(owner, SIGSTOP) == 0);
    value = query("web");
    SHOWS(value, "state", "\"unknown\"");
    cJSON_Delete(value);
    REQUIRE(kill(owner, SIGCONT) == 0);
    end_owner("web", owner);

    /* A profile that cannot be read might connect to it. */
    REQUIRE(mkdir(at(".hamn/broken"), 0700) == 0);
    write_file(".hamn/broken/config.yaml", "kind: Service\nport: 0\n", 0600);
    value = query("web");
    SHOWS(value, "usedBy", "null");
    cJSON_Delete(value);
    value = query(NULL);
    const cJSON *broken = row(value, "broken");
    REQUIRE(cJSON_GetArraySize(broken) == 5 &&
            cJSON_GetObjectItem(broken, "directory") &&
            cJSON_GetObjectItem(broken, "configurationError"));
    SHOWS(broken, "kind", "\"Service\"");
    SHOWS(broken, "state", "\"stopped\"");
    cJSON_Delete(value);
    char *text;
    REQUIRE(hamn_control_query("broken", &text) == -1 && !text &&
            strstr(log_last_error(), "cannot read the configuration of "
                   "profile broken: "));
    REQUIRE(unlink(at(".hamn/broken/config.yaml")) == 0);
}

/* It is still a service, which a connection can wake, and the reason is that
 * of the reader of services. */
static void a_service_that_cannot_be_read_keeps_its_kind_and_state(void)
{
    char *before = NULL, *after = NULL;
    REQUIRE(hamn_control_access(NULL, NULL, &before) == 0);
    write_file(".hamn/broken/config.yaml", "kind: Service\nimage:\n"
               "  profile: default\n  reference: nginx\nport: 80\n"
               "memoryMiB: 256\nrootGiB: 1\n", 0600);
    write_file("registered/broken", "", 0600);
    char expected[512];
    snprintf(expected, sizeof(expected), "{\"kind\":\"Service\",\"name\":"
             "\"broken\",\"state\":\"asleep\",\"directory\":\"%s\","
             "\"configurationError\":\"cpus is required\"}",
             at(".hamn/broken"));
    cJSON *list = query(NULL);
    SHOWS(row(list, "broken"), "", expected);
    cJSON_Delete(list);
    pid_t owner = start_owner("broken", "running", NULL);
    list = query(NULL);
    SHOWS(row(list, "broken"), "state", "\"running\"");
    cJSON_Delete(list);
    end_owner("broken", owner);
    REQUIRE(hamn_control_access(NULL, NULL, &after) == 0 &&
            strcmp(before, after) == 0);
    hamn_control_free(before);
    hamn_control_free(after);
    REQUIRE(unlink(at("registered/broken")) == 0 &&
            unlink(at(".hamn/broken/config.yaml")) == 0);
}

/* Its config.yaml says no kind any more, the files beside it do. Every view
 * takes it for a service, and none quotes a value of the file. */
static void a_service_that_lost_its_kind_is_still_one(void)
{
    char *before = NULL, *after = NULL, *text = NULL;
    REQUIRE(hamn_control_access(NULL, NULL, &before) == 0);
    write_file(".hamn/broken/config.yaml", "image:\n  profile: default\n"
               "  reference: nginx\nport: 80\nenv:\n  TOKEN: " SECRET_VALUE
               "\n", 0600);
    /* Without them it is a Docker profile that cannot be read. */
    REQUIRE(!hamn_control_is_service("broken"));
    cJSON *list = query(NULL);
    REQUIRE(!cJSON_GetObjectItem(row(list, "broken"), "kind"));
    cJSON_Delete(list);

    write_file(".hamn/broken/root-a.img", "", 0600);
    REQUIRE(hamn_control_is_service("broken") == 1);
    list = query(NULL);
    const cJSON *broken = row(list, "broken");
    SHOWS(broken, "kind", "\"Service\"");
    SHOWS(broken, "state", "\"stopped\"");
    const char *reason = cJSON_GetStringValue(
        cJSON_GetObjectItem(broken, "configurationError"));
    REQUIRE(reason && strstr(reason, "kind") && !strstr(reason, SECRET_VALUE));
    cJSON_Delete(list);
    REQUIRE(hamn_control_query("broken", &text) == -1 && !text &&
            strstr(log_last_error(), "cannot read the configuration of "
                   "profile broken: ") &&
            strstr(log_last_error(), "kind") &&
            !strstr(log_last_error(), SECRET_VALUE));
    REQUIRE(hamn_control_access("broken", NULL, &text) == 2 && !text &&
            hamn_control_access(NULL, NULL, &after) == 0 &&
            strcmp(before, after) == 0);
    /* A secret can be in its log, and nobody can tell which text it is. */
    REQUIRE(mkdir(at(".hamn/broken/logs"), 0700) == 0);
    write_file(".hamn/broken/logs/service.log", SECRET_VALUE, 0600);
    REQUIRE(hamn_control_logs("broken", 1, &text) == 1 && !text &&
            strstr(log_last_error(), "/.hamn/broken/logs, which is therefore "
                   "not shown: ") &&
            !strstr(log_last_error(), SECRET_VALUE));
    hamn_control_free(before);
    hamn_control_free(after);
    REQUIRE(unlink(at(".hamn/broken/logs/service.log")) == 0 &&
            rmdir(at(".hamn/broken/logs")) == 0 &&
            unlink(at(".hamn/broken/root-a.img")) == 0 &&
            unlink(at(".hamn/broken/config.yaml")) == 0);
}

static void a_wake_is_judged_with_the_limits_of_the_last_start(void)
{
    char reason[SERVICE_REASON_CAP];
    make_service("web", "");
    cJSON *value = query("web");
    SHOWS(value, "limits", "{\"memoryReserveMiB\":0,\"memoryPressure\":"
          "\"critical\",\"maxLoadPerCpu\":null,\"minBatteryPercent\":0}");
    SHOWS(value, "wake.runningMemoryMiB", "0");
    REQUIRE(cJSON_IsNumber(cJSON_GetObjectItem(
        cJSON_GetObjectItem(value, "wake"), "totalMemoryMiB")));
    cJSON_Delete(value);
    /* More than any Mac has. The environment of this call does not count. */
    REQUIRE(setenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "4294967295", 1) == 0);
    REQUIRE(service_admission_store(at(".hamn/web"), reason) == 0);
    REQUIRE(unsetenv("HAMN_ADMISSION_MEMORY_RESERVE_MIB") == 0);
    value = query("web");
    SHOWS(value, "limits.memoryReserveMiB", "4294967295");
    SHOWS(value, "wake.admitted", "false");
    REQUIRE(strstr(shown(value, "wake.reasons"), "\"memory\""));
    cJSON_Delete(value);
    /* A running VM counts, its own never. */
    pid_t owner = start_owner("db", "running", NULL);
    value = query("web");
    SHOWS(value, "wake.runningMemoryMiB", "256");
    cJSON_Delete(value);
    end_owner("db", owner);
    write_file(".hamn/web/service-admission.json", "{}", 0600);
    value = query("web");
    SHOWS(value, "limits", "null");
    REQUIRE(strstr(shown(value, "wake"), "{\"error\":"));
    cJSON_Delete(value);
    REQUIRE(unlink(at(".hamn/web/service-admission.json")) == 0);
}

static void no_wake_is_promised_without_the_program(void)
{
    struct service_job job;
    char text[1024];
    make_service("web", "");
    REQUIRE(service_job_init(&job, "web") == 0);
    write_file("registered/web", "", 0600);
    snprintf(text, sizeof(text), "<plist version=\"1.0\"><dict>"
             "<key>ProgramArguments</key><array><string>%s</string></array>"
             "</dict></plist>", at("hamn"));
    REQUIRE(strncmp(job.plist, home, strlen(home)) == 0);
    write_file(job.plist + strlen(home) + 1, text, 0600);
    cJSON *value = query("web");
    SHOWS(value, "state", "\"asleep\"");
    SHOWS(value, "wake.admitted", "false");
    REQUIRE(strstr(shown(value, "wake.reasons"), "\"programMissing\""));
    cJSON_Delete(value);
    write_file("hamn", "", 0700);
    value = query("web");
    REQUIRE(!strstr(shown(value, "wake.reasons"), "programMissing"));
    cJSON_Delete(value);
    REQUIRE(unlink(at("hamn")) == 0 && unlink(at("registered/web")) == 0);
    /* vm start registers a stopped one with the program that runs then. */
    value = query("web");
    SHOWS(value, "state", "\"stopped\"");
    REQUIRE(!strstr(shown(value, "wake.reasons"), "programMissing"));
    cJSON_Delete(value);
    REQUIRE(unlink(job.plist) == 0);
}

static void a_result_is_told_in_a_sentence(void)
{
    static const struct {
        struct service_outcome outcome;
        const char *message;
    } cases[] = {
        { { .result = SERVICE_RESULT_READY }, "answered on port 8080" },
        { { .result = SERVICE_RESULT_FAILED,
            .reason = SERVICE_REASON_NOT_READY, .listening = { 3000 },
            .listening_count = 1 }, "waited for port 8080, but 3000 is open" },
        { { .result = SERVICE_RESULT_FAILED,
            .reason = SERVICE_REASON_NOT_READY, .listening = { 22, 3000 },
            .listening_count = 2 },
          "waited for port 8080, but 22, 3000 are open" },
        { { .result = SERVICE_RESULT_FAILED,
            .reason = SERVICE_REASON_NOT_READY },
          "waited for port 8080, but nothing answered there" },
        { { .result = SERVICE_RESULT_FAILED, .reason = SERVICE_REASON_EXITED,
            .exited = 1, .exit_code = 137 },
          "the service ended by itself, with exit code 137" },
        { { .result = SERVICE_RESULT_FAILED, .reason = SERVICE_REASON_EXITED,
            .exited = 1, .exit_signal = 9, .oom = 1 },
          "the service ended by itself, by signal 9, after the VM ran out of "
          "memory" },
        { { .result = SERVICE_RESULT_FAILED, .reason = SERVICE_REASON_VM,
            .detail = "disk busy" },
          "the VM did not start or went off by itself: disk busy" },
        { { .result = SERVICE_RESULT_REFUSED,
            .reason = SERVICE_REASON_ADMISSION,
            .refusal = "{\"admission\":\"refused\",\"reasons\":[\"memory\"]}" },
          "this Mac had no room for the VM" },
    };
    for (size_t index = 0; index < sizeof(cases) / sizeof(*cases); index++) {
        char expected[256];
        outcome("web", cases[index].outcome);
        cJSON *value = query("web"), *list = query(NULL);
        snprintf(expected, sizeof(expected), "\"%s\"", cases[index].message);
        SHOWS(value, "lastResult.message", expected);
        SHOWS(row(list, "web"), "lastResult.message", expected);
        SHOWS(row(list, "web"), "lastResult.detail", "(absent)");
        SHOWS(value, "lastResult.timeMs", "1797900000000");
        cJSON_Delete(value);
        cJSON_Delete(list);
    }
    /* A definition that was applied after the wake may have another port. */
    static const struct {
        struct service_outcome outcome;
        const char *message;
    } earlier[] = {
        { { .result = SERVICE_RESULT_READY }, "\"answered on its port\"" },
        { { .result = SERVICE_RESULT_FAILED,
            .reason = SERVICE_REASON_NOT_READY, .listening = { 3000 },
            .listening_count = 1 },
          "\"waited for its port, but 3000 is open\"" },
    };
    for (size_t index = 0; index < 2; index++) {
        outcome("web", earlier[index].outcome);
        defined_at("web", 1797900000 + 60);
        cJSON *changed = query("web");
        SHOWS(changed, "lastResult.message", earlier[index].message);
        cJSON_Delete(changed);
    }
    outcome("web", cases[sizeof(cases) / sizeof(*cases) - 1].outcome);
    cJSON *value = query("web");
    SHOWS(value, "lastResult.refusal.reasons", "[\"memory\"]");
    SHOWS(value, "lastResult.exitCode", "null");
    cJSON_Delete(value);

    /* The longest detail, of bytes that a terminal would obey. */
    struct service_outcome hostile = { .result = SERVICE_RESULT_FAILED,
        .reason = SERVICE_REASON_GUEST };
    memset(hostile.detail, 0x1b, sizeof(hostile.detail) - 1);
    outcome("web", hostile);
    value = query("web");
    const char *message = cJSON_GetObjectItem(
        cJSON_GetObjectItem(value, "lastResult"), "message")->valuestring;
    REQUIRE(strlen(message) > SERVICE_DETAIL_CAP && !strchr(message, 0x1b));
    cJSON_Delete(value);

    write_file(".hamn/web/service-result.json", "{\"schemaVersion\":2}", 0600);
    value = query(NULL);
    REQUIRE(strstr(shown(row(value, "web"), "lastResult"), "{\"error\":"));
    cJSON_Delete(value);
    REQUIRE(unlink(at(".hamn/web/service-result.json")) == 0);
}

static void an_unfinished_replacement_is_told(void)
{
    char reason[SERVICE_REASON_CAP];
    make_service("web", "secretEnv:\n  - \"API_KEY\"\n");
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0)
        _exit(service_replacement_begin("web", 1, reason) == 0 ? 0 : 1);
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && status == 0);
    cJSON *value = query("web");
    SHOWS(value, "replacement", "{\"active\":false,\"wasStopped\":true,"
          "\"previousImageId\":\"" IMAGE_ID "\"}");
    cJSON_Delete(value);
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    value = query("web");
    SHOWS(value, "replacement.active", "true");
    cJSON_Delete(value);
    write_file(".hamn/web/service-replacement.json", SECRET_VALUE, 0600);
    value = query("web");
    REQUIRE(strstr(shown(value, "replacement"), "{\"error\":"));
    cJSON_Delete(value);
    REQUIRE(unlink(at(".hamn/web/service-replacement.json")) == 0);
}

/* What a listing of ~/.hamn shows of every file: name, size, inode, change. */
static void listing(char *out, size_t cap)
{
    char command[256];
    snprintf(command, sizeof(command), "/usr/bin/find '%s/.hamn' -type f "
             "-exec /usr/bin/stat -f '%%N %%z %%i %%Fc' {} + | /usr/bin/sort",
             home);
    FILE *pipe = popen(command, "r");
    REQUIRE(pipe);
    size_t length = fread(out, 1, cap - 1, pipe);
    REQUIRE(length > 0 && length < cap - 1 && pclose(pipe) == 0);
    out[length] = '\0';
}

static int listen_at(const struct sockaddr *address, socklen_t length)
{
    int fd = socket(address->sa_family, SOCK_STREAM, 0);
    REQUIRE(fd >= 0 && bind(fd, address, length) == 0 && listen(fd, 8) == 0);
    return fd;
}

/* One connection to either socket would wake it. */
static void reading_wakes_nothing_and_changes_nothing(void)
{
    struct sockaddr_in tcp = { .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int listener = listen_at((struct sockaddr *)&tcp, sizeof(tcp));
    socklen_t length = sizeof(tcp);
    REQUIRE(getsockname(listener, (struct sockaddr *)&tcp, &length) == 0);
    char settings[128];
    snprintf(settings, sizeof(settings),
             "listen: \"127.0.0.1:%u\"\nprotocol: tcp\n", ntohs(tcp.sin_port));
    make_service("web", settings);
    struct sockaddr_un mesh = { .sun_family = AF_UNIX };
    snprintf(mesh.sun_path, sizeof(mesh.sun_path), "%s/.hamn/web/mesh.sock",
             home);
    int peer = listen_at((struct sockaddr *)&mesh, sizeof(mesh));
    pid_t owner = start_owner("web", "running",
        "{\"state\":\"running\",\"openConnections\":0}");
    static char before[65536], after[65536];
    listing(before, sizeof(before));
    for (int count = 0; count < 2; count++) {
        char *text = NULL;
        cJSON_Delete(query(NULL));
        cJSON_Delete(query("web"));
        REQUIRE(hamn_control_access(NULL, NULL, &text) == 0);
        hamn_control_free(text);
        REQUIRE(hamn_control_logs("web", 10, &text) == 0);
        hamn_control_free(text);
    }
    listing(after, sizeof(after));
    REQUIRE(strcmp(before, after) == 0);
    struct pollfd watched[] = { { listener, POLLIN, 0 }, { peer, POLLIN, 0 } };
    REQUIRE(poll(watched, 2, 0) == 0);
    end_owner("web", owner);
    close(listener);
    close(peer);
}

/* The program of a service prints what it likes, also when it ends for it. */
static void logs_have_no_value_of_a_secret(void)
{
    char *text = NULL;
    make_service("web", "secretEnv:\n  - \"API_KEY\"\n");
    REQUIRE(mkdir(at(".hamn/web/logs"), 0700) == 0);
    write_file(".hamn/web/logs/service.previous.log",
               "no key " SECRET_VALUE "\nno key canary-of-", 0600);
    write_file(".hamn/web/logs/service.log", "a-stored-secret, API_KEY\n",
               0600);
    REQUIRE(hamn_control_logs("web", 9, &text) == 0 &&
            strcmp(text, "{\"lines\":[\"no key [redacted]\","
                   "\"no key [redacted], API_KEY\"],\"truncated\":false,"
                   "\"profile\":\"web\"}") == 0);
    hamn_control_free(text);
    make_service("web", "");
    REQUIRE(unlink(at(".hamn/web/logs/service.previous.log")) == 0 &&
            unlink(at(".hamn/web/logs/service.log")) == 0 &&
            rmdir(at(".hamn/web/logs")) == 0);
}

static void logs_are_of_services_only(void)
{
    char *text = NULL;
    REQUIRE(mkdir(at(".hamn/web/logs"), 0700) == 0);
    write_file(".hamn/web/logs/service.log", "one\ntwo\n", 0600);
    REQUIRE(hamn_control_logs("web", 1, &text) == 0 &&
            strcmp(text, "{\"lines\":[\"two\"],\"truncated\":false,"
                   "\"profile\":\"web\"}") == 0);
    hamn_control_free(text);
    REQUIRE(hamn_control_logs("default", 10, &text) == 2 && !text &&
            strstr(log_last_error(), "is a Docker VM"));
    REQUIRE(hamn_control_logs("nobody", 10, &text) == 1 && !text &&
            strcmp(log_last_error(), "profile nobody does not exist") == 0);
    REQUIRE(hamn_control_is_service("web") == 1 &&
            hamn_control_is_service("default") == 0 &&
            hamn_control_is_service("nobody") == 0 &&
            hamn_control_is_service("../web") == 0 &&
            hamn_control_is_service(NULL) == 0);
    REQUIRE(hamn_control_logs("web", 0, &text) == 2 && !text);
    REQUIRE(hamn_control_logs("web", 10001, &text) == 2 && !text);
    REQUIRE(hamn_control_logs("../web", 10, &text) == 2 && !text);
    REQUIRE(hamn_control_logs(NULL, 10, &text) == 2 && !text);
}

int main(void)
{
    snprintf(home, sizeof(home), "%s", "/tmp/hamn-observe-XXXXXX");
    REQUIRE(mkdtemp(home) && setenv("HOME", home, 1) == 0);
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        alarm(120);
        /* The owners of a failed case end with it. */
        REQUIRE(setpgid(0, 0) == 0);
        make_launchctl();
        a_docker_profile_is_shown_as_before();
        the_settings_are_shown_without_any_value();
        every_state_is_told();
        a_running_service_tells_why_it_is_awake();
        a_service_that_cannot_be_read_keeps_its_kind_and_state();
        a_service_that_lost_its_kind_is_still_one();
        a_wake_is_judged_with_the_limits_of_the_last_start();
        no_wake_is_promised_without_the_program();
        a_result_is_told_in_a_sentence();
        an_unfinished_replacement_is_told();
        reading_wakes_nothing_and_changes_nothing();
        logs_have_no_value_of_a_secret();
        logs_are_of_services_only();
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner);
    (void)kill(-runner, SIGKILL);
    char command[128];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", home);
    int removed = system(command) == 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service observations (wait status %d)\n",
                status);
        return 1;
    }
    REQUIRE(removed);
    puts("PASS: services are told as they are, without waking them");
    return 0;
}
