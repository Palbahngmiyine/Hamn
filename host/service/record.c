#include "service/record.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <unistd.h>

#include "cjson/cJSON.h"
#include "core/lifecycle.h"
#include "core/log.h"
#include "util/fs.h"
#include "util/proc.h"

#define RESULT_FILE "service-result.json"
#define ADMISSION_FILE "service-admission.json"
#define START_FILE "service-start.json"
#define STOP_LOCK "service-stop.lock"
#define REPLACEMENT_FILE "service-replacement.json"
#define ANSWERED_FILE "service-answered.json"
#define LIST_FILE ".services.json"
#define LIST_LOCK ".service-list.lock"

#define RECORD_CAP (64 * 1024)
#define REFUSAL_CAP (32 * 1024)
#define START_CAP 256
#define ANSWERED_CAP 256
/* A config.yaml of the largest size, in which every byte may need a '\'. */
#define REPLACEMENT_CAP (2 * PROFILE_DEFINITION_CAP + 1024)
#define SAFE_INTEGER 9007199254740991.0 /* exact in a JSON number */

/* ---- Files ---- */

static int refuse(char *reason, int error, const char *format, ...)
    __attribute__((format(printf, 3, 4)));

/* Sets the reason and errno; returns -1. */
static int refuse(char *reason, int error, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(reason, SERVICE_REASON_CAP, format, arguments);
    va_end(arguments);
    for (unsigned char *cursor = (unsigned char *)reason; *cursor; cursor++) {
        if (*cursor < 0x20 || *cursor > 0x7e)
            *cursor = '?';
    }
    errno = error;
    return -1;
}

static int path_in(const char *dir, const char *file,
                   char path[PROFILE_PATH_CAP])
{
    int length = snprintf(path, PROFILE_PATH_CAP, "%s/%s", dir, file);
    if (length > 0 && length < PROFILE_PATH_CAP)
        return 0;
    errno = ENAMETOOLONG;
    return -1;
}

/* The path of a file in ~/.hamn itself. */
static int home_path(const char *file, char path[PROFILE_PATH_CAP])
{
    char root[PROFILE_PATH_CAP];
    if (hamn_home(root, sizeof(root)))
        return path_in(root, file, path);
    errno = EPERM;
    return -1;
}

/* The bytes of path, with a terminating NUL: 1, 0 without a file, or -1. */
static int read_text(const char *path, size_t cap, char **text, char *reason)
{
    *text = NULL;
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0)
        return errno == ENOENT ? 0 :
            refuse(reason, errno, "%s", strerror(errno));
    struct stat status;
    if (fstat(fd, &status) != 0 || !S_ISREG(status.st_mode) ||
        status.st_uid != geteuid() || status.st_nlink != 1 ||
        (status.st_mode & 0077) || status.st_size <= 0 ||
        (unsigned long long)status.st_size > cap) {
        close(fd);
        return refuse(reason, EINVAL, "it is not a private file of 1 to %zu "
                      "bytes", cap);
    }
    size_t length = (size_t)status.st_size;
    char *data = malloc(length + 1);
    ssize_t count = data ? pread(fd, data, length, 0) : -1;
    int error = data ? errno : ENOMEM;
    close(fd);
    if (count < 0) {
        free(data);
        return refuse(reason, error, "%s", strerror(error));
    }
    data[count] = '\0';
    if ((size_t)count != length || strlen(data) != length) {
        free(data);
        return refuse(reason, EINVAL, "it is cut off or holds a NUL");
    }
    *text = data;
    return 1;
}

int service_json_holds_nul(const char *text)
{
    for (; *text; text++) {
        if (*text != '\\')
            continue;
        if (strncmp(text, "\\u0000", 6) == 0)
            return 1;
        if (!*++text)
            break;
    }
    return 0;
}

/* The object in path, whose members must all be in keys, none twice: 1, 0
 * without a file, or -1. */
static int record_read(const char *path, size_t cap, const char *const keys[],
                       cJSON **out, char *reason)
{
    char *text;
    *out = NULL;
    reason[0] = '\0';
    int rc = read_text(path, cap, &text, reason);
    if (rc != 1)
        return rc;
    cJSON *value = service_json_holds_nul(text) ? NULL :
        cJSON_ParseWithOpts(text, NULL, 1);
    free(text);
    if (!cJSON_IsObject(value)) {
        cJSON_Delete(value);
        return refuse(reason, EINVAL, "it is not a JSON object "
                      "without NULs");
    }
    const cJSON *item, *other;
    cJSON_ArrayForEach(item, value) {
        int known = strcmp(item->string, "schemaVersion") == 0;
        for (size_t index = 0; keys[index] && !known; index++)
            known = strcmp(item->string, keys[index]) == 0;
        int repeated = 0;
        for (other = item->next; other; other = other->next)
            repeated |= strcmp(item->string, other->string) == 0;
        if (!known || repeated) {
            cJSON_Delete(value);
            return refuse(reason, EINVAL, "it has an unknown or repeated "
                          "member");
        }
    }
    const cJSON *version =
        cJSON_GetObjectItemCaseSensitive(value, "schemaVersion");
    if (!cJSON_IsNumber(version) || version->valuedouble != 1) {
        cJSON_Delete(value);
        return refuse(reason, EINVAL, "its schemaVersion is not 1");
    }
    *out = value;
    return 1;
}

