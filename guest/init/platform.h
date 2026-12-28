#ifndef HAMN_INIT_PLATFORM_H
#define HAMN_INIT_PLATFORM_H

/*
 * What hamn-init needs from the virtual machine itself: kernel modules, disks,
 * vsock, the clock, consoles and the power switch. vm.c implements it for the
 * real VM. The Linux tests link another implementation, so the whole of main.c
 * runs in namespaces without touching the test machine's clock, modules or
 * power.
 *
 * Fallible functions return 0 or a descriptor, or -1 with errno. Descriptors
 * are close-on-exec and nonblocking unless stated.
 */

#include <stddef.h>
#include <stdint.h>

/* Directories init owns; all exist after platform_prepare. */
struct platform_paths {
    const char *cgroup;   /* cgroup v2 root */
    const char *root;     /* where platform_mount_root mounts the image */
    const char *data;     /* where platform_mount_data mounts the data disk */
    const char *files;    /* writable, holds hosts, hostname, resolv.conf */
};
extern const struct platform_paths platform_paths;
/* The network device on the shared NAT. */
extern const char *const platform_network_device;

/* Mounts /proc, /dev and cgroup v2 and points stderr at the kernel console. */
int platform_prepare(void);

/* Kernel modules, by when they are needed. */
enum platform_modules {
    MODULES_HOST,      /* vsock and the random number device */
    MODULES_FILTER,    /* nf_tables with connection tracking */
    MODULES_CONNECTS,  /* virtual cable; only for a service with targets */
};
int platform_load_modules(enum platform_modules group);
/* Limits of the whole kernel, which the service cannot change; see vm.c. After
 * MODULES_FILTER. */
int platform_set_kernel_limits(void);

int platform_mount_root(void);
int platform_mount_data(void);
/* The service's console: blocking, never a controlling terminal, raw. */
int platform_open_output(void);

/* A stream to the host. The control connection waits for the host. */
int platform_connect_control(void);
/* Starts connecting; completion is reported by poll(2) as writable. */
int platform_connect_host(uint32_t port);
int platform_listen_service(void);
/* The next connection from the host; anyone else is refused with EACCES. */
int platform_accept_service(int listener);

int64_t platform_clock_ms(void);          /* wall clock */
int platform_set_clock_ms(int64_t now);

/* Forgets init's own files, which are no longer needed. */
void platform_remove_initial_files(void);

/*
 * Waits briefly until the host has the last message, makes both disks clean
 * and cuts the power. Never returns.
 */
void platform_power_off(int control) __attribute__((noreturn));

#endif
