#ifndef HAMN_YAML_SCAN_H
#define HAMN_YAML_SCAN_H

/* The checks that every YAML text of Hamn goes through first, and the rules of
 * names and paths that need no file system. yaml_scan.c defines
 * profile_name_valid, profile_parse_positive, profile_path_within,
 * profile_path_normalized, profile_yaml_scan and profile_setting_key, whose
 * contracts are in core/profile.h; it is compiled on every system. What is
 * declared here is only for the parser of a Docker profile in profile.c. */

#include <yaml.h>

#include "core/profile.h"
#include "util/printf_format.h"

struct yaml_parse {
    yaml_parser_t parser;
    char error[PROFILE_REASON_CAP]; /* the first one, printable; "": none */
};

/* Sets parse->error unless there is one. */
HAMN_PRINTF(2, 3)
void yaml_fail(struct yaml_parse *parse, const char *format, ...);
/* Copies text to reason, of PROFILE_REASON_CAP bytes, unless that is NULL. */
void reason_set(char *reason, const char *text);
/* The next event, which the caller deletes. -1 with an error, and nothing to
 * delete, for broken YAML, an alias, an anchor or a tag. */
int yaml_next(struct yaml_parse *parse, yaml_event_t *event);

#endif
