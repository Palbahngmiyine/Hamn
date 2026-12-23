#ifndef HAMN_SERVICE_DEFINITION_INTERNAL_H
#define HAMN_SERVICE_DEFINITION_INTERNAL_H

#include <stddef.h>
#include <stdint.h>

#include "util/printf_format.h"

/* For the files that make up service/definition.h, for service/policy.c and
 * for the tests: what that header does not offer to the rest of Hamn. */

/* Writes a reason of up to SERVICE_REASON_CAP bytes, in which every byte that
 * is not printable ASCII becomes '?', and sets errno to error. Returns -1. */
HAMN_PRINTF(3, 4)
int service_fail(char *reason, int error, const char *format, ...);
/* The same for ENOMEM, with the text of the C library. */
int service_no_memory(char *reason);

/* Whether text matches the pattern of service_fields[field]; true for a field
 * without one. The lengths of the field are not looked at. */
int service_field_matches(size_t field, const char *text);

/* The parts of a listen address, as service_address_parse gives them, without
 * the numbers of a socket header. -1 for text of another form. */
int service_address_split(const char *text, char host[16], uint16_t *port,
                          int *is_ipv6);

#endif
