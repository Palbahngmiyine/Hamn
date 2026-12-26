/*
 * What Hamn stores about a service beside its definition
 * (host/service/record.h).
 *
 *   test_service_record [SEED]    every case; SEED (decimal) repeats the
 *                                 mutated files of an earlier run
 */
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#include "service/record.h"
#include "util/fs.h"

/* The nth call from the module, counted from now, fails; none while 0. */
static struct { int read_config, write_file, look; } fails;

static int faulty_config_read(const struct profile *profile, char **text,
                              size_t *length, char *why)
{
    if (fails.read_config && --fails.read_config == 0) {
        errno = EIO;
        return -1;
    }
    return profile_config_read(profile, text, length, why);
}

static int faulty_write(const char *path, const char *data, size_t length,
                        mode_t mode)
{
    if (fails.write_file && --fails.write_file == 0) {
        errno = ENOSPC;
        return -1;
    }
    return fs_write_file_atomic(path, data, length, mode);
}

static int faulty_look(const char *path, struct stat *status)
{
    if (fails.look && --fails.look == 0) {
        errno = EIO;
        return -1;
    }
    return lstat(path, status);
}

#define lstat faulty_look
#define profile_config_read faulty_config_read
#define fs_write_file_atomic faulty_write
#include "../../host/service/record.c"
#undef lstat
#undef profile_config_read
#undef fs_write_file_atomic

static char reason[SERVICE_REASON_CAP];
static char home[64];
static char dir[96]; /* of service web */

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; reason: %s\n", __FILE__,    \
                    __LINE__, #condition, strerror(errno), reason);           \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

#define RESULT "web/service-result.json"
#define ADMISSION "web/service-admission.json"
#define START "web/service-start.json"
#define STOP "web/service-stop.lock"
#define REPLACEMENT "web/service-replacement.json"
#define ANSWERED "web/service-answered.json"
#define LIST ".services.json"
#define CONFIG "web/config.yaml"

/* A path below ~/.hamn. */
static const char *in_hamn(const char *file)
{
    static char paths[4][256];
    static int next;
    next = (next + 1) % 4;
    snprintf(paths[next], sizeof(paths[next]), "%s/.hamn/%s", home, file);
    return paths[next];
}

static void write_bytes(const char *file, const char *text, size_t length)
{
    int fd = open(in_hamn(file), O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0 && write(fd, text, length) == (ssize_t)length &&
            close(fd) == 0);
}

static void write_text(const char *file, const char *text)
{
    write_bytes(file, text, strlen(text));
}

/* The contents, valid until the next call. */
static const char *contents(const char *file)
{
    static char text[256 * 1024];
    int fd = open(in_hamn(file), O_RDONLY);
    REQUIRE(fd >= 0);
    ssize_t length = read(fd, text, sizeof(text) - 1);
    REQUIRE(length >= 0 && close(fd) == 0);
    text[length] = '\0';
    return text;
}

static int exists(const char *file)
{
    struct stat status;
    return lstat(in_hamn(file), &status) == 0;
}

static void is_private(const char *file)
{
    struct stat status;
    REQUIRE(lstat(in_hamn(file), &status) == 0 && S_ISREG(status.st_mode) &&
            (status.st_mode & 0777) == 0600);
}

/* Reads one kind of file and drops what it says: its result. A refusal must
 * have a reason, in printable ASCII. */
static int read_result(void)
{
    struct service_outcome outcome;
    static const struct service_outcome empty;
    int rc = service_outcome_read(dir, &outcome, reason);
    REQUIRE(rc == 1 || memcmp(&outcome, &empty, sizeof(empty)) == 0);
    service_outcome_free(&outcome);
    return rc;
}

static int read_admission(void)
{
    struct service_admission stored;
    static const struct service_admission empty;
    int rc = service_admission_load(dir, &stored, reason);
    REQUIRE(rc == 1 || memcmp(&stored, &empty, sizeof(empty)) == 0);
    return rc;
}

static int read_list(void)
{
    struct service_list names;
    int rc = service_registered_read(&names, reason);
    REQUIRE(rc == 1 || (!names.items && names.count == 0));
    service_list_free(&names);
    return rc;
}

static int read_replacement(void)
{
    struct service_replacement replacement;
    static const struct service_replacement empty;
    int rc = service_replacement_read("web", &replacement, reason);
    REQUIRE(rc == 1 || memcmp(&replacement, &empty, sizeof(empty)) == 0);
    service_replacement_free(&replacement);
    return rc;
}

struct reader {
    const char *file;
    int (*read)(void);
};
static const struct reader readers[] = {
    { RESULT, read_result },
    { ADMISSION, read_admission },
    { LIST, read_list },
    { REPLACEMENT, read_replacement },
};

static int checked_read(const struct reader *reader)
{
    memset(reason, 0, sizeof(reason));
    int rc = reader->read();
    int error = errno;
    REQUIRE(rc == 1 || rc == 0 || (rc == -1 && error && reason[0]));
    for (const char *cursor = reason; *cursor; cursor++)
        REQUIRE(*cursor >= 0x20 && *cursor < 0x7f);
    REQUIRE(!strstr(reason, "marker"));
    errno = error;
    return rc;
}

static void damaged(const struct reader *reader, const char *text)
{
    write_text(reader->file, text);
    if (checked_read(reader) != -1 || errno != EINVAL) {
        fprintf(stderr, "%s should be refused: %.300s\n", reader->file, text);
        REQUIRE(!"refused");
    }
}

/* ---- Every file ---- */

static const char stored_config[] =
    "kind: Service\nimage:\n  profile: default\n  reference: \"nginx\"\n"
    "port: 80\ncpus: 1\nmemoryMiB: 128\nrootGiB: 1\n"
    "secretEnv:\n  - \"API_KEY\"\n"
    "stored:\n  imageId: \"sha256:"
    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\"\n"
    "  rootDisk: \"root-old.img\"\n  secrets:\n    \"API_KEY\": \"marker\"\n";

