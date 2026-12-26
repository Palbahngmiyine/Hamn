#include "vmrun/capped_log.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "core/log.h"
#include "util/fs.h"

struct capped_log {
    const char *path;
    const char *previous;
    const char *log_name;
    uint64_t cap;
    uint64_t size; /* of the open file */
    int fd;        /* -1 after a failure to begin a new file */
    int failing;   /* the last write lost bytes, and that was logged */
};

static int open_file(struct capped_log *log)
{
    int fd = open(log->path,
                  O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC | O_NOFOLLOW |
                      O_NONBLOCK,
                  0600);
    if (fd < 0)
        return -1;
    struct stat sb;
    if (fstat(fd, &sb) != 0 || !S_ISREG(sb.st_mode) ||
        sb.st_uid != geteuid() || sb.st_nlink != 1) {
        close(fd);
        errno = EINVAL;
        return -1;
    }
    log->fd = fd;
    log->size = (uint64_t)sb.st_size;
    return 0;
}

/* Makes room for at least one byte. */
static int make_room(struct capped_log *log)
{
    if (log->fd < 0 && open_file(log) != 0)
        return -1;
    if (log->size < log->cap)
        return 0;
    if (fs_keep_previous(log->path, log->previous) != 0)
        return -1;
    close(log->fd);
    log->fd = -1;
    return open_file(log);
}

struct capped_log *capped_log_open(const char *path, const char *previous,
                                   uint64_t cap, const char *log_name)
{
    assert(cap >= 1);
    struct capped_log *log = calloc(1, sizeof(*log));
    if (!log)
        return NULL;
    log->path = path;
    log->previous = previous;
    log->log_name = log_name;
    log->cap = cap;
    if (open_file(log) != 0) {
        int saved = errno;
        free(log);
        errno = saved;
        return NULL;
    }
    return log;
}

void capped_log_write(struct capped_log *log, const void *bytes, size_t length)
{
    const char *next = bytes;
    while (length > 0) {
        ssize_t written = -1;
        if (make_room(log) == 0) {
            uint64_t room = log->cap - log->size;
            written = write(log->fd, next, length < room ? length
                                                         : (size_t)room);
        }
        if (written < 0 && errno == EINTR)
            continue;
        if (written <= 0) {
            if (!log->failing)
                logerr("%s: cannot write %s: %s; output is lost until it can "
                       "be written again", log->log_name, log->path,
                       written < 0 ? strerror(errno) : "no progress");
            log->failing = 1;
            return;
        }
        log->size += (uint64_t)written;
        next += written;
        length -= (size_t)written;
    }
    log->failing = 0;
}

void capped_log_close(struct capped_log *log)
{
    if (log->fd >= 0)
        close(log->fd);
    free(log);
}
