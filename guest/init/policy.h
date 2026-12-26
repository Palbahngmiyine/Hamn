#ifndef HAMN_INIT_POLICY_H
#define HAMN_INIT_POLICY_H

/*
 * What the service may do, as data. The baseline is what Docker gives a
 * container by default, without CAP_NET_RAW (design 5.6). Portable, so the
 * tables are checked on every development machine.
 */

#include <stdint.h>

/* One bit per Linux capability number. */
uint64_t policy_capabilities(void);

/* NULL-terminated paths inside the service's root. */
extern const char *const policy_masked_paths[];    /* unreadable */
extern const char *const policy_read_only_paths[]; /* mounted read-only */
/* NULL-terminated names of the device nodes the service gets in /dev. */
extern const char *const policy_devices[];

/* PATH when the image sets none; the same value as Docker's. */
#define POLICY_DEFAULT_PATH                                                  \
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"

#endif