/* One whole file of each kind, made by its writer. */
static void write_all(void)
{
    struct service_outcome outcome = {
        .result = SERVICE_RESULT_FAILED, .reason = SERVICE_REASON_NOT_READY,
        .time_ms = 1797900000000, .process = { 4242, 1797900000, 999999 },
        .exited = 1, .exit_code = 137, .exit_signal = 9, .oom = 1,
        .listening = { 3000, 65535 }, .listening_count = 2, .failures = 3,
        .refusal = "{\"admission\":\"refused\",\"reasons\":[1,{\"a\":null}]}",
        .detail = "no answer on port 8080",
        .request = "00112233445566778899aabbccddeeff",
    };
    REQUIRE(service_outcome_write(dir, &outcome, 1) == 0);
    REQUIRE(setenv("HAMN_ADMISSION_MEMORY_PRESSURE", "warn", 1) == 0);
    REQUIRE(service_admission_store(dir, reason) == 0);
    unlink(in_hamn(LIST));
    REQUIRE(service_registered_add("web", reason) == 0);
    REQUIRE(service_registered_add("db", reason) == 0);
    write_text(CONFIG, stored_config);
    unlink(in_hamn(REPLACEMENT));
    REQUIRE(service_replacement_begin("web", 1, reason) == 0);
    for (size_t index = 0; index < 4; index++) {
        is_private(readers[index].file);
        REQUIRE(checked_read(&readers[index]) == 1);
    }
}

static void files_that_no_writer_made_are_refused(void)
{
    for (size_t index = 0; index < 4; index++) {
        const struct reader *reader = &readers[index];
        char good[8192], text[16384], path[256], other[256];
        write_all();
        snprintf(good, sizeof(good), "%s", contents(reader->file));
        snprintf(path, sizeof(path), "%s", in_hamn(reader->file));
        snprintf(other, sizeof(other), "%s/other", home);

        /* Another kind of file, or one that others could have changed. */
        REQUIRE(unlink(path) == 0 && checked_read(reader) == 0);
        REQUIRE(mkfifo(path, 0600) == 0 && checked_read(reader) == -1);
        REQUIRE(unlink(path) == 0 && mkdir(path, 0700) == 0 &&
                checked_read(reader) == -1 && rmdir(path) == 0);
        write_text(reader->file, good);
        REQUIRE(rename(path, other) == 0 && symlink(other, path) == 0 &&
                checked_read(reader) == -1);
        REQUIRE(unlink(path) == 0 && link(other, path) == 0 &&
                checked_read(reader) == -1);
        REQUIRE(unlink(other) == 0 && checked_read(reader) == 1);
        REQUIRE(chmod(path, 0640) == 0 && checked_read(reader) == -1 &&
                chmod(path, 0600) == 0);

        damaged(reader, "");
        damaged(reader, "null");
        damaged(reader, "[]");
        damaged(reader, "{}");
        damaged(reader, "{\"schemaVersion\":1");
        snprintf(text, sizeof(text), "%s x", good);
        damaged(reader, text);
        size_t length = strlen(good);
        write_bytes(reader->file, good, length + 1); /* a NUL at the end */
        REQUIRE(checked_read(reader) == -1);

        /* Members: another version, one more, one twice, each one gone. */
        cJSON *value = cJSON_Parse(good);
        REQUIRE(value);
        cJSON *version = cJSON_GetObjectItemCaseSensitive(value,
                                                          "schemaVersion");
        cJSON_SetNumberValue(version, 2);
        char *changed = cJSON_PrintUnformatted(value);
        damaged(reader, changed);
        cJSON_free(changed);
        cJSON_SetNumberValue(version, 1);
        REQUIRE(cJSON_AddNumberToObject(value, "more", 1));
        changed = cJSON_PrintUnformatted(value);
        damaged(reader, changed);
        cJSON_free(changed);
        cJSON_DeleteItemFromObjectCaseSensitive(value, "more");
        int members = cJSON_GetArraySize(value);
        for (int member = 0; member < members; member++) {
            cJSON *item = cJSON_DetachItemFromArray(value, member);
            char *without = cJSON_PrintUnformatted(value);
            /* Only these say something by not being there. */
            int optional = strcmp(item->string, "exit") == 0 ||
                strcmp(item->string, "refusal") == 0 ||
                strcmp(item->string, "memoryPressure") == 0;
            if (!optional)
                damaged(reader, without);
            cJSON_free(without);
            /* Another type in its place, then the same twice. */
            cJSON *odd = cJSON_CreateArray();
            REQUIRE(cJSON_AddItemToArray(odd, cJSON_CreateObject()));
            char key[64];
            snprintf(key, sizeof(key), "%s", item->string);
            REQUIRE(cJSON_AddItemToObject(value, key, odd));
            changed = cJSON_PrintUnformatted(value);
            damaged(reader, changed);
            cJSON_free(changed);
            cJSON_DeleteItemFromObjectCaseSensitive(value, key);
            REQUIRE(cJSON_AddItemToObject(value, key,
                                          cJSON_Duplicate(item, 1)));
            REQUIRE(cJSON_AddItemToObject(value, key,
                                          cJSON_Duplicate(item, 1)));
            changed = cJSON_PrintUnformatted(value);
            damaged(reader, changed);
            cJSON_free(changed);
            cJSON_DeleteItemFromObjectCaseSensitive(value, key);
            cJSON_DeleteItemFromObjectCaseSensitive(value, key);
            REQUIRE(cJSON_InsertItemInArray(value, member, item));
        }
        cJSON_Delete(value);
        /* Cut off anywhere. */
        for (size_t cut = 0; cut < length; cut++) {
            write_bytes(reader->file, good, cut);
            REQUIRE(checked_read(reader) == -1);
        }
        write_text(reader->file, good);
        REQUIRE(checked_read(reader) == 1);
    }
}

static uint32_t state;

