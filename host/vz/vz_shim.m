#import <Foundation/Foundation.h>
#import <Virtualization/Virtualization.h>

#include <fcntl.h>
#include <stdlib.h>
#include <unistd.h>

#include "core/log.h"
#include "vz/vz_shim.h"

/* vz_config.m */
VZVirtualMachineConfiguration *hamn_vz_build_config(const vz_vm_spec *spec,
                                                    NSError **outErr);

static void err_from_ns(char **err, NSError *e, const char *what)
{
    if (!err)
        return;
    const char *msg = e ? e.localizedDescription.UTF8String : "unknown error";
    if (asprintf(err, "%s: %s", what, msg) < 0)
        *err = NULL;
}

/* One answer that is still due on the main queue, which alone uses it. */
@interface HamnAnswer : NSObject
@property (assign) void (*done)(void *context, const char *error);
@property (assign) vz_connection_fn connected; /* instead of done */
@property (assign) void *context;
@end

@implementation HamnAnswer
@end

@interface CimaVM : NSObject <VZVirtualMachineDelegate>
@property (strong) VZVirtualMachine *vm;
@property (strong) dispatch_queue_t queue;
@property (assign) vz_state_cb cb;
@property (assign) void *ud;

/* Of a VM with the asynchronous functions. The VM's queue alone uses these: */
@property (assign) BOOL stopWhenStarted;
@property (strong) NSMutableArray *listeners; /* the device holds none */
/* and the main queue these: */
@property (assign) struct vz_vm_events events;
@property (strong) HamnAnswer *starting;
@property (strong) NSMutableArray *stops;    /* HamnAnswer */
@property (strong) NSMutableArray *connects; /* HamnAnswer */
@property (assign) BOOL isOff;    /* not started yet, or off again */
@property (assign) BOOL released;

- (void)wentOff:(NSString *)error;
@end

@implementation CimaVM

- (void)guestDidStopVirtualMachine:(VZVirtualMachine *)virtualMachine
{
    (void)virtualMachine;
    if (self.cb)
        self.cb(self.ud, VZ_ST_STOPPED);
    [self wentOff:nil];
}

- (void)virtualMachine:(VZVirtualMachine *)virtualMachine
      didStopWithError:(NSError *)error
{
    (void)virtualMachine;
    logerr("vm stopped with error: %s",
           error.localizedDescription.UTF8String);
    if (self.cb)
        self.cb(self.ud, VZ_ST_ERROR);
    [self wentOff:error.localizedDescription];
}

/* Runs what on the main queue unless the VM is released by then. */
- (void)onMain:(dispatch_block_t)what
{
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!self.released)
            what();
    });
}

/* On the VM's queue, for every way in which a VM ends; the second one of them
 * for the same end changes nothing. */
- (void)wentOff:(NSString *)error
{
    [self onMain:^{
        if (!self.isOff && self.events.off) {
            self.isOff = YES;
            self.events.off(self.events.context, error.UTF8String);
        }
        if (!self.released)
            [self answerStops:nil];
    }];
}

/* On the main queue; a callback can release the VM. */
- (void)answerStops:(NSString *)error
{
    NSArray *stops = [NSArray arrayWithArray:self.stops];
    [self.stops removeAllObjects];
    for (HamnAnswer *stop in stops)
        if (!self.released)
            stop.done(stop.context, error.UTF8String);
}

/* On the main queue: the answer to the start, unless it was given. */
- (void)answerStart:(NSString *)error
{
    HamnAnswer *start = self.starting;
    self.starting = nil;
    if (start.done)
        start.done(start.context, error.UTF8String);
}

/* On the VM's queue. The framework refuses to stop a VM that is starting. */
- (void)stopNow
{
    switch (self.vm.state) {
    case VZVirtualMachineStateStarting:
        self.stopWhenStarted = YES;
        return;
    case VZVirtualMachineStateStopped:
    case VZVirtualMachineStateError:
        [self wentOff:nil];
        return;
    default:
        break;
    }
    [self.vm stopWithCompletionHandler:^(NSError *error) {
        VZVirtualMachineState state = self.vm.state;
        /* An error while the guest is just ending is none: its end follows. */
        if (!error || state == VZVirtualMachineStateStopped ||
            state == VZVirtualMachineStateError)
            [self wentOff:nil];
        else if (state != VZVirtualMachineStateStopping)
            [self onMain:^{
                [self answerStops:error.localizedDescription];
            }];
    }];
}

@end

/* The framework holds a listener's delegate weakly; CimaVM holds this one. */
@interface HamnListener : NSObject <VZVirtioSocketListenerDelegate>
@property (assign) CimaVM *owner; /* not retained: the owner holds this */
@property (assign) uint32_t port;
@property (assign) BOOL once;
@property (assign) BOOL taken;
@property (assign) int waiting; /* connections on their way to incoming */
@property (assign) vz_connection_fn incoming;
@property (assign) void *context;
@end

