#ifndef HAMN_SERVICE_DEFINITION_INTERNAL_H
#define HAMN_SERVICE_DEFINITION_INTERNAL_H

#include <stddef.h>
#include <stdint.h>

#include "service/definition.h"
#include "util/printf_format.h"

/* For the files that make up service/definition.h, for service/policy.c and
 * for the tests: what that header does not offer to the rest of Hamn. */

/* On macOS a service is a VM of its own and its image comes from a Docker VM of
 * Hamn; elsewhere it is a container of the computer's Docker Engine. Texts for
 * users name what they have. */
#ifdef __APPLE__
#define SERVICE_WORDS(vm, container) vm
#else
#define SERVICE_WORDS(vm, container) container
#endif

/* Writes a reason of up to SERVICE_REASON_CAP bytes, in which every byte that
 * is not printable ASCII becomes '?', and sets errno to error. Returns -1. */
HAMN_PRINTF(3, 4)
int service_fail(char *reason, int error, const char *format, ...);
/* The same for ENOMEM, with the text of the C library. */
int service_no_memory(char *reason);

/* The pattern of service_fields[field] under rules; NULL: any. */
const char *service_field_pattern(enum service_rules rules, size_t field);
/* Whether text matches that pattern; true for a field without one. The lengths
 * of the field are not looked at. */
int service_field_matches(enum service_rules rules, size_t field,
                          const char *text);

/* service_definition_parse, _parse_stored and _text under rules. A name in
 * image.profile that the first one accepts is one for the other two under the
 * same rules. What _text writes, _parse_stored reads under the same rules. */
int service_definition_parse_for(enum service_rules rules, const char *text,
                                 size_t length,
                                 struct service_definition *definition,
                                 char reason[SERVICE_REASON_CAP]);
int service_definition_parse_stored_for(enum service_rules rules,
                                        const char *name, const char *text,
                                        size_t length,
                                        struct service_definition *definition,
                                        char reason[SERVICE_REASON_CAP]);
int service_definition_text_for(enum service_rules rules,
                                const struct service_definition *definition,
                                char **text, size_t *length,
                                char reason[SERVICE_REASON_CAP]);

/* The parts of a listen address, as service_address_parse gives them, without
 * the numbers of a socket header. -1 for text of another form. */
int service_address_split(const char *text, char host[16], uint16_t *port,
                          int *is_ipv6);

#endif
