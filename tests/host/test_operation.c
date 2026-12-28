#include "core/operation.h"
#include <assert.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <poll.h>
#include <signal.h>
#include <sys/wait.h>
static int alive = 1, cancelled;
int proc_cancelled(void) { return cancelled; }
int proc_start_identity(pid_t pid, uint64_t *sec, uint64_t *usec)
{ (void)pid; *sec = 123; *usec = 456; return alive ? 0 : -1; }
int proc_executable_identity(pid_t pid, unsigned char uuid[16])
{ (void)pid; memset(uuid, 0, 16); return 0; }
void proc_executable_uuid_format(const unsigned char uuid[16], char hex[33])
{ (void)uuid; memset(hex, '0', 32); hex[32] = 0; }
const char *profile_path(const struct profile *p, const char *file, char *out, size_t cap)
{ return snprintf(out, cap, "%s/%s", p->dir, file) < (int)cap ? out : NULL; }
static int has_status(const struct profile *p, const char *status)
{
    cJSON *value = operation_snapshot(p);
    const char *found = cJSON_GetStringValue(cJSON_GetObjectItem(value, "status"));
    int same = found && !strcmp(found, status);
    cJSON_Delete(value);
    return same;
}
/* Whatever write of a record fails, the process can begin the next operation. */
static void failed_writes(const struct profile *p)
{
    struct profile other = *p;
    /* The first one: there is no operation then. */
    assert(chmod(p->dir, 0500) == 0);
    assert(operation_begin(p, "vm start") == -1 && errno == EACCES);
    assert(operation_finish(0, 1) == 0 && operation_phase("launching") == 0);
    assert(chmod(p->dir, 0700) == 0);
    assert(operation_begin(&other, "vm start") == 0);
    /* One in between: the operation stays, and its end is written. */
    assert(chmod(p->dir, 0500) == 0);
    assert(operation_phase("launching") == -1);
    assert(chmod(p->dir, 0700) == 0);
    assert(operation_begin(p, "vm stop") == -1 && errno == EBUSY);
    assert(operation_finish(1, 1) == -1 && has_status(p, "failed"));
    /* The last one: the file still says "running" with this process. */
    assert(operation_begin(p, "vm start") == 0);
    assert(chmod(p->dir, 0500) == 0);
    assert(operation_finish(0, 1) == -1);
    assert(chmod(p->dir, 0700) == 0);
    assert(has_status(p, "running"));
    assert(operation_begin(p, "vm apply") == 0);
    /* Nothing tells how that one ended. */
    assert(operation_finish_unchanged(1) == 1 && has_status(p, "outcomeUnknown"));
    /* An operation of another process is not taken over. */
    pid_t child = fork(); assert(child >= 0);
    if (child == 0) _exit(operation_begin(p, "vm start") != 0);
    int status; assert(waitpid(child, &status, 0) == child && status == 0);
    assert(has_status(p, "running"));
    assert(operation_begin(p, "vm stop") == -1 && errno == EBUSY);
    assert(operation_finish(0, 1) == 0 && has_status(p, "running"));
}
int main(void)
{
    char directory[] = "/tmp/hamn-operation-XXXXXX", path[1024];
    assert(mkdtemp(directory)); struct profile p = {0}; strcpy(p.dir, directory);
    cJSON *value = operation_snapshot(&p); assert(cJSON_IsNull(value)); cJSON_Delete(value);
    failed_writes(&p);
    profile_path(&p, "operation.json", path, sizeof(path)); assert(unlink(path) == 0);
    assert(operation_begin(&p, "vm start") == 0);
    assert(operation_phase("forwarding") == 0); operation_started_vm();
    alive = 0; value = operation_snapshot(&p);
    assert(!strcmp(cJSON_GetObjectItem(value, "status")->valuestring, "outcomeUnknown"));
    assert(cJSON_IsTrue(cJSON_GetObjectItem(value, "startedVm"))); cJSON_Delete(value);
    assert(operation_finish(0, 1) == 0);
    value = operation_snapshot(&p);
    assert(!strcmp(cJSON_GetObjectItem(value, "status")->valuestring, "completed")); cJSON_Delete(value);
    alive = 1;
    assert(operation_begin(&p, "vm stop") == 0);
    cancelled = 1;
    assert(operation_finish(1, 1) == 130);
    value = operation_snapshot(&p);
    assert(!strcmp(cJSON_GetObjectItem(value, "status")->valuestring, "cancelled")); cJSON_Delete(value);
    assert(operation_begin(&p, "vm start") == 0);
    assert(operation_finish(1, 0) == 1);
    value = operation_snapshot(&p);
    assert(!strcmp(cJSON_GetObjectItem(value, "status")->valuestring, "outcomeUnknown")); cJSON_Delete(value);
    profile_path(&p, "operation.json", path, sizeof(path)); assert(chmod(path, 0644) == 0);
    assert(!operation_snapshot(&p)); assert(unlink(path) == 0);
    assert(mkfifo(path, 0600) == 0);
    int gate[2]; assert(pipe(gate) == 0);
    pid_t child = fork(); assert(child >= 0);
    if (child == 0) {
        close(gate[0]);
        assert(!operation_snapshot(&p));
        assert(operation_begin(&p, "vm start") == -1);
        _exit(0);
    }
    close(gate[1]);
    struct pollfd ready = { .fd = gate[0], .events = POLLIN };
    int completed = poll(&ready, 1, 5000);
    if (completed <= 0) kill(child, SIGKILL);
    int status; assert(waitpid(child, &status, 0) == child);
    close(gate[0]);
    assert(unlink(path) == 0); assert(rmdir(directory) == 0);
    assert(completed > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 0);
    puts("PASS: operation ownership, completion and unsafe record handling");
}
