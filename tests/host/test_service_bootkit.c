/*
 * The boot kit cache (host/service/bootkit.h). Expected contents and digests
 * come from the fixture this file makes, never from the module.
 *
 *   test_service_bootkit [SEED]        every case, on fixture sections given
 *                                      through the HAMN_TEST seam
 *   test_service_bootkit --write DIR   writes the fixture's three sections
 *   test_service_bootkit --embedded    in a program linked with those three
 *                                      sections: the product object reads them
 *
 * A file of another owner cannot be made without root, so that refusal is not
 * exercised; it is the same condition as the link count, which is.
 */
#include <CommonCrypto/CommonDigest.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <zlib.h>

#include "service/bootkit.h"

#define REQUIRE(condition)                                                    \
    do {                                                                      \
        if (!(condition)) {                                                   \
            fprintf(stderr, "%s:%d: %s: errno=%s; last error: %s\n", __FILE__, \
                    __LINE__, #condition, strerror(errno), error);             \
            exit(1);                                                          \
        }                                                                     \
    } while (0)

/* Several blocks of the module's buffer, ending inside one. */
#define KERNEL_SIZE (5 * 65536 + 4321)
#define INITRD_SIZE (2 * 65536 + 77)

static char error[512];
static char home[PATH_MAX];

struct bytes {
    unsigned char data[KERNEL_SIZE + 65536];
    size_t size;
};

struct fixture {
    struct bytes kernel, packed, initrd, manifest;
    char name[96]; /* service-boot-<digest> */
};

static struct fixture kit;
static uint32_t state = 1;

static uint32_t next_random(void)
{
    state ^= state << 13;
    state ^= state >> 17;
    state ^= state << 5;
    return state;
}

static void hex_digest(const unsigned char *data, size_t size, char text[65])
{
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256(data, (CC_LONG)size, digest);
    for (size_t i = 0; i < sizeof(digest); i++)
        snprintf(text + 2 * i, 3, "%02x", digest[i]);
}

static void pack(const struct bytes *plain, struct bytes *packed)
{
    z_stream stream = {
        .next_in = (Bytef *)(uintptr_t)plain->data, .avail_in = (uInt)plain->size,
        .next_out = packed->data, .avail_out = sizeof(packed->data),
    };
    REQUIRE(deflateInit2(&stream, 9, Z_DEFLATED, 16 + MAX_WBITS, 8,
                         Z_DEFAULT_STRATEGY) == Z_OK);
    REQUIRE(deflate(&stream, Z_FINISH) == Z_STREAM_END);
    packed->size = stream.total_out;
    deflateEnd(&stream);
}

/* The manifest of fixture's current contents, and the directory it names. */
static void seal(struct fixture *fixture)
{
    char kernel[65], initrd[65], digest[65];
    hex_digest(fixture->kernel.data, fixture->kernel.size, kernel);
    hex_digest(fixture->initrd.data, fixture->initrd.size, initrd);
    fixture->manifest.size = (size_t)snprintf(
        (char *)fixture->manifest.data, sizeof(fixture->manifest.data),
        "hamn-boot-kit 1\nrelease 6.8.0-139-generic\nkernel %zu %s\ninitrd %zu %s\n",
        fixture->kernel.size, kernel, fixture->initrd.size, initrd);
    hex_digest(fixture->manifest.data, fixture->manifest.size, digest);
    snprintf(fixture->name, sizeof(fixture->name), "service-boot-%s", digest);
}

static void make_fixture(struct fixture *fixture, uint32_t seed)
{
    uint32_t saved = state;
    state = seed;
    fixture->kernel.size = KERNEL_SIZE;
    /* Compressible, so that packed and plain sizes differ clearly. */
    for (size_t i = 0; i < KERNEL_SIZE; i++)
        fixture->kernel.data[i] = (unsigned char)(next_random() & 15);
    fixture->initrd.size = INITRD_SIZE;
    for (size_t i = 0; i < INITRD_SIZE; i++)
        fixture->initrd.data[i] = (unsigned char)next_random();
    pack(&fixture->kernel, &fixture->packed);
    seal(fixture);
    state = saved;
}

static struct stat status_of(const char *path)
{
    struct stat st;
    REQUIRE(lstat(path, &st) == 0);
    return st;
}

static void write_file(const char *path, const void *data, size_t size, mode_t mode)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, mode);
    REQUIRE(fd >= 0 && write(fd, data, size) == (ssize_t)size);
    REQUIRE(fchmod(fd, mode) == 0 && close(fd) == 0);
}

