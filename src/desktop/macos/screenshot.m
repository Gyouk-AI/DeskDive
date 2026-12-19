#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <errno.h>
#include <os/lock.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>

// Keep in sync with Screenshot in screen.rs.
typedef struct {
    uint32_t display;
    uint32_t width;
    uint32_t height;
    CGImageRef image;
} DDScreenshot;

// ScreenCaptureKit is weak-linked so older systems can use Quartz.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
typedef struct {
    uint64_t generation;
    uint32_t display, ids[3];
} DDFilterKey;
extern bool dd_filter_covers(DDFilterKey old, DDFilterKey next);
extern bool dd_hud_window_retired(uint64_t generation, uint32_t id);
extern bool dd_hud_filter_current(DDFilterKey key);

@interface DDFilterEntry : NSObject {
    // The low bit marks failure; the remaining bits order the batches.
    _Atomic(uint64_t) _lastUse;
}
@property DDFilterKey key;
@property(strong) SCDisplay *display;
@property(strong) SCContentFilter *filter;
- (BOOL)recordSuccessForBatch:(uint64_t)batchID;
- (BOOL)invalidateForFailureOfBatch:(uint64_t)batchID;
- (BOOL)lastUseSucceeded;
@end

@implementation DDFilterEntry
- (instancetype)init {
    if ((self = [super init])) atomic_init(&_lastUse, 0);
    return self;
}

- (BOOL)recordSuccessForBatch:(uint64_t)batchID {
    uint64_t success = batchID << 1;
    uint64_t previous = atomic_load_explicit(&_lastUse, memory_order_relaxed);
    while (previous < success) {
        if (atomic_compare_exchange_weak_explicit(&_lastUse, &previous, success,
            memory_order_relaxed, memory_order_relaxed)) return previous & 1;
    }
    return NO;
}

- (BOOL)invalidateForFailureOfBatch:(uint64_t)batchID {
    uint64_t failure = (batchID << 1) | 1;
    uint64_t previous = atomic_load_explicit(&_lastUse, memory_order_relaxed);
    while (previous < failure) {
        if (atomic_compare_exchange_weak_explicit(&_lastUse, &previous, failure,
            memory_order_relaxed, memory_order_relaxed)) return YES;
    }
    return NO;
}

- (BOOL)lastUseSucceeded {
    return !(atomic_load_explicit(&_lastUse, memory_order_relaxed) & 1);
}
@end

static NSMutableDictionary<NSNumber *, DDFilterEntry *> *filters;
// In-flight batches own the evicted entries that can still recover.
static NSMapTable<NSNumber *, DDFilterEntry *> *evictedFilters;
static uint64_t nextBatchID;

static void restore_filter(DDFilterEntry *entry) {
    NSNumber *number = @(entry.key.display);
    @synchronized ([DDFilterEntry class]) {
        if (!filters[number] && [evictedFilters objectForKey:number] == entry &&
            [entry lastUseSucceeded] && dd_hud_filter_current(entry.key)) {
            filters[number] = entry;
            [evictedFilters removeObjectForKey:number];
        }
    }
}

// Callbacks may outlive the deadline. They own the batch, never the caller's
// array. The lock protects completion state and ownership of the images.
@interface DDCaptureBatch : NSObject {
    @public
    DDScreenshot *_screens;
    @private
    DDScreenshot _single;
    os_unfair_lock _lock;
    dispatch_semaphore_t _done;
    dispatch_time_t _deadline;
    size_t _pending;
    size_t _submitted;
    int64_t _status;
    uint32_t _failedDisplay;
}
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline;
- (BOOL)canSubmit:(BOOL)startingCapture;
- (void)fail:(int64_t)status display:(uint32_t)display;
- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error
    filter:(DDFilterEntry *)filter batchID:(uint64_t)batchID;
- (int64_t)waitForImagesWithFailure:(uint32_t *)failure submitted:(size_t *)submitted;
@end

@implementation DDCaptureBatch
- (instancetype)initWithScreens:(const DDScreenshot *)screens
                         count:(size_t)count
                      deadline:(dispatch_time_t)deadline {
    if (!(self = [super init])) return nil;
    _screens = count == 1 ? &_single : calloc(count, sizeof(*_screens));
    if (!_screens) return nil;
    for (size_t i = 0; i < count; ++i) {
        _screens[i] = (DDScreenshot){screens[i].display, screens[i].width, screens[i].height, NULL};
    }
    _lock = OS_UNFAIR_LOCK_INIT;
    _done = dispatch_semaphore_create(0);
    if (!_done) return nil;
    _deadline = deadline;
    _pending = count;
    return self;
}

- (void)dealloc {
    if (_screens != &_single) free(_screens);
}

