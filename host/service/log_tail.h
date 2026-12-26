#ifndef HAMN_SERVICE_LOG_TAIL_H
#define HAMN_SERVICE_LOG_TAIL_H

#include "cjson/cJSON.h"
#include "service/definition.h"

/*
 * The end of what a service printed, for vm logs. service-run writes it with
 * vmrun/capped_log.h to the first of these files in the profile directory,
 * without the values of the secrets of that start; the second one is the older.
 */
#define SERVICE_LOG_FILE "service.log"
#define SERVICE_LOG_PREVIOUS_FILE "service.previous.log"
#define SERVICE_LOG_DIRECTORY "logs"

#define SERVICE_LOG_LINES_MAX 10000
/* The most that the lines of one answer take as JSON writes them, in bytes. */
#define SERVICE_LOG_TEXT_MAX (512u * 1024)

/*
 * {"lines": the last `lines` (1 to SERVICE_LOG_LINES_MAX) lines of both files
 * taken as one text, without their newlines, "truncated"}, which the caller
 * deletes, or NULL with errno. dir is the profile directory. An unfinished
 * last line counts as one. Without files there are no lines. truncated says
 * that asked lines were left out for SERVICE_LOG_TEXT_MAX; of a last line that
 * is larger by itself the end is kept. Reads at most that many bytes.
 *
 * What a service prints is untrusted: a NUL and each byte that is not part of
 * valid UTF-8 become U+FFFD. Other control characters stay, so whoever shows
 * a line on a terminal must remove them. The values of secrets are hidden
 * first, as service/redact.h says, since an earlier version of Hamn wrote them:
 * also one that is in both files or that was cut where the reading began. Other text that the service chose to print is
 * there.
 *
 * The files must be regular files of this user, reached without a symbolic
 * link below dir (EINVAL, ELOOP, ENOTDIR). Takes no lock and changes nothing;
 * a service may print meanwhile. EAGAIN when the files were replaced under
 * the reader each time it tried.
 */
cJSON *service_log_tail(const char *dir, unsigned lines,
                        const struct service_map *secrets);

#ifdef HAMN_TEST
/* Runs hook before the files are opened (stage 0), between the two (1). */
void service_log_tail_test_hook(void (*hook)(int stage));
#endif

#endif