static int holds(const char *path, const struct bytes *expected)
{
    static unsigned char data[sizeof(((struct bytes *)0)->data) + 1];
    int fd = open(path, O_RDONLY | O_NOFOLLOW);
    if (fd < 0)
        return 0;
    size_t size = 0;
    ssize_t count;
    while ((count = read(fd, data + size, sizeof(data) - size)) > 0)
        size += (size_t)count;
    close(fd);
    return count == 0 && size == expected->size &&
           memcmp(data, expected->data, size) == 0;
}

static void remove_tree(const char *path)
{
    struct stat st;
    if (lstat(path, &st) != 0)
        return;
    if (S_ISDIR(st.st_mode)) {
        REQUIRE(chmod(path, 0700) == 0);
        DIR *directory = opendir(path);
        REQUIRE(directory);
        struct dirent *entry;
        while ((entry = readdir(directory))) {
            char child[PATH_MAX];
            if (!strcmp(entry->d_name, ".") || !strcmp(entry->d_name, ".."))
                continue;
            snprintf(child, sizeof(child), "%s/%s", path, entry->d_name);
            remove_tree(child);
        }
        closedir(directory);
        REQUIRE(rmdir(path) == 0);
    } else {
        REQUIRE(unlink(path) == 0);
    }
}

static void remove_home(void)
{
    if (*home)
        remove_tree(home);
}

static void make_home(void)
{
    const char *parent = getenv("TMPDIR");
    snprintf(home, sizeof(home), "%s/hamn-bootkit-XXXXXX",
             parent && *parent ? parent : "/tmp");
    if (!mkdtemp(home)) {
        perror(home);
        exit(1);
    }
    REQUIRE(setenv("HOME", home, 1) == 0);
}

static struct service_bootkit paths;

static enum service_bootkit_status prepare(void)
{
    enum service_bootkit_status status =
        service_bootkit_prepare(&paths, error, sizeof(error));
    /* The contract of every result: a reason and no paths, or the reverse. */
    REQUIRE((status == SERVICE_BOOTKIT_READY) == (error[0] == '\0'));
    REQUIRE((status == SERVICE_BOOTKIT_READY) == (paths.kernel[0] == '/'));
    REQUIRE((status == SERVICE_BOOTKIT_READY) == (paths.initrd[0] == '/'));
    REQUIRE(!strchr(error, '\n'));
    return status;
}

/* The paths just returned name private files with fixture's contents. */
static void require_kit(const struct fixture *fixture)
{
    char expected[PATH_MAX];
    snprintf(expected, sizeof(expected), "%s/.hamn/cache/%s", home, fixture->name);
    REQUIRE((status_of(expected).st_mode & 07777) == 0700);
    snprintf(expected, sizeof(expected), "%s/.hamn/cache/%s/kernel", home, fixture->name);
    REQUIRE(strcmp(paths.kernel, expected) == 0);
    snprintf(expected, sizeof(expected), "%s/.hamn/cache/%s/initrd", home, fixture->name);
    REQUIRE(strcmp(paths.initrd, expected) == 0);
    REQUIRE(holds(paths.kernel, &fixture->kernel) && holds(paths.initrd, &fixture->initrd));
    const char *files[] = { paths.kernel, paths.initrd };
    for (size_t i = 0; i < 2; i++) {
        struct stat st = status_of(files[i]);
        REQUIRE(S_ISREG(st.st_mode) && (st.st_mode & 07777) == 0600 && st.st_nlink == 1);
    }
}

#ifdef HAMN_TEST

static struct fixture other;

/* PATH_MAX strings below ~/.hamn/cache, from a rotating set. */
static const char *in_cache(const char *name)
{
    static char paths[8][PATH_MAX];
    static unsigned next;
    char *path = paths[next++ % 8];
    snprintf(path, PATH_MAX, "%s/.hamn/cache/%s", home, name);
    return path;
}

static const char *in_kit(const char *name)
{
    char relative[256];
    snprintf(relative, sizeof(relative), "%s/%s", kit.name, name);
    return in_cache(relative);
}

static void lock_name(char name[128])
{
    snprintf(name, 128, ".%s.lock", kit.name);
}

static int exists(const char *path)
{
    struct stat st;
    return lstat(path, &st) == 0;
}

/* An untouched ~/.hamn: absent. */
static void fresh(void)
{
    char root[PATH_MAX];
    snprintf(root, sizeof(root), "%s/.hamn", home);
    remove_tree(root);
}

