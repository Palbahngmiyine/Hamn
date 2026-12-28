#include "helper/machine.h"

#include <errno.h>
#include <string.h>
#include <unistd.h>

#include "helper/end.h"

#define BOOT_ID "/proc/sys/kernel/random/boot_id"
#define MEMINFO "/proc/meminfo"
#define BOOT_ID_LENGTH 36
#define DIGITS_MAX 15 /* of a number of KiB; far above any memory */

/* "01234567-89ab-cdef-0123-456789abcdef" and a newline, nothing else. */
static int read_boot_id(char out[BOOT_ID_LENGTH + 1], FILE *file)
{
    char line[BOOT_ID_LENGTH + 3];
    if (!fgets(line, sizeof(line), file) || strlen(line) != BOOT_ID_LENGTH + 1 ||
        line[BOOT_ID_LENGTH] != '\n')
        return -1;
    for (int i = 0; i < BOOT_ID_LENGTH; i++) {
        int hyphen = i == 8 || i == 13 || i == 18 || i == 23;
        if (hyphen ? line[i] != '-' : !strchr("0123456789abcdef", line[i]))
            return -1;
    }
    memcpy(out, line, BOOT_ID_LENGTH);
    out[BOOT_ID_LENGTH] = '\0';
    return 0;
}

/* The digits of "MemAvailable:    7654321 kB". */
static int read_available(char out[DIGITS_MAX + 1], FILE *file)
{
    static const char name[] = "MemAvailable:";
    char line[256];
    while (fgets(line, sizeof(line), file)) {
        if (strncmp(line, name, strlen(name)) != 0)
            continue;
        const char *number = line + strlen(name);
        number += strspn(number, " ");
        size_t digits = strspn(number, "0123456789");
        if (digits == 0 || digits > DIGITS_MAX ||
            strcmp(number + digits, " kB\n") != 0)
            return -1;
        memcpy(out, number, digits);
        out[digits] = '\0';
        return 0;
    }
    return -1;
}

int machine_text(char out[MACHINE_TEXT_CAP], FILE *boot_id, FILE *meminfo)
{
    char id[BOOT_ID_LENGTH + 1], available[DIGITS_MAX + 1];
    if (read_boot_id(id, boot_id) != 0 || read_available(available, meminfo) != 0)
        return -1;
    return snprintf(out, MACHINE_TEXT_CAP, "boot_id %s\nmem_available_kib %s\n",
                    id, available);
}

static FILE *open_file(const char *path)
{
    FILE *file = fopen(path, "r");
    if (!file)
        end(STATUS_FAILED, path, errno);
    return file;
}

_Noreturn void machine_run(void)
{
    char text[MACHINE_TEXT_CAP];
    int length = machine_text(text, open_file(BOOT_ID), open_file(MEMINFO));
    if (length < 0)
        end(STATUS_FAILED, "the kernel's values have another form", 0);
    if (write(STDOUT_FILENO, text, (size_t)length) != length)
        end(STATUS_FAILED, "write to the host", errno);
    _exit(STATUS_ENDED);
}