static uint32_t next_random(uint32_t below)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state % below;
}

/* A mutated file keeps its length, so its bytes are changed in memory that the
 * file is mapped to: 6000 writes make the test wait for minutes when the disk
 * is busy. */
static void mutated_files_never_break_a_reader(uint32_t seed)
{
    static char good[4][8192], text[8192];
    char *mapped[4];
    int refused = 0;
    static const char *const pieces[] = { "\"", "\\", "{", "}", "[", "]", ",",
        ":", "-1", "1e999", "0.5", "\\u0000", "\\ud800", "null", "\xff", "" };
    write_all();
    for (size_t index = 0; index < 4; index++) {
        snprintf(good[index], sizeof(good[index]), "%s",
                 contents(readers[index].file));
        int fd = open(in_hamn(readers[index].file), O_RDWR);
        REQUIRE(fd >= 0);
        mapped[index] = mmap(NULL, strlen(good[index]), PROT_READ | PROT_WRITE,
                             MAP_SHARED, fd, 0);
        REQUIRE(mapped[index] != MAP_FAILED && close(fd) == 0);
    }
    state = seed;
    for (int round = 0; round < 6000; round++) {
        size_t index = next_random(4);
        size_t length = strlen(good[index]);
        memcpy(text, good[index], length);
        for (uint32_t count = 1 + next_random(3); count > 0; count--) {
            size_t at = next_random((uint32_t)length);
            const char *piece = pieces[next_random(16)];
            size_t extra = strlen(piece);
            if (next_random(2) && at + extra <= length)
                memcpy(text + at, piece, extra);
            else
                text[at] = (char)next_random(256);
        }
        memcpy(mapped[index], text, length);
        refused += checked_read(&readers[index]) == -1;
    }
    /* The readers saw the changes. */
    REQUIRE(refused > 0);
    for (size_t index = 0; index < 4; index++)
        REQUIRE(munmap(mapped[index], strlen(good[index])) == 0);
}

/* ---- The result of a wake ---- */

static void a_result_is_read_as_written(void)
{
    struct service_outcome outcome, stored;
    write_all();
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1);
    REQUIRE(stored.result == SERVICE_RESULT_FAILED &&
            stored.reason == SERVICE_REASON_NOT_READY &&
            stored.time_ms == 1797900000000 && stored.process.pid == 4242 &&
            stored.process.start_sec == 1797900000 &&
            stored.process.start_usec == 999999);
    REQUIRE(stored.exited && stored.exit_code == 137 &&
            stored.exit_signal == 9 && stored.oom == 1);
    REQUIRE(stored.listening_count == 2 && stored.listening[0] == 3000 &&
            stored.listening[1] == 65535);
    REQUIRE(stored.failures == 3 && stored.last_failure_ms == 1797900000000);
    REQUIRE(strcmp(stored.detail, "no answer on port 8080") == 0);
    REQUIRE(strcmp(stored.refusal, "{\"admission\":\"refused\",\"reasons\":"
                   "[1,{\"a\":null}]}") == 0);
    service_outcome_free(&stored);

    /* A result that says nothing about the failures keeps them. */
    struct service_outcome refused = {
        .result = SERVICE_RESULT_REFUSED, .reason = SERVICE_REASON_ADMISSION,
        .time_ms = 1797900001000, .process = { 1, 0, 0 }, .failures = 77 };
    REQUIRE(service_outcome_write(dir, &refused, 0) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1);
    REQUIRE(stored.failures == 3 && stored.last_failure_ms == 1797900000000 &&
            !stored.refusal && !stored.exited && !stored.detail[0] &&
            stored.listening_count == 0);
    service_outcome_free(&stored);
    /* One that ends them clears both. */
    outcome = refused;
    outcome.result = SERVICE_RESULT_READY;
    outcome.reason = SERVICE_REASON_NONE;
    outcome.failures = 0;
    REQUIRE(service_outcome_write(dir, &outcome, 1) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
            stored.failures == 0 && stored.last_failure_ms == 0);
    service_outcome_free(&stored);
    /* A damaged file is no obstacle to the next result. */
    write_text(RESULT, "{");
    REQUIRE(service_outcome_write(dir, &refused, 0) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
            stored.failures == 0);
    service_outcome_free(&stored);

    /* Every result and reason of the machine has a name of its own. */
    for (int result = SERVICE_RESULT_READY; result <= SERVICE_RESULT_FAILED;
         result++) {
        for (int why = SERVICE_REASON_NONE; why <= SERVICE_REASON_EXITED;
             why++) {
            outcome.result = (enum service_result)result;
            outcome.reason = (enum service_reason)why;
            REQUIRE(service_outcome_write(dir, &outcome, 1) == 0);
            REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
                    stored.result == outcome.result &&
                    stored.reason == outcome.reason);
            service_outcome_free(&stored);
        }
    }

    /* Text from a guest: cut and made harmless. */
    memset(outcome.detail, 'x', sizeof(outcome.detail));
    memcpy(outcome.detail, "a\x1b[31m\n\xff\x7f", 9);
    REQUIRE(service_outcome_write(dir, &outcome, 1) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1);
    REQUIRE(strlen(stored.detail) == SERVICE_DETAIL_CAP - 1 &&
            strncmp(stored.detail, "a?[31m???x", 10) == 0);
    service_outcome_free(&stored);
    /* A refusal that cannot be kept does not cost the result. */
    char *large = malloc(40000);
    REQUIRE(large);
    memset(large, 'x', 40000);
    memcpy(large, "{\"a\":\"", 6);
    memcpy(large + 39997, "\"}", 3);
    char *const refusals[] = { large, "{", "[]", "\"x\"", "{\"a\":\"\xff\"}" };
    for (size_t index = 0; index < 5; index++) {
        refused.refusal = refusals[index];
        REQUIRE(service_outcome_write(dir, &refused, 1) == 0);
        REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
                !stored.refusal && stored.result == SERVICE_RESULT_REFUSED);
        service_outcome_free(&stored);
    }
    free(large);

    /* What the reader would refuse is not written. */
    char before[4096];
    snprintf(before, sizeof(before), "%s", contents(RESULT));
    struct service_outcome bad[6];
    for (size_t index = 0; index < 6; index++)
        bad[index] = outcome;
    bad[0].result = SERVICE_RESULT_NONE;
    bad[1].reason = (enum service_reason)99;
    bad[2].listening_count = SERVICE_LISTENING_MAX + 1;
    bad[3].exited = 1;
    bad[3].exit_code = 256;
    bad[4].process.pid = 0;
    bad[5].time_ms = -1;
    for (size_t index = 0; index < 6; index++) {
        errno = 0;
        REQUIRE(service_outcome_write(dir, &bad[index], 1) == -1 &&
                errno == EINVAL);
        REQUIRE(strcmp(before, contents(RESULT)) == 0);
    }
    REQUIRE(service_outcome_reset(dir) == 0 && !exists(RESULT) &&
            service_outcome_reset(dir) == 0 && read_result() == 0);
}

