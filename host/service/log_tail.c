#include "service/log_tail.h"

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "service/redact.h"

#define OPEN_ATTEMPTS 5
#define REPLACEMENT_CHARACTER "\xef\xbf\xbd"

#ifdef HAMN_TEST
static void (*test_hook)(int stage);
void service_log_tail_test_hook(void (*hook)(int stage))
{
    test_hook = hook;
}
#define TEST_HOOK(stage) do { if (test_hook) test_hook(stage); } while (0)
#else
#define TEST_HOOK(stage) do { } while (0)
#endif

struct log_file {
    int fd; /* -1 without a file */
    struct stat status;
};

static void close_file(struct log_file *file)
{
    if (file->fd >= 0)
        close(file->fd);
    file->fd = -1;
}

static int open_file(int directory, const char *name, struct log_file *file)
{
    file->fd = openat(directory, name,
                      O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (file->fd < 0)
        return errno == ENOENT ? 0 : -1;
    int error = 0;
    if (fstat(file->fd, &file->status) != 0)
        error = errno;
    else if (!S_ISREG(file->status.st_mode) ||
             file->status.st_uid != geteuid())
        error = EINVAL;
    if (!error)
        return 0;
    close_file(file);
    errno = error;
    return -1;
}

/* 1 when name is file, or both are absent; 0 when it is not; -1. */
static int still_there(int directory, const char *name,
                       const struct log_file *file)
{
    struct stat status;
    if (fstatat(directory, name, &status, AT_SYMLINK_NOFOLLOW) != 0)
        return errno == ENOENT ? file->fd < 0 : -1;
    return file->fd >= 0 && status.st_dev == file->status.st_dev &&
           status.st_ino == file->status.st_ino;
}

/* Opens both files of one moment. The writer renames the first over the second
 * when it is full: opened on two sides of that they would be the same one
 * twice, or leave a gap. */
static int open_both(int directory, struct log_file *current,
                     struct log_file *previous)
{
    for (int attempt = 0; attempt < OPEN_ATTEMPTS; attempt++) {
        TEST_HOOK(0);
        if (open_file(directory, SERVICE_LOG_FILE, current) != 0)
            return -1;
        TEST_HOOK(1);
        int there = -1;
        if (open_file(directory, SERVICE_LOG_PREVIOUS_FILE, previous) == 0)
            there = still_there(directory, SERVICE_LOG_FILE, current);
        if (there == 1)
            return 0;
        int error = errno;
        close_file(current);
        close_file(previous);
        if (there < 0) {
            errno = error;
            return -1;
        }
    }
    errno = EAGAIN;
    return -1;
}

/* The last bytes of file, at most length, to the end of buffer[0..length].
 * Returns how many, or -1. A writer only appends, so they stay. */
static ssize_t read_end(const struct log_file *file, char *buffer,
                        size_t length)
{
    if (file->fd < 0)
        return 0;
    size_t size = (size_t)file->status.st_size;
    size_t wanted = size < length ? size : length, used = 0;
    while (used < wanted) {
        ssize_t count = pread(file->fd, buffer + length - wanted + used,
                              wanted - used, (off_t)(size - wanted + used));
        if (count < 0 && errno == EINTR)
            continue;
        if (count <= 0) {
            if (count == 0)
                errno = EIO;
            return -1;
        }
        used += (size_t)count;
    }
    return (ssize_t)wanted;
}

/* The length of the valid UTF-8 character at text, or 0. */
static size_t character(const unsigned char *text, size_t length)
{
    unsigned char first = text[0];
    if (first < 0x80)
        return first ? 1 : 0;
    size_t size = first >= 0xc2 && first <= 0xdf ? 2 :
        (first & 0xf0) == 0xe0 ? 3 : first >= 0xf0 && first <= 0xf4 ? 4 : 0;
    if (size == 0 || size > length)
        return 0;
    /* No overlong form, no surrogate, nothing above U+10FFFF. */
    unsigned char low = first == 0xe0 ? 0xa0 : first == 0xf0 ? 0x90 : 0x80;
    unsigned char high = first == 0xed ? 0x9f : first == 0xf4 ? 0x8f : 0xbf;
    if (text[1] < low || text[1] > high)
        return 0;
    for (size_t index = 2; index < size; index++) {
        if ((text[index] & 0xc0) != 0x80)
            return 0;
    }
    return size;
}

/* The bytes that cJSON prints for one valid character. */
static size_t printed_size(unsigned char first, size_t size)
{
    if (size > 1)
        return size;
    if (first == '"' || first == '\\' || (first >= '\b' && first <= '\r' &&
                                           first != '\v'))
        return 2;
    return first < 0x20 ? 6 : 1;
}

/* line as valid UTF-8, to out unless that is NULL, with a NUL. Returns its
 * printed size with the quotes and the comma. */
static size_t convert(const char *line, size_t length, char *out)
{
    size_t printed = 3;
    for (size_t offset = 0; offset < length;) {
        const unsigned char *next = (const unsigned char *)line + offset;
        size_t size = character(next, length - offset);
        const char *source = size ? line + offset : REPLACEMENT_CHARACTER;
        size_t count = size ? size : strlen(REPLACEMENT_CHARACTER);
        if (out) {
            memcpy(out, source, count);
            out += count;
        }
        printed += printed_size((unsigned char)source[0], count);
        offset += size ? size : 1;
    }
    if (out)
        *out = '\0';
    return printed;
}

/* Puts a line before the others. */
static int add_line(cJSON *lines, const char *line, size_t length)
{
    char *text = malloc(length * strlen(REPLACEMENT_CHARACTER) + 1);
    if (!text)
        return -1;
    (void)convert(line, length, text);
    cJSON *item = cJSON_CreateString(text);
    free(text);
    if (item && cJSON_InsertItemInArray(lines, 0, item))
        return 0;
    cJSON_Delete(item);
    return -1;
}

/* Fills lines from text[0..length], which begins in the middle of a longer
 * text when cut is set. */
static int add_lines(cJSON *lines, const char *text, size_t length, int cut,
                     unsigned wanted, int *truncated)
{
    size_t left = SERVICE_LOG_TEXT_MAX;
    size_t end = length > 0 && text[length - 1] == '\n' ? length - 1 : length;
    if (length == 0)
        return 0;
    for (unsigned count = 0; count < wanted; count++) {
        size_t start = end;
        while (start > 0 && text[start - 1] != '\n')
            start--;
        int whole = start > 0 || !cut;
        size_t printed = whole ? convert(text + start, end - start, NULL) : 0;
        if (!whole || printed > left) {
            *truncated = 1;
            if (count > 0)
                return 0;
            /* Every byte is printed as 6 at most. */
            size_t most = SERVICE_LOG_TEXT_MAX / 6 - 1;
            if (end - start > most)
                start = end - most;
            for (int skipped = 0; skipped < 3 && start < end &&
                 ((unsigned char)text[start] & 0xc0) == 0x80; skipped++)
                start++;
            return add_line(lines, text + start, end - start);
        }
        if (add_line(lines, text + start, end - start) != 0)
            return -1;
        left -= printed;
        if (start == 0)
            return 0;
        end = start - 1;
    }
    return 0;
}

/* text[0..*length] with SERVICE_REDACTED for each run of bytes of secrets, and
 * every other byte as it is: owned, with its length in *length, or NULL. cut:
 * the text begins in the middle of a longer one. What is left there of a value
 * cannot be told from other text, so as many bytes as that can have are left
 * out. */
static char *without_secrets(const char *text, size_t *length, int cut,
                             const struct service_map *secrets)
{
    char *marks = calloc(1, *length + 1);
    char *shown = malloc(*length * strlen(SERVICE_REDACTED) + 1), *out = shown;
    if (!marks || !shown) {
        free(marks);
        free(shown);
        return NULL;
    }
    size_t longest = service_redact_mark(text, *length, &secrets, 1, marks);
    size_t from = cut && longest > 1 ? longest - 1 : 0;
    for (size_t i = from; i < *length; i++) {
        if (!marks[i])
            *out++ = text[i];
        else if (i == from || !marks[i - 1])
            out = stpcpy(out, SERVICE_REDACTED);
    }
    free(marks);
    *length = (size_t)(out - shown);
    return shown;
}

cJSON *service_log_tail(const char *dir, unsigned lines,
                        const struct service_map *secrets)
{
    if (lines < 1 || lines > SERVICE_LOG_LINES_MAX) {
        errno = EINVAL;
        return NULL;
    }
    struct log_file current = { .fd = -1 }, previous = { .fd = -1 };
    int profile = open(dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    if (profile < 0)
        return NULL;
    int directory = openat(profile, SERVICE_LOG_DIRECTORY,
                           O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    int error = errno;
    close(profile);
    int rc = 0;
    if (directory < 0) {
        errno = error;
        rc = error == ENOENT ? 0 : -1;
    } else {
        rc = open_both(directory, &current, &previous);
        error = errno;
        close(directory);
        errno = error;
    }
    cJSON *result = NULL, *array;
    char *shown = NULL;
    char *text = rc == 0 ? malloc(SERVICE_LOG_TEXT_MAX) : NULL;
    if (!text)
        goto out;
    /* The newer file ends the text, and the older one takes what is left. */
    ssize_t newer = read_end(&current, text, SERVICE_LOG_TEXT_MAX);
    size_t room = newer < 0 ? 0 : SERVICE_LOG_TEXT_MAX - (size_t)newer;
    ssize_t older = newer < 0 ? -1 : read_end(&previous, text, room);
    if (older < 0)
        goto out;
    size_t begin = room - (size_t)older;
    int cut = (current.fd >= 0 && current.status.st_size > newer) ||
              (previous.fd >= 0 && previous.status.st_size > older);
    int truncated = 0;
    size_t length = SERVICE_LOG_TEXT_MAX - begin;
    shown = without_secrets(text + begin, &length, cut, secrets);
    result = shown ? cJSON_CreateObject() : NULL;
    array = result ? cJSON_AddArrayToObject(result, "lines") : NULL;
    if (!array ||
        add_lines(array, shown, length, cut, lines, &truncated) != 0 ||
        !cJSON_AddBoolToObject(result, "truncated", truncated)) {
        cJSON_Delete(result);
        result = NULL;
        errno = ENOMEM;
    }
out:
    error = errno;
    free(shown);
    free(text);
    close_file(&current);
    close_file(&previous);
    errno = error;
    return result;
}