/* Takes value, which may be NULL for one that could not be built, and replaces
 * path with it. */
static int record_write(const char *path, size_t cap, cJSON *value)
{
    char *text = value && cJSON_AddNumberToObject(value, "schemaVersion", 1) ?
        cJSON_PrintUnformatted(value) : NULL;
    cJSON_Delete(value);
    if (!text) {
        errno = ENOMEM;
        return -1;
    }
    size_t length = strlen(text);
    int rc = -1;
    if (length > cap)
        errno = EFBIG;
    else
        rc = fs_write_file_atomic(path, text, length, 0600);
    int error = errno;
    cJSON_free(text);
    errno = error;
    return rc;
}

static int remove_file(const char *dir, const char *file)
{
    char path[PROFILE_PATH_CAP];
    return path_in(dir, file, path) == 0 ? fs_unlink_if_exists(path) : -1;
}

/* ---- Members ---- */

static int is_printable(const char *text)
{
    for (const unsigned char *cursor = (const unsigned char *)text; *cursor;
         cursor++) {
        if (*cursor < 0x20 || *cursor > 0x7e)
            return 0;
    }
    return 1;
}

/* A whole number from min to max, which are exact as doubles. */
static int whole(const cJSON *item, double min, double max, int64_t *out)
{
    if (!cJSON_IsNumber(item) || !(item->valuedouble >= min) ||
        !(item->valuedouble <= max) ||
        floor(item->valuedouble) != item->valuedouble)
        return 0;
    *out = (int64_t)item->valuedouble;
    return 1;
}

static int get_whole(const cJSON *object, const char *key, double min,
                     double max, int64_t *out)
{
    return whole(cJSON_GetObjectItemCaseSensitive(object, key), min, max, out);
}

/* 32 lower-case hex digits. */
static int is_token(const char *text)
{
    size_t length = strspn(text, "0123456789abcdef");
    return length == SERVICE_START_TOKEN_CAP - 1 && text[length] == '\0';
}

static int get_bool(const cJSON *object, const char *key, int *out)
{
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(object, key);
    *out = cJSON_IsTrue(item);
    return cJSON_IsBool(item);
}

static int get_process(const cJSON *object, struct service_process *process)
{
    int64_t pid, sec, usec;
    if (!get_whole(object, "pid", 1, INT_MAX, &pid) ||
        !get_whole(object, "startSec", 0, SAFE_INTEGER, &sec) ||
        !get_whole(object, "startUsec", 0, 999999, &usec))
        return 0;
    process->pid = (pid_t)pid;
    process->start_sec = (uint64_t)sec;
    process->start_usec = (uint64_t)usec;
    return 1;
}

static int add_process(cJSON *object, const struct service_process *process)
{
    return cJSON_AddNumberToObject(object, "pid", process->pid) &&
           cJSON_AddNumberToObject(object, "startSec",
                                   (double)process->start_sec) &&
           cJSON_AddNumberToObject(object, "startUsec",
                                   (double)process->start_usec);
}

int service_process_self(struct service_process *process)
{
    process->pid = getpid();
    return proc_start_identity(process->pid, &process->start_sec,
                               &process->start_usec);
}

int service_process_alive(const struct service_process *process)
{
    uint64_t sec, usec;
    return process->pid > 0 &&
           proc_start_identity(process->pid, &sec, &usec) == 0 &&
           sec == process->start_sec && usec == process->start_usec;
}

/* ---- The result of a wake ---- */

static const char *const results[] = {
    [SERVICE_RESULT_NONE] = "none",
    [SERVICE_RESULT_READY] = "ready",
    [SERVICE_RESULT_REFUSED] = "refused",
    [SERVICE_RESULT_FAILED] = "failed",
};
static const char *const reasons[] = {
    [SERVICE_REASON_NONE] = "none",
    [SERVICE_REASON_LOCK] = "lock",
    [SERVICE_REASON_PREPARE] = "prepare",
    [SERVICE_REASON_ADMISSION] = "admission",
    [SERVICE_REASON_BACKOFF] = "backoff",
    [SERVICE_REASON_VM] = "vm",
    [SERVICE_REASON_GUEST] = "guest",
    [SERVICE_REASON_PANIC] = "panic",
    [SERVICE_REASON_NOT_READY] = "notReady",
    [SERVICE_REASON_EXITED] = "exited",
};
#define COUNT(array) (sizeof(array) / sizeof((array)[0]))

static int get_word(const cJSON *object, const char *key,
                    const char *const words[], size_t count, unsigned *out)
{
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(object, key);
    for (*out = 0; cJSON_IsString(item) && *out < count; ++*out) {
        if (strcmp(item->valuestring, words[*out]) == 0)
            return 1;
    }
    return 0;
}

void service_outcome_free(struct service_outcome *outcome)
{
    cJSON_free(outcome->refusal);
    memset(outcome, 0, sizeof(*outcome));
}

/* The object value as text that a reader accepts, or NULL. */
static char *refusal_text(const cJSON *value)
{
    char *text = cJSON_IsObject(value) ? cJSON_PrintUnformatted(value) : NULL;
    if (text && strlen(text) <= REFUSAL_CAP && is_printable(text))
        return text;
    cJSON_free(text);
    return NULL;
}

