/* The Virtualization.framework configuration that vz_config.m builds for a
 * VM (host/vz/vz_config.m): its disk attachments read back through the
 * framework's own properties. The main disk is writable, host-cached and
 * fully synchronized; the seed ISO is read-only. The guest console is
 * attached only for a descriptor the spec names: a zero-initialized spec has
 * none. Only a VM that boots its own kernel gets a vsock device, a data disk
 * and a second console: a Docker VM must have no such way in. No VM is started,
 * so this runs without the virtualization entitlement. */
#import <Foundation/Foundation.h>
#import <Virtualization/Virtualization.h>

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#include "vz/vz_shim.h"

/* Defined in vz_config.m; vz_shim.m declares it the same way. */
VZVirtualMachineConfiguration *hamn_vz_build_config(const vz_vm_spec *spec,
                                                    NSError **outErr);

static void fail(const char *format, ...) __attribute__((format(printf, 1, 2), noreturn));

static void fail(const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    fputs("FAIL: ", stderr);
    vfprintf(stderr, format, arguments);
    fputc('\n', stderr);
    va_end(arguments);
    exit(1);
}

#define REQUIRE(condition, ...) \
    do { \
        if (!(condition)) \
            fail(__VA_ARGS__); \
    } while (0)

static void make_file(const char *path, off_t size)
{
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    REQUIRE(fd >= 0, "create %s", path);
    REQUIRE(ftruncate(fd, size) == 0, "size %s", path);
    REQUIRE(close(fd) == 0, "close %s", path);
}

static VZDiskImageStorageDeviceAttachment *disk_at(VZVirtualMachineConfiguration *cfg,
                                                   NSUInteger index)
{
    REQUIRE(index < cfg.storageDevices.count, "no storage device %lu",
            (unsigned long)index);
    VZStorageDeviceConfiguration *device = cfg.storageDevices[index];
    REQUIRE([device isKindOfClass:[VZVirtioBlockDeviceConfiguration class]],
            "storage device %lu is not virtio-blk", (unsigned long)index);
    REQUIRE([device.attachment isKindOfClass:[VZDiskImageStorageDeviceAttachment class]],
            "storage device %lu is not a disk image", (unsigned long)index);
    return (VZDiskImageStorageDeviceAttachment *)device.attachment;
}

static void main_disk_is_cached_and_fully_synchronized(const char *dir)
{
    char disk[PATH_MAX], seed[PATH_MAX], efi[PATH_MAX];
    snprintf(disk, sizeof(disk), "%s/disk.img", dir);
    snprintf(seed, sizeof(seed), "%s/seed.iso", dir);
    snprintf(efi, sizeof(efi), "%s/efi-vars.bin", dir);
    make_file(disk, 64 << 20);
    make_file(seed, 1 << 20);

    vz_vm_spec spec;
    memset(&spec, 0, sizeof(spec));
    spec.cpus = 1;
    spec.mem_bytes = 512ull << 20;
    spec.disk_img = disk;
    spec.seed_iso = seed;
    spec.efi_vars = efi;

    NSError *error = nil;
    VZVirtualMachineConfiguration *cfg = hamn_vz_build_config(&spec, &error);
    REQUIRE(cfg != nil, "build config: %s",
            error.localizedDescription.UTF8String ?: "no error");
    REQUIRE(cfg.storageDevices.count == 2, "expected main disk and seed, got %lu",
            (unsigned long)cfg.storageDevices.count);

    VZDiskImageStorageDeviceAttachment *main_disk = disk_at(cfg, 0);
    REQUIRE([main_disk.URL.path isEqualToString:@(disk)], "main disk is %s",
            main_disk.URL.path.UTF8String);
    REQUIRE(!main_disk.readOnly, "main disk is read-only");
    REQUIRE(main_disk.cachingMode == VZDiskImageCachingModeCached,
            "main disk caching mode %ld, expected Cached (%ld)",
            (long)main_disk.cachingMode, (long)VZDiskImageCachingModeCached);
    REQUIRE(main_disk.synchronizationMode == VZDiskImageSynchronizationModeFull,
            "main disk synchronization mode %ld, expected Full (%ld)",
            (long)main_disk.synchronizationMode,
            (long)VZDiskImageSynchronizationModeFull);

    VZDiskImageStorageDeviceAttachment *seed_disk = disk_at(cfg, 1);
    REQUIRE([seed_disk.URL.path isEqualToString:@(seed)], "seed is %s",
            seed_disk.URL.path.UTF8String);
    REQUIRE(seed_disk.readOnly, "seed ISO is writable");
}

/* serial_fd 0 is "no console": a zeroed spec must not attach stdin. A pipe's
 * write end becomes the one virtio console, through a duplicate. */
