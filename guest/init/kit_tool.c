/*
 * hamn-kit-tool: assembles the boot kit of a service VM (design 7.1) from a
 * kernel, that kernel's modules and a static hamn-init. Runs on the machine
 * that builds a release; portable C, starts nothing, reads no clock.
 *
 *   hamn-kit-tool OUTPUT_DIR KERNEL MODULES_DIR INIT
 *
 * KERNEL is an uncompressed arm64 Image, the only form VZLinuxBootLoader
 * starts. MODULES_DIR is a copy of /lib/modules/RELEASE that ends in the
 * kernel's own release and holds modules.dep, modules.builtin and every module
 * the kit needs. Writes the form that tools/hamn-dev/src/release/boot_kit.rs
 * reads:
 *
 *   OUTPUT_DIR/kernel    the kernel, unchanged, at most 128 MiB
 *   OUTPUT_DIR/initrd    one gzip member with a newc cpio, at most 32 MiB
 *   OUTPUT_DIR/manifest  the release, and size and SHA-256 of both files
 *
 * Equal inputs give equal bytes. The manifest is written last. Exit status 0,
 * or 1 with one line on stderr.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "image/digest.h"
#include "image/image_util.h"
#include "json/strict_json.h"

#define FILE_MAX (128 * 1024 * 1024)
#define INITRD_MAX (32 * 1024 * 1024)
#define RELEASE_CAP 65
#define MODULES_MAX 32
#define MODE_FILE 0100000
#define MODE_DIRECTORY 0040000
#define MODE_CHARACTER 0020000

/* The groups of platform.h; vm.c loads them by these names. */
static const struct {
    const char *group;
    const char *module;
} wanted[] = {
    /* Without it getrandom(2) blocks the service for a second after boot. */
    { "host", "virtio-rng" },
    { "host", "vmw_vsock_virtio_transport" },
    { "filter", "nf_tables" },
    { "filter", "nft_ct" },
    { "connects", "veth" },
};

struct module {
    const char *group;
    char path[256];           /* below MODULES_DIR, as in modules.dep */
};

struct kit {
    const char *modules_dir;
    char *dependencies;       /* text of modules.dep */
    char *builtin;            /* text of modules.builtin */
    struct module modules[MODULES_MAX];
    size_t module_count;
    char *kernel;
    struct json_buffer archive;
    struct json_buffer initrd; /* the archive in gzip's form */
    unsigned inode;
    struct image_error error;
};

static const char *base_name(const char *path)
{
    const char *slash = strrchr(path, '/');
    return slash ? slash + 1 : path;
}

/* DIRECTORY/NAME. A path that was cut could name another file. */
static int join(struct kit *kit, char out[1024], const char *directory,
                const char *name)
{
    int length = snprintf(out, 1024, "%s/%s", directory, name);
    return length >= 0 && length < 1024
               ? 0 : image_fail(&kit->error, "the path to %s is too long", name);
}

/*
 * The line of a depmod file whose module is NAME, whatever its directory and
 * compression; NULL when there is none.
 */
static const char *find_line(const char *text, const char *name)
{
    size_t length = strlen(name);
    while (*text) {
        size_t line = strcspn(text, "\n");
        size_t path = strcspn(text, ":\n");
        size_t start = path;
        while (start > 0 && text[start - 1] != '/')
            start--;
        /* NAME.ko or NAME.ko.zst */
        if (path - start >= length + 3 &&
            strncmp(text + start, name, length) == 0 &&
            strncmp(text + start + length, ".ko", 3) == 0)
            return text;
        text += line + (text[line] == '\n');
    }
    return NULL;
}

/* "kernel/net/a_b.ko.zst" to "a_b". */
static int module_name(char *out, size_t capacity, const char *path,
                       size_t length)
{
    size_t start = length;
    while (start > 0 && path[start - 1] != '/')
        start--;
    size_t end = start;
    while (end < length && path[end] != '.')
        end++;
    if (end == start || end - start >= capacity)
        return -1;
    memcpy(out, path + start, end - start);
    out[end - start] = '\0';
    return 0;
}

