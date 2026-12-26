#include "init/policy.h"

/* Numbers from linux/capability.h, which macOS does not have. */
enum {
    CAPABILITY_CHOWN = 0,
    CAPABILITY_DAC_OVERRIDE = 1,
    CAPABILITY_FOWNER = 3,
    CAPABILITY_FSETID = 4,
    CAPABILITY_KILL = 5,
    CAPABILITY_SETGID = 6,
    CAPABILITY_SETUID = 7,
    CAPABILITY_SETPCAP = 8,
    CAPABILITY_NET_BIND_SERVICE = 10,
    CAPABILITY_SYS_CHROOT = 18,
    CAPABILITY_MKNOD = 27,
    CAPABILITY_AUDIT_WRITE = 29,
    CAPABILITY_SETFCAP = 31,
};

uint64_t policy_capabilities(void)
{
    static const unsigned char kept[] = {
        CAPABILITY_CHOWN,      CAPABILITY_DAC_OVERRIDE,
        CAPABILITY_FOWNER,     CAPABILITY_FSETID,
        CAPABILITY_KILL,       CAPABILITY_SETGID,
        CAPABILITY_SETUID,     CAPABILITY_SETPCAP,
        CAPABILITY_NET_BIND_SERVICE, CAPABILITY_SYS_CHROOT,
        CAPABILITY_MKNOD,      CAPABILITY_AUDIT_WRITE,
        CAPABILITY_SETFCAP,
    };
    uint64_t mask = 0;
    for (unsigned i = 0; i < sizeof(kept); i++)
        mask |= UINT64_C(1) << kept[i];
    return mask;
}

const char *const policy_masked_paths[] = {
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/sys/devices/virtual/powercap",
    "/sys/firmware",
    0,
};

const char *const policy_read_only_paths[] = {
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
    0,
};

const char *const policy_devices[] = {
    "full", "null", "random", "tty", "urandom", "zero", 0,
};