- (BOOL)canSubmit:(BOOL)startingCapture {
    os_unfair_lock_lock(&_lock);
    BOOL open = _status == 0 && dispatch_time(DISPATCH_TIME_NOW, 0) < _deadline;
    if (open && startingCapture) ++_submitted;
    os_unfair_lock_unlock(&_lock);
    return open;
}

- (void)fail:(int64_t)status display:(uint32_t)display {
    os_unfair_lock_lock(&_lock);
    BOOL first = _status == 0;
    if (first) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
        } else {
            _status = status ? status : EIO;
            _failedDisplay = display;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (first) dispatch_semaphore_signal(_done);
}

- (void)complete:(size_t)index image:(CGImageRef)image error:(NSError *)error
    filter:(DDFilterEntry *)filter batchID:(uint64_t)batchID {
    os_unfair_lock_lock(&_lock);
    BOOL finished = NO;
    BOOL restore = NO;
    if (_status == 0) {
        if (dispatch_time(DISPATCH_TIME_NOW, 0) >= _deadline) {
            _status = ETIMEDOUT;
            finished = YES;
        } else if (image && !error) {
            _screens[index].image = CGImageRetain(image);
            restore = [filter recordSuccessForBatch:batchID];
            finished = --_pending == 0;
        } else {
            int64_t code = error.code;
            _status = code ? code : EIO;
            _failedDisplay = _screens[index].display;
            finished = YES;
        }
    }
    os_unfair_lock_unlock(&_lock);
    if (restore) restore_filter(filter);
    if (finished) dispatch_semaphore_signal(_done);
}

- (int64_t)waitForImagesWithFailure:(uint32_t *)failure submitted:(size_t *)submitted {
    if (dispatch_semaphore_wait(_done, _deadline) != 0) {
        os_unfair_lock_lock(&_lock);
        // A completion can reach the lock before the deadline and signal after it.
        if (_status == 0 && _pending != 0) _status = ETIMEDOUT;
        os_unfair_lock_unlock(&_lock);
    }
    *failure = _failedDisplay;
    *submitted = _submitted;
    return _status;
}
@end

// Check the entry point so linkers can omit Clang's availability shim.
bool dd_has_screenshots(void) {
    static dispatch_once_t once;
    static bool available;
    dispatch_once(&once, ^{
        available = [SCScreenshotManager respondsToSelector:
            @selector(captureImageWithFilter:configuration:completionHandler:)];
    });
    return available;
}

static NSArray<SCWindow *> *match_exclusions(SCShareableContent *content,
                                             DDFilterKey *key, size_t count) {
    if (!count) return @[];

    SCWindow *found[3] = {nil};
    size_t remaining = count;
    for (SCWindow *window in content.windows) {
        uint32_t id = window.windowID;
        for (size_t i = 0; i < count; ++i) {
            if (!found[i] && key->ids[i] == id) {
                found[i] = window;
                --remaining;
            }
        }
        if (!remaining) break;
    }

    NSMutableArray<SCWindow *> *matches = [NSMutableArray arrayWithCapacity:count - remaining];
    for (size_t i = 0; i < count; ++i) {
        if (found[i]) {
            [matches addObject:found[i]];
        } else if (dd_hud_window_retired(key->generation, key->ids[i])) {
            key->ids[i] = 0;
        } else {
            return nil;
        }
    }
    return matches;
}

