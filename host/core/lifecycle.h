#ifndef HAMN_LIFECYCLE_H
#define HAMN_LIFECYCLE_H

#include <stdint.h>

#include "core/profile.h"

#define VM_SPAWN_TOKEN_HEX_SIZE 33

enum vm_process_state {
    VM_PROCESS_STALE = 0,
    VM_PROCESS_VERIFIED,
    VM_PROCESS_UNVERIFIED,
};

enum vm_stop_result {
    VM_STOP_OK = 0,
    VM_STOP_FAILED = -1,
    VM_STOP_FORWARD_UNSAFE = -2,
};

struct vm_lifecycle_lock {
    int fd;
};

/* How long a function that waits for another process may take, in time that
 * the Mac is awake (CLOCK_UPTIME_RAW). It looks once at least, also with 0. */
struct vm_wait {
    int timeout_ms; /* at least 0 */
    /* Asked before each further look, about every 50 ms, on the waiting
     * thread: non-zero ends the wait. NULL: proc_cancelled(). */
    int (*cancelled)(void *context);
    void *context;
};

struct vm_spawned_process {
    int pid;
    uint64_t start_sec;
    uint64_t start_usec;
    unsigned char executable_uuid[16];
    int captured;
    int reaped;
};

enum vm_spawn_process_result {
    VM_SPAWN_PROCESS_ERROR = -1,
    VM_SPAWN_PROCESS_READY = 0,
    VM_SPAWN_PROCESS_EXITED = 1,
};

/* Opens ~/.hamn/.locks/<file>, creating that directory (0700) and the file
 * (0600) when missing. The directory must be this user's and writable by no
 * one else, and the file a regular file of this user with one link that no
 * one else can write; a symbolic link is refused. Returns a close-on-exec
 * descriptor that holds no lock yet, or -1 with errno (EPERM for the
 * directory, EINVAL for the file). */
int vm_lock_file_open(const char *file);

/* start/stop/delete와 fork된 supervisor 수명을 직렬화하는 inherited lock. */
int vm_lifecycle_lock_acquire(const char *profile_name,
                              struct vm_lifecycle_lock *lock);
void vm_lifecycle_lock_release(struct vm_lifecycle_lock *lock);
/* As vm_lifecycle_lock_acquire without waiting: -1 with errno EWOULDBLOCK
 * when another process holds the lock. */
int vm_lifecycle_lock_try(const char *profile_name,
                          struct vm_lifecycle_lock *lock);

/* As vm_lifecycle_lock_acquire, giving up with errno ETIMEDOUT or ECANCELED.
 * It does not queue: a waiter that blocks can get the lock first. A lock that
 * was got counts, although the wait was cancelled at the same moment. */
int vm_lifecycle_lock_acquire_within(const char *profile_name,
                                     struct vm_lifecycle_lock *lock,
                                     const struct vm_wait *wait);

/*
 * spawn 전에 durable marker를 잠그고, vmrun이 identity를 기록할 때까지
 * inherited fd로 잠금을 넘긴다. 성공 handoff에서는 remove=0으로 parent
 * descriptor만 닫고, spawn 실패에서는 remove=1로 marker도 정리한다.
 */
int vm_spawn_guard_create(const struct profile *p, int *fd_out,
                          char token[VM_SPAWN_TOKEN_HEX_SIZE]);
int vm_spawn_guard_release(const struct profile *p, int fd, int remove);

/* 진행 중 spawn이 identity handoff를 끝내거나 사라질 때까지 bounded wait. */
int vm_process_wait_spawn_transition(const struct profile *p,
                                     int timeout_dsec);

/* ctl PID의 OS start token과 저장된 소유권을 확인해야 VERIFIED.
 * Identity files that are lost while a hamn process answers on the control
 * socket are written again. They stay only if it answers once more after that:
 * a process that released its VM meanwhile and lives on (vmrun/owner.h) is not
 * left with an identity, and this look at it says UNVERIFIED. */
enum vm_process_state vm_process_probe(const struct profile *p, int *pid);

/* Waits until vm_process_probe would say STALE: no process owns a VM of this
 * profile. 0, or -1 with errno ETIMEDOUT or ECANCELED, also while it cannot be
 * verified who does; nothing is removed, written or signalled either way. One
 * look at a process that does not answer takes up to 300 ms for each send and
 * receive, which can pass the timeout by that much. This is how a caller
 * learns that a service has ended its VM after a "stop" request: the process
 * itself may live on (vmrun/owner.h). */
int vm_process_wait_gone(const struct profile *p, const struct vm_wait *wait);

/* Return buf with the VM state (or "unknown" when unverified), truncated
 * to cap - 1 bytes and NUL-terminated. cap must be positive. Each control
 * socket send and receive waits up to 300 ms. vm_live_state can recover
 * missing identity files. The read-only query requires both records to
 * match before it reports the state from that same socket reply. */
const char *vm_live_state(const struct profile *p, char *buf, size_t cap);
const char *vm_live_state_readonly(const struct profile *p, char *buf, size_t cap);

/* direct child가 zombie인 동안 PID 재사용 전에 exact start/UUID를 캡처한다. */
enum vm_spawn_process_result vm_process_capture_spawned(
    int pid, struct vm_spawned_process *spawned);

/* vmrun 자식이 PID/start/executable identity를 durable하게 기록할 때까지 대기. */
enum vm_spawn_process_result vm_process_wait_spawned(
    const struct profile *p, struct vm_spawned_process *spawned,
    int timeout_dsec);

/* identity handshake 전 실패한 direct vmrun child만 exact UUID로 종료/reap. */
int vm_process_abort_spawned(struct vm_spawned_process *spawned,
                             int timeout_dsec);

/* 검증된 vmrun 프로세스이면 pid, 아니면 -1.
 * vm_process_probe()'s status query on the control socket waits 300 ms for
 * each send and each receive of each connection it opens; this one's ends
 * within budget_ms (at least 1) of the call, the checks before it included
 * (ctlsock_query_status_within()), so a caller can keep the check inside a
 * deadline of its own. */
int vm_running_pid(const struct profile *p, int budget_ms);

/* 살아 있는 hamn vmrun이 없을 때만 stale host artifacts를 정리한다. */
int vm_cleanup_stale(const struct profile *p);

/* The same for a profile that runs a service: removes what an owner of its VM
 * left behind (the identity files and vmrun.sock) and records "stopped" in
 * state.json. It starts no process and touches nothing else: mesh.sock is
 * launchd's and stays while the service is registered, and a service has no
 * SSH, Docker observer or port forwards to clean up. The caller holds the
 * lifecycle lock. 0, or -1 (logged) when a process owns the VM or may, with
 * nothing removed, or when a file could not be removed or written. */
int vm_cleanup_stale_service(const struct profile *p);

/*
 * graceful 정지 시퀀스:
 *   ssh poweroff → 25초 대기 → SIGTERM(vmrun이 requestStop→15초→강제)
 *   → 18초 대기 → SIGKILL.
 * 매 신호 전 ctl/PID/start token을 재검증하며, 불확실하면 상태를
 * 보존하고 실패한다. 종료 확인 후 ssh master 정리 + state.json 갱신.
 * was_running이 NULL이 아니면 실행 중이었는지 기록. VM_STOP_OK=성공.
 * VM_STOP_FORWARD_UNSAFE이면 추적 중인 host forward를 안전하게 정리하지
 * 못했으므로 profile의 ownership state를 삭제하면 안 된다.
 */
int vm_stop(const struct profile *p, int *was_running);

#endif
