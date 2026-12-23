#ifndef HAMN_SERVICE_DEFINITION_INTERNAL_H
#define HAMN_SERVICE_DEFINITION_INTERNAL_H

#include <stddef.h>

/* For service/policy.c and the tests of the definition: what
 * service/definition.h does not offer to the rest of Hamn. */

/* Whether text matches the pattern of service_fields[field]: 1 or 0, and 1 for
 * a field without one. The lengths of the field are not looked at. -1 without
 * memory. */
int service_field_matches(size_t field, const char *text);

#endif
