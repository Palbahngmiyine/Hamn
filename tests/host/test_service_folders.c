/*
 * Which files a build may see: service_definition_resolve against the cases of
 * tests/host/service_folders.txt, which describes them and which the Rust code
 * of Linux and Windows is tested with as well.
 *
 *   test_service_folders          run from the root of the repository
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "service/definition.h"

#define CASES "tests/host/service_folders.txt"
#define WORDS_MAX 6

static char line[512]; /* the case that runs */
static char home[1024];

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; case: %s\n", __FILE__,      \
                    __LINE__, #condition, strerror(errno), line);             \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

static void below_home(char path[2048], const char *name)
{
    REQUIRE(snprintf(path, 2048, "%s/%s", home, name) < 2048);
}

/* Resolves the build of a definition file at path below HOME; dockerfile "-":
 * none given. */
static int resolve(const char *path, const char *context,
                   const char *dockerfile,
                   struct service_definition *definition,
                   char reason[SERVICE_REASON_CAP])
{
    char text[2048], file[2048];
    int written = snprintf(text, sizeof(text),
        "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n"
        "  image:\n    profile: default\n    build:\n"
        "      context: \"%s\"\n%s%s%s"
        "  port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n", context,
        strcmp(dockerfile, "-") ? "      dockerfile: \"" : "",
        strcmp(dockerfile, "-") ? dockerfile : "",
        strcmp(dockerfile, "-") ? "\"\n" : "");
    REQUIRE(written > 0 && written < (int)sizeof(text));
    if (service_definition_parse(text, (size_t)written, definition, reason)) {
        fprintf(stderr, "%s\n", reason);
        REQUIRE(!"parsed");
    }
    below_home(file, path);
    return service_definition_resolve(definition, file, reason);
}

static void takes(char *const words[])
{
    struct service_definition definition;
    char reason[SERVICE_REASON_CAP], expected[2048];
    if (resolve(words[1], words[2], words[3], &definition, reason) != 0) {
        fprintf(stderr, "%s\n", reason);
        REQUIRE(!"taken");
    }
    below_home(expected, words[4]);
    REQUIRE(strcmp(definition.build_context, expected) == 0);
    below_home(expected, words[5]);
    REQUIRE(strcmp(definition.build_dockerfile, expected) == 0);
    service_definition_free(&definition);
}

static void refuses(char *const words[], const char *why)
{
    struct service_definition definition;
    char reason[SERVICE_REASON_CAP];
    REQUIRE(why && why[0]);
    REQUIRE(resolve(words[1], words[2], words[3], &definition, reason) == -1);
    if (!strstr(reason, why)) {
        fprintf(stderr, "%s\n", reason);
        REQUIRE(!"refused for that");
    }
    service_definition_free(&definition);
}

static int judge(FILE *cases)
{
    int judged = 0;
    while (fgets(line, sizeof(line), cases)) {
        char copy[sizeof(line)], *words[WORDS_MAX] = { 0 }, *rest = copy;
        size_t length = strcspn(line, "\n"), count = 0;
        REQUIRE(line[length] == '\n');
        line[length] = '\0';
        if (!line[0] || line[0] == '#')
            continue;
        strcpy(copy, line);
        int refusal = strncmp(line, "refuses ", 8) == 0;
        /* The words of a reason stay in one piece. */
        while (rest && count < (refusal ? 4 : WORDS_MAX))
            words[count++] = strsep(&rest, " ");
        char path[2048];
        if (count > 1)
            below_home(path, words[1]);
        if (refusal && count == 4) {
            refuses(words, rest);
            judged++;
        } else if (!strcmp(words[0], "takes") && count == 6 && !rest) {
            takes(words);
            judged++;
        } else if (!strcmp(words[0], "folder") && count == 2) {
            REQUIRE(mkdir(path, 0700) == 0);
        } else if (!strcmp(words[0], "file") && count == 2) {
            FILE *file = fopen(path, "wx");
            REQUIRE(file && fputs("FROM scratch\n", file) >= 0 &&
                    fclose(file) == 0);
        } else if (!strcmp(words[0], "link") && count == 3) {
            REQUIRE(symlink(words[2], path) == 0);
        } else {
            REQUIRE(!"a known line");
        }
    }
    REQUIRE(!ferror(cases) && judged > 20);
    return judged;
}

int main(void)
{
    char template[] = "/tmp/hamn-service-folders-XXXXXX", command[128];
    FILE *cases = fopen(CASES, "r");
    REQUIRE(cases && mkdtemp(template));
    fflush(stdout);
    /* In a process of its own, so that a failure leaves no files either. */
    pid_t runner = fork();
    REQUIRE(runner >= 0);
    if (runner == 0) {
        alarm(60);
        REQUIRE(realpath(template, home) && setenv("HOME", home, 1) == 0);
        int judged = judge(cases);
        printf("PASS: %d cases of files that a build may see\n", judged);
        exit(0);
    }
    int status = 0;
    REQUIRE(waitpid(runner, &status, 0) == runner && fclose(cases) == 0);
    snprintf(command, sizeof(command), "/bin/rm -rf '%s'", template);
    REQUIRE(system(command) == 0);
    return WIFEXITED(status) ? WEXITSTATUS(status) : 1;
}
