#ifndef HAMN_SERVICE_FAILURE_H
#define HAMN_SERVICE_FAILURE_H

#include <stddef.h>
#include <sys/types.h>

#include "cjson/cJSON.h"
#include "service/definition.h"
#include "service/record.h"

/*
 * What a vm apply of a service that failed tells beside its sentence: the
 * details object that core/control.h describes at hamn_control_apply, and the
 * end of what the failed version printed.
 *
 * No global state; every function may run on any thread.
 */

/* Where it failed. "build" is the word of the Rust side, which builds. */
enum service_stage {
    SERVICE_STAGE_DEFINITION = 0,
    SERVICE_STAGE_CONVERT,
    SERVICE_STAGE_STOP,
    SERVICE_STAGE_START,
};

/* A truth value that is null in the JSON when it is not known or does not
 * apply. */
enum service_told { SERVICE_UNTOLD = 0, SERVICE_NO, SERVICE_YES };

/* Zero is a failure of which nothing but the stage is known. Everything is
 * borrowed. */
struct service_failure {
    enum service_stage stage;
    enum service_told rolled_back, previous_running;
    const cJSON *output;                   /* strings; NULL: none */
    unsigned port;                         /* that the version should open */
    const struct service_outcome *outcome; /* of its wake; NULL: none */
    int data_disk;                         /* dataDiskNotRolledBack */
    const cJSON *targets, *warnings;       /* arrays; NULL: left out */
    const char *refusal;                   /* admission_admit; NULL: none */
};

/* Of the JSON text, without the NUL. */
#define SERVICE_FAILURE_MAX (64 * 1024)

/* The object as text, to be released with cJSON_free; NULL without memory.
 * What does not fit is left out whole, the least useful first. */
char *service_failure_text(const struct service_failure *failure);

/* How far the logs of a service in dir have come (service/log_tail.h). Taken
 * while it does not run, it separates what the next run prints from what
 * earlier versions did. Files that are absent or cannot be read are none. */
struct service_log_mark {
    struct service_log_position {
        dev_t dev;
        ino_t ino; /* 0: no file */
        off_t size;
    } current, previous;
};
void service_log_mark(const char *dir, struct service_log_mark *mark);

#define SERVICE_OUTPUT_LINES 50
#define SERVICE_OUTPUT_BYTES (16 * 1024)

/* The last lines printed since mark, an array of strings that the caller
 * deletes, at most SERVICE_OUTPUT_LINES and SERVICE_OUTPUT_BYTES; NULL without
 * memory, and empty when the logs cannot be read. Every occurrence of a value
 * of the count maps in secrets has become "[redacted]", before anything was
 * cut; so has any run of overlapping ones. Looked for are the value, the value
 * without the blanks around it, and when it has several lines each line without
 * the blanks around it, since a program can put text of its own before every
 * line, or end them with CR LF. How short a line is does not matter; only one
 * of nothing but brackets and commas tells nothing, and is in most output. A
 * value that the service printed in another form, or in smaller pieces, is not
 * found. Control characters and bytes that are not UTF-8 are "?". Reads at most
 * 128 KiB, and assumes that the run has ended: a line printed meanwhile can be
 * missing. */
cJSON *service_output_since(const char *dir, const struct service_log_mark *mark,
                            const struct service_map *const secrets[],
                            size_t count);

#endif
