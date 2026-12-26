#import <Foundation/Foundation.h>
#import <Virtualization/Virtualization.h>

#include <fcntl.h>
#include <unistd.h>

#include "vz/vz_shim.h"

static NSError *mk_err(NSString *msg)
{
    return [NSError errorWithDomain:@"dev.hamn"
                               code:1
                           userInfo:@{NSLocalizedDescriptionKey : msg}];
}

static VZEFIBootLoader *make_bootloader(const vz_vm_spec *spec,
                                        NSError **outErr)
{
    VZEFIBootLoader *efi = [[VZEFIBootLoader alloc] init];
    NSURL *url = [NSURL fileURLWithPath:@(spec->efi_vars)];
    VZEFIVariableStore *vs;

    if ([[NSFileManager defaultManager] fileExistsAtPath:@(spec->efi_vars)]) {
        vs = [[VZEFIVariableStore alloc] initWithURL:url];
    } else {
        vs = [[VZEFIVariableStore alloc]
            initCreatingVariableStoreAtURL:url
                                   options:0
                                     error:outErr];
        if (!vs)
            return nil;
    }
    efi.variableStore = vs;
    return efi;
}

static VZLinuxBootLoader *make_kernel_loader(const vz_vm_spec *spec,
                                             NSError **outErr)
{
    if (!spec->initrd || spec->seed_iso) {
        *outErr = mk_err(@"a kernel needs an initial RAM disk and no seed");
        return nil;
    }
    VZLinuxBootLoader *loader = [[VZLinuxBootLoader alloc]
        initWithKernelURL:[NSURL fileURLWithPath:@(spec->kernel)]];
    loader.initialRamdiskURL = [NSURL fileURLWithPath:@(spec->initrd)];
    loader.commandLine = @VZ_KERNEL_COMMAND_LINE;
    return loader;
}

static VZGenericPlatformConfiguration *make_platform(const vz_vm_spec *spec,
                                                     NSError **outErr)
{
    VZGenericPlatformConfiguration *platform =
        [[VZGenericPlatformConfiguration alloc] init];

    if (spec->nested_virtualization) {
        if (@available(macOS 15.0, *)) {
            if (![VZGenericPlatformConfiguration
                    isNestedVirtualizationSupported]) {
                *outErr = mk_err(@"nested virtualization requires an Apple silicon Mac with M3 or later");
                return nil;
            }
            platform.nestedVirtualizationEnabled = YES;
        } else {
            *outErr = mk_err(@"nested virtualization requires macOS 15 or later");
            return nil;
        }
    }

    if (!spec->machine_id_file)
        return platform; /* 비영속 식별자 (테스트 부팅용) */

    NSString *path = @(spec->machine_id_file);
    if ([[NSFileManager defaultManager] fileExistsAtPath:path]) {
        NSData *data = [NSData dataWithContentsOfFile:path];
        VZGenericMachineIdentifier *mid = [[VZGenericMachineIdentifier alloc]
            initWithDataRepresentation:data];
        if (!mid) {
            *outErr = mk_err(@"corrupt machine identifier file");
            return nil;
        }
        platform.machineIdentifier = mid;
    } else {
        VZGenericMachineIdentifier *mid =
            [[VZGenericMachineIdentifier alloc] init];
        if (![mid.dataRepresentation writeToFile:path atomically:YES]) {
            *outErr = mk_err(@"cannot persist machine identifier");
            return nil;
        }
        platform.machineIdentifier = mid;
    }
    return platform;
}

/*
 * Disk images are attached with host caching on and full synchronization.
 *
 * The plain initializer picks VZDiskImageCachingModeAutomatic, which has
 * corrupted Linux ext4/btrfs guests on virtio-blk under sustained mixed I/O
 * (utmapp/UTM#4840; Lima pins Cached for the same reason). In a Hamn guest
 * that damage shows up as an ext4 error on the root filesystem and EIO from
 * the containerd content store. Full synchronization is what the plain
 * initializer already used: data the guest flushes is not lost on a host
 * panic or power loss, so the journal survives a forced stop.
 */
static VZVirtioBlockDeviceConfiguration *make_disk(const char *path,
                                                   BOOL readOnly,
                                                   NSError **outErr)
{
    VZDiskImageStorageDeviceAttachment *att =
        [[VZDiskImageStorageDeviceAttachment alloc]
                    initWithURL:[NSURL fileURLWithPath:@(path)]
                       readOnly:readOnly
                    cachingMode:VZDiskImageCachingModeCached
            synchronizationMode:VZDiskImageSynchronizationModeFull
                          error:outErr];
    if (!att)
        return nil;
    return [[VZVirtioBlockDeviceConfiguration alloc] initWithAttachment:att];
}