static struct service_bootkit_sections sections_of(const struct fixture *fixture)
{
    return (struct service_bootkit_sections){
        .manifest = { fixture->manifest.data, fixture->manifest.size },
        .kernel = { fixture->packed.data, fixture->packed.size },
        .initrd = { fixture->initrd.data, fixture->initrd.size },
    };
}

/* Neither a partial file nor a wrong one has a name a caller could use. */
static void require_no_wrong_file(void)
{
    REQUIRE(!exists(in_kit("kernel")) || holds(in_kit("kernel"), &kit.kernel));
    REQUIRE(!exists(in_kit("initrd")) || holds(in_kit("initrd"), &kit.initrd));
}

static void require_no_stage(void)
{
    REQUIRE(!exists(in_kit("kernel.stage")) && !exists(in_kit("initrd.stage")));
}

/* The fault hook: counts steps, fails or kills at chosen ones. */
static int steps, fail_first, fail_second, fail_with, kill_at, log_fd = -1;

static int hook(const char *step)
{
    steps++;
    if (log_fd >= 0 && strcmp(step, "rename") == 0)
        REQUIRE(write(log_fd, "r", 1) == 1);
    if (steps == kill_at)
        kill(getpid(), SIGKILL);
    return steps == fail_first || steps == fail_second ? fail_with : 0;
}

static void reset_hook(void)
{
    steps = fail_first = fail_second = fail_with = kill_at = 0;
}

static void a_build_without_a_kit_is_named_and_creates_nothing(void)
{
    char root[PATH_MAX];
    fresh();
    REQUIRE(prepare() == SERVICE_BOOTKIT_ABSENT);
    REQUIRE(strstr(error, "without a boot kit"));
    snprintf(root, sizeof(root), "%s/.hamn", home);
    REQUIRE(!exists(root));
}

static void require_damaged(const struct service_bootkit_sections *sections)
{
    service_bootkit_test_sections(sections);
    REQUIRE(prepare() == SERVICE_BOOTKIT_DAMAGED);
    REQUIRE(strstr(error, "damaged"));
}

static void malformed_manifests_are_refused_before_the_cache_is_touched(void)
{
    static const char digest[] =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    static const char *forms[] = {
        "hamn-boot-kit 2\nrelease r\nkernel 1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nkernel 1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease \nkernel 1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease a b\nkernel 1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease ../r\nkernel 1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\ninitrd 1 %s\nkernel 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 0 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 01 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel -1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel  1 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 134217729 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 18446744073709551617 %s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %s\ninitrd 33554433 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %s0\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %s\ninitrd 1 A%s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %.63s\ninitrd 1 %s\n",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %s\ninitrd 1 %s",
        "hamn-boot-kit 1\nrelease r\nkernel 1 %s\ninitrd 1 %s\n\n",
        "hamn-boot-kit 1\r\nrelease r\nkernel 1 %s\ninitrd 1 %s\n",
        "\n", "x",
    };
    char root[PATH_MAX], text[1024];
    fresh();
    snprintf(root, sizeof(root), "%s/.hamn", home);
    struct service_bootkit_sections sections = sections_of(&kit);
    for (size_t i = 0; i < sizeof(forms) / sizeof(forms[0]); i++) {
        /* The formats above are this table's own. */
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wformat-nonliteral"
#pragma clang diagnostic ignored "-Wformat-security"
        int size = snprintf(text, sizeof(text), forms[i], digest, digest);
#pragma clang diagnostic pop
        sections.manifest.bytes = (const unsigned char *)text;
        sections.manifest.size = (size_t)size;
        require_damaged(&sections);
    }
    /* A NUL ends C strings, not the manifest; and every cut is noticed. */
    memcpy(text, kit.manifest.data, kit.manifest.size);
    text[kit.manifest.size] = '\0';
    sections.manifest.size = kit.manifest.size + 1;
    require_damaged(&sections);
    memset(text, 'a', sizeof(text));
    sections.manifest.size = 513;
    require_damaged(&sections);
    for (size_t size = 1; size < kit.manifest.size; size++) {
        sections.manifest = (struct service_bootkit_section){ kit.manifest.data, size };
        require_damaged(&sections);
    }
    /* A kit is whole or absent. */
    for (int missing = 0; missing < 3; missing++) {
        sections = sections_of(&kit);
        struct service_bootkit_section *each[] = {
            &sections.manifest, &sections.kernel, &sections.initrd,
        };
        *each[missing] = (struct service_bootkit_section){ NULL, 0 };
        require_damaged(&sections);
    }
    REQUIRE(!exists(root));
}