static int is_hex_token(const char *token)
{
    return strlen(token) == 32 &&
           strspn(token, "0123456789abcdef") == 32;
}

/* A stop in another process; returns once it has begun. */
static pid_t begin_stop(void)
{
    int ready[2];
    char byte;
    REQUIRE(pipe(ready) == 0);
    fflush(NULL);
    pid_t stop = fork();
    REQUIRE(stop >= 0);
    if (stop == 0) {
        close(ready[0]);
        if (service_stop_begin(dir) < 0 || write(ready[1], "", 1) != 1)
            _exit(1);
        /* Until it is killed, or this test is. */
        while (getppid() != 1)
            usleep(10 * 1000);
        _exit(0);
    }
    close(ready[1]);
    REQUIRE(read(ready[0], &byte, 1) == 1);
    close(ready[0]);
    return stop;
}

static void kill_stop(pid_t stop)
{
    int status;
    REQUIRE(kill(stop, SIGKILL) == 0 && waitpid(stop, &status, 0) == stop);
}

static void a_stop_is_under_way_while_its_process_lives(void)
{
    REQUIRE(!service_stop_under_way(dir) && !exists(STOP));
    pid_t first = begin_stop(), second = begin_stop();
    is_private(STOP);
    REQUIRE(service_stop_under_way(dir) && service_stop_under_way(dir));
    kill_stop(second);
    REQUIRE(service_stop_under_way(dir));
    second = begin_stop();
    kill_stop(first);
    REQUIRE(service_stop_under_way(dir));
    kill_stop(second);
    REQUIRE(!service_stop_under_way(dir));

    int stop = service_stop_begin(dir);
    REQUIRE(stop >= 0);
    service_stop_end(stop);
    service_stop_end(-1);
    REQUIRE(unlink(in_hamn(STOP)) == 0 &&
            symlink("elsewhere", in_hamn(STOP)) == 0);
    REQUIRE(service_stop_begin(dir) == -1 && errno == ELOOP &&
            !service_stop_under_way(dir) && unlink(in_hamn(STOP)) == 0);
}

static void a_start_request_is_taken_once(void)
{
    char first[SERVICE_START_TOKEN_CAP], second[SERVICE_START_TOKEN_CAP];
    char taken[SERVICE_START_TOKEN_CAP], text[256];
    REQUIRE(service_start_request_present(dir) == 0);
    strcpy(taken, "x");
    REQUIRE(service_start_request_take(dir, taken) == 0 && taken[0] == '\0');
    REQUIRE(service_start_request_clear(dir) == 0);

    REQUIRE(service_start_request_write(dir, first) == 0);
    REQUIRE(is_hex_token(first));
    is_private(START);
    snprintf(text, sizeof(text), "{\"token\":\"%s\",\"schemaVersion\":1}",
             first);
    REQUIRE(strcmp(contents(START), text) == 0);
    /* A later start replaces the earlier one. */
    REQUIRE(service_start_request_write(dir, second) == 0);
    REQUIRE(is_hex_token(second) && strcmp(first, second) != 0);
    REQUIRE(service_start_request_present(dir) == 1 && exists(START));
    REQUIRE(service_start_request_take(dir, taken) == 1 &&
            strcmp(taken, second) == 0);
    REQUIRE(!exists(START) && service_start_request_present(dir) == 0);
    REQUIRE(service_start_request_take(dir, taken) == 0);
    REQUIRE(service_start_request_write(dir, first) == 0 &&
            service_start_request_clear(dir) == 0 && !exists(START));

    /* What no vm start wrote is present, gives no token and does not stay. */
    static const char *const bad[] = {
        "", "{}", "{\"schemaVersion\":1}", "[]", "{\"schemaVersion\":1,\"token\":7}",
        "{\"schemaVersion\":1,\"token\":\"\"}",
        "{\"schemaVersion\":1,\"token\":\"00112233445566778899aabbccddeef\"}",
        "{\"schemaVersion\":1,\"token\":\"00112233445566778899aabbccddeeff0\"}",
        "{\"schemaVersion\":1,\"token\":\"00112233445566778899AABBCCDDEEFF\"}",
        "{\"schemaVersion\":2,\"token\":\"00112233445566778899aabbccddeeff\"}",
        ("{\"schemaVersion\":1,\"token\":\"00112233445566778899aabbccddeeff\","
         "\"more\":1}"),
    };
    for (size_t index = 0; index < sizeof(bad) / sizeof(bad[0]); index++) {
        write_text(START, bad[index]);
        REQUIRE(service_start_request_present(dir) == 1);
        strcpy(taken, "x");
        errno = 0;
        REQUIRE(service_start_request_take(dir, taken) == -1 &&
                errno == EINVAL && taken[0] == '\0' && !exists(START));
    }
    snprintf(text, sizeof(text), "%s/elsewhere", home);
    REQUIRE(symlink(text, in_hamn(START)) == 0 &&
            service_start_request_present(dir) == 1 &&
            service_start_request_take(dir, taken) == -1 && !exists(START));
    /* What cannot be removed gives no token either. */
    REQUIRE(mkdir(in_hamn(START), 0700) == 0 &&
            service_start_request_take(dir, taken) == -1 &&
            taken[0] == '\0' && rmdir(in_hamn(START)) == 0);
    REQUIRE(chmod(dir, 0500) == 0);
    REQUIRE(service_start_request_write(dir, taken) == -1 && taken[0] == '\0');
    REQUIRE(chmod(dir, 0700) == 0 && !exists(START));
}