static int get_exit(const cJSON *value, struct service_outcome *outcome)
{
    const cJSON *exit = cJSON_GetObjectItemCaseSensitive(value, "exit");
    int64_t code, signal;
    if (!exit)
        return 1;
    if (!cJSON_IsObject(exit) || cJSON_GetArraySize(exit) != 3 ||
        !get_whole(exit, "code", 0, 255, &code) ||
        !get_whole(exit, "signal", 0, 127, &signal) ||
        !get_bool(exit, "oom", &outcome->oom))
        return 0;
    outcome->exited = 1;
    outcome->exit_code = (int)code;
    outcome->exit_signal = (int)signal;
    return 1;
}

static int get_listening(const cJSON *value, struct service_outcome *outcome)
{
    const cJSON *ports = cJSON_GetObjectItemCaseSensitive(value, "listening");
    const cJSON *item;
    int64_t port;
    if (!cJSON_IsArray(ports))
        return 0;
    cJSON_ArrayForEach(item, ports) {
        if (outcome->listening_count == SERVICE_LISTENING_MAX ||
            !whole(item, 1, 65535, &port))
            return 0;
        outcome->listening[outcome->listening_count++] = (uint16_t)port;
    }
    return 1;
}

static int outcome_from(const cJSON *value, struct service_outcome *outcome)
{
    unsigned result, reason;
    int64_t failures;
    const cJSON *detail = cJSON_GetObjectItemCaseSensitive(value, "detail");
    const cJSON *refusal = cJSON_GetObjectItemCaseSensitive(value, "refusal");
    const cJSON *request = cJSON_GetObjectItemCaseSensitive(value, "request");
    if (!get_word(value, "result", results, COUNT(results), &result) ||
        !get_word(value, "reason", reasons, COUNT(reasons), &reason) ||
        result == SERVICE_RESULT_NONE ||
        !get_whole(value, "timeMs", 0, SAFE_INTEGER, &outcome->time_ms) ||
        !get_process(value, &outcome->process) || !cJSON_IsString(detail) ||
        strlen(detail->valuestring) >= sizeof(outcome->detail) ||
        !is_printable(detail->valuestring) || !get_exit(value, outcome) ||
        !get_listening(value, outcome) ||
        !get_whole(value, "failures", 0, UINT_MAX, &failures) ||
        !get_whole(value, "lastFailureMs", 0, SAFE_INTEGER,
                   &outcome->last_failure_ms) ||
        (failures == 0) != (outcome->last_failure_ms == 0) ||
        !cJSON_IsString(request) ||
        (request->valuestring[0] && !is_token(request->valuestring)))
        return 0;
    outcome->result = (enum service_result)result;
    outcome->reason = (enum service_reason)reason;
    outcome->failures = (unsigned)failures;
    snprintf(outcome->detail, sizeof(outcome->detail), "%s",
             detail->valuestring);
    snprintf(outcome->request, sizeof(outcome->request), "%s",
             request->valuestring);
    return !refusal || (outcome->refusal = refusal_text(refusal)) != NULL;
}