/* Adds NAME after everything it depends on. DEPTH only stops a broken file. */
static int add_module(struct kit *kit, const char *group, const char *name,
                      unsigned depth)
{
    const char *line = find_line(kit->dependencies, name);
    if (!line) {
        /* modules.builtin names built-in modules the same way. */
        if (find_line(kit->builtin, name))
            return 0;
        return image_fail(&kit->error, "modules.dep has no module %s", name);
    }
    size_t length = strcspn(line, ":\n");
    if (line[length] != ':' || depth > MODULES_MAX)
        return image_fail(&kit->error, "modules.dep is malformed at %s", name);
    for (size_t i = 0; i < kit->module_count; i++)
        if (strlen(kit->modules[i].path) == length &&
            strncmp(kit->modules[i].path, line, length) == 0)
            return 0;
    const char *at = line + length + 1;
    for (;;) {
        char dependency[128];
        at += strspn(at, " ");
        size_t size = strcspn(at, " \n");
        if (size == 0)
            break;
        if (module_name(dependency, sizeof(dependency), at, size) != 0)
            return image_fail(&kit->error, "modules.dep is malformed at %s",
                              name);
        if (add_module(kit, group, dependency, depth + 1) != 0)
            return -1;
        at += size;
    }
    if (kit->module_count == MODULES_MAX ||
        length >= sizeof(kit->modules[0].path))
        return image_fail(&kit->error, "too many modules, or a long path: %s",
                          name);
    struct module *module = &kit->modules[kit->module_count++];
    module->group = group;
    memcpy(module->path, line, length);
    module->path[length] = '\0';
    return 0;
}

static int archive_pad(struct kit *kit, size_t alignment)
{
    static const char zeros[512];
    size_t extra = kit->archive.length % alignment;
    return extra ? json_buffer_append(&kit->archive, zeros, alignment - extra)
                 : 0;
}

/* One newc member. Everything that varies between builds is fixed. */
static int archive_add(struct kit *kit, const char *name, unsigned mode,
                       unsigned device_major, unsigned device_minor,
                       const char *data, size_t length)
{
    char header[111];
    unsigned links = (mode & 0170000) == MODE_DIRECTORY ? 2 : 1;
    snprintf(header, sizeof(header),
             "070701%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X%08X",
             kit->inode++, mode, 0U, 0U, links, 0U, (unsigned)length, 0U, 0U,
             device_major, device_minor, (unsigned)strlen(name) + 1, 0U);
    if (json_buffer_append(&kit->archive, header, sizeof(header) - 1) != 0 ||
        json_buffer_append(&kit->archive, name, strlen(name) + 1) != 0 ||
        archive_pad(kit, 4) != 0 ||
        json_buffer_append(&kit->archive, data, length) != 0 ||
        archive_pad(kit, 4) != 0)
        return image_fail(&kit->error, "out of memory");
    return 0;
}

static int archive_add_file(struct kit *kit, const char *name, unsigned mode,
                            const char *source)
{
    char *data;
    size_t length;
    if (image_read_file(source, FILE_MAX, &data, &length, &kit->error) != 0)
        return -1;
    int result = length ? archive_add(kit, name, MODE_FILE | mode, 0, 0, data,
                                      length)
                        : image_fail(&kit->error, "%s is empty", source);
    free(data);
    return result;
}