static void a_result_names_its_request(void)
{
    struct service_outcome outcome = {
        .result = SERVICE_RESULT_READY, .time_ms = 1,
        .process = { 1, 1, 1 },
    }, stored;
    REQUIRE(service_outcome_write(dir, &outcome, 1) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
            stored.request[0] == '\0');
    service_outcome_free(&stored);
    REQUIRE(service_start_request_write(dir, outcome.request) == 0 &&
            service_outcome_write(dir, &outcome, 1) == 0);
    REQUIRE(service_outcome_read(dir, &stored, reason) == 1 &&
            strcmp(stored.request, outcome.request) == 0);
    service_outcome_free(&stored);
    outcome.request[3] = 'x';
    REQUIRE(service_outcome_write(dir, &outcome, 1) == -1 && errno == EINVAL);
    REQUIRE(service_start_request_clear(dir) == 0 &&
            service_outcome_reset(dir) == 0);
}

static void a_process_is_not_taken_for_another(void)
{
    struct service_process self, other;
    REQUIRE(service_process_self(&self) == 0 && self.pid == getpid());
    REQUIRE(service_process_alive(&self));
    other = self;
    other.start_usec ^= 1; /* the same PID, started at another time */
    REQUIRE(!service_process_alive(&other));
    other.pid = 0;
    REQUIRE(!service_process_alive(&other));
    int gate[2];
    REQUIRE(pipe(gate) == 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        struct service_process mine;
        _exit(service_process_self(&mine) == 0 &&
              write(gate[1], &mine, sizeof(mine)) == sizeof(mine) ? 0 : 1);
    }
    REQUIRE(read(gate[0], &other, sizeof(other)) == sizeof(other));
    int status;
    REQUIRE(waitpid(child, &status, 0) == child && status == 0);
    REQUIRE(!service_process_alive(&other));
    close(gate[0]);
    close(gate[1]);
}

/* ---- Admission limits ---- */

static void admission_limits_travel_to_the_wake(void)
{
    static const char *const names[] = {
        "HAMN_ADMISSION_MEMORY_RESERVE_MIB", "HAMN_ADMISSION_MEMORY_PRESSURE",
        "HAMN_ADMISSION_MAX_LOAD_PER_CPU",
        "HAMN_ADMISSION_MIN_BATTERY_PERCENT" };
    static const char *const values[] = { "2048", "not checked here", "1.5",
                                          "" };
    struct service_admission stored;
    const char *const *texts[] = {
        &stored.settings.memory_reserve_mib, &stored.settings.memory_pressure,
        &stored.settings.max_load_per_cpu,
        &stored.settings.min_battery_percent };
    unlink(in_hamn(ADMISSION));
    for (size_t index = 0; index < 4; index++)
        unsetenv(names[index]);
    /* Nothing is set: no file. */
    REQUIRE(service_admission_store(dir, reason) == 0 && !exists(ADMISSION));
    /* Each one alone, then all, exactly as they were. What the wake has in
     * its own environment does not count. */
    for (size_t set = 0; set <= 4; set++) {
        for (size_t index = 0; index < 4; index++) {
            unsetenv(names[index]);
            if (set == index || set == 4)
                setenv(names[index], values[index], 1);
        }
        REQUIRE(service_admission_store(dir, reason) == 0);
        for (size_t index = 0; index < 4; index++)
            setenv(names[index], "9", 1);
        REQUIRE(service_admission_load(dir, &stored, reason) == 1);
        for (size_t index = 0; index < 4; index++) {
            const char *value = *texts[index];
            REQUIRE(set == index || set == 4 ?
                    value && strcmp(value, values[index]) == 0 : !value);
        }
    }
    /* A value that is too long is named, and the file stays. */
    char large[SERVICE_ADMISSION_TEXT_MAX + 2];
    memset(large, '1', sizeof(large) - 1);
    large[sizeof(large) - 1] = '\0';
    setenv(names[2], large, 1);
    REQUIRE(service_admission_store(dir, reason) == -1 && errno == EINVAL &&
            strstr(reason, names[2]));
    REQUIRE(service_admission_load(dir, &stored, reason) == 1 &&
            strcmp(stored.settings.max_load_per_cpu, "1.5") == 0);
    setenv(names[2], large + 1, 1);
    REQUIRE(service_admission_store(dir, reason) == 0);
    /* A damaged file leaves no limit behind that nobody chose. */
    write_text(ADMISSION, "{\"schemaVersion\":1,\"memoryReserveMiB\":\"1\","
               "\"maxLoadPerCpu\":1}");
    REQUIRE(read_admission() == -1);
    /* The next start without limits removes it. */
    for (size_t index = 0; index < 4; index++)
        unsetenv(names[index]);
    REQUIRE(service_admission_store(dir, reason) == 0 && !exists(ADMISSION) &&
            read_admission() == 0);
}

/* ---- The registration list ---- */

static void list_is(const char *expected)
{
    struct service_list names;
    char text[512] = "";
    REQUIRE(service_registered_read(&names, reason) == (expected[0] ? 1 : 0));
    for (size_t index = 0; index < names.count; index++)
        snprintf(text + strlen(text), sizeof(text) - strlen(text), "%s%s",
                 index ? " " : "", names.items[index]);
    service_list_free(&names);
    if (strcmp(text, expected) != 0) {
        fprintf(stderr, "\"%s\" instead of \"%s\"\n", text, expected);
        REQUIRE(!"the expected names");
    }
}

