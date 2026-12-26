#ifndef HAMN_VZ_SHIM_H
#define HAMN_VZ_SHIM_H

#include <stdint.h>

/*
 * Virtualization.framework에 대한 순수 C 경계.
 * 이 헤더 뒤의 구현(vz_shim.m, vz_config.m)만 Objective-C이며,
 * 나머지 호스트 코드는 전부 .c로 유지한다.
 */

#define VZ_MAX_SHARES 18

/* What a VM that boots its kernel directly is given. The panic watch
 * (vmrun/console.h) needs the console and oops=panic panic=0. */
#define VZ_KERNEL_COMMAND_LINE \
    "console=hvc0 quiet loglevel=4 oops=panic panic=0 rdinit=/init"

typedef struct vz_vm vz_vm;

typedef struct {
    unsigned cpus;
    uint64_t mem_bytes;
    const char *disk_img;        /* raw 디스크 (필수, rw) */
    const char *seed_iso;        /* cloud-init seed (선택, ro) */
    const char *efi_vars;        /* EFI variable store 경로 (kernel이 없으면 필수,
                                  * 파일이 없으면 생성) */
    const char *machine_id_file; /* VZGenericMachineIdentifier 영속 파일 (선택) */
    const char *mac_addr;        /* "52:54:00:xx:xx:xx" (선택, NULL=랜덤) */
    /* Write end for the guest's virtio console (hvc0) output; 0 or
     * negative = no console, so a zero-initialized spec has none (vmrun's
     * pipe descriptors are above 2). vz_vm_create duplicates it
     * (close-on-exec) for the VM, and the caller keeps and closes its own
     * descriptor. */
    int serial_fd;
    int nested_virtualization;   /* supported Apple Silicon hosts only */
    struct {
        const char *tag;         /* virtiofs 태그 */
        const char *host_path;   /* 공유할 호스트 디렉토리 */
        int read_only;
    } shares[VZ_MAX_SHARES];
    int nshares;

    /* A VM that runs a service boots this kernel without EFI, with
     * VZ_KERNEL_COMMAND_LINE, and also gets a vsock device. disk_img is its
     * /dev/vda. NULL: the disk's own boot loader, and none of the rest. */
    const char *kernel;
    const char *initrd;          /* required with kernel */
    const char *data_img;        /* /dev/vdb, rw, optional; with kernel only */
    /* Write end for the output of the guest's second console (hvc1), as
     * serial_fd, which it needs, since the first console is hvc0. With kernel
     * only. */
    int output_fd;
} vz_vm_spec;

enum vz_state {
    VZ_ST_STOPPED = 0,
    VZ_ST_RUNNING,
    VZ_ST_PAUSED,
    VZ_ST_ERROR,
    VZ_ST_STARTING,
    VZ_ST_STOPPING,
    VZ_ST_OTHER,
};

/* 상태 콜백은 VM 내부 직렬 큐에서 호출된다. It must not call vz_vm_state or
 * another function that waits for that queue. */
typedef void (*vz_state_cb)(void *ud, enum vz_state st);

/* 실패 시 NULL 반환, *err에 malloc된 메시지 (호출자가 free). cb may be NULL. */
vz_vm *vz_vm_create(const vz_vm_spec *spec, vz_state_cb cb, void *ud,
                    char **err);

/* 동기 시작: 부팅 시작 성공/실패가 결정될 때까지 블록. 0=성공. */
int vz_vm_start(vz_vm *vm, char **err);

/* 게스트에 graceful 종료 요청 (게스트 OS가 처리). 0=요청 성공. */
int vz_vm_request_stop(vz_vm *vm, char **err);

/* 강제 종료 (전원 차단에 해당). 동기. 0=성공. */
int vz_vm_force_stop(vz_vm *vm, char **err);

enum vz_state vz_vm_state(vz_vm *vm);

/*
 * ---- A VM of a process that goes on after it ----
 *
 * The functions below are called on the main queue and return without waiting
 * for the VM or the guest. All callbacks run on the main queue too, never
 * inside of the call that asked for them except where vz_vm_release says so.
 * So nothing here can wait for itself, and nothing happens after
 * vz_vm_release. An error is a message that is valid during the callback.
 */

struct vz_vm_events {
    /* The answer to vz_vm_start_async, once: error is NULL when the VM runs. */
    void (*started)(void *context, const char *error);
    /* No VM runs any more and none will: it did not start, the guest powered
     * off, the framework stopped it with an error, or it was forced off. Once
     * for each vz_vm_start_async, after started. error is NULL when the guest
     * or a force stop ended it. */
    void (*off)(void *context, const char *error);
    void *context;
};

/*
 * Starts vm, once, and not after a force stop. When the framework does not
 * answer within timeout_ms (time awake), started reports that; the VM may still
 * start later, so it is to be forced off, and off comes when that is known.
 */
void vz_vm_start_async(vz_vm *vm, int timeout_ms,
                       const struct vz_vm_events *events);

/*
 * Turns the VM off without the guest, also while it is still starting. done
 * comes once, with NULL as soon as the VM is off (at once when it is already or
 * was never started), and otherwise with an error after timeout_ms: then the
 * framework has not said that the VM is off. A guest whose vsock bytes nobody
 * reads can bring it to that. May be called again.
 */
void vz_vm_force_stop_async(vz_vm *vm, int timeout_ms,
                            void (*done)(void *context, const char *error),
                            void *context);

/* fd is a connected vsock stream socket, close-on-exec, that the callee owns;
 * the framework holds no other descriptor of it, so closing it is what the
 * guest sees. Read it to its end whatever happens: some KiB that lie unread
 * stop every connection of the VM. */
typedef void (*vz_connection_fn)(void *context, int fd);

/*
 * Hands each connection of the guest to port to incoming. Call it before the
 * VM starts, once for a port. With `once`, the framework refuses every
 * connection after the first; otherwise those that come while
 * VZ_WAITING_CONNECTIONS wait to be handed over, since a VM with some 250 open
 * connections dies. How many are open beyond that is the caller's to limit.
 * -1 when the VM has no vsock device.
 */
#define VZ_WAITING_CONNECTIONS 32
int vz_vm_listen(vz_vm *vm, uint32_t port, int once, vz_connection_fn incoming,
                 void *context);

/* Connects to a port on which the guest listens and calls connected once, with
 * -1 when the guest refuses, the VM is off or a descriptor cannot be made, and
 * at latest from within vz_vm_release. There is no other limit: a guest that is
 * stuck answers late or not at all, so a caller that gives up earlier still has
 * to close the descriptor that comes. */
void vz_vm_connect(vz_vm *vm, uint32_t port, vz_connection_fn connected,
                   void *context);

/*
 * Ends the use of vm, which is not valid afterwards, and frees it with the
 * descriptors and disk images it holds, soon after the return. For a VM that
 * is off or was never started; one that is still on is turned off by the
 * framework some time later, unseen. Connections already handed over are the
 * caller's and stay open. Of the callbacks still due, each vz_vm_connect gets
 * its -1 before the return, and no other one is called any more.
 */
void vz_vm_release(vz_vm *vm);

/* 메인 스레드를 dispatch 런루프로 넘긴다. 반환하지 않는다. */
void vz_runloop(void) __attribute__((noreturn));

#endif