static int build_archive(struct kit *kit, const char *init)
{
    char path[1024], name[300];
    struct json_buffer order = { 0 };
    kit->inode = 1;
    /* The kernel opens /dev/console for the first process before it runs. */
    if (archive_add(kit, "dev", MODE_DIRECTORY | 0755, 0, 0, "", 0) != 0 ||
        archive_add(kit, "dev/console", MODE_CHARACTER | 0600, 5, 1, "", 0) !=
            0 ||
        archive_add_file(kit, "init", 0755, init) != 0 ||
        archive_add(kit, "modules", MODE_DIRECTORY | 0755, 0, 0, "", 0) != 0)
        return -1;
    for (size_t i = 0; i < kit->module_count; i++) {
        const struct module *module = &kit->modules[i];
        const char *file = base_name(module->path);
        snprintf(name, sizeof(name), "modules/%s", file);
        if (join(kit, path, kit->modules_dir, module->path) != 0 ||
            archive_add_file(kit, name, 0644, path) != 0)
            goto fail;
        snprintf(name, sizeof(name), "%s %s\n", module->group, file);
        if (json_buffer_append(&order, name, strlen(name)) != 0) {
            image_fail(&kit->error, "out of memory");
            goto fail;
        }
    }
    if (archive_add(kit, "modules/order", MODE_FILE | 0644, 0, 0, order.data,
                    order.length) != 0)
        goto fail;
    json_buffer_free(&order);
    kit->inode = 0;
    if (archive_add(kit, "TRAILER!!!", 0, 0, 0, "", 0) != 0)
        return -1;
    return archive_pad(kit, 512) == 0 ? 0
                                      : image_fail(&kit->error, "out of memory");
fail:
    json_buffer_free(&order);
    return -1;
}

/* Finds "Linux version RELEASE (" in the image. */
static int kernel_release(const char *kernel, size_t length, char *out,
                          size_t capacity)
{
    static const char banner[] = "Linux version ";
    const size_t size = sizeof(banner) - 1;
    for (const char *at = kernel;
         (at = memchr(at, 'L', length - (size_t)(at - kernel))) != NULL; at++) {
        size_t left = length - (size_t)(at - kernel);
        if (left <= size || memcmp(at, banner, size) != 0)
            continue;
        size_t n = 0;
        while (n < left - size && n < capacity &&
               strchr("0123456789abcdefghijklmnopqrstuvwxyz"
                      "ABCDEFGHIJKLMNOPQRSTUVWXYZ.-+~_",
                      at[size + n]) && at[size + n])
            n++;
        if (n == 0 || n >= capacity || n == left - size || at[size + n] != ' ')
            continue;
        memcpy(out, at + size, n);
        out[n] = '\0';
        return 0;
    }
    return -1;
}

static int check_kernel(struct kit *kit, const char *path, const char *kernel,
                        size_t length)
{
    if (length >= 2 && memcmp(kernel, "\x1f\x8b", 2) == 0)
        return image_fail(&kit->error, "%s is compressed; unpack it first",
                          path);
    /* Documentation/arch/arm64/booting.rst: magic at byte 56. */
    if (length < 64 || memcmp(kernel + 56, "ARM\x64", 4) != 0)
        return image_fail(&kit->error, "%s is not an arm64 kernel Image", path);
    return 0;
}

static int append_byte(struct json_buffer *buffer, unsigned value)
{
    char byte = (char)value;
    return json_buffer_append(buffer, &byte, 1);
}

/*
 * RFC 1952 around stored deflate blocks (RFC 1951, 3.2.4). The modules, nearly
 * all of the archive, arrive compressed, and storing gives the same bytes with
 * every compressor version: there is none.
 */
static int gzip_store(struct json_buffer *out, const char *data, size_t length)
{
    static const char header[10] = { 0x1f, (char)0x8b, 8, 0, 0, 0, 0, 0, 0,
                                     (char)0xff };
    int failed = json_buffer_append(out, header, sizeof(header));
    size_t at = 0;
    do {
        size_t part = length - at < 65535 ? length - at : 65535;
        failed |= append_byte(out, at + part == length);
        for (int i = 0; i < 2; i++)
            failed |= append_byte(out, (unsigned)(part >> 8 * i));
        for (int i = 0; i < 2; i++)
            failed |= append_byte(out, ~(unsigned)(part >> 8 * i));
        failed |= json_buffer_append(out, data + at, part);
        at += part;
    } while (at < length);
    uint32_t crc = crc32_ieee(0, data, length);
    for (int i = 0; i < 4; i++)
        failed |= append_byte(out, crc >> 8 * i);
    for (int i = 0; i < 4; i++)
        failed |= append_byte(out, (unsigned)(length >> 8 * i));
    return failed ? -1 : 0;
}

