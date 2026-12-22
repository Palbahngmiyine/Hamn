/* A service's log and the one before it (vmrun/capped_log.h): together they
 * hold the last bytes printed over many processes, neither exceeds the cap,
 * and what cannot be stored is dropped without ending the log. A failing disk
 * is a file size limit of this process, and a failing rename a directory in
 * the previous log's place. */
#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "vmrun/capped_log.h"

static char path[PATH_MAX], previous[PATH_MAX];

static struct capped_log *open_log(uint64_t cap)
{
    struct capped_log *log = capped_log_open(path, previous, cap, "test");
    assert(log);
    return log;
}

/* The size, or -1 when nothing is there; text gets at most cap bytes. */
static long contents(const char *file, char *text, size_t cap)
{
    int fd = open(file, O_RDONLY);
    if (fd < 0) {
        assert(errno == ENOENT);
        return -1;
    }
    ssize_t length = read(fd, text, cap);
    char more;
    assert(length >= 0 && read(fd, &more, 1) == 0 && close(fd) == 0);
    return length;
}

static void expect(const char *file, const char *text)
{
    char got[256];
    long length = contents(file, got, sizeof(got));
    if (!text) {
        assert(length == -1);
        return;
    }
    assert(length == (long)strlen(text) &&
           memcmp(got, text, (size_t)length) == 0);
}

static void remove_logs(void)
{
    assert(unlink(path) == 0 || errno == ENOENT);
    assert(unlink(previous) == 0 || errno == ENOENT);
}

static void a_write_is_cut_at_the_cap(void)
{
    struct capped_log *log = open_log(4);
    struct stat sb;
    assert(stat(path, &sb) == 0 && sb.st_size == 0 &&
           (sb.st_mode & 0777) == 0600);
    capped_log_write(log, "", 0);
    capped_log_write(log, "abcd", 4);
    expect(path, "abcd");
    expect(previous, NULL);
    capped_log_write(log, "e", 1);
    expect(previous, "abcd");
    expect(path, "e");
    capped_log_write(log, "fghijklmno", 10);
    expect(previous, "ijkl");
    expect(path, "mno");
    capped_log_close(log);
    remove_logs();
}

static void a_later_process_goes_on_at_the_end(void)
{
    struct capped_log *log = open_log(4);
    capped_log_write(log, "ab", 2);
    capped_log_close(log);
    log = open_log(4);
    capped_log_write(log, "cd", 2);
    capped_log_close(log);
    expect(path, "abcd");
    log = open_log(4);
    expect(path, "abcd");
    capped_log_write(log, "e", 1);
    capped_log_close(log);
    expect(previous, "abcd");
    expect(path, "e");
    /* A file that is longer than the cap already does not grow. */
    log = open_log(1);
    capped_log_write(log, "f", 1);
    capped_log_close(log);
    expect(previous, "e");
    expect(path, "f");
    remove_logs();
}

static void a_full_disk_costs_only_the_bytes_of_that_time(void)
{
    struct rlimit limit, tight;
    assert(signal(SIGXFSZ, SIG_IGN) != SIG_ERR &&
           getrlimit(RLIMIT_FSIZE, &limit) == 0);
    struct capped_log *log = open_log(8);
    tight = limit;
    tight.rlim_cur = 3;
    assert(setrlimit(RLIMIT_FSIZE, &tight) == 0);
    capped_log_write(log, "abcde", 5);
    capped_log_write(log, "fg", 2);
    assert(setrlimit(RLIMIT_FSIZE, &limit) == 0);
    expect(path, "abc");
    capped_log_write(log, "hijklm", 6);
    capped_log_close(log);
    expect(previous, "abchijkl");
    expect(path, "m");
    remove_logs();
}