static void the_list_holds_each_name_once(void)
{
    unlink(in_hamn(LIST));
    unlink(in_hamn(".locks/.service-list.lock"));
    /* Without services nothing appears. */
    list_is("");
    REQUIRE(service_registered_remove("web", reason) == 0 && !exists(LIST) &&
            !exists(".locks/.service-list.lock"));
    static const char *const names[] = { "web", "db", "queue", "db", "A" };
    for (size_t index = 0; index < 5; index++)
        REQUIRE(service_registered_add(names[index], reason) == 0);
    is_private(LIST);
    list_is("A db queue web");
    REQUIRE(service_registered_remove("none", reason) == 0);
    REQUIRE(service_registered_remove("db", reason) == 0);
    list_is("A queue web");
    REQUIRE(service_registered_add("../x", reason) == -1 && errno == EINVAL);
    REQUIRE(service_registered_remove("A", reason) == 0 &&
            service_registered_remove("web", reason) == 0 &&
            service_registered_remove("queue", reason) == 0);
    REQUIRE(!exists(LIST));
    /* A damaged list may be the only trace of what is registered. */
    write_text(LIST, "{\"schemaVersion\":1,\"services\":[\"web\",\"db\"]}");
    REQUIRE(service_registered_add("a", reason) == -1 && errno == EINVAL);
    REQUIRE(service_registered_remove("web", reason) == -1 && errno == EINVAL);
    REQUIRE(strstr(contents(LIST), "[\"web\",\"db\"]"));
    REQUIRE(unlink(in_hamn(LIST)) == 0);

    /* Changes at the same time do not lose each other. */
    pid_t children[8];
    for (int index = 0; index < 8; index++) {
        children[index] = fork();
        REQUIRE(children[index] >= 0);
        if (children[index] == 0) {
            char name[16];
            int rc = 0;
            for (int round = 0; round < 10 && rc == 0; round++) {
                snprintf(name, sizeof(name), "t%d-%d", index, round);
                rc = service_registered_add(name, reason);
                if (rc == 0 && round < 9)
                    rc = service_registered_remove(name, reason);
            }
            _exit(rc == 0 ? 0 : 1);
        }
    }
    for (int index = 0; index < 8; index++) {
        int status;
        REQUIRE(waitpid(children[index], &status, 0) == children[index] &&
                status == 0);
    }
    list_is("t0-9 t1-9 t2-9 t3-9 t4-9 t5-9 t6-9 t7-9");
    REQUIRE(unlink(in_hamn(LIST)) == 0);
}

/* The temporary file of a process that was killed while it wrote the list, in
 * the form of fs_write_file_atomic, goes with the next change; nothing else
 * does, whatever its name is like. */
static void what_a_killed_writer_left_beside_the_list_is_removed(void)
{
    static const char leftover[] = LIST ".tmp.4711.0123abcd";
    static const char *const others[] = {
        LIST ".tmp.4711.0123abc", LIST ".tmp.4711.0123abcde",
        LIST ".tmp.4711.0123ABCE", LIST ".tmp..0123abcd",
        LIST ".tmp.47x1.0123abcd", LIST ".tmp.47110123abcd",
        LIST ".tmp.4711.0123abcd.x", LIST ".tmp.", ".services.jso",
        ".other.json.tmp.4711.0123abcd", LIST ".tmp.1.00000001",
        LIST ".tmp.1.00000002", LIST ".tmp.1.00000003",
    };
    enum { COUNT = sizeof(others) / sizeof(others[0]), DIRECTORY = COUNT - 3,
           LINK, HARD_LINK };
    for (size_t i = 0; i < DIRECTORY; i++)
        write_text(others[i], "x");
    write_text("target", "x");
    REQUIRE(mkdir(in_hamn(others[DIRECTORY]), 0700) == 0 &&
            symlink("target", in_hamn(others[LINK])) == 0 &&
            link(in_hamn("target"), in_hamn(others[HARD_LINK])) == 0);
    write_text(leftover, "{\"schemaVer");
    REQUIRE(service_registered_add("web", reason) == 0 && !exists(leftover));
    write_text(leftover, "");
    REQUIRE(service_registered_remove("none", reason) == 0 &&
            !exists(leftover));
    list_is("web");
    /* The list is not there yet, or not any more. */
    REQUIRE(service_registered_remove("web", reason) == 0 && !exists(LIST));
    write_text(leftover, "{");
    REQUIRE(service_registered_remove("web", reason) == 0 &&
            !exists(leftover) && !exists(LIST));
    for (size_t i = 0; i < COUNT; i++)
        REQUIRE(exists(others[i]) && remove(in_hamn(others[i])) == 0);
    REQUIRE(unlink(in_hamn("target")) == 0);
    /* A user without services gets no lock. */
    REQUIRE(unlink(in_hamn(".locks/.service-list.lock")) == 0 &&
            service_registered_remove("web", reason) == 0 &&
            !exists(".locks/.service-list.lock"));
    /* Its writer lives: it holds the lock, and the file stays for it. */
    int lock = open(in_hamn(".locks/.service-list.lock"),
                    O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    REQUIRE(lock >= 0 && flock(lock, LOCK_EX) == 0);
    write_text(leftover, "{");
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        close(lock); /* or it would hold the lock that it waits for */
        _exit(service_registered_remove("web", reason) != 0);
    }
    usleep(200 * 1000); /* without the lock it would be done by then */
    int status;
    REQUIRE(waitpid(child, &status, WNOHANG) == 0 && exists(leftover));
    close(lock);
    REQUIRE(waitpid(child, &status, 0) == child && status == 0 &&
            !exists(leftover));
}

/* ---- Replacements ---- */