static void serial_console_is_attached_only_for_a_descriptor(const char *dir)
{
    char disk[PATH_MAX], efi[PATH_MAX];
    snprintf(disk, sizeof(disk), "%s/disk.img", dir);
    snprintf(efi, sizeof(efi), "%s/efi-vars.bin", dir);
    make_file(disk, 64 << 20);

    vz_vm_spec spec;
    memset(&spec, 0, sizeof(spec));
    spec.cpus = 1;
    spec.mem_bytes = 512ull << 20;
    spec.disk_img = disk;
    spec.efi_vars = efi;
    NSError *error = nil;
    VZVirtualMachineConfiguration *cfg = hamn_vz_build_config(&spec, &error);
    REQUIRE(cfg != nil, "build config: %s",
            error.localizedDescription.UTF8String ?: "no error");
    REQUIRE(cfg.serialPorts.count == 0,
            "a zeroed spec attached %lu serial ports",
            (unsigned long)cfg.serialPorts.count);

    int pipe_fds[2];
    REQUIRE(pipe(pipe_fds) == 0, "pipe: %s", strerror(errno));
    spec.serial_fd = pipe_fds[1];
    cfg = hamn_vz_build_config(&spec, &error);
    REQUIRE(cfg != nil, "build config with a console: %s",
            error.localizedDescription.UTF8String ?: "no error");
    REQUIRE(cfg.serialPorts.count == 1, "expected one serial port, got %lu",
            (unsigned long)cfg.serialPorts.count);
    VZSerialPortConfiguration *port = cfg.serialPorts[0];
    REQUIRE([port isKindOfClass:[VZVirtioConsoleDeviceSerialPortConfiguration class]],
            "the console is not a virtio console");
    REQUIRE([port.attachment isKindOfClass:[VZFileHandleSerialPortAttachment class]],
            "the console is not attached to a file handle");
    VZFileHandleSerialPortAttachment *attachment =
        (VZFileHandleSerialPortAttachment *)port.attachment;
    int attached = attachment.fileHandleForWriting.fileDescriptor;
    REQUIRE(attached != pipe_fds[1] && attached > STDERR_FILENO,
            "the console uses descriptor %d, not a duplicate of %d", attached,
            pipe_fds[1]);
    /* The caller keeps its own descriptor. */
    REQUIRE(close(pipe_fds[1]) == 0 && close(pipe_fds[0]) == 0,
            "the caller's console descriptors must stay open");
}

static int console_descriptor(VZSerialPortConfiguration *port)
{
    REQUIRE([port isKindOfClass:[VZVirtioConsoleDeviceSerialPortConfiguration class]] &&
                [port.attachment isKindOfClass:[VZFileHandleSerialPortAttachment class]],
            "a console is not a virtio console on a file handle");
    return ((VZFileHandleSerialPortAttachment *)port.attachment)
        .fileHandleForWriting.fileDescriptor;
}

static int same_pipe(int a, int b)
{
    struct stat first, second;
    return fstat(a, &first) == 0 && fstat(b, &second) == 0 &&
           first.st_dev == second.st_dev && first.st_ino == second.st_ino;
}