static void the_first_call_writes_the_kit_and_later_calls_only_read_it(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    fresh();
    reset_hook();
    service_bootkit_test_hook(hook);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&kit);
    require_no_stage();
    REQUIRE(steps > 0);
    struct stat kernel = status_of(paths.kernel), initrd = status_of(paths.initrd);
    reset_hook();
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    /* "mkdir" is asked before the directory is found to exist. */
    REQUIRE(steps == 1);
    REQUIRE(status_of(paths.kernel).st_ino == kernel.st_ino);
    REQUIRE(status_of(paths.initrd).st_ino == initrd.st_ino);
    /* Another build's kit is a second directory; the first one stays. */
    struct service_bootkit_sections others = sections_of(&other);
    service_bootkit_test_sections(&others);
    REQUIRE(strcmp(kit.name, other.name) != 0);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&other);
    service_bootkit_test_sections(&sections);
    reset_hook();
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY && steps == 1);
    require_kit(&kit);
    REQUIRE(status_of(paths.kernel).st_ino == kernel.st_ino);
    service_bootkit_test_hook(NULL);
}

enum damage { FLIP_FIRST, FLIP_LAST, FLIP_ANY, TRUNCATE, EMPTY, EXTEND, OPEN_MODE,
              NO_MODE, MISSING, DAMAGES };

static void damage(const char *path, enum damage how)
{
    struct stat st = status_of(path);
    int fd = open(path, O_RDWR);
    REQUIRE(fd >= 0);
    off_t at = how == FLIP_FIRST ? 0 : how == FLIP_LAST ? st.st_size - 1 :
        (off_t)(next_random() % (uint32_t)st.st_size);
    unsigned char byte;
    switch (how) {
    case FLIP_FIRST: case FLIP_LAST: case FLIP_ANY:
        REQUIRE(pread(fd, &byte, 1, at) == 1);
        byte ^= (unsigned char)(1u << (next_random() % 8));
        REQUIRE(pwrite(fd, &byte, 1, at) == 1);
        break;
    case TRUNCATE: REQUIRE(ftruncate(fd, st.st_size - 1) == 0); break;
    case EMPTY: REQUIRE(ftruncate(fd, 0) == 0); break;
    case EXTEND: REQUIRE(ftruncate(fd, st.st_size + 1) == 0); break;
    case OPEN_MODE: REQUIRE(fchmod(fd, 0666) == 0); break;
    case NO_MODE: REQUIRE(fchmod(fd, 0) == 0); break;
    case MISSING: REQUIRE(unlink(path) == 0); break;
    case DAMAGES: abort();
    }
    close(fd);
}

static void a_damaged_file_is_replaced_and_the_intact_one_kept(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    fresh();
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    const char *names[] = { "kernel", "initrd" };
    for (int file = 0; file < 2; file++) {
        for (int how = 0; how < DAMAGES; how++) {
            struct stat before = status_of(in_kit(names[file]));
            struct stat intact = status_of(in_kit(names[!file]));
            int reader = open(in_kit(names[file]), O_RDONLY);
            REQUIRE(reader >= 0);
            damage(in_kit(names[file]), (enum damage)how);
            REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
            require_kit(&kit);
            require_no_stage();
            /* Replaced by name: whoever has the old file open keeps it. */
            struct stat held;
            REQUIRE(fstat(reader, &held) == 0 && held.st_ino == before.st_ino);
            REQUIRE(status_of(in_kit(names[file])).st_ino != before.st_ino);
            REQUIRE(status_of(in_kit(names[!file])).st_ino == intact.st_ino);
            close(reader);
        }
    }
}

/* Sections that disagree with a well-formed manifest never reach a VM, and
 * do not disturb files that already match it. */