/* The stored definition with another root disk. */
static const char *config_with(const char *disk)
{
    static char text[1024];
    const char *old = strstr(stored_config, "root-old.img");
    snprintf(text, sizeof(text), "%.*s%s%s", (int)(old - stored_config),
             stored_config, disk, old + strlen("root-old.img"));
    return text;
}

static void previous_is(const char *disk, int was_stopped)
{
    struct service_replacement replacement;
    REQUIRE(service_replacement_read("web", &replacement, reason) == 1);
    REQUIRE(strcmp(replacement.config, config_with(disk)) == 0 &&
            replacement.config_length == strlen(replacement.config));
    REQUIRE(strcmp(replacement.previous.root_disk, disk) == 0 &&
            strcmp(replacement.previous.name, "web") == 0 &&
            strcmp(replacement.previous.dir, dir) == 0 &&
            replacement.previous.image_id);
    REQUIRE(replacement.was_stopped == was_stopped);
    service_replacement_free(&replacement);
}

/* A replacement that ends or stays without finishing: its process ID. The
 * child holds the reading end's writer until it ends. */
static pid_t replace_in_child(int stays, int *release)
{
    int began[2], hold[2];
    char byte;
    REQUIRE(pipe(began) == 0 && pipe(hold) == 0);
    pid_t child = fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        alarm(60);
        close(hold[1]);
        int rc = service_replacement_begin("web", 1, reason);
        if (rc != 0 || write(began[1], "x", 1) != 1)
            _exit(1);
        if (stays)
            (void)read(hold[0], &byte, 1);
        _exit(0);
    }
    close(began[1]);
    close(hold[0]);
    REQUIRE(read(began[0], &byte, 1) == 1);
    close(began[0]);
    *release = hold[1];
    return child;
}

static void a_replacement_remembers_the_last_version_that_answered(void)
{
    int release, status;
    unlink(in_hamn(REPLACEMENT));
    unlink(in_hamn(CONFIG));
    REQUIRE(service_replacement_begin("web", 0, reason) == -1 &&
            errno == ENOENT && !exists(REPLACEMENT));
    write_text(CONFIG, "cpus: 2\n");
    REQUIRE(service_replacement_begin("web", 0, reason) == -1 &&
            errno == EINVAL && !exists(REPLACEMENT));

    write_text(CONFIG, stored_config);
    /* While that process lives, nobody else may replace the service. */
    pid_t child = replace_in_child(1, &release);
    write_text(CONFIG, config_with("root-second.img"));
    REQUIRE(service_replacement_begin("web", 0, reason) == -1 &&
            errno == EBUSY && strstr(reason, "is replacing service web"));
    previous_is("root-old.img", 1);
    /* It is killed after it stored the new version, which never answered. */
    REQUIRE(kill(child, SIGKILL) == 0 && waitpid(child, &status, 0) == child);
    close(release);
    previous_is("root-old.img", 1);
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    previous_is("root-old.img", 1);
    struct service_replacement replacement;
    REQUIRE(service_replacement_read("web", &replacement, reason) == 1 &&
            replacement.process.pid == getpid());
    service_replacement_free(&replacement);
    /* The new version answered: from now on it is the one to go back to. */
    REQUIRE(service_replacement_finish(dir) == 0 && !exists(REPLACEMENT) &&
            service_replacement_finish(dir) == 0);
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    previous_is("root-second.img", 0);

    /* A damaged record may be the only copy, so it stays. */
    write_text(REPLACEMENT, "{\"schemaVersion\":1}");
    REQUIRE(service_replacement_begin("web", 0, reason) == -1 &&
            errno == EINVAL);
    REQUIRE(strcmp(contents(REPLACEMENT), "{\"schemaVersion\":1}") == 0);
    REQUIRE(service_replacement_finish(dir) == 0);

    /* Nor is what comes after an escaped NUL lost without a word, while a
     * backslash of the definition is none. */
    char hidden[2048];
    snprintf(hidden, sizeof(hidden), "%s# \\u0000\n", stored_config);
    write_text(CONFIG, hidden);
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    REQUIRE(service_replacement_read("web", &replacement, reason) == 1 &&
            strcmp(replacement.config, hidden) == 0);
    service_replacement_free(&replacement);
    snprintf(hidden, sizeof(hidden), "%s", contents(REPLACEMENT));
    char *escape = strstr(hidden, "\\\\u0000");
    REQUIRE(escape);
    memmove(escape, escape + 1, strlen(escape));
    write_text(REPLACEMENT, hidden);
    REQUIRE(service_replacement_read("web", &replacement, reason) == -1 &&
            errno == EINVAL);
    REQUIRE(service_replacement_finish(dir) == 0);

    /* The largest config.yaml fits, even if every byte needs two. */
    size_t length = strlen(stored_config);
    char *large = malloc(PROFILE_DEFINITION_CAP + 1);
    REQUIRE(large);
    memcpy(large, stored_config, length);
    for (; length < PROFILE_DEFINITION_CAP; length++)
        large[length] = length == strlen(stored_config) ? '#' : '\\';
    large[length] = '\0';
    write_text(CONFIG, large);
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    REQUIRE(service_replacement_read("web", &replacement, reason) == 1 &&
            strcmp(replacement.config, large) == 0);
    service_replacement_free(&replacement);
    free(large);
    REQUIRE(service_replacement_finish(dir) == 0);
}

/* What service-run records at the end of a start. */
static void it_ended(enum service_result result)
{
    struct service_outcome outcome = {
        .result = result, .reason = result == SERVICE_RESULT_READY ?
            SERVICE_REASON_NONE : SERVICE_REASON_NOT_READY,
        .time_ms = 1797900000000, .process = { 4242, 1797900000, 0 } };
    REQUIRE(service_outcome_write(dir, &outcome, 0) == 0);
}