int service_outcome_read(const char *dir, struct service_outcome *outcome,
                         char reason[SERVICE_REASON_CAP])
{
    static const char *const keys[] = {
        "result", "reason", "timeMs", "pid", "startSec", "startUsec",
        "request", "detail", "exit", "refusal", "listening", "failures",
        "lastFailureMs", NULL };
    char path[PROFILE_PATH_CAP];
    cJSON *value;
    memset(outcome, 0, sizeof(*outcome));
    if (path_in(dir, RESULT_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    int rc = record_read(path, RECORD_CAP, keys, &value, reason);
    if (rc == 1 && !outcome_from(value, outcome)) {
        service_outcome_free(outcome);
        rc = refuse(reason, EINVAL, "a member is missing or not valid");
    }
    int error = errno;
    cJSON_Delete(value);
    errno = error;
    return rc;
}

/* The object, or NULL without memory. */
static cJSON *outcome_json(const struct service_outcome *outcome)
{
    char detail[SERVICE_DETAIL_CAP], request[SERVICE_START_TOKEN_CAP];
    snprintf(request, sizeof(request), "%.*s",
             (int)sizeof(outcome->request) - 1, outcome->request);
    snprintf(detail, sizeof(detail), "%.*s", (int)sizeof(outcome->detail) - 1,
             outcome->detail);
    for (unsigned char *cursor = (unsigned char *)detail; *cursor; cursor++) {
        if (*cursor < 0x20 || *cursor > 0x7e)
            *cursor = '?';
    }
    cJSON *value = cJSON_CreateObject();
    if (!value ||
        !cJSON_AddStringToObject(value, "result", results[outcome->result]) ||
        !cJSON_AddStringToObject(value, "reason", reasons[outcome->reason]) ||
        !cJSON_AddNumberToObject(value, "timeMs", (double)outcome->time_ms) ||
        !add_process(value, &outcome->process) ||
        !cJSON_AddStringToObject(value, "request", request) ||
        !cJSON_AddStringToObject(value, "detail", detail) ||
        !cJSON_AddNumberToObject(value, "failures", outcome->failures) ||
        !cJSON_AddNumberToObject(value, "lastFailureMs",
                                 (double)outcome->last_failure_ms))
        goto fail;
    cJSON *ports = cJSON_AddArrayToObject(value, "listening");
    for (size_t index = 0; ports && index < outcome->listening_count; index++) {
        cJSON *port = cJSON_CreateNumber(outcome->listening[index]);
        if (!port || !cJSON_AddItemToArray(ports, port)) {
            cJSON_Delete(port);
            goto fail;
        }
    }
    if (!ports)
        goto fail;
    if (outcome->exited) {
        cJSON *exit = cJSON_AddObjectToObject(value, "exit");
        if (!exit ||
            !cJSON_AddNumberToObject(exit, "code", outcome->exit_code) ||
            !cJSON_AddNumberToObject(exit, "signal", outcome->exit_signal) ||
            !cJSON_AddBoolToObject(exit, "oom", outcome->oom))
            goto fail;
    }
    cJSON *refusal = outcome->refusal ? cJSON_Parse(outcome->refusal) : NULL;
    char *text = refusal_text(refusal);
    if (text && !cJSON_AddItemToObject(value, "refusal", refusal)) {
        cJSON_free(text);
        cJSON_Delete(refusal);
        goto fail;
    }
    if (!text)
        cJSON_Delete(refusal);
    cJSON_free(text);
    return value;
fail:
    cJSON_Delete(value);
    return NULL;
}

/* The text of config.yaml in dir, owned, and its version; NULL with errno. */
static char *present_config(const char *dir, char version[SERVICE_VERSION_CAP])
{
    struct profile located;
    char *text, reason[PROFILE_REASON_CAP];
    size_t length;
    memset(&located, 0, sizeof(located));
    snprintf(located.dir, sizeof(located.dir), "%s", dir);
    if (profile_config_read(&located, &text, &length, reason) != 0)
        return NULL;
    service_text_version(text, length, version);
    return text;
}

/* Notes that config.yaml has answered, if a replacement may have to know. A
 * version names one registration, since each has a root disk of its own, so an
 * old note never speaks of another one. 0, or -1 with errno. */
static int note_answer(const char *dir)
{
    char path[PROFILE_PATH_CAP], version[SERVICE_VERSION_CAP];
    struct stat status;
    if (path_in(dir, REPLACEMENT_FILE, path) != 0)
        return -1;
    if (lstat(path, &status) != 0)
        return errno == ENOENT ? 0 : -1;
    char *config = present_config(dir, version);
    cJSON *value = config ? cJSON_CreateObject() : NULL;
    if (value && !cJSON_AddStringToObject(value, "version", version)) {
        cJSON_Delete(value);
        value = NULL;
    }
    int rc = config && path_in(dir, ANSWERED_FILE, path) == 0 ?
        record_write(path, ANSWERED_CAP, value) : -1;
    int error = errno;
    free(config);
    errno = error;
    return rc;
}

int service_outcome_write(const char *dir,
                          const struct service_outcome *outcome,
                          int failures_changed)
{
    char path[PROFILE_PATH_CAP], reason[SERVICE_REASON_CAP];
    if (path_in(dir, RESULT_FILE, path) != 0)
        return -1;
    if ((unsigned)outcome->result >= COUNT(results) ||
        outcome->result == SERVICE_RESULT_NONE ||
        (unsigned)outcome->reason >= COUNT(reasons) ||
        outcome->listening_count > SERVICE_LISTENING_MAX) {
        errno = EINVAL;
        return -1;
    }
    struct service_outcome complete = *outcome;
    if (failures_changed) {
        complete.last_failure_ms = outcome->failures ?
            outcome->time_ms : 0;
    } else {
        struct service_outcome stored;
        (void)service_outcome_read(dir, &stored, reason);
        complete.failures = stored.failures;
        complete.last_failure_ms = stored.last_failure_ms;
        service_outcome_free(&stored);
    }
    cJSON *value = outcome_json(&complete);
    /* What the reader would refuse is not written. */
    struct service_outcome check;
    memset(&check, 0, sizeof(check));
    int valid = !value || outcome_from(value, &check);
    service_outcome_free(&check);
    if (!valid) {
        cJSON_Delete(value);
        errno = EINVAL;
        return -1;
    }
    /* First, so that nothing that ends this process keeps it from being noted.
     * What kept it, such as a full volume, may be over once the result is
     * written. */
    int noted = complete.result != SERVICE_RESULT_READY ||
        note_answer(dir) == 0;
    int rc = record_write(path, RECORD_CAP, value);
    int error = errno;
    if (!noted && note_answer(dir) != 0)
        logmsg("cannot note that this version of the service has answered: %s",
               strerror(errno));
    errno = error;
    return rc;
}

int service_outcome_reset(const char *dir)
{
    return remove_file(dir, RESULT_FILE);
}

/* ---- The request of a start ---- */

int service_start_request_write(const char *dir,
                                char token[SERVICE_START_TOKEN_CAP])
{
    char path[PROFILE_PATH_CAP];
    unsigned char random[(SERVICE_START_TOKEN_CAP - 1) / 2];
    token[0] = '\0';
    if (path_in(dir, START_FILE, path) != 0)
        return -1;
    char text[SERVICE_START_TOKEN_CAP];
    arc4random_buf(random, sizeof(random));
    for (size_t index = 0; index < sizeof(random); index++)
        snprintf(text + 2 * index, 3, "%02x", random[index]);
    cJSON *value = cJSON_CreateObject();
    if (!value || !cJSON_AddStringToObject(value, "token", text)) {
        cJSON_Delete(value);
        errno = ENOMEM;
        return -1;
    }
    if (record_write(path, START_CAP, value) != 0)
        return -1;
    memcpy(token, text, sizeof(text));
    return 0;
}

int service_start_request_present(const char *dir)
{
    char path[PROFILE_PATH_CAP];
    struct stat status;
    if (path_in(dir, START_FILE, path) != 0)
        return -1;
    if (lstat(path, &status) == 0)
        return 1;
    return errno == ENOENT ? 0 : -1;
}

int service_start_request_take(const char *dir,
                               char token[SERVICE_START_TOKEN_CAP])
{
    static const char *const keys[] = { "token", NULL };
    char path[PROFILE_PATH_CAP], reason[SERVICE_REASON_CAP];
    cJSON *value;
    token[0] = '\0';
    if (path_in(dir, START_FILE, path) != 0)
        return -1;
    int rc = record_read(path, START_CAP, keys, &value, reason);
    int error = errno;
    if (rc == 0)
        return 0;
    const cJSON *item = cJSON_GetObjectItemCaseSensitive(value, "token");
    int valid = rc == 1 && cJSON_IsString(item) && is_token(item->valuestring);
    if (rc == 1 && !valid)
        error = EINVAL;
    if (fs_unlink_if_exists(path) != 0) {
        error = errno;
        valid = 0;
    }
    if (valid)
        memcpy(token, item->valuestring, SERVICE_START_TOKEN_CAP);
    cJSON_Delete(value);
    errno = error;
    return valid ? 1 : -1;
}

int service_start_request_clear(const char *dir)
{
    return remove_file(dir, START_FILE);
}

/* ---- A stop that is under way ---- */

static int stop_lock_open(const char *dir, int flags)
{
    char path[PROFILE_PATH_CAP];
    if (path_in(dir, STOP_LOCK, path) != 0)
        return -1;
    return open(path, flags | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC, 0600);
}

int service_stop_begin(const char *dir)
{
    struct flock shared = { .l_type = F_RDLCK, .l_whence = SEEK_SET };
    int fd = stop_lock_open(dir, O_RDWR | O_CREAT);
    if (fd < 0 || fcntl(fd, F_SETLK, &shared) == 0)
        return fd;
    int error = errno;
    close(fd);
    errno = error;
    return -1;
}

void service_stop_end(int stop)
{
    if (stop >= 0)
        close(stop);
}

int service_stop_under_way(const char *dir)
{
    struct flock wanted = { .l_type = F_WRLCK, .l_whence = SEEK_SET };
    int fd = stop_lock_open(dir, O_RDWR);
    if (fd < 0)
        return 0;
    int held = fcntl(fd, F_GETLK, &wanted) == 0 && wanted.l_type != F_UNLCK;
    close(fd);
    return held;
}

/* ---- The admission limits of a start ---- */

static const struct {
    const char *key, *variable;
    size_t offset; /* in struct admission_settings */
} limits[] = {
    { "memoryReserveMiB", "HAMN_ADMISSION_MEMORY_RESERVE_MIB",
      offsetof(struct admission_settings, memory_reserve_mib) },
    { "memoryPressure", "HAMN_ADMISSION_MEMORY_PRESSURE",
      offsetof(struct admission_settings, memory_pressure) },
    { "maxLoadPerCpu", "HAMN_ADMISSION_MAX_LOAD_PER_CPU",
      offsetof(struct admission_settings, max_load_per_cpu) },
    { "minBatteryPercent", "HAMN_ADMISSION_MIN_BATTERY_PERCENT",
      offsetof(struct admission_settings, min_battery_percent) },
};

static int limit_text_valid(const char *text)
{
    return strlen(text) <= SERVICE_ADMISSION_TEXT_MAX && is_printable(text);
}

int service_admission_store(const char *dir, char reason[SERVICE_REASON_CAP])
{
    char path[PROFILE_PATH_CAP];
    reason[0] = '\0';
    if (path_in(dir, ADMISSION_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    cJSON *value = cJSON_CreateObject();
    int count = 0;
    for (size_t index = 0; value && index < COUNT(limits); index++) {
        const char *text = getenv(limits[index].variable);
        if (!text)
            continue;
        if (!limit_text_valid(text)) {
            cJSON_Delete(value);
            return refuse(reason, EINVAL, "%s is not a valid value",
                          limits[index].variable);
        }
        count++;
        if (!cJSON_AddStringToObject(value, limits[index].key, text)) {
            cJSON_Delete(value);
            value = NULL;
        }
    }
    int rc;
    if (value && count == 0) {
        cJSON_Delete(value);
        rc = fs_unlink_if_exists(path);
    } else {
        rc = record_write(path, RECORD_CAP, value);
    }
    return rc == 0 ? 0 : refuse(reason, errno, "%s", strerror(errno));
}

int service_admission_load(const char *dir, struct service_admission *stored,
                           char reason[SERVICE_REASON_CAP])
{
    const char *keys[COUNT(limits) + 1] = { NULL };
    char path[PROFILE_PATH_CAP];
    cJSON *value;
    memset(stored, 0, sizeof(*stored));
    for (size_t index = 0; index < COUNT(limits); index++)
        keys[index] = limits[index].key;
    if (path_in(dir, ADMISSION_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    int rc = record_read(path, RECORD_CAP, keys, &value, reason);
    for (size_t index = 0; rc == 1 && index < COUNT(limits); index++) {
        const cJSON *item =
            cJSON_GetObjectItemCaseSensitive(value, limits[index].key);
        if (!item)
            continue;
        if (!cJSON_IsString(item) || !limit_text_valid(item->valuestring)) {
            memset(stored, 0, sizeof(*stored));
            rc = refuse(reason, EINVAL, "%s is not valid", limits[index].key);
            break;
        }
        snprintf(stored->texts[index], sizeof(stored->texts[index]), "%s",
                 item->valuestring);
        *(const char **)((char *)&stored->settings + limits[index].offset) =
            stored->texts[index];
    }
    int error = errno;
    cJSON_Delete(value);
    errno = error;
    return rc;
}

/* ---- The names that launchd may know ---- */

/* More than a Mac can run; it only bounds the file. */
#define REGISTERED_MAX 512

static int list_append(struct service_list *list, const char *name)
{
    char *copy = strdup(name);
    char **items = copy ? realloc(list->items, (list->count + 1) *
                                  sizeof(*items)) : NULL;
    if (!items) {
        free(copy);
        errno = ENOMEM;
        return -1;
    }
    items[list->count++] = copy;
    list->items = items;
    return 0;
}

int service_registered_read(struct service_list *names,
                            char reason[SERVICE_REASON_CAP])
{
    static const char *const keys[] = { "services", NULL };
    char path[PROFILE_PATH_CAP];
    cJSON *value;
    memset(names, 0, sizeof(*names));
    if (home_path(LIST_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    int rc = record_read(path, RECORD_CAP, keys, &value, reason);
    if (rc != 1)
        return rc;
    const cJSON *list = cJSON_GetObjectItemCaseSensitive(value, "services");
    const cJSON *item;
    const char *before = "";
    int valid = cJSON_IsArray(list) &&
        cJSON_GetArraySize(list) <= REGISTERED_MAX;
    if (valid) {
        cJSON_ArrayForEach(item, list) {
            /* Sorted, so none is there twice. */
            valid = cJSON_IsString(item) &&
                profile_name_valid(item->valuestring) &&
                strcmp(before, item->valuestring) < 0;
            if (!valid)
                break;
            before = item->valuestring;
            if (list_append(names, before) != 0) {
                rc = refuse(reason, ENOMEM, "%s", strerror(ENOMEM));
                break;
            }
        }
    }
    if (!valid)
        rc = refuse(reason, EINVAL, "services is not a sorted list of names");
    cJSON_Delete(value);
    if (rc != 1) {
        int error = errno;
        service_list_free(names);
        errno = error;
    }
    return rc;
}

static int registered_write(const struct service_list *names)
{
    char path[PROFILE_PATH_CAP];
    if (home_path(LIST_FILE, path) != 0)
        return -1;
    if (names->count == 0)
        return fs_unlink_if_exists(path);
    if (names->count > REGISTERED_MAX) {
        errno = EFBIG;
        return -1;
    }
    cJSON *value = cJSON_CreateObject();
    cJSON *list = value ? cJSON_AddArrayToObject(value, "services") : NULL;
    for (size_t index = 0; list && index < names->count; index++) {
        cJSON *item = cJSON_CreateString(names->items[index]);
        if (!item || !cJSON_AddItemToArray(list, item)) {
            cJSON_Delete(item);
            list = NULL;
        }
    }
    if (!list) {
        cJSON_Delete(value);
        value = NULL;
    }
    return record_write(path, RECORD_CAP, value);
}

/* Puts name in its place in the sorted names, or takes it out. */
static int registered_edit(struct service_list *names, const char *name,
                           int add)
{
    size_t at = 0;
    while (at < names->count && strcmp(names->items[at], name) < 0)
        at++;
    int there = at < names->count && strcmp(names->items[at], name) == 0;
    if (there == add)
        return 0;
    if (!add) {
        free(names->items[at]);
        names->count--;
        memmove(names->items + at, names->items + at + 1,
                (names->count - at) * sizeof(*names->items));
        return 0;
    }
    if (list_append(names, name) != 0)
        return -1;
    char *added = names->items[names->count - 1];
    memmove(names->items + at + 1, names->items + at,
            (names->count - 1 - at) * sizeof(*names->items));
    names->items[at] = added;
    return 0;
}

/* Whether file is a name that fs_write_file_atomic gives its temporary file for
 * the list: LIST_FILE.tmp.<pid>.<8 hex digits>. */
static int is_list_leftover(const char *file)
{
    static const char prefix[] = LIST_FILE ".tmp.";
    if (strncmp(file, prefix, sizeof(prefix) - 1) != 0)
        return 0;
    const char *pid = file + sizeof(prefix) - 1;
    size_t digits = strspn(pid, "0123456789");
    const char *nonce = pid + digits + 1;
    return digits > 0 && pid[digits] == '.' && strlen(nonce) == 8 &&
        strspn(nonce, "0123456789abcdef") == 8;
}

/* What a process that was killed while it wrote the list has left, and
 * whether there was any. remove: takes it away, with the lock of the list held,
 * which every writer has until its temporary file is gone. Only a regular file
 * of this user counts. */
static int list_leftovers(int remove)
{
    char root[PROFILE_PATH_CAP];
    DIR *directory = hamn_home(root, sizeof(root)) ? opendir(root) : NULL;
    int found = 0;
    if (!directory)
        return 0;
    for (struct dirent *entry; (entry = readdir(directory));) {
        struct stat status;
        if (!is_list_leftover(entry->d_name) ||
            fstatat(dirfd(directory), entry->d_name, &status,
                    AT_SYMLINK_NOFOLLOW) != 0 ||
            !S_ISREG(status.st_mode) || status.st_uid != geteuid() ||
            status.st_nlink != 1)
            continue;
        found = 1;
        /* One that stays does no harm, and the next change tries again. */
        if (remove && unlinkat(dirfd(directory), entry->d_name, 0) != 0)
            logmsg("cannot remove ~/.hamn/%s: %s", entry->d_name,
                   strerror(errno));
    }
    closedir(directory);
    return found;
}

static int registered_change(const char *name, int add, char *reason)
{
    char path[PROFILE_PATH_CAP];
    reason[0] = '\0';
    if (!profile_name_valid(name))
        return refuse(reason, EINVAL, "invalid profile name");
    if (home_path(LIST_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    /* Without a list there is nothing to remove, and no lock to create. */
    if (!add && access(path, F_OK) != 0 && errno == ENOENT &&
        !list_leftovers(0))
        return 0;
    int lock = vm_lock_file_open(LIST_LOCK);
    if (lock < 0)
        return refuse(reason, errno, "%s", strerror(errno));
    int rc;
    do {
        rc = flock(lock, LOCK_EX);
    } while (rc != 0 && errno == EINTR);
    struct service_list names = { NULL, 0 };
    if (rc == 0)
        (void)list_leftovers(1);
    if (rc != 0)
        rc = refuse(reason, errno, "%s", strerror(errno));
    else if (service_registered_read(&names, reason) < 0)
        rc = -1;
    else if (registered_edit(&names, name, add) != 0 ||
             registered_write(&names) != 0)
        rc = refuse(reason, errno, "%s", strerror(errno));
    int error = errno;
    service_list_free(&names);
    close(lock);
    errno = error;
    return rc;
}

int service_registered_add(const char *name, char reason[SERVICE_REASON_CAP])
{
    return registered_change(name, 1, reason);
}

int service_registered_remove(const char *name,
                              char reason[SERVICE_REASON_CAP])
{
    return registered_change(name, 0, reason);
}

/* ---- A replacement that is not finished ---- */

void service_replacement_free(struct service_replacement *replacement)
{
    free(replacement->config);
    service_definition_free(&replacement->previous);
    memset(replacement, 0, sizeof(*replacement));
}

static int locate(const char *name, struct profile *located, char *reason)
{
    memset(located, 0, sizeof(*located));
    if (!profile_name_valid(name))
        return refuse(reason, EINVAL, "invalid profile name");
    snprintf(located->name, sizeof(located->name), "%s", name);
    return profile_locate(located) == 0 ? 0 :
        refuse(reason, errno, "%s", strerror(errno));
}

int service_replacement_read(const char *name,
                             struct service_replacement *replacement,
                             char reason[SERVICE_REASON_CAP])
{
    static const char *const keys[] = { "previousConfig", "wasStopped", "pid",
                                        "startSec", "startUsec", NULL };
    struct profile located;
    char path[PROFILE_PATH_CAP], why[SERVICE_REASON_CAP];
    cJSON *value;
    memset(replacement, 0, sizeof(*replacement));
    if (locate(name, &located, reason) != 0)
        return -1;
    if (path_in(located.dir, REPLACEMENT_FILE, path) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    int rc = record_read(path, REPLACEMENT_CAP, keys, &value, reason);
    if (rc != 1)
        return rc;
    const cJSON *config =
        cJSON_GetObjectItemCaseSensitive(value, "previousConfig");
    if (!cJSON_IsString(config) ||
        !get_bool(value, "wasStopped", &replacement->was_stopped) ||
        !get_process(value, &replacement->process)) {
        rc = refuse(reason, EINVAL, "a member is missing or not valid");
    } else if (!(replacement->config = strdup(config->valuestring))) {
        rc = refuse(reason, ENOMEM, "%s", strerror(ENOMEM));
    } else {
        replacement->config_length = strlen(replacement->config);
        if (service_definition_parse_stored(name, replacement->config,
                                            replacement->config_length,
                                            &replacement->previous, why) != 0)
            rc = refuse(reason, errno, "its previous definition: %.*s",
                        SERVICE_REASON_CAP - 64, why);
        else
            memcpy(replacement->previous.dir, located.dir,
                   sizeof(replacement->previous.dir));
    }
    int error = errno;
    cJSON_Delete(value);
    if (rc != 1)
        service_replacement_free(replacement);
    errno = error;
    return rc;
}

static int replacement_write(const char *dir, const char *config,
                             int was_stopped, char *reason)
{
    struct service_process self;
    char path[PROFILE_PATH_CAP];
    if (path_in(dir, REPLACEMENT_FILE, path) != 0 ||
        service_process_self(&self) != 0)
        return refuse(reason, errno, "%s", strerror(errno));
    cJSON *value = cJSON_CreateObject();
    if (value &&
        (!cJSON_AddStringToObject(value, "previousConfig", config) ||
         !cJSON_AddBoolToObject(value, "wasStopped", was_stopped) ||
         !add_process(value, &self))) {
        cJSON_Delete(value);
        value = NULL;
    }
    return record_write(path, REPLACEMENT_CAP, value) == 0 ? 0 :
        refuse(reason, errno, "%s", strerror(errno));
}

int service_replacement_begin(const char *name, int was_stopped,
                              char reason[SERVICE_REASON_CAP])
{
    struct profile located;
    struct service_replacement earlier;
    struct service_definition present;
    char why[PROFILE_REASON_CAP] = "";
    reason[0] = '\0';
    if (locate(name, &located, reason) != 0)
        return -1;
    int found = service_replacement_read(name, &earlier, reason);
    if (found < 0)
        return -1;
    if (found == 1) {
        int rc = service_process_alive(&earlier.process) ?
            refuse(reason, EBUSY, "another vm apply (PID %d) is replacing "
                   "service %s", (int)earlier.process.pid, name) :
            replacement_write(located.dir, earlier.config,
                              earlier.was_stopped || was_stopped, reason);
        int error = errno;
        service_replacement_free(&earlier);
        errno = error;
        return rc;
    }
    char *config;
    size_t length;
    if (profile_config_read(&located, &config, &length, why) != 0)
        return refuse(reason, errno, "%s", why[0] ? why : strerror(errno));
    int rc = service_definition_parse_stored(name, config, length, &present,
                                             reason);
    if (rc == 0) {
        service_definition_free(&present);
        rc = replacement_write(located.dir, config, was_stopped, reason);
    }
    int error = errno;
    free(config);
    errno = error;
    return rc;
}

int service_replacement_finish(const char *dir)
{
    if (remove_file(dir, REPLACEMENT_FILE) != 0)
        return -1;
    (void)remove_file(dir, ANSWERED_FILE); /* means nothing without it */
    return 0;
}

/* The config.yaml that is stored now, owned, when it is not the recorded one and
 * has answered; else NULL. */
static char *answered_config(const struct service_replacement *replacement)
{
    static const char *const keys[] = { "version", NULL };
    const char *dir = replacement->previous.dir;
    char path[PROFILE_PATH_CAP], version[SERVICE_VERSION_CAP],
        reason[SERVICE_REASON_CAP];
    cJSON *note;
    if (path_in(dir, ANSWERED_FILE, path) != 0 ||
        record_read(path, ANSWERED_CAP, keys, &note, reason) != 1)
        return NULL;
    const char *noted = cJSON_GetStringValue(
        cJSON_GetObjectItemCaseSensitive(note, "version"));
    char *config = noted ? present_config(dir, version) : NULL;
    if (config && (strcmp(noted, version) != 0 ||
                   strcmp(config, replacement->config) == 0)) {
        free(config);
        config = NULL;
    }
    cJSON_Delete(note);
    return config;
}

int service_replacement_update(const char *name, int was_stopped, int *advanced,
                               char reason[SERVICE_REASON_CAP])
{
    struct service_replacement record;
    struct service_process self;
    if (advanced)
        *advanced = 0;
    int found = service_replacement_read(name, &record, reason);
    if (found < 0)
        return -1;
    if (found == 0 || service_process_self(&self) != 0 ||
        record.process.pid != self.pid ||
        record.process.start_sec != self.start_sec ||
        record.process.start_usec != self.start_usec) {
        service_replacement_free(&record);
        return refuse(reason, EPERM, "it is not that of this process");
    }
    char *config = advanced ? answered_config(&record) : NULL;
    int rc = config || record.was_stopped != was_stopped ?
        replacement_write(record.previous.dir, config ? config : record.config,
                          was_stopped, reason) : 0;
    int error = errno;
    if (advanced)
        *advanced = rc == 0 && config;
    free(config);
    service_replacement_free(&record);
    errno = error;
    return rc;
}

/* Whether the process of a replacement has ended and its version answered. */
static int is_settled(const struct service_replacement *replacement)
{
    char *config = service_process_alive(&replacement->process) ? NULL :
        answered_config(replacement);
    int settled = config != NULL;
    free(config);
    return settled;
}

int service_replacement_settle(const char *name, int registration_held)
{
    int finished = 0;
    struct service_replacement record;
    struct service_registration_lock lock = { .fd = -1 };
    char reason[SERVICE_REASON_CAP];
    int answered = service_replacement_read(name, &record, reason) == 1 &&
        is_settled(&record);
    service_replacement_free(&record);
    if (!answered ||
        (!registration_held && service_registration_lock_acquire(&lock) != 0))
        return 0;
    if (service_replacement_read(name, &record, reason) == 1 &&
        is_settled(&record)) {
        logmsg("service %s: the version of an interrupted vm apply --start has "
               "answered", name);
        finished = service_replacement_finish(record.previous.dir) == 0;
        if (!finished)
            logmsg("cannot remove its replacement record: %s", strerror(errno));
    }
    service_replacement_free(&record);
    service_registration_lock_release(&lock);
    return finished;
}