static void only_a_vm_with_its_own_kernel_has_service_devices(const char *dir)
{
    char disk[PATH_MAX], data[PATH_MAX], efi[PATH_MAX], kernel[PATH_MAX],
        initrd[PATH_MAX];
    snprintf(disk, sizeof(disk), "%s/disk.img", dir);
    snprintf(data, sizeof(data), "%s/data.img", dir);
    snprintf(efi, sizeof(efi), "%s/efi-vars.bin", dir);
    snprintf(kernel, sizeof(kernel), "%s/kernel", dir);
    snprintf(initrd, sizeof(initrd), "%s/initrd", dir);
    make_file(disk, 64 << 20);
    make_file(data, 32 << 20);
    make_file(kernel, 1 << 20);
    make_file(initrd, 1 << 20);

    /* The Docker VM, as cmd_vmrun.c fills its spec. */
    vz_vm_spec docker = { .cpus = 1, .mem_bytes = 512ull << 20,
                          .disk_img = disk, .efi_vars = efi };
    int console[2], output[2];
    REQUIRE(pipe(console) == 0 && pipe(output) == 0, "pipe: %s",
            strerror(errno));
    docker.serial_fd = console[1];
    NSError *error = nil;
    VZVirtualMachineConfiguration *cfg = hamn_vz_build_config(&docker, &error);
    REQUIRE(cfg != nil, "build the Docker configuration: %s",
            error.localizedDescription.UTF8String ?: "no error");
    REQUIRE(cfg.socketDevices.count == 0,
            "a Docker VM has %lu socket devices",
            (unsigned long)cfg.socketDevices.count);
    REQUIRE([cfg.bootLoader isKindOfClass:[VZEFIBootLoader class]],
            "a Docker VM does not boot through EFI");
    REQUIRE(cfg.memoryBalloonDevices.count == 1 &&
                cfg.entropyDevices.count == 1 && cfg.serialPorts.count == 1 &&
                cfg.storageDevices.count == 1 && cfg.networkDevices.count == 1,
            "a Docker VM's devices have changed");

    vz_vm_spec service = { .cpus = 1, .mem_bytes = 256ull << 20,
                           .disk_img = disk, .data_img = data,
                           .kernel = kernel, .initrd = initrd,
                           .serial_fd = console[1], .output_fd = output[1],
                           .mac_addr = "5a:94:ef:e4:0c:e5" };
    cfg = hamn_vz_build_config(&service, &error);
    REQUIRE(cfg != nil, "build a service configuration: %s",
            error.localizedDescription.UTF8String ?: "no error");
    REQUIRE([cfg.bootLoader isKindOfClass:[VZLinuxBootLoader class]],
            "a service VM does not boot its kernel");
    VZLinuxBootLoader *loader = (VZLinuxBootLoader *)cfg.bootLoader;
    REQUIRE([loader.kernelURL.path isEqualToString:@(kernel)] &&
                [loader.initialRamdiskURL.path isEqualToString:@(initrd)],
            "wrong kernel or initial RAM disk");
    REQUIRE([loader.commandLine isEqualToString:
                @"console=hvc0 quiet loglevel=4 oops=panic panic=0 "
                 "rdinit=/init"],
            "command line: %s", loader.commandLine.UTF8String);
    REQUIRE(cfg.storageDevices.count == 2, "expected the root and data disk");
    REQUIRE([disk_at(cfg, 0).URL.path isEqualToString:@(disk)] &&
                [disk_at(cfg, 1).URL.path isEqualToString:@(data)],
            "vda must be the root disk and vdb the data disk");
    for (NSUInteger i = 0; i < 2; i++)
        REQUIRE(!disk_at(cfg, i).readOnly &&
                    disk_at(cfg, i).cachingMode ==
                        VZDiskImageCachingModeCached &&
                    disk_at(cfg, i).synchronizationMode ==
                        VZDiskImageSynchronizationModeFull,
                "disk %lu is not writable, cached and fully synchronized",
                (unsigned long)i);
    REQUIRE(cfg.serialPorts.count == 2, "expected hvc0 and hvc1");
    REQUIRE(same_pipe(console_descriptor(cfg.serialPorts[0]), console[1]) &&
                same_pipe(console_descriptor(cfg.serialPorts[1]), output[1]),
            "hvc0 must be the console and hvc1 the service's output");
    REQUIRE(cfg.socketDevices.count == 1 &&
                [cfg.socketDevices[0] isKindOfClass:
                    [VZVirtioSocketDeviceConfiguration class]],
            "a service VM needs one vsock device");
    REQUIRE(cfg.entropyDevices.count == 1 && cfg.networkDevices.count == 1 &&
                cfg.memoryBalloonDevices.count == 0,
            "wrong devices of a service VM");

    service.data_img = NULL;
    service.output_fd = 0;
    cfg = hamn_vz_build_config(&service, &error);
    REQUIRE(cfg != nil && cfg.storageDevices.count == 1 &&
                cfg.serialPorts.count == 1 && cfg.socketDevices.count == 1,
            "a data disk and hvc1 must be optional");

    vz_vm_spec wrong[6] = { docker, docker, docker, service, service, service };
    wrong[0].data_img = data;
    wrong[1].output_fd = output[1];
    wrong[2].initrd = initrd;
    wrong[3].initrd = NULL;
    wrong[4].seed_iso = data; /* would be vdb */
    wrong[5].serial_fd = 0;   /* hvc1 would be hvc0 */
    wrong[5].output_fd = output[1];
    for (int i = 0; i < 6; i++) {
        error = nil;
        REQUIRE(hamn_vz_build_config(&wrong[i], &error) == nil && error,
                "wrong specification %d was accepted", i);
    }
    REQUIRE(close(console[0]) == 0 && close(console[1]) == 0 &&
                close(output[0]) == 0 && close(output[1]) == 0,
            "the caller's descriptors must stay open");
}

static char test_dir[] = "/tmp/hamn-vz-config-XXXXXX";

/* Runs on every exit, failures included; a file the test never created is
 * not an error. */
static void remove_dir(void)
{
    const char *names[] = {"disk.img", "seed.iso", "efi-vars.bin", "data.img",
                           "kernel", "initrd"};
    for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
        char path[PATH_MAX];
        snprintf(path, sizeof(path), "%s/%s", test_dir, names[i]);
        if (unlink(path) != 0 && errno != ENOENT)
            fprintf(stderr, "cannot remove %s: %s\n", path, strerror(errno));
    }
    if (rmdir(test_dir) != 0)
        fprintf(stderr, "cannot remove %s: %s\n", test_dir, strerror(errno));
}

int main(void)
{
    @autoreleasepool {
        REQUIRE(mkdtemp(test_dir) != NULL, "mkdtemp");
        REQUIRE(atexit(remove_dir) == 0, "atexit");
        main_disk_is_cached_and_fully_synchronized(test_dir);
        serial_console_is_attached_only_for_a_descriptor(test_dir);
        only_a_vm_with_its_own_kernel_has_service_devices(test_dir);
    }
    puts("vz disk config: ok");
    return 0;
}
