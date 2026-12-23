#include "service/failure.h"

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "service/log_tail.h"

#define READ_MAX (128 * 1024)
#define REDACTED "[redacted]"

/* ---- The object ---- */

static int add_told(cJSON *value, const char *name, enum service_told told)
{
    return (told == SERVICE_UNTOLD ? cJSON_AddNullToObject(value, name) :
            cJSON_AddBoolToObject(value, name, told == SERVICE_YES)) != NULL;
}

static int add_number(cJSON *value, const char *name, int applies, int number)
{
    return (applies ? cJSON_AddNumberToObject(value, name, number) :
            cJSON_AddNullToObject(value, name)) != NULL;
}

static int add_copy(cJSON *value, const char *name, const cJSON *array)
{
    cJSON *copy = cJSON_Duplicate(array, 1);
    if (copy && cJSON_AddItemToObject(value, name, copy))
        return 1;
    cJSON_Delete(copy);
    return 0;
}

/* How the version ended, by itself or at the ready deadline. */
static int add_outcome(cJSON *value, const struct service_failure *failure)
{
    static const struct service_outcome none;
    const struct service_outcome *outcome = failure->outcome ?
        failure->outcome : &none;
    int waited = outcome->result == SERVICE_RESULT_FAILED &&
        outcome->reason == SERVICE_REASON_NOT_READY;
    if (!add_number(value, "waitedForPort", waited, (int)failure->port))
        return 0;
    cJSON *listening = cJSON_AddArrayToObject(value, "listening");
    for (size_t i = 0; listening && waited && i < outcome->listening_count;
         i++) {
        cJSON *port = cJSON_CreateNumber(outcome->listening[i]);
        if (!port || !cJSON_AddItemToArray(listening, port)) {
            cJSON_Delete(port);
            return 0;
        }
    }
    return listening &&
        add_number(value, "exitCode", outcome->exited && !outcome->exit_signal,
                   outcome->exit_code) &&
        add_number(value, "exitSignal", outcome->exited && outcome->exit_signal,
                   outcome->exit_signal) &&
        cJSON_AddBoolToObject(value, "oom", outcome->exited && outcome->oom);
}

/* The members of the refusal, beside the others, as vm start has them. */
static int add_refusal(cJSON *value, const char *text)
{
    cJSON *refusal = cJSON_Parse(text);
    while (refusal && refusal->child) {
        cJSON *member = cJSON_DetachItemViaPointer(refusal, refusal->child);
        if (cJSON_HasObjectItem(value, member->string) ||
            !cJSON_AddItemToObject(value, member->string, member)) {
            cJSON_Delete(member);
        }
    }
    cJSON_Delete(refusal);
    return 1;
}

char *service_failure_text(const struct service_failure *failure)
{
    static const char *const stages[] = {
        [SERVICE_STAGE_DEFINITION] = "definition",
        [SERVICE_STAGE_CONVERT] = "convert",
        [SERVICE_STAGE_STOP] = "stop",
        [SERVICE_STAGE_START] = "start",
    };
    static const char *const least_useful[] = { "startedTargets", "warnings",
                                                "runningProfiles", "output" };
    cJSON *value = cJSON_CreateObject();
    int built = value &&
        cJSON_AddStringToObject(value, "stage", stages[failure->stage]) &&
        add_told(value, "rolledBack", failure->rolled_back) &&
        add_told(value, "previousRunning", failure->previous_running) &&
        (failure->output ? add_copy(value, "output", failure->output) :
         cJSON_AddArrayToObject(value, "output") != NULL) &&
        add_outcome(value, failure) &&
        cJSON_AddBoolToObject(value, "dataDiskNotRolledBack",
                              failure->data_disk) &&
        (!failure->targets ||
         add_copy(value, "startedTargets", failure->targets)) &&
        (!failure->warnings || add_copy(value, "warnings", failure->warnings)) &&
        (!failure->refusal || add_refusal(value, failure->refusal));
    char *text = built ? cJSON_PrintUnformatted(value) : NULL;
    for (size_t i = 0; text && strlen(text) > SERVICE_FAILURE_MAX &&
         i < sizeof(least_useful) / sizeof(least_useful[0]); i++) {
        cJSON_free(text);
        cJSON_DeleteItemFromObjectCaseSensitive(value, least_useful[i]);
        text = cJSON_PrintUnformatted(value);
    }
    cJSON_Delete(value);
    return text;
}

/* ---- What a run printed ---- */

