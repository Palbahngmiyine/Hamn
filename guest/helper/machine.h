#ifndef HAMN_HELPER_MACHINE_H
#define HAMN_HELPER_MACHINE_H

/*
 * What the host asks about the Linux kernel that its containers run on (design
 * 17.7), as text of two lines:
 *
 *   boot_id 01234567-89ab-cdef-0123-456789abcdef
 *   mem_available_kib 7654321
 *
 * Neither file belongs to a namespace: a container reads the machine's values,
 * whatever its own memory limit is.
 */

#include <stdio.h>

#define MACHINE_TEXT_CAP 128

/*
 * Writes the text for the contents of /proc/sys/kernel/random/boot_id and
 * /proc/meminfo, NUL-terminated. Returns its length, or -1 when either has not
 * the form the kernel gives it: both values or none.
 */
int machine_text(char out[MACHINE_TEXT_CAP], FILE *boot_id, FILE *meminfo);

/* The role `machine`: writes the text to standard output and ends. */
_Noreturn void machine_run(void);

#endif