static void a_damaged_embedded_kit_publishes_nothing(void)
{
    static struct fixture bad;
    static struct bytes packed;
    struct service_bootkit_sections good = sections_of(&kit);
    for (int installed = 0; installed < 2; installed++) {
        for (int how = 0; how < 9; how++) {
            fresh();
            if (installed) {
                service_bootkit_test_sections(&good);
                REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
                damage(in_kit(how < 6 ? "kernel" : "initrd"), FLIP_ANY);
            }
            struct service_bootkit_sections sections = good;
            memcpy(&bad, &kit, sizeof(bad));
            switch (how) {
            case 0: bad.kernel.data[KERNEL_SIZE / 2] ^= 1; break;
            case 1: bad.kernel.size--; break;
            /* More output than the manifest allows, ending one block later. */
            case 2: bad.kernel.size += 65536; break;
            case 3: bad.kernel.size++; break;
            default: break;
            }
            if (how < 4) {
                pack(&bad.kernel, &packed);
                sections.kernel = (struct service_bootkit_section){ packed.data, packed.size };
            }
            if (how == 4)
                sections.kernel.size--;
            if (how == 5) {
                memcpy(&packed, &kit.packed, sizeof(packed));
                packed.data[packed.size++] = 0;
                sections.kernel = (struct service_bootkit_section){ packed.data, packed.size };
            }
            if (how == 6)
                sections.initrd.size--;
            if (how >= 7) {
                bad.initrd.data[how == 7 ? 0 : INITRD_SIZE - 1] ^= 0x80;
                sections.initrd.bytes = bad.initrd.data;
            }
            require_damaged(&sections);
            require_no_stage();
            if (!installed)
                require_no_wrong_file();
            service_bootkit_test_sections(&good);
            REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
            require_kit(&kit);
        }
    }
}

static void require_refused(const char *named)
{
    REQUIRE(prepare() == SERVICE_BOOTKIT_REFUSED);
    REQUIRE(strstr(error, named));
}

static void links_and_foreign_kinds_of_file_are_refused_and_left_alone(void)
{
    static const char precious[] = "outside the cache";
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    char outside[PATH_MAX], elsewhere[PATH_MAX], lock[128];
    snprintf(outside, sizeof(outside), "%s/outside", home);
    snprintf(elsewhere, sizeof(elsewhere), "%s/elsewhere", home);
    lock_name(lock);
    const char *names[] = { "kernel", "initrd" };
    for (int i = 0; i < 2; i++) {
        const char *name = names[i];
        const struct bytes *contents = i ? &kit.initrd : &kit.kernel;
        fresh();
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        /* Right contents behind a link are refused too. */
        write_file(outside, contents->data, contents->size, 0600);
        REQUIRE(unlink(in_kit(name)) == 0 && symlink(outside, in_kit(name)) == 0);
        require_refused(name);
        REQUIRE(S_ISLNK(status_of(in_kit(name)).st_mode) && holds(outside, contents));
        REQUIRE(unlink(in_kit(name)) == 0 && link(outside, in_kit(name)) == 0);
        require_refused(name);
        REQUIRE(status_of(outside).st_nlink == 2 && holds(outside, contents));
        REQUIRE(unlink(in_kit(name)) == 0 && mkfifo(in_kit(name), 0600) == 0);
        require_refused(name);
        REQUIRE(unlink(in_kit(name)) == 0 && mkdir(in_kit(name), 0700) == 0);
        require_refused(name);
        REQUIRE(rmdir(in_kit(name)) == 0);
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        require_kit(&kit);
        /* A link left at the stage name is removed, not written through. */
        char stage[32];
        snprintf(stage, sizeof(stage), "%s.stage", name);
        write_file(outside, precious, sizeof(precious), 0600);
        REQUIRE(unlink(in_kit(name)) == 0 && symlink(outside, in_kit(stage)) == 0);
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        require_kit(&kit);
        require_no_stage();
        REQUIRE(status_of(outside).st_size == sizeof(precious));
        REQUIRE(unlink(outside) == 0);
    }
    /* The kit's directory. */
    fresh();
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    REQUIRE(chmod(in_cache(kit.name), 0750) == 0);
    require_refused(kit.name);
    REQUIRE(chmod(in_cache(kit.name), 0700) == 0);
    REQUIRE(rename(in_cache(kit.name), elsewhere) == 0);
    REQUIRE(symlink(elsewhere, in_cache(kit.name)) == 0);
    require_refused(kit.name);
    REQUIRE(unlink(in_cache(kit.name)) == 0);
    write_file(in_cache(kit.name), "", 0, 0600);
    require_refused(kit.name);
    REQUIRE(unlink(in_cache(kit.name)) == 0);
    REQUIRE(rename(elsewhere, in_cache(kit.name)) == 0);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    /* The lock. */
    write_file(outside, precious, sizeof(precious), 0600);
    REQUIRE(unlink(in_cache(lock)) == 0 && symlink(outside, in_cache(lock)) == 0);
    require_refused(lock);
    REQUIRE(unlink(in_cache(lock)) == 0 && link(outside, in_cache(lock)) == 0);
    require_refused(lock);
    REQUIRE(unlink(in_cache(lock)) == 0 && mkfifo(in_cache(lock), 0600) == 0);
    require_refused(lock);
    REQUIRE(unlink(in_cache(lock)) == 0);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    REQUIRE(unlink(outside) == 0);
    /* The cache directory, and ~/.hamn. */
    char cache[PATH_MAX], root[PATH_MAX];
    snprintf(cache, sizeof(cache), "%s/.hamn/cache", home);
    snprintf(root, sizeof(root), "%s/.hamn", home);
    REQUIRE(chmod(cache, 0777) == 0);
    require_refused("cache");
    REQUIRE(chmod(cache, 0755) == 0);
    REQUIRE(rename(cache, elsewhere) == 0 && symlink(elsewhere, cache) == 0);
    require_refused("cache");
    REQUIRE(unlink(cache) == 0);
    write_file(cache, "", 0, 0600);
    require_refused("cache");
    REQUIRE(unlink(cache) == 0 && rename(elsewhere, cache) == 0);
    REQUIRE(rename(root, elsewhere) == 0 && symlink(elsewhere, root) == 0);
    require_refused("~/.hamn");
    REQUIRE(unlink(root) == 0 && rename(elsewhere, root) == 0);
    REQUIRE(unsetenv("HOME") == 0);
    require_refused("HOME");
    REQUIRE(setenv("HOME", home, 1) == 0);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&kit);
}