/* A descriptor of the connection's socket, or -1. The connection is closed
 * soon after, once the framework is done with it. On the VM's queue. */
static int take_descriptor(VZVirtioSocketConnection *connection,
                           dispatch_queue_t queue)
{
    int fd = fcntl(connection.fileDescriptor, F_DUPFD_CLOEXEC, 3);
    dispatch_async(queue, ^{
        [connection close];
    });
    return fd;
}

@implementation HamnListener

- (BOOL)listener:(VZVirtioSocketListener *)listener
    shouldAcceptNewConnection:(VZVirtioSocketConnection *)connection
             fromSocketDevice:(VZVirtioSocketDevice *)device
{
    (void)listener;
    (void)device;
    CimaVM *owner = self.owner;
    if ((self.once && self.taken) || self.waiting >= VZ_WAITING_CONNECTIONS)
        return NO;
    int fd = take_descriptor(connection, owner.queue);
    if (fd < 0) {
        logerr("cannot take a connection of the guest: %s", strerror(errno));
        return NO;
    }
    self.taken = YES;
    self.waiting++;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (owner.released)
            close(fd);
        else
            self.incoming(self.context, fd);
        dispatch_async(owner.queue, ^{
            self.waiting--;
        });
    });
    return YES;
}

@end

struct vz_vm {
    void *obj; /* CFBridgingRetain(CimaVM *) */
};

static CimaVM *handle(vz_vm *v)
{
    return (__bridge CimaVM *)v->obj;
}

vz_vm *vz_vm_create(const vz_vm_spec *spec, vz_state_cb cb, void *ud,
                    char **err)
{
    @autoreleasepool {
        NSError *e = nil;
        VZVirtualMachineConfiguration *cfg = hamn_vz_build_config(spec, &e);
        if (!cfg) {
            err_from_ns(err, e, "vz: build configuration");
            return NULL;
        }
        if (![cfg validateWithError:&e]) {
            err_from_ns(err, e, "vz: validate configuration");
            return NULL;
        }

        CimaVM *h = [CimaVM new];
        /* A pool for each block: the framework's objects hold descriptors, and
         * without it a thread keeps them until it has nothing else to do. */
        h.queue = dispatch_queue_create(
            "dev.hamn.vm", DISPATCH_QUEUE_SERIAL_WITH_AUTORELEASE_POOL);
        h.cb = cb;
        h.ud = ud;
        h.isOff = YES;
        h.stops = [NSMutableArray array];
        h.connects = [NSMutableArray array];
        h.listeners = [NSMutableArray array];

        dispatch_sync(h.queue, ^{
            h.vm = [[VZVirtualMachine alloc] initWithConfiguration:cfg
                                                             queue:h.queue];
            h.vm.delegate = h;
        });

        vz_vm *out = calloc(1, sizeof(*out));
        out->obj = (void *)CFBridgingRetain(h);
        return out;
    }
}

int vz_vm_start(vz_vm *v, char **err)
{
    CimaVM *h = handle(v);
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block NSError *se = nil;

    dispatch_async(h.queue, ^{
        [h.vm startWithCompletionHandler:^(NSError *e) {
            se = e;
            dispatch_semaphore_signal(sem);
        }];
    });
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);

    if (se) {
        err_from_ns(err, se, "vz: start");
        return -1;
    }
    return 0;
}

int vz_vm_request_stop(vz_vm *v, char **err)
{
    CimaVM *h = handle(v);
    __block NSError *e = nil;
    __block BOOL ok = NO;

    dispatch_sync(h.queue, ^{
        ok = [h.vm requestStopWithError:&e];
    });
    if (!ok) {
        err_from_ns(err, e, "vz: request stop");
        return -1;
    }
    return 0;
}

int vz_vm_force_stop(vz_vm *v, char **err)
{
    CimaVM *h = handle(v);
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block NSError *se = nil;

    dispatch_async(h.queue, ^{
        [h.vm stopWithCompletionHandler:^(NSError *e) {
            se = e;
            dispatch_semaphore_signal(sem);
        }];
    });
    dispatch_semaphore_wait(sem, DISPATCH_TIME_FOREVER);

    if (se) {
        err_from_ns(err, se, "vz: force stop");
        return -1;
    }
    return 0;
}

enum vz_state vz_vm_state(vz_vm *v)
{
    CimaVM *h = handle(v);
    __block VZVirtualMachineState st;

    dispatch_sync(h.queue, ^{
        st = h.vm.state;
    });
    switch (st) {
    case VZVirtualMachineStateStopped:
        return VZ_ST_STOPPED;
    case VZVirtualMachineStateRunning:
        return VZ_ST_RUNNING;
    case VZVirtualMachineStatePaused:
        return VZ_ST_PAUSED;
    case VZVirtualMachineStateError:
        return VZ_ST_ERROR;
    case VZVirtualMachineStateStarting:
        return VZ_ST_STARTING;
    case VZVirtualMachineStateStopping:
        return VZ_ST_STOPPING;
    default:
        return VZ_ST_OTHER;
    }
}

