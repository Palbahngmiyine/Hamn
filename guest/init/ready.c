#include "init/ready.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <stddef.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

static int bpf(int command, union bpf_attr *attributes)
{
    return (int)syscall(SYS_bpf, command, attributes, sizeof(*attributes));
}

static uint64_t address_of(const void *pointer)
{
    return (uint64_t)(uintptr_t)pointer;
}

static int create_ring(size_t page)
{
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.map_type = BPF_MAP_TYPE_RINGBUF;
    a.max_entries = (uint32_t)page;
    return bpf(BPF_MAP_CREATE, &a);
}

#define LOAD_CONTEXT(register, field)                                        \
    { .code = BPF_LDX | BPF_MEM | BPF_W, .dst_reg = (register),              \
      .src_reg = BPF_REG_1, .off = offsetof(struct bpf_sock_ops, field) }
#define SET(register, value)                                                 \
    { .code = BPF_ALU64 | BPF_MOV | BPF_K, .dst_reg = (register), .imm = (value) }
#define SKIP_UNLESS(register, value, count)                                  \
    { .code = BPF_JMP | BPF_JNE | BPF_K, .dst_reg = (register),              \
      .off = (count), .imm = (value) }

/* if (op == LISTEN && local_port == PORT) ringbuf_output(ring, 0, 8, WAKE) */
static int load_program(int ring, uint16_t port)
{
    const struct bpf_insn program[] = {
        LOAD_CONTEXT(BPF_REG_2, op),
        SKIP_UNLESS(BPF_REG_2, BPF_SOCK_OPS_TCP_LISTEN_CB, 10),
        LOAD_CONTEXT(BPF_REG_2, local_port),
        SKIP_UNLESS(BPF_REG_2, port, 8),
        { .code = BPF_ST | BPF_MEM | BPF_DW, .dst_reg = BPF_REG_10, .off = -8 },
        { .code = BPF_LD | BPF_DW | BPF_IMM, .dst_reg = BPF_REG_1,
          .src_reg = BPF_PSEUDO_MAP_FD, .imm = ring },
        { .code = 0 }, /* second half of the 64-bit load */
        { .code = BPF_ALU64 | BPF_MOV | BPF_X, .dst_reg = BPF_REG_2,
          .src_reg = BPF_REG_10 },
        { .code = BPF_ALU64 | BPF_ADD | BPF_K, .dst_reg = BPF_REG_2,
          .imm = -8 },
        SET(BPF_REG_3, 8),
        SET(BPF_REG_4, BPF_RB_FORCE_WAKEUP),
        { .code = BPF_JMP | BPF_CALL, .imm = BPF_FUNC_ringbuf_output },
        SET(BPF_REG_0, 1),
        { .code = BPF_JMP | BPF_EXIT },
    };
    static const char license[] = "";
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.prog_type = BPF_PROG_TYPE_SOCK_OPS;
    a.expected_attach_type = BPF_CGROUP_SOCK_OPS;
    a.insns = address_of(program);
    a.insn_cnt = sizeof(program) / sizeof(program[0]);
    a.license = address_of(license);
    return bpf(BPF_PROG_LOAD, &a);
}

static int attach(int program, const char *cgroup)
{
    int directory = open(cgroup, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (directory < 0)
        return -1;
    union bpf_attr a;
    memset(&a, 0, sizeof(a));
    a.link_create.prog_fd = (uint32_t)program;
    a.link_create.target_fd = (uint32_t)directory;
    a.link_create.attach_type = BPF_CGROUP_SOCK_OPS;
    int link = bpf(BPF_LINK_CREATE, &a);
    int error = errno;
    close(directory);
    errno = error;
    return link;
}

int ready_watch_open(struct ready_watch *watch, const char *cgroup,
                     uint16_t port)
{
    size_t page = (size_t)sysconf(_SC_PAGESIZE);
    *watch = (struct ready_watch){ .fd = -1, .program = -1, .link = -1 };
    /* BPF descriptors are close-on-exec by themselves. */
    if ((watch->fd = create_ring(page)) < 0)
        goto fail;
    void *consumed = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED,
                          watch->fd, 0);
    if (consumed == MAP_FAILED)
        goto fail;
    watch->consumed = consumed;
    void *produced = mmap(NULL, page, PROT_READ, MAP_SHARED, watch->fd,
                          (off_t)page);
    if (produced == MAP_FAILED)
        goto fail;
    watch->produced = produced;
    if ((watch->program = load_program(watch->fd, port)) < 0 ||
        (watch->link = attach(watch->program, cgroup)) < 0)
        goto fail;
    return 0;
fail:;
    int error = errno;
    ready_watch_close(watch);
    errno = error;
    return -1;
}

void ready_watch_drain(struct ready_watch *watch)
{
    __atomic_store_n(watch->consumed,
                     __atomic_load_n(watch->produced, __ATOMIC_ACQUIRE),
                     __ATOMIC_RELEASE);
}

void ready_watch_close(struct ready_watch *watch)
{
    size_t page = (size_t)sysconf(_SC_PAGESIZE);
    int descriptors[] = { watch->link, watch->program, watch->fd };
    if (watch->consumed)
        munmap(watch->consumed, page);
    if (watch->produced)
        munmap((void *)(uintptr_t)watch->produced, page);
    for (size_t i = 0; i < sizeof(descriptors) / sizeof(descriptors[0]); i++)
        if (descriptors[i] >= 0)
            close(descriptors[i]);
    *watch = (struct ready_watch){ .fd = -1, .program = -1, .link = -1 };
}