/* A regular file of this user in the log directory, or -1. */
static int open_log(const char *dir, const char *name, struct stat *status)
{
    int profile = open(dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    int logs = profile < 0 ? -1 :
        openat(profile, SERVICE_LOG_DIRECTORY,
               O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    int fd = logs < 0 ? -1 :
        openat(logs, name, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (profile >= 0)
        close(profile);
    if (logs >= 0)
        close(logs);
    if (fd >= 0 && (fstat(fd, status) != 0 || !S_ISREG(status->st_mode) ||
                    status->st_uid != geteuid())) {
        close(fd);
        fd = -1;
    }
    return fd;
}

static void take_position(const char *dir, const char *name,
                          struct service_log_position *position)
{
    struct stat status;
    memset(position, 0, sizeof(*position));
    int fd = open_log(dir, name, &status);
    if (fd < 0)
        return;
    position->dev = status.st_dev;
    position->ino = status.st_ino;
    position->size = status.st_size;
    close(fd);
}

void service_log_mark(const char *dir, struct service_log_mark *mark)
{
    take_position(dir, SERVICE_LOG_FILE, &mark->current);
    take_position(dir, SERVICE_LOG_PREVIOUS_FILE, &mark->previous);
}

static int is_at(const struct service_log_position *position,
                 const struct stat *status)
{
    return position->ino && position->ino == status->st_ino &&
        position->dev == status->st_dev;
}

/* The text of the run, its last *length bytes, at most READ_MAX. */
struct run_text {
    char bytes[READ_MAX];
    size_t length;
    int cut; /* more came before */
};

/* Puts the end of what file name got since mark before text. A log that is
 * full becomes the previous one, so a run's text can begin in either. 1 when
 * the run may have printed to an older file as well, else 0. */
static int read_before(const char *dir, const char *name,
                       const struct service_log_mark *mark,
                       struct run_text *text)
{
    struct stat status;
    int fd = open_log(dir, name, &status);
    if (fd < 0)
        return 0;
    int marked = is_at(&mark->current, &status);
    off_t from = marked ? mark->current.size :
        is_at(&mark->previous, &status) ? status.st_size : 0;
    size_t size = status.st_size > from ? (size_t)(status.st_size - from) : 0;
    size_t room = READ_MAX - text->length;
    size_t wanted = size < room ? size : room, used = 0;
    if (size > room)
        text->cut = 1;
    memmove(text->bytes + wanted, text->bytes, text->length);
    while (used < wanted) {
        ssize_t count = pread(fd, text->bytes + used, wanted - used,
                              status.st_size - (off_t)(wanted - used));
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0)
            break;
        used += (size_t)count;
    }
    close(fd);
    /* What could not be read must not look like text. */
    memset(text->bytes + used, '\n', wanted - used);
    text->length += wanted;
    return !marked;
}

/* Marks every byte that belongs to an occurrence of a pattern. */
static void hide(const struct run_text *text, char *hidden,
                 const char *pattern, size_t length)
{
    const char *at = text->bytes, *end = text->bytes + text->length;
    while (length > 0 &&
           (at = memmem(at, (size_t)(end - at), pattern, length))) {
        memset(hidden + (at - text->bytes), 1, length);
        at++;
    }
}

/* The blanks of trim_ascii in control/service_image.rs. */
static int is_blank(char byte)
{
    return byte == ' ' || byte == '\t' || byte == '\n' || byte == '\f' ||
        byte == '\r';
}

/* The same without the blanks around it; returns the new length. */
static size_t trim(const char **bytes, size_t length)
{
    while (length > 0 && is_blank((*bytes)[length - 1]))
        length--;
    while (length > 0 && is_blank(**bytes)) {
        (*bytes)++;
        length--;
    }
    return length;
}

/* Hides a value, also without the blanks around it, and when it has several
 * lines each of them. The patterns are those of patterns() in
 * control/service_image.rs, which does this for the output of a build. */
static void hide_value(const struct run_text *text, char *hidden,
                       const char *value)
{
    const char *bare = value;
    size_t bare_length = trim(&bare, strlen(value));
    hide(text, hidden, value, strlen(value));
    hide(text, hidden, bare, bare_length);
    if (!value[strcspn(value, "\r\n")])
        return;
    for (const char *line = value;; line++) {
        const char *start = line;
        line += strcspn(line, "\r\n");
        size_t length = trim(&start, (size_t)(line - start));
        if (strspn(start, "{}[](),") < length)
            hide(text, hidden, start, length);
        if (!*line)
            return;
    }
}

/* Marks every byte that belongs to an occurrence of a secret. Returns the
 * length of the longest one. */
static size_t find_secrets(const struct run_text *text, char *hidden,
                           const struct service_map *const secrets[],
                           size_t count)
{
    size_t longest = 0;
    for (size_t map = 0; map < count; map++) {
        for (size_t i = 0; i < secrets[map]->count; i++) {
            const char *secret = secrets[map]->items[i].value;
            if (strlen(secret) > longest)
                longest = strlen(secret);
            hide_value(text, hidden, secret);
        }
    }
    return longest;
}

/* The length of the printable UTF-8 character at bytes, or 0. */
static size_t printable(const unsigned char *bytes, size_t length)
{
    unsigned char first = bytes[0];
    if (first < 0x80)
        return first >= 0x20 && first != 0x7f;
    size_t size = first >= 0xc2 && first <= 0xdf ? 2 :
        (first & 0xf0) == 0xe0 ? 3 : first >= 0xf0 && first <= 0xf4 ? 4 : 0;
    if (size == 0 || size > length)
        return 0;
    /* No C1 control, overlong form, surrogate, nothing above U+10FFFF. */
    unsigned char low = first == 0xe0 || first == 0xc2 ? 0xa0 :
        first == 0xf0 ? 0x90 : 0x80;
    unsigned char high = first == 0xed ? 0x9f : first == 0xf4 ? 0x8f : 0xbf;
    if (bytes[1] < low || bytes[1] > high)
        return 0;
    for (size_t i = 2; i < size; i++)
        if ((bytes[i] & 0xc0) != 0x80)
            return 0;
    return size;
}

/* text as it may be shown, NUL-terminated, or NULL without memory. */
static char *shown_text(const struct run_text *text, const char *hidden,
                        size_t from)
{
    char *shown = malloc((text->length + 1) * (sizeof(REDACTED) - 1) + 1);
    char *out = shown;
    if (!shown)
        return NULL;
    for (size_t i = from; i < text->length;) {
        const unsigned char *next = (const unsigned char *)text->bytes + i;
        if (hidden[i]) {
            while (i < text->length && hidden[i])
                i++;
            out = stpcpy(out, REDACTED);
            continue;
        }
        size_t size = printable(next, text->length - i);
        for (size_t at = 1; at < size; at++)
            if (hidden[i + at])
                size = 0;
        if (size > 0) {
            memcpy(out, next, size);
            out += size;
        } else if (*next == '\n') {
            *out++ = '\n';
        } else if (*next == '\t') {
            *out++ = ' ';
        } else if (*next != '\r' || i + 1 == text->length || next[1] != '\n') {
            *out++ = '?';
        }
        i += size ? size : 1;
    }
    *out = '\0';
    return shown;
}

/* The last lines of shown, which is cut up. NULL without memory. */
static cJSON *last_lines(char *shown)
{
    cJSON *lines = cJSON_CreateArray();
    size_t left = SERVICE_OUTPUT_BYTES, length = strlen(shown);
    if (length > 0 && shown[length - 1] == '\n')
        shown[--length] = '\0';
    else if (length == 0)
        return lines;
    for (int count = 0; lines && count < SERVICE_OUTPUT_LINES; count++) {
        char *newline = strrchr(shown, '\n');
        char *line = newline ? newline + 1 : shown;
        size_t size = strlen(line);
        if (size > left && count > 0)
            break;
        if (size > left) {
            line += size - left;
            while (((unsigned char)*line & 0xc0) == 0x80)
                line++;
            size = left;
        }
        cJSON *item = cJSON_CreateString(line);
        if (!item || !cJSON_InsertItemInArray(lines, 0, item)) {
            cJSON_Delete(item);
            cJSON_Delete(lines);
            return NULL;
        }
        left -= size;
        if (!newline || left == 0)
            break;
        *newline = '\0';
    }
    return lines;
}

cJSON *service_output_since(const char *dir, const struct service_log_mark *mark,
                            const struct service_map *const secrets[],
                            size_t count)
{
    cJSON *lines = NULL;
    struct run_text *text = calloc(1, sizeof(*text));
    char *hidden = calloc(1, READ_MAX), *shown = NULL;
    if (text && hidden) {
        if (read_before(dir, SERVICE_LOG_FILE, mark, text))
            (void)read_before(dir, SERVICE_LOG_PREVIOUS_FILE, mark, text);
        size_t longest = find_secrets(text, hidden, secrets, count);
        /* The end of a secret that began before the text cannot be told from
         * other text. */
        size_t from = text->cut && longest > 1 ? longest - 1 : 0;
        shown = shown_text(text, hidden, from);
    }
    if (shown)
        lines = last_lines(shown);
    free(shown);
    free(hidden);
    free(text);
    return lines;
}
