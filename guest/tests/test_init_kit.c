/*
 * Runs hamn-kit-tool on made-up inputs and reads its output with other
 * programs' eyes: gzip(1) unpacks the initrd and this file walks the cpio by
 * the kernel's Documentation/driver-api/early-userspace/buffer-format.rst.
 *
 *   test_init_kit HAMN_KIT_TOOL
 */
#include <errno.h>
#include <ftw.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

#include "image/digest.h"

#define RELEASE "6.8.0-1-test"

static int failures;
static const char *tool;
static char work[64];

#define CHECK(condition)                                                     \
    do {                                                                     \
        if (!(condition)) {                                                  \
            fprintf(stderr, "FAIL: %s:%d: %s\n", __FILE__, __LINE__,          \
                    #condition);                                             \
            failures++;                                                      \
        }                                                                    \
    } while (0)

static void put(const char *name, const void *data, size_t length)
{
    char path[512];
    snprintf(path, sizeof(path), "%s/%s", work, name);
    for (char *slash = path + strlen(work) + 1;
         (slash = strchr(slash, '/')) != NULL; slash++) {
        *slash = '\0';
        if (mkdir(path, 0755) != 0 && errno != EEXIST)
            exit(2);
        *slash = '/';
    }
    FILE *file = fopen(path, "wb");
    if (!file || fwrite(data, 1, length, file) != length || fclose(file) != 0)
        exit(2);
}

static void put_text(const char *name, const char *text)
{
    put(name, text, strlen(text));
}

static char *get(const char *command, const char *name, size_t *length)
{
    char full[600];
    snprintf(full, sizeof(full), "%s '%s/%s'", command, work, name);
    FILE *file = popen(full, "r");
    char *data = malloc(1 << 20);
    *length = file && data ? fread(data, 1, (1 << 20) - 1, file) : 0;
    if (!file || !data || pclose(file) != 0)
        *length = 0;
    if (!data)
        exit(2);
    data[*length] = '\0';
    return data;
}

/* The tool's exit status; its complaint goes to WORK/said. */
static int assemble(const char *output, const char *kernel, const char *modules)
{
    char command[1024], path[300];
    snprintf(path, sizeof(path), "%s/%s", work, output);
    (void)mkdir(path, 0755);
    snprintf(command, sizeof(command),
             "'%s' '%s/%s' '%s/%s' '%s/%s' '%s/init' 2>'%s/said'", tool, work,
             output, work, kernel, work, modules, work, work);
    int status = system(command);
    return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int says(const char *text)
{
    size_t length;
    char *said = get("cat", "said", &length);
    int found = strstr(said, text) != NULL;
    if (!found)
        fprintf(stderr, "the tool said: %s\n", said);
    free(said);
    return found;
}

static void make_kernel(char image[4096], const char *release)
{
    memset(image, 0, 4096);
    memcpy(image + 56, "ARM\x64", 4);
    snprintf(image + 500, 200, "Linux version %%s (not this one)");
    snprintf(image + 1000, 200, "Linux version %s (builder@host) #1", release);
}

static const char dependencies[] =
    "kernel/drivers/char/hw_random/virtio-rng.ko.zst:\n"
    "kernel/net/vmw_vsock/vsock.ko.zst:\n"
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport_common.ko.zst: "
    "kernel/net/vmw_vsock/vsock.ko.zst\n"
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport.ko.zst: "
    "kernel/net/vmw_vsock/vmw_vsock_virtio_transport_common.ko.zst "
    "kernel/net/vmw_vsock/vsock.ko.zst\n"
    "kernel/net/netfilter/nf_tables.ko.zst: kernel/lib/libcrc32c.ko.zst\n"
    "kernel/lib/libcrc32c.ko.zst:\n"
    "kernel/net/netfilter/nft_ct.ko.zst: "
    "kernel/net/netfilter/nf_tables.ko.zst kernel/lib/libcrc32c.ko.zst\n";

static void make_modules(const char *directory)
{
    static const char *const files[] = {
        "kernel/drivers/char/hw_random/virtio-rng.ko.zst",
        "kernel/net/vmw_vsock/vsock.ko.zst",
        "kernel/net/vmw_vsock/vmw_vsock_virtio_transport_common.ko.zst",
        "kernel/net/vmw_vsock/vmw_vsock_virtio_transport.ko.zst",
        "kernel/net/netfilter/nf_tables.ko.zst", "kernel/lib/libcrc32c.ko.zst",
        "kernel/net/netfilter/nft_ct.ko.zst",
    };
    char path[400];
    for (size_t i = 0; i < sizeof(files) / sizeof(files[0]); i++) {
        snprintf(path, sizeof(path), "%s/%s", directory, files[i]);
        put_text(path, files[i]); /* each file's content is its own path */
    }
    snprintf(path, sizeof(path), "%s/modules.dep", directory);
    put_text(path, dependencies);
    snprintf(path, sizeof(path), "%s/modules.builtin", directory);
    put_text(path, "kernel/drivers/net/veth.ko\n");
}

static unsigned long hex(const char *at)
{
    char digits[9];
    memcpy(digits, at, 8);
    digits[8] = '\0';
    return strtoul(digits, NULL, 16);
}

/* Appends "NAME MODE\n" for every member to LIST and copies modules/order. */
static void walk(const char *archive, size_t length, char list[8192],
                 char order[8192])
{
    size_t at = 0, used = 0;
    list[0] = order[0] = '\0';
    while (at + 110 < length && memcmp(archive + at, "070701", 6) == 0) {
        const char *field = archive + at + 6;
        unsigned long mode = hex(field + 8), size = hex(field + 48);
        unsigned long name_size = hex(field + 88);
        char name[256] = "";
        if (name_size < sizeof(name))
            memcpy(name, archive + at + 110, name_size);
        size_t data = (at + 110 + name_size + 3) & ~(size_t)3;
        CHECK(hex(field + 16) == 0 && hex(field + 24) == 0); /* owner */
        CHECK(hex(field + 40) == 0);                         /* time */
        if (strcmp(name, "TRAILER!!!") == 0)
            return;
        used += (size_t)snprintf(list + used, 8192 - used, "%s %lo\n", name,
                                 mode);
        if (strcmp(name, "dev/console") == 0)
            CHECK(hex(field + 72) == 5 && hex(field + 80) == 1);
        if (strcmp(name, "modules/order") == 0 && size < 8192) {
            memcpy(order, archive + data, size);
            order[size] = '\0';
        }
        at = (data + size + 3) & ~(size_t)3;
    }
    CHECK(!"the archive ends with its trailer");
}

static void test_contents(void)
{
    static char list[8192], order[8192];
    char image[4096], manifest[600], digests[2][SHA256_HEX_CAP];
    size_t kernel_length, initrd_length, length, again_length;
    make_kernel(image, RELEASE);
    put("kernel", image, sizeof(image));
    make_modules(RELEASE);
    /* Larger than one stored deflate block. */
    char *init = malloc(150000);
    for (size_t i = 0; init && i < 150000; i++)
        init[i] = (char)(i * 7 + i / 300);
    put("init", init, 150000);
    CHECK(assemble("one", "kernel", RELEASE) == 0);

    char *kernel = get("cat", "one/kernel", &kernel_length);
    CHECK(kernel_length == sizeof(image) &&
          memcmp(kernel, image, sizeof(image)) == 0);
    char *archive = get("gzip -dc <", "one/initrd", &length);
    walk(archive, length, list, order);
    CHECK(strcmp(list, "dev 40755\ndev/console 20600\ninit 100755\n"
                       "modules 40755\nmodules/virtio-rng.ko.zst 100644\n"
                       "modules/vsock.ko.zst 100644\n"
                       "modules/vmw_vsock_virtio_transport_common.ko.zst "
                       "100644\n"
                       "modules/vmw_vsock_virtio_transport.ko.zst 100644\n"
                       "modules/libcrc32c.ko.zst 100644\n"
                       "modules/nf_tables.ko.zst 100644\n"
                       "modules/nft_ct.ko.zst 100644\nmodules/order 100644\n") ==
          0);
    /* Dependencies first; the built-in veth needs no file. */
    CHECK(strcmp(order, "host virtio-rng.ko.zst\nhost vsock.ko.zst\n"
                        "host vmw_vsock_virtio_transport_common.ko.zst\n"
                        "host vmw_vsock_virtio_transport.ko.zst\n"
                        "filter libcrc32c.ko.zst\nfilter nf_tables.ko.zst\n"
                        "filter nft_ct.ko.zst\n") == 0);
    char *found = memmem(archive, length, init, 150000);
    CHECK(found != NULL);

    char *initrd = get("cat", "one/initrd", &initrd_length);
    const char *data[2] = { kernel, initrd };
    const size_t sizes[2] = { kernel_length, initrd_length };
    for (int i = 0; i < 2; i++) {
        struct sha256 context;
        unsigned char digest[SHA256_DIGEST_BYTES];
        sha256_init(&context);
        sha256_update(&context, data[i], sizes[i]);
        sha256_final(&context, digest);
        sha256_hex(digest, digests[i]);
    }
    snprintf(manifest, sizeof(manifest),
             "hamn-boot-kit 1\nrelease " RELEASE "\nkernel %zu %s\n"
             "initrd %zu %s\n", kernel_length, digests[0], initrd_length,
             digests[1]);
    char *text = get("cat", "one/manifest", &length);
    CHECK(strcmp(text, manifest) == 0);

    /* The same inputs at another time and place give the same bytes. */
    CHECK(assemble("two", "kernel", RELEASE) == 0);
    char *again = get("cat", "two/initrd", &again_length);
    CHECK(again_length == initrd_length &&
          memcmp(again, initrd, initrd_length) == 0);
    free(init);
    free(kernel);
    free(archive);
    free(initrd);
    free(text);
    free(again);
}

static int no_manifest(const char *output)
{
    char path[300];
    snprintf(path, sizeof(path), "%s/%s/manifest", work, output);
    return access(path, F_OK) != 0;
}

static void test_refusals(void)
{
    char image[4096];
    put("packed", "\x1f\x8b\x08\0\0\0\0\0", 8);
    CHECK(assemble("bad", "packed", RELEASE) == 1 && says("compressed"));
    make_kernel(image, RELEASE);
    image[56] = 'X';
    put("foreign", image, sizeof(image));
    CHECK(assemble("bad", "foreign", RELEASE) == 1 && says("arm64"));
    make_kernel(image, "6.8.0-2-test");
    put("newer", image, sizeof(image));
    CHECK(assemble("bad", "newer", RELEASE) == 1 && says("6.8.0-2-test"));
    make_kernel(image, "");
    put("nameless", image, sizeof(image));
    CHECK(assemble("bad", "nameless", RELEASE) == 1 && says("release"));

    make_modules("lacking/" RELEASE);
    char path[300];
    snprintf(path, sizeof(path),
             "%s/lacking/" RELEASE "/kernel/lib/libcrc32c.ko.zst", work);
    CHECK(unlink(path) == 0);
    CHECK(assemble("bad", "kernel", "lacking/" RELEASE) == 1 &&
          says("libcrc32c"));
    put_text("lacking/" RELEASE "/modules.builtin", "");
    make_modules("unlisted/" RELEASE);
    put_text("unlisted/" RELEASE "/modules.builtin", "kernel/net/other.ko\n");
    CHECK(assemble("bad", "kernel", "unlisted/" RELEASE) == 1 && says("veth"));
    CHECK(assemble("bad", "missing", RELEASE) == 1);
    CHECK(no_manifest("bad"));
}

/* OUTPUT is 1024 bytes long: cut to that size, the path of each file in it
 * names the file beside it. */
static void test_long_output(void)
{
    char image[4096], output[1025], command[2048];
    size_t length, slashes = sizeof(output) - 1 - strlen(work) -
                             strlen("long/kit2");
    make_kernel(image, RELEASE);
    put("kernel", image, sizeof(image));
    put_text("long/kit", "somebody's");
    put_text("long/kit2/.keep", "");
    memset(output, '/', sizeof(output));
    memcpy(output, work, strlen(work));
    strcpy(output + strlen(work) + slashes, "long/kit2");
    snprintf(command, sizeof(command),
             "'%s' '%s' '%s/kernel' '%s/" RELEASE "' '%s/init' 2>'%s/said'",
             tool, output, work, work, work, work);
    int status = system(command);
    CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 1 && says("too long"));
    char *kept = get("cat", "long/kit", &length);
    CHECK(strcmp(kept, "somebody's") == 0);
    free(kept);
    CHECK(no_manifest("long/kit2"));
}

static int remove_entry(const char *path, const struct stat *info, int flag,
                        struct FTW *walk_state)
{
    (void)info;
    (void)flag;
    (void)walk_state;
    return remove(path);
}

static void clean_up(void)
{
    nftw(work, remove_entry, 16, FTW_DEPTH | FTW_PHYS);
}

int main(int argc, char **argv)
{
    if (argc != 2) {
        fprintf(stderr, "usage: test_init_kit HAMN_KIT_TOOL\n");
        return 2;
    }
    tool = argv[1];
    const char *parent = getenv("TMPDIR");
    snprintf(work, sizeof(work), "%.40s/hamn-kit-XXXXXX",
             parent && strlen(parent) < 40 ? parent : "/tmp");
    if (!mkdtemp(work))
        return 2;
    atexit(clean_up);
    test_contents();
    test_refusals();
    test_long_output();
    if (failures)
        return 1;
    printf("PASS: hamn-kit-tool\n");
    return 0;
}