/* How many steps that can fail a call takes from an absent ~/.hamn. */
static int count_steps(void)
{
    fresh();
    reset_hook();
    service_bootkit_test_hook(hook);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    service_bootkit_test_hook(NULL);
    /* mkdir and its sync; open, blocks, fsync, rename, fsync for two files. */
    REQUIRE(steps == 2 + 2 * 4 + (KERNEL_SIZE + 65535) / 65536 +
                         (INITRD_SIZE + 65535) / 65536);
    return steps;
}

static void every_failed_step_is_reported_and_repaired_by_the_next_call(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    const int errors[] = { ENOSPC, EIO };
    int total = count_steps();
    for (int step = 1; step <= total; step++) {
        fresh();
        reset_hook();
        fail_first = step;
        fail_with = errors[step % 2];
        service_bootkit_test_hook(hook);
        REQUIRE(prepare() == SERVICE_BOOTKIT_FAILED);
        REQUIRE(strstr(error, strerror(fail_with)));
        require_no_wrong_file();
        require_no_stage();
        /* The recovery fails too, at each step it would take. */
        for (int second = 1;; second++) {
            reset_hook();
            fail_second = second;
            fail_with = ENOSPC;
            enum service_bootkit_status status = prepare();
            require_no_wrong_file();
            require_no_stage();
            if (status == SERVICE_BOOTKIT_READY)
                break;
            REQUIRE(status == SERVICE_BOOTKIT_FAILED && second <= total);
        }
        service_bootkit_test_hook(NULL);
        require_kit(&kit);
    }
}