static void a_failing_rename_never_lets_the_log_grow(void)
{
    char inside[PATH_MAX + 2];
    snprintf(inside, sizeof(inside), "%s/x", previous);
    assert(mkdir(previous, 0700) == 0 && mkdir(inside, 0700) == 0);
    struct capped_log *log = open_log(4);
    capped_log_write(log, "abcdef", 6);
    capped_log_write(log, "gh", 2);
    expect(path, "abcd");
    assert(rmdir(inside) == 0 && rmdir(previous) == 0);
    capped_log_write(log, "ij", 2);
    capped_log_close(log);
    expect(previous, "abcd");
    expect(path, "ij");
    remove_logs();
}

static void a_removed_log_is_begun_again_at_the_next_turn(void)
{
    struct capped_log *log = open_log(4);
    capped_log_write(log, "abcd", 4);
    assert(unlink(path) == 0);
    capped_log_write(log, "ef", 2);
    capped_log_close(log);
    expect(previous, NULL);
    expect(path, "ef");
    remove_logs();
}

static void only_an_own_regular_file_is_opened(void)
{
    assert(mkdir(path, 0700) == 0);
    assert(!capped_log_open(path, previous, 4, "test"));
    assert(rmdir(path) == 0 && symlink("elsewhere", path) == 0);
    assert(!capped_log_open(path, previous, 4, "test") && errno == ELOOP);
    assert(unlink(path) == 0 && mkfifo(path, 0600) == 0);
    /* Without a reader, and without waiting for one. */
    assert(!capped_log_open(path, previous, 4, "test"));
    remove_logs();
}

/* Any bytes in any pieces, by one process after another: the two files hold
 * the last bytes of all, and the older one is full. */
static void the_last_bytes_are_kept(unsigned seed)
{
    enum { TOTAL = 20000, CAP = 97 };
    static char printed[TOTAL];
    char got[2 * CAP];
    size_t length = 0;
    srandom(seed);
    struct capped_log *log = open_log(CAP);
    while (length < TOTAL) {
        size_t n = (size_t)random() % (random() % 4 ? 12 : 3 * CAP);
        if (n > TOTAL - length)
            n = TOTAL - length;
        for (size_t i = 0; i < n; i++)
            printed[length + i] = (char)random();
        capped_log_write(log, printed + length, n);
        length += n;
        if (random() % 8 == 0) {
            capped_log_close(log);
            log = open_log(CAP);
        }
        long old = contents(previous, got, CAP);
        assert(old == (length > CAP ? CAP : -1));
        size_t held = old < 0 ? 0 : CAP;
        long now = contents(path, got + held, CAP);
        assert(now >= 0 && (now > 0 || length == 0));
        held += (size_t)now;
        assert(length > CAP || held == length);
        assert(memcmp(got, printed + length - held, held) == 0);
    }
    capped_log_close(log);
    remove_logs();
}

int main(void)
{
    char root[] = "/tmp/hamn-capped-log-XXXXXX";
    assert(mkdtemp(root));
    snprintf(path, sizeof(path), "%s/service.log", root);
    snprintf(previous, sizeof(previous), "%s/service.log.1", root);
    unsigned seed = arc4random();
    /* The cases run in a child, so that a failed one leaves no files. */
    pid_t pid = fork();
    assert(pid >= 0);
    if (pid == 0) {
        a_write_is_cut_at_the_cap();
        a_later_process_goes_on_at_the_end();
        a_full_disk_costs_only_the_bytes_of_that_time();
        a_failing_rename_never_lets_the_log_grow();
        a_removed_log_is_begun_again_at_the_next_turn();
        only_an_own_regular_file_is_opened();
        the_last_bytes_are_kept(seed);
        exit(rmdir(root) == 0 ? 0 : 1);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0)
        assert(errno == EINTR);
    if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
        printf("capped log: all cases passed (seed %u)\n", seed);
        return 0;
    }
    fprintf(stderr, "FAIL: capped log, seed %u, status %d\n", seed, status);
    char command[sizeof(root) + 32];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", root);
    (void)system(command);
    return 1;
}