int64_t dd_screenshots(DDScreenshot *screens, size_t count, const uint32_t *excluded_ids,
                       size_t excluded_count, uint64_t generation, uint32_t *failure) {
    *failure = 0;
    if (!count) return 0;
    if (excluded_count > 3 || (excluded_count && !excluded_ids)) return INT64_MIN;
    @autoreleasepool {
        if (!dd_has_screenshots()) return ENOTSUP;
        dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC);
        DDCaptureBatch *batch = [[DDCaptureBatch alloc] initWithScreens:screens count:count
            deadline:deadline];
        if (!batch) return ENOMEM;
        DDFilterKey key = {.generation = generation};
        for (size_t i = 0; i < excluded_count; ++i) {
            if (!excluded_ids[i]) return INT64_MIN;
            key.ids[i] = excluded_ids[i];
        }
        // Snapshot strong references before leaving the lock. No caller-owned
        // arrays escape into a completion that may run after the timeout.
        NSMutableDictionary<NSNumber *, DDFilterEntry *> *cached = [NSMutableDictionary new];
        uint64_t batchID;
        @synchronized ([DDFilterEntry class]) {
            batchID = ++nextBatchID;
            for (size_t i = 0; i < count; ++i) {
                key.display = screens[i].display;
                NSNumber *number = @(key.display);
                DDFilterEntry *entry = filters[number];
                if (entry && dd_filter_covers(entry.key, key)) {
                    cached[number] = entry;
                }
            }
        }
        size_t missing = count - cached.count;
        __block NSDictionary<NSNumber *, DDFilterEntry *> *created = nil;
        void (^submit)(SCShareableContent *, NSError *) = ^(SCShareableContent *content, NSError *err) {
            if (![batch canSubmit:NO]) return;
            if (err || (!content && missing)) {
                [batch fail:err ? err.code : EIO display:0];
                return;
            }
            if (content) {
                DDFilterKey current = key;
                NSArray<SCWindow *> *matches = match_exclusions(content, &current, excluded_count);
                if (!matches) {
                    [batch fail:INT64_MIN display:0];
                    return;
                }
                NSArray<SCDisplay *> *displays = content.displays;
                NSMutableDictionary<NSNumber *, DDFilterEntry *> *entries =
                    [NSMutableDictionary dictionaryWithCapacity:missing];
                for (size_t i = 0; i < count; ++i) {
                    current.display = batch->_screens[i].display;
                    NSNumber *number = @(current.display);
                    if (cached[number]) continue;
                    SCDisplay *display = nil;
                    for (SCDisplay *candidate in displays) {
                        if (candidate.displayID == current.display) {
                            display = candidate;
                            break;
                        }
                    }
                    if (!display) {
                        [batch fail:ENODEV display:current.display];
                        return;
                    }
                    DDFilterEntry *entry = [DDFilterEntry new];
                    entry.key = current;
                    entry.display = display;
                    entry.filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:matches];
                    if (!entry.filter) {
                        [batch fail:EIO display:display.displayID];
                        return;
                    }
                    entries[number] = entry;
                }
                created = entries;
            }
            for (size_t i = 0; i < count; ++i) {
                const DDScreenshot *screen = &batch->_screens[i];
                NSNumber *number = @(screen->display);
                DDFilterEntry *entry = cached[number] ?: created[number];
                SCStreamConfiguration *config = [SCStreamConfiguration new];
                config.width = screen->width;
                config.height = screen->height;
                config.showsCursor = NO;
                if (!config) {
                    [batch fail:EIO display:screen->display];
                    return;
                }
                if (![batch canSubmit:YES]) return;
                [SCScreenshotManager captureImageWithFilter:entry.filter configuration:config
                    completionHandler:^(CGImageRef image, NSError *error) {
                    [batch complete:i image:image error:error filter:entry batchID:batchID];
                }];
            }
        };
        // A HUD window can be ordered out between the snapshot and this lookup.
        if (!missing) submit(nil, nil);
        else [SCShareableContent getShareableContentExcludingDesktopWindows:excluded_count == 0
            onScreenWindowsOnly:excluded_count == 0 completionHandler:submit];

        size_t submitted = 0;
        int64_t status = [batch waitForImagesWithFailure:failure submitted:&submitted];
        uint32_t failedDisplay = *failure;
        if (status && cached.count && submitted && (failedDisplay || status == ETIMEDOUT)) {
            @synchronized ([DDFilterEntry class]) {
                // A shared timeout invalidates only submitted requests without images.
                for (size_t i = 0; i < submitted; ++i) {
                    uint32_t display = screens[i].display;
                    if (failedDisplay ? failedDisplay != display : batch->_screens[i].image != NULL) continue;
                    NSNumber *number = @(display);
                    DDFilterEntry *entry = cached[number];
                    if (!entry) continue;
                    BOOL active = filters[number] == entry;
                    if (active || [evictedFilters objectForKey:number] == entry) {
                        if ([entry invalidateForFailureOfBatch:batchID] && active) {
                            if (!evictedFilters) evictedFilters = [NSMapTable strongToWeakObjectsMapTable];
                            [evictedFilters setObject:entry forKey:number];
                            [filters removeObjectForKey:number];
                        }
                    }
                }
            }
        }
        for (size_t i = 0; i < count; ++i) {
            CGImageRef image = batch->_screens[i].image;
            batch->_screens[i].image = NULL;
            if (!status) screens[i].image = image;
            else if (image) CGImageRelease(image);
        }
        if (status || !created.count) return status;
        @synchronized ([DDFilterEntry class]) {
            if (!filters) filters = [NSMutableDictionary new];
            for (NSNumber *number in created) {
                DDFilterEntry *existing = filters[number];
                DDFilterEntry *entry = created[number];
            if ((!existing || (existing.key.generation <= entry.key.generation &&
                !dd_filter_covers(existing.key, entry.key))) && dd_hud_filter_current(entry.key)) {
                    filters[number] = entry;
                [evictedFilters removeObjectForKey:number];
                }
            }
        }
        return 0;
    }
}
#pragma clang diagnostic pop