static void digest_of(const char *data, size_t length, char hex[SHA256_HEX_CAP])
{
    struct sha256 context;
    unsigned char digest[SHA256_DIGEST_BYTES];
    sha256_init(&context);
    sha256_update(&context, data, length);
    sha256_final(&context, digest);
    sha256_hex(digest, hex);
}

static int depmod_file(struct kit *kit, const char *name, char **text)
{
    char path[1024];
    size_t length;
    if (join(kit, path, kit->modules_dir, name) != 0)
        return -1;
    return image_read_file(path, FILE_MAX, text, &length, &kit->error);
}

static int build(struct kit *kit, const char *output, const char *kernel_path,
                 const char *init)
{
    char path[1024], last[1024], release[RELEASE_CAP], manifest[512];
    char kernel_digest[SHA256_HEX_CAP], initrd_digest[SHA256_HEX_CAP];
    size_t length;
    if (image_read_file(kernel_path, FILE_MAX, &kit->kernel, &length,
                        &kit->error) != 0 ||
        check_kernel(kit, kernel_path, kit->kernel, length) != 0)
        return -1;
    if (kernel_release(kit->kernel, length, release, sizeof(release)) != 0)
        return image_fail(&kit->error, "%s does not name its release",
                          kernel_path);
    /* Modules of another kernel only fail when a service VM boots. */
    if (strcmp(base_name(kit->modules_dir), release) != 0)
        return image_fail(&kit->error,
                          "the kernel is %s, but its modules are in %s",
                          release, kit->modules_dir);
    if (depmod_file(kit, "modules.dep", &kit->dependencies) != 0 ||
        depmod_file(kit, "modules.builtin", &kit->builtin) != 0)
        return -1;
    for (size_t i = 0; i < sizeof(wanted) / sizeof(wanted[0]); i++)
        if (add_module(kit, wanted[i].group, wanted[i].module, 0) != 0)
            return -1;
    if (build_archive(kit, init) != 0)
        return -1;
    if (gzip_store(&kit->initrd, kit->archive.data, kit->archive.length) != 0)
        return image_fail(&kit->error, "out of memory");
    if (kit->initrd.length > INITRD_MAX)
        return image_fail(&kit->error, "the initrd is over 32 MiB");
    /* The longest name first: nothing is written when it does not fit. */
    if (join(kit, last, output, "manifest") != 0 ||
        join(kit, path, output, "kernel") != 0 ||
        image_write_file(path, kit->kernel, length, &kit->error) != 0 ||
        join(kit, path, output, "initrd") != 0 ||
        image_write_file(path, kit->initrd.data, kit->initrd.length,
                         &kit->error) != 0)
        return -1;
    digest_of(kit->kernel, length, kernel_digest);
    digest_of(kit->initrd.data, kit->initrd.length, initrd_digest);
    int size = snprintf(manifest, sizeof(manifest),
                        "hamn-boot-kit 1\nrelease %s\nkernel %zu %s\n"
                        "initrd %zu %s\n",
                        release, length, kernel_digest, kit->initrd.length,
                        initrd_digest);
    return image_write_file(last, manifest, (size_t)size, &kit->error);
}

int main(int argc, char **argv)
{
    static struct kit kit;
    if (argc != 5) {
        fprintf(stderr,
                "usage: hamn-kit-tool OUTPUT_DIR KERNEL MODULES_DIR INIT\n");
        return 2;
    }
    kit.modules_dir = argv[3];
    if (build(&kit, argv[1], argv[2], argv[4]) != 0) {
        fprintf(stderr, "hamn-kit-tool: %s\n", kit.error.message);
        return 1;
    }
    return 0;
}
