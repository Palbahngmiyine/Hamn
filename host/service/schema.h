#ifndef HAMN_SERVICE_SCHEMA_H
#define HAMN_SERVICE_SCHEMA_H

#include "cjson/cJSON.h"
#include "service/definition.h"

/*
 * What a program needs to write the definition file of a service without
 * other help, for vm schema. Pure: reads and writes no file, needs no HOME
 * and no profile. Any thread.
 *
 * The caller deletes the result, NULL without memory:
 *   {"schema": a JSON Schema (draft 2020-12) of the file,
 *    "example": {"name": of the service, "definition": the text of a file
 *                that vm apply accepts as it is once the Docker VM that it
 *                names runs, "dockerfile": that of the file Dockerfile, which
 *                has to be in the same folder}}
 *
 * The schema is made from service_fields (service/definition.h), so a setting
 * or a limit cannot differ from what vm apply checks, and it says the rules
 * between settings as far as JSON Schema can. vm apply is a little stricter in
 * what the schema cannot say, and the descriptions say so: a text limit counts
 * bytes and not characters, connects ignores case, a variable is in env or in
 * secretEnv, and no text holds a NUL. It is more lenient in one thing: a number
 * or a boolean where a text belongs is taken as its text.
 */
cJSON *service_schema(void);
/* The same under rules; service_schema means SERVICE_RULES_POSIX. */
cJSON *service_schema_for(enum service_rules rules);

#endif