void vz_vm_start_async(vz_vm *v, int timeout_ms,
                       const struct vz_vm_events *events)
{
    CimaVM *h = handle(v);
    HamnAnswer *start = [HamnAnswer new];
    start.done = events->started;
    start.context = events->context;
    h.starting = start;
    h.events = *events;
    h.isOff = NO;
    dispatch_async(h.queue, ^{
        [h.vm startWithCompletionHandler:^(NSError *error) {
            NSString *message = error.localizedDescription;
            [h onMain:^{
                [h answerStart:message];
            }];
            if (error)
                [h wentOff:message];
            else if (h.stopWhenStarted)
                [h stopNow];
        }];
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW,
                                 (int64_t)timeout_ms * NSEC_PER_MSEC),
                   dispatch_get_main_queue(), ^{
        if (!h.released && h.starting == start)
            [h answerStart:@"the VM did not start in time"];
    });
}

void vz_vm_force_stop_async(vz_vm *v, int timeout_ms,
                            void (*done)(void *context, const char *error),
                            void *context)
{
    CimaVM *h = handle(v);
    HamnAnswer *stop = [HamnAnswer new];
    stop.done = done;
    stop.context = context;
    [h.stops addObject:stop];
    dispatch_async(h.queue, ^{
        [h stopNow];
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW,
                                 (int64_t)timeout_ms * NSEC_PER_MSEC),
                   dispatch_get_main_queue(), ^{
        if (h.released || ![h.stops containsObject:stop])
            return;
        [h.stops removeObject:stop];
        stop.done(stop.context, "the VM did not stop in time");
    });
}

/* On the VM's queue. */
static VZVirtioSocketDevice *socket_device(CimaVM *h)
{
    return (VZVirtioSocketDevice *)h.vm.socketDevices.firstObject;
}

/* In a pool of its own: what the framework hands out here would otherwise keep
 * the VM and its descriptors until the caller's thread drains one. */
int vz_vm_listen(vz_vm *v, uint32_t port, int once, vz_connection_fn incoming,
                 void *context)
{
    @autoreleasepool {
        CimaVM *h = handle(v);
        HamnListener *delegate = [HamnListener new];
        delegate.owner = h;
        delegate.port = port;
        delegate.once = once != 0;
        delegate.incoming = incoming;
        delegate.context = context;
        VZVirtioSocketListener *listener =
            [[VZVirtioSocketListener alloc] init];
        listener.delegate = delegate;
        __block int rc = -1;
        dispatch_sync(h.queue, ^{
            VZVirtioSocketDevice *device = socket_device(h);
            if (!device)
                return;
            [device setSocketListener:listener forPort:port];
            [h.listeners addObject:delegate];
            rc = 0;
        });
        return rc;
    }
}

void vz_vm_connect(vz_vm *v, uint32_t port, vz_connection_fn connected,
                   void *context)
{
    CimaVM *h = handle(v);
    HamnAnswer *answer = [HamnAnswer new];
    answer.connected = connected;
    answer.context = context;
    [h.connects addObject:answer];
    void (^finish)(int) = ^(int fd) {
        dispatch_async(dispatch_get_main_queue(), ^{
            /* vz_vm_release has answered the ones that it removed. */
            if (![h.connects containsObject:answer]) {
                if (fd >= 0)
                    close(fd);
                return;
            }
            [h.connects removeObject:answer];
            answer.connected(answer.context, fd);
        });
    };
    dispatch_async(h.queue, ^{
        VZVirtioSocketDevice *device = socket_device(h);
        if (!device) {
            finish(-1);
            return;
        }
        [device connectToPort:port
            completionHandler:^(VZVirtioSocketConnection *connection,
                                NSError *error) {
                (void)error;
                finish(connection ? take_descriptor(connection, h.queue) : -1);
            }];
    });
}

void vz_vm_release(vz_vm *v)
{
    CimaVM *h = (CimaVM *)CFBridgingRelease(v->obj);
    free(v);
    h.released = YES;
    NSArray *connects = [NSArray arrayWithArray:h.connects];
    [h.connects removeAllObjects];
    for (HamnAnswer *answer in connects)
        answer.connected(answer.context, -1);
    dispatch_async(h.queue, ^{
        @autoreleasepool {
            VZVirtioSocketDevice *device = socket_device(h);
            for (HamnListener *listener in h.listeners)
                [device removeSocketListenerForPort:listener.port];
            [h.listeners removeAllObjects];
            h.vm.delegate = nil;
            h.vm = nil;
        }
    });
}

void vz_runloop(void)
{
    dispatch_main();
}