/* A replacement of root-old.img by disk whose process was killed. */
static void a_replacement_is_left(const char *disk)
{
    int release, status;
    (void)unlink(in_hamn(REPLACEMENT));
    write_text(CONFIG, stored_config);
    pid_t child = replace_in_child(0, &release);
    REQUIRE(waitpid(child, &status, 0) == child && status == 0);
    close(release);
    write_text(CONFIG, config_with(disk));
}

static void a_version_that_answered_ends_the_replacement(void)
{
    /* Whatever the results after its answer are, and also without any. */
    a_replacement_is_left("root-second.img");
    it_ended(SERVICE_RESULT_READY);
    is_private(ANSWERED);
    it_ended(SERVICE_RESULT_FAILED);
    REQUIRE(service_outcome_reset(dir) == 0);
    REQUIRE(service_replacement_settle("web", 0) == 1 &&
            !exists(REPLACEMENT) && !exists(ANSWERED));
    REQUIRE(service_replacement_settle("web", 0) == 0);

    /* Without a replacement there is nothing to note. */
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(!exists(ANSWERED));

    /* A failure is no answer. */
    a_replacement_is_left("root-second.img");
    it_ended(SERVICE_RESULT_FAILED);
    REQUIRE(!exists(ANSWERED) && service_replacement_settle("web", 0) == 0);
    /* The answer of another version than the stored one does not count, */
    it_ended(SERVICE_RESULT_READY);
    write_text(CONFIG, config_with("root-third.img"));
    REQUIRE(service_replacement_settle("web", 0) == 0);
    /* nor that of the recorded one, which may come back that way. */
    write_text(CONFIG, stored_config);
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(service_replacement_settle("web", 0) == 0);
    previous_is("root-old.img", 1);

    /* The process that replaces decides while it lives. */
    int release, status;
    (void)unlink(in_hamn(REPLACEMENT));
    pid_t child = replace_in_child(1, &release);
    write_text(CONFIG, config_with("root-second.img"));
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(service_replacement_settle("web", 0) == 0);
    REQUIRE(kill(child, SIGKILL) == 0 && waitpid(child, &status, 0) == child);
    close(release);

    /* A damaged note says nothing, and the next answer replaces it. */
    static const char *const damaged[] = {
        "", "{}", "{\"schemaVersion\":1}", "{\"schemaVersion\":1,\"version\":7}",
        "{\"schemaVersion\":2,\"version\":\"a\"}",
    };
    for (size_t i = 0; i < sizeof(damaged) / sizeof(damaged[0]); i++) {
        write_text(ANSWERED, damaged[i]);
        REQUIRE(service_replacement_settle("web", 0) == 0);
    }
    /* A note that cannot be written loses only itself, not the result. */
    REQUIRE(unlink(in_hamn(ANSWERED)) == 0 &&
            mkdir(in_hamn(ANSWERED), 0700) == 0);
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(read_result() == 1 && service_replacement_settle("web", 0) == 0);
    REQUIRE(rmdir(in_hamn(ANSWERED)) == 0);
    /* When the result could be written after all, so can the note. */
    fails.write_file = 1;
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(fails.write_file == 0 && read_result() == 1);
    REQUIRE(service_replacement_settle("web", 0) == 1);
    /* Nor is a replacement that cannot be looked for no replacement. */
    a_replacement_is_left("root-second.img");
    fails.look = 1;
    it_ended(SERVICE_RESULT_READY);
    REQUIRE(fails.look == 0 && exists(ANSWERED));
    REQUIRE(service_replacement_settle("web", 0) == 1);
    REQUIRE(unlink(in_hamn(RESULT)) == 0 && unlink(in_hamn(CONFIG)) == 0);
}

/* The interrupted version answers while the next vm apply --start stops it. When
 * its config.yaml can be read once, it is the one to go back to. */
static void an_answer_is_not_lost_to_a_second_read(void)
{
    int advanced;
    a_replacement_is_left("root-second.img");
    REQUIRE(service_replacement_begin("web", 0, reason) == 0);
    it_ended(SERVICE_RESULT_READY);
    fails.read_config = 2;
    REQUIRE(service_replacement_update("web", 0, &advanced, reason) == 0);
    fails.read_config = 0;
    REQUIRE(advanced);
    previous_is("root-second.img", 0);
    REQUIRE(service_replacement_finish(dir) == 0 &&
            unlink(in_hamn(RESULT)) == 0 && unlink(in_hamn(CONFIG)) == 0);
}

int main(int argc, char **argv)
{
    uint32_t seed = argc > 1 ? (uint32_t)strtoul(argv[1], NULL, 10) :
        (uint32_t)time(NULL) ^ (uint32_t)getpid();
    if (seed == 0)
        seed = 1;
    printf("service records: seed %u\n", seed);
    fflush(stdout);
    snprintf(home, sizeof(home), "%s", "/tmp/hamn-service-record-XXXXXX");
    REQUIRE(mkdtemp(home) && setenv("HOME", home, 1) == 0);
    snprintf(dir, sizeof(dir), "%s/.hamn/web", home);
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        alarm(300);
        REQUIRE(mkdir(in_hamn(""), 0700) == 0 && mkdir(dir, 0700) == 0);
        a_result_is_read_as_written();
        a_start_request_is_taken_once();
        a_stop_is_under_way_while_its_process_lives();
        a_result_names_its_request();
        a_process_is_not_taken_for_another();
        admission_limits_travel_to_the_wake();
        the_list_holds_each_name_once();
        what_a_killed_writer_left_beside_the_list_is_removed();
        a_replacement_remembers_the_last_version_that_answered();
        a_version_that_answered_ends_the_replacement();
        an_answer_is_not_lost_to_a_second_read();
        files_that_no_writer_made_are_refused();
        mutated_files_never_break_a_reader(seed);
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner);
    char command[128];
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", home);
    int removed = system(command) == 0;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        fprintf(stderr, "FAIL: service records (wait status %d, seed %u)\n",
                status, seed);
        return 1;
    }
    REQUIRE(removed);
    puts("PASS: service records are read as written, or refused");
    return 0;
}