static void a_process_killed_at_any_step_leaves_a_repairable_cache(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    int total = count_steps();
    for (int step = 1; step <= total; step++) {
        fresh();
        pid_t child = fork();
        REQUIRE(child >= 0);
        if (child == 0) {
            reset_hook();
            kill_at = step;
            service_bootkit_test_hook(hook);
            prepare();
            _exit(1);
        }
        int status;
        REQUIRE(waitpid(child, &status, 0) == child);
        REQUIRE(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
        require_no_wrong_file();
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        require_kit(&kit);
        require_no_stage();
    }
}

static void concurrent_calls_write_each_file_once(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    char log[PATH_MAX];
    snprintf(log, sizeof(log), "%s/renames", home);
    for (int damaged = 0; damaged < 2; damaged++) {
        fresh();
        if (damaged) {
            REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
            damage(in_kit("kernel"), FLIP_ANY);
        }
        write_file(log, "", 0, 0600);
        int gate[2];
        pid_t children[4];
        REQUIRE(pipe(gate) == 0);
        for (int i = 0; i < 4; i++) {
            children[i] = fork();
            REQUIRE(children[i] >= 0);
            if (children[i] == 0) {
                char byte;
                close(gate[1]);
                log_fd = open(log, O_WRONLY | O_APPEND);
                reset_hook();
                service_bootkit_test_hook(hook);
                /* All wait here until the parent closes the gate. */
                if (log_fd < 0 || read(gate[0], &byte, 1) != 0)
                    _exit(1);
                if (prepare() != SERVICE_BOOTKIT_READY) {
                    fprintf(stderr, "concurrent call: %s\n", error);
                    _exit(1);
                }
                require_kit(&kit);
                _exit(0);
            }
        }
        close(gate[0]);
        close(gate[1]);
        for (int i = 0; i < 4; i++) {
            int status;
            REQUIRE(waitpid(children[i], &status, 0) == children[i]);
            REQUIRE(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        }
        REQUIRE(status_of(log).st_size == (damaged ? 1 : 2));
        REQUIRE(unlink(log) == 0);
    }
}

static void a_held_lock_ends_in_busy(void)
{
    struct service_bootkit_sections sections = sections_of(&kit);
    service_bootkit_test_sections(&sections);
    char lock[128];
    lock_name(lock);
    fresh();
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    damage(in_kit("kernel"), MISSING);
    int fd = open(in_cache(lock), O_RDWR);
    REQUIRE(fd >= 0 && flock(fd, LOCK_EX) == 0);
    service_bootkit_test_lock_deadline(30);
    REQUIRE(prepare() == SERVICE_BOOTKIT_BUSY);
    REQUIRE(!exists(in_kit("kernel")));
    service_bootkit_test_lock_deadline(60000);
    close(fd);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&kit);
}

/* A service that wakes: its answer, and whether the kit's lock was held when
 * it was asked, so that a later wake has to wait. */
struct waking {
    int answer, asked;
};

static int is_waking(void *context)
{
    struct waking *waking = context;
    char lock[160];
    snprintf(lock, sizeof(lock), ".%s.lock", other.name);
    int fd = open(in_cache(lock), O_RDWR);
    REQUIRE(fd >= 0 && flock(fd, LOCK_EX | LOCK_NB) != 0 &&
            errno == EWOULDBLOCK);
    close(fd);
    waking->asked++;
    return waking->answer;
}

static void only_unused_kits_of_other_builds_are_swept(void)
{
    struct service_bootkit_sections one = sections_of(&kit),
                                    two = sections_of(&other);
    struct waking waking = { 0 };
    char lock[160], kernel[160];
    fresh();
    /* No cache, nothing to sweep, nothing made. */
    service_bootkit_test_sections(&one);
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(!exists(in_cache("")) && waking.asked == 0);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(waking.asked == 0);
    service_bootkit_test_sections(&two);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    service_bootkit_test_sections(&one);
    snprintf(kernel, sizeof(kernel), "%s/kernel", other.name);
    snprintf(lock, sizeof(lock), ".%s.lock", other.name);
    /* What only looks like a kit. */
    char odd[160];
    snprintf(odd, sizeof(odd), "%s0", other.name);
    REQUIRE(mkdir(in_cache(odd), 0700) == 0);
    REQUIRE(mkdir(in_cache("service-boot-notes"), 0700) == 0);
    snprintf(odd, sizeof(odd), "service-boot-%064d", 0);
    REQUIRE(symlink(in_cache(kit.name), in_cache(odd)) == 0);

    waking.answer = 1;
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(waking.asked == 1 && exists(in_cache(kernel)));
    waking.answer = 0;
    int held = open(in_cache(lock), O_RDWR);
    REQUIRE(held >= 0 && flock(held, LOCK_EX) == 0);
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(waking.asked == 1 && exists(in_cache(kernel)));
    close(held);
    /* A build without a kit does not know which one counts. */
    struct service_bootkit_sections none = { 0 };
    service_bootkit_test_sections(&none);
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(waking.asked == 1 && exists(in_cache(kernel)));

    service_bootkit_test_sections(&one);
    service_bootkit_sweep(is_waking, &waking);
    REQUIRE(waking.asked == 2 && !exists(in_cache(other.name)));
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&kit);
    REQUIRE(exists(in_cache(odd)) && exists(in_cache("service-boot-notes")));
    snprintf(odd, sizeof(odd), "%s0", other.name);
    REQUIRE(exists(in_cache(odd)));
    /* The other build makes its kit again. */
    service_bootkit_test_sections(&two);
    REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
    require_kit(&other);
}

