#include "core/installation.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "cli.h"
#include "util/proc.h"

#define GENERATIONS "/.hamn-generations/"

int installation_generation_name_valid(const char *name)
{
    if (!name || strlen(name) != 71 || name[64] != '-')
        return 0;
    for (size_t index = 0; index < 64; index++) {
        char character = name[index];
        if (!((character >= '0' && character <= '9') ||
              (character >= 'a' && character <= 'f')))
            return 0;
    }
    for (size_t index = 65; index < 71; index++) {
        char character = name[index];
        if (!((character >= '0' && character <= '9') ||
              (character >= 'a' && character <= 'z') ||
              (character >= 'A' && character <= 'Z')))
            return 0;
    }
    return 1;
}

static int join(char output[PATH_MAX], const char *parent, const char *child)
{
    return snprintf(output, PATH_MAX, "%s/%s", parent, child) < PATH_MAX ? 0
                                                                         : -1;
}

int installation_invocation(char output[PATH_MAX])
{
    const char *input = cli_invocation_path();
    if (!input || !input[0])
        return -1;
    if (strchr(input, '/')) {
        if (input[0] == '/') {
            if (snprintf(output, PATH_MAX, "%s", input) >= PATH_MAX)
                return -1;
        } else {
            char current[PATH_MAX];
            if (!getcwd(current, sizeof(current)) ||
                join(output, current, input) != 0)
                return -1;
        }
    } else {
        const char *path = getenv("PATH");
        if (!path)
            return -1;
        const char *cursor = path;
        while (1) {
            const char *separator = strchr(cursor, ':');
            size_t length = separator ? (size_t)(separator - cursor) :
                strlen(cursor);
            char directory[PATH_MAX];
            size_t used = 0;
            /* An empty entry is the working directory, and one that is not
             * absolute begins there. */
            if (cursor[0] != '/') {
                if (!getcwd(directory, sizeof(directory)))
                    return -1;
                used = strlen(directory);
                if (length > 0 && used + 1 < sizeof(directory))
                    directory[used++] = '/';
            }
            if (length >= sizeof(directory) - used)
                return -1;
            memcpy(directory + used, cursor, length);
            directory[used + length] = '\0';
            if (join(output, directory, input) == 0 &&
                access(output, X_OK) == 0)
                break;
            if (!separator)
                return -1;
            cursor = separator + 1;
        }
    }
    struct stat status;
    return lstat(output, &status) == 0 ? 0 : -1;
}

/* The bytes of DATADIR in path, when it is <DATADIR>/.hamn-generations/<valid
 * name>/bin/hamn; otherwise 0. */
static size_t data_directory_length(const char *path)
{
    const char *found = strstr(path, GENERATIONS);
    if (!found)
        return 0;
    const char *name = found + sizeof(GENERATIONS) - 1;
    const char *end = strchr(name, '/');
    char generation[72];
    if (!end || (size_t)(end - name) >= sizeof(generation) ||
        strcmp(end, "/bin/hamn") != 0)
        return 0;
    memcpy(generation, name, (size_t)(end - name));
    generation[end - name] = '\0';
    return installation_generation_name_valid(generation) ?
        (size_t)(found - path) : 0;
}

enum installation_program installation_program(char path[PATH_MAX])
{
    char executable[PATH_MAX], self[PATH_MAX], link[PATH_MAX], target[PATH_MAX];
    struct stat status;
    path[0] = '\0';
    if (!proc_self_path(executable, sizeof(executable)) ||
        !realpath(executable, self))
        return INSTALLATION_NONE;
    size_t own = data_directory_length(self);
    if (own > 0 && installation_invocation(link) == 0 &&
        lstat(link, &status) == 0 && S_ISLNK(status.st_mode) &&
        realpath(link, target) && data_directory_length(target) == own &&
        strncmp(self, target, own) == 0) {
        strcpy(path, link);
        return INSTALLATION_LINK;
    }
    strcpy(path, self);
    return INSTALLATION_FILE;
}