/* A guest console (hvc0, hvc1) → the caller's descriptor (a console relay). */
static VZVirtioConsoleDeviceSerialPortConfiguration *make_serial(int caller_fd,
                                                                 NSError **outErr)
{
    int fd = fcntl(caller_fd, F_DUPFD_CLOEXEC, 0);
    if (fd < 0) {
        *outErr = mk_err(@"cannot duplicate the serial console descriptor");
        return nil;
    }
    NSFileHandle *wh = [[NSFileHandle alloc] initWithFileDescriptor:fd
                                                     closeOnDealloc:YES];
    VZFileHandleSerialPortAttachment *spa =
        [[VZFileHandleSerialPortAttachment alloc]
            initWithFileHandleForReading:nil
                    fileHandleForWriting:wh];
    VZVirtioConsoleDeviceSerialPortConfiguration *serial =
        [[VZVirtioConsoleDeviceSerialPortConfiguration alloc] init];
    serial.attachment = spa;
    return serial;
}

/* What only a VM with its own kernel has: the data disk, the second console
 * and the vsock device, over which the host talks to its init. It has no
 * balloon, which nothing would use. */
static BOOL add_service_devices(VZVirtualMachineConfiguration *cfg,
                                const vz_vm_spec *spec, NSError **outErr)
{
    if (spec->data_img) {
        VZVirtioBlockDeviceConfiguration *data =
            make_disk(spec->data_img, NO, outErr);
        if (!data)
            return NO;
        cfg.storageDevices =
            [cfg.storageDevices arrayByAddingObject:data];
    }
    if (spec->output_fd > 0) {
        VZVirtioConsoleDeviceSerialPortConfiguration *output =
            make_serial(spec->output_fd, outErr);
        if (!output)
            return NO;
        cfg.serialPorts = [cfg.serialPorts arrayByAddingObject:output];
    }
    cfg.socketDevices =
        @[ [[VZVirtioSocketDeviceConfiguration alloc] init] ];
    return YES;
}

VZVirtualMachineConfiguration *hamn_vz_build_config(const vz_vm_spec *spec,
                                                    NSError **outErr)
{
    if ((!spec->kernel && (spec->initrd || spec->data_img ||
                           spec->output_fd > 0)) ||
        (spec->output_fd > 0 && spec->serial_fd <= 0)) {
        *outErr = mk_err(@"a setting of a service VM without its kernel or "
                          "first console");
        return nil;
    }
    VZVirtualMachineConfiguration *cfg =
        [[VZVirtualMachineConfiguration alloc] init];
    cfg.CPUCount = spec->cpus;
    cfg.memorySize = spec->mem_bytes;

    if (spec->kernel)
        cfg.bootLoader = make_kernel_loader(spec, outErr);
    else
        cfg.bootLoader = make_bootloader(spec, outErr);
    if (!cfg.bootLoader)
        return nil;

    VZGenericPlatformConfiguration *platform = make_platform(spec, outErr);
    if (!platform)
        return nil;
    cfg.platform = platform;

    /* 디스크: 메인(rw) + seed ISO(ro, 선택) */
    NSMutableArray *disks = [NSMutableArray array];
    VZVirtioBlockDeviceConfiguration *main_disk =
        make_disk(spec->disk_img, NO, outErr);
    if (!main_disk)
        return nil;
    [disks addObject:main_disk];
    if (spec->seed_iso) {
        VZVirtioBlockDeviceConfiguration *seed =
            make_disk(spec->seed_iso, YES, outErr);
        if (!seed)
            return nil;
        [disks addObject:seed];
    }
    cfg.storageDevices = disks;

    /* Every Hamn VM uses Virtualization.framework shared NAT. */
    VZVirtioNetworkDeviceConfiguration *net =
        [[VZVirtioNetworkDeviceConfiguration alloc] init];
    net.attachment = [[VZNATNetworkDeviceAttachment alloc] init];
    if (spec->mac_addr) {
        VZMACAddress *mac =
            [[VZMACAddress alloc] initWithString:@(spec->mac_addr)];
        if (!mac) {
            *outErr = mk_err(@"invalid MAC address");
            return nil;
        }
        net.MACAddress = mac;
    }
    cfg.networkDevices = @[ net ];

    if (spec->serial_fd > 0) {
        VZVirtioConsoleDeviceSerialPortConfiguration *serial =
            make_serial(spec->serial_fd, outErr);
        if (!serial)
            return nil;
        cfg.serialPorts = @[ serial ];
    }

    /* virtiofs 공유 */
    NSMutableArray *sharing = [NSMutableArray array];
    for (int i = 0; i < spec->nshares; i++) {
        VZVirtioFileSystemDeviceConfiguration *fsd =
            [[VZVirtioFileSystemDeviceConfiguration alloc]
                initWithTag:@(spec->shares[i].tag)];
        VZSharedDirectory *dir = [[VZSharedDirectory alloc]
            initWithURL:[NSURL fileURLWithPath:@(spec->shares[i].host_path)]
               readOnly:spec->shares[i].read_only ? YES : NO];
        fsd.share = [[VZSingleDirectoryShare alloc] initWithDirectory:dir];
        [sharing addObject:fsd];
    }
    cfg.directorySharingDevices = sharing;

    cfg.entropyDevices =
        @[ [[VZVirtioEntropyDeviceConfiguration alloc] init] ];
    if (spec->kernel)
        return add_service_devices(cfg, spec, outErr) ? cfg : nil;
    cfg.memoryBalloonDevices =
        @[ [[VZVirtioTraditionalMemoryBalloonDeviceConfiguration alloc] init] ];
    return cfg;
}