/* Whatever the embedded bytes become, READY means the original contents. */
static void random_damage_to_the_embedded_kit_is_never_accepted(uint32_t seed)
{
    static struct bytes manifest, packed, initrd;
    state = seed;
    for (int round = 0; round < 400; round++) {
        memcpy(&manifest, &kit.manifest, sizeof(manifest));
        memcpy(&packed, &kit.packed, sizeof(packed));
        memcpy(&initrd, &kit.initrd, sizeof(initrd));
        struct bytes *targets[] = { &manifest, &packed, &packed, &initrd };
        struct bytes *target = targets[next_random() % 4];
        if (next_random() % 4 == 0)
            target->size = next_random() % target->size;
        else
            for (uint32_t i = next_random() % 4 + 1; i; i--)
                target->data[next_random() % target->size] = (unsigned char)next_random();
        int changed = target->size != (target == &manifest ? kit.manifest.size :
                                       target == &packed ? kit.packed.size : kit.initrd.size) ||
            memcmp(manifest.data, kit.manifest.data, kit.manifest.size) ||
            memcmp(packed.data, kit.packed.data, kit.packed.size) ||
            memcmp(initrd.data, kit.initrd.data, kit.initrd.size);
        struct service_bootkit_sections sections = {
            { manifest.data, manifest.size }, { packed.data, packed.size },
            { initrd.data, initrd.size },
        };
        fresh();
        service_bootkit_test_sections(&sections);
        enum service_bootkit_status status = prepare();
        if (status == SERVICE_BOOTKIT_READY)
            /* The gzip header has bytes that do not affect the contents, and
             * the manifest a release name; both files still are the kit's. */
            REQUIRE(holds(paths.kernel, &kit.kernel) && holds(paths.initrd, &kit.initrd));
        else
            REQUIRE(changed && status == SERVICE_BOOTKIT_DAMAGED);
    }
}

#endif

static void write_sections(const char *directory)
{
    char path[PATH_MAX];
    const struct { const char *name; const struct bytes *bytes; } files[] = {
        { "manifest", &kit.manifest }, { "kernel.gz", &kit.packed }, { "initrd", &kit.initrd },
    };
    REQUIRE(mkdir(directory, 0755) == 0 || errno == EEXIST);
    for (size_t i = 0; i < sizeof(files) / sizeof(files[0]); i++) {
        snprintf(path, sizeof(path), "%s/%s", directory, files[i].name);
        write_file(path, files[i].bytes->data, files[i].bytes->size, 0644);
    }
}

int main(int argc, char **argv)
{
    make_fixture(&kit, 0x48414d4e);
    if (argc == 3 && strcmp(argv[1], "--write") == 0) {
        write_sections(argv[2]);
        return 0;
    }
    /* Bounds every wait on a child or a lock; generous for a loaded host. */
    alarm(240);
    make_home();
    atexit(remove_home);
    if (argc == 2 && strcmp(argv[1], "--embedded") == 0) {
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        require_kit(&kit);
        REQUIRE(prepare() == SERVICE_BOOTKIT_READY);
        puts("PASS: the boot kit linked into an executable is found and prepared");
        return 0;
    }
#ifdef HAMN_TEST
    uint32_t seed = argc == 2 ? (uint32_t)strtoul(argv[1], NULL, 0) :
        (uint32_t)time(NULL) ^ (uint32_t)getpid();
    if (seed == 0)
        seed = 1;
    printf("test_service_bootkit seed %u\n", seed);
    fflush(stdout);
    state = seed;
    make_fixture(&other, 0x6b697432);
    a_build_without_a_kit_is_named_and_creates_nothing();
    malformed_manifests_are_refused_before_the_cache_is_touched();
    the_first_call_writes_the_kit_and_later_calls_only_read_it();
    a_damaged_file_is_replaced_and_the_intact_one_kept();
    a_damaged_embedded_kit_publishes_nothing();
    links_and_foreign_kinds_of_file_are_refused_and_left_alone();
    every_failed_step_is_reported_and_repaired_by_the_next_call();
    a_process_killed_at_any_step_leaves_a_repairable_cache();
    concurrent_calls_write_each_file_once();
    a_held_lock_ends_in_busy();
    only_unused_kits_of_other_builds_are_swept();
    random_damage_to_the_embedded_kit_is_never_accepted(seed);
    puts("PASS: boot kit digests, damage repair, refusals, faults, crashes and concurrency");
    return 0;
#else
    fprintf(stderr, "usage: %s --write DIR | --embedded\n", argv[0]);
    return 2;
#endif
}
