// SPDX-License-Identifier: MIT
//
// OneiOS: SpringBoard app snapshots and PaperBoardUI/PosterUIFoundation poster snapshots as JPEG or PNG, never ATX
// (an ASTC texture), plus PaperBoardUI extendedRenderSession re-snapshot loop suppression and SpringBoard portrait
// visiblePageSlots guard. Appended to the Metal plug-in's NativeAdrenoMetalPlugin.mm by userland/metal/build.sh
// (stage), as DisplayWide.inc is; acts in SpringBoard and Poster processes only.
//
// Why:
// 1. +[XBApplicationSnapshotManifestImpl _outputFormatForSnapshot:] (SplashBoard) chooses the file format of the
//    picture SpringBoard takes of an app that leaves the screen (0 PNG, 1/2 ATX, 3 JPEG). A device with a wide-colour
//    display that answers DeviceSupportsASTC gets ATX and iOS compresses it on CPU (seconds a picture). Ported from
//    ios-garnet (rafsanbasunia/ios-garnet, userland/src/inject_sb.c snapshot_output_format, f6276db; MIT).
// 2. -[PUIImageOnDiskFormat typeIdentifier/filenameExtension/destinationOptions/addImageOptions] (PosterUIFoundation)
//    still chose com.apple.atx for wallpaper snapshots (RuntimeSnapshot-*-{lock,home}.atx and Composite.atx), causing
//    multi-second CPU ASTC encodes and SpringBoard hangs. In SpringBoard/Poster processes, ATX on-disk formats map to
//    PNG ("public.png" / "png", empty options) so wallpaper snapshots encode fast without ASTC CPU stalls.
// 3. -[PBUIPosterVariantViewController invalidateSnapshotPreconditions:] (PaperBoardUI, SpringBoard): on Fold4,
//    MercuryPosterExtension's extendedRenderSession toggling triggers "didUpdateClientSettings with diff for variant
//    home; extendedRenderSessionDidChange YES inExtendedRenderSession NO", which re-drives PUISceneSnapshotAction in an
//    infinite feedback loop burning ~200% CPU and causing hundreds of SpringBoard hangs. Suppressing re-invalidations
//    from extendedRenderSessionDidChange while already snapshotting or within 5 s of _markSnapshottingFinished stops
//    the runaway loop while keeping initial/rotation/wallpaper-change snapshots intact.
// 4. -[SBFolderView _maximumNumberOfVisiblePageSlotsForOrientation:] and -[SBFolderControllerConfiguration
//    visiblePageSlots] (SpringBoardHome, SpringBoard): when SpringBoard initializes SBRootFolderView at
//    orientation 0 (Unknown) before bounds settle on iPhone Duo (V68), it temporarily resolves visiblePageSlots = 2,
//    leaving TodayView occupying/hijacking programmatic home scroll transitions. Mapping orientation 0 -> 1 and
//    clamping initial portrait visiblePageSlots to 1 fixes swipe-to-home landing on the Today/widget page while keeping
//    2-up landscape layouts intact.
//
// Switches:
// - oneios-snapshot-astc=1 keeps iOS's own choice for XBApplicationSnapshotManifestImpl and PUIImageOnDiskFormat
//   (docs/switches.md).
// - oneios-poster-resnap=1 disables the PaperBoardUI extendedRenderSession re-snapshot loop guard.
//
// What it logs (iOS's log):
// - SpringBoard: "OneiOS snapshots: JPEG or PNG, not ATX (hooked)"
// - SpringBoard / Poster processes: "OneiOS snapshots: PosterUIFoundation PNG, not ATX (hooked <proc>: dest=<0|1> add=<0|1>)"
// - SpringBoard: "OneiOS snapshots: PaperBoardUI extendedRenderSession loop guard hooked (bool=<0|1> mark=<0|1>)"
// - SpringBoard: "OneiOS HomeScreen: portrait visiblePageSlots guard hooked (folder=<0|1> config=<0|1>)"
#include <atomic>
#include <mach-o/dyld.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <os/log.h>
#include <stdint.h>
#include <string.h>
#include <sys/sysctl.h>
#include <time.h>

namespace oneios_snapshots {
static bool hooked;

static long format(id self, SEL selector, id snapshot) {
    (void)self;
    (void)selector;
    SEL opaque = sel_registerName("isImageOpaque");
    if (snapshot && class_getInstanceMethod(object_getClass(snapshot), opaque) &&
        ((BOOL (*)(id, SEL))objc_msgSend)(snapshot, opaque))
        return 3;   // JPEG
    return 0;       // PNG
}

static bool hook() {
    if (hooked) return true;
    Class manifest = objc_getClass("XBApplicationSnapshotManifestImpl");
    Method method = manifest ? class_getClassMethod(manifest, sel_registerName("_outputFormatForSnapshot:")) : nullptr;
    if (!method) return false;
    method_setImplementation(method, (IMP)format);
    hooked = true;
    os_log(OS_LOG_DEFAULT, "OneiOS snapshots: JPEG or PNG, not ATX (hooked)");
    return true;
}
}   // namespace oneios_snapshots

namespace oneios_pui_snapshots {
static bool hooked;
static id (*origTypeId)(id, SEL);
static id (*origExt)(id, SEL);
static id (*origDest)(id, SEL);
static id (*origAdd)(id, SEL);
static SEL selTypeId;

static bool isAtx(id s) {
    if (!s) return false;
    SEL utf8Sel = sel_registerName("UTF8String");
    if (!class_getInstanceMethod(object_getClass(s), utf8Sel)) return false;
    const char *cstr = ((const char *(*)(id, SEL))objc_msgSend)(s, utf8Sel);
    return cstr && (strstr(cstr, "atx") != nullptr || strstr(cstr, "ATX") != nullptr);
}

static id hookTypeId(id self, SEL selector) {
    id r = origTypeId(self, selector);
    return isAtx(r) ? @"public.png" : r;
}

static id hookExt(id self, SEL selector) {
    id r = origExt(self, selector);
    return isAtx(r) ? @"png" : r;
}

static id hookDest(id self, SEL selector) {
    if (isAtx(origTypeId(self, selTypeId))) return @{};
    return origDest(self, selector);
}

static id hookAdd(id self, SEL selector) {
    if (isAtx(origTypeId(self, selTypeId))) return @{};
    return origAdd(self, selector);
}

static bool hook() {
    if (hooked) return true;
    Class cls = objc_getClass("PUIImageOnDiskFormat");
    if (!cls) return false;
    selTypeId = sel_registerName("typeIdentifier");
    SEL selExt = sel_registerName("filenameExtension");
    SEL selDest = sel_registerName("destinationOptions");
    SEL selAdd = sel_registerName("addImageOptions");
    Method mType = class_getInstanceMethod(cls, selTypeId);
    Method mExt = class_getInstanceMethod(cls, selExt);
    if (!mType || !mExt) return false;
    Method mDest = class_getInstanceMethod(cls, selDest);
    Method mAdd = class_getInstanceMethod(cls, selAdd);
    origTypeId = (id (*)(id, SEL))method_setImplementation(mType, (IMP)hookTypeId);
    origExt = (id (*)(id, SEL))method_setImplementation(mExt, (IMP)hookExt);
    if (mDest) origDest = (id (*)(id, SEL))method_setImplementation(mDest, (IMP)hookDest);
    if (mAdd) origAdd = (id (*)(id, SEL))method_setImplementation(mAdd, (IMP)hookAdd);
    hooked = true;
    os_log(OS_LOG_DEFAULT, "OneiOS snapshots: PosterUIFoundation PNG, not ATX (hooked %s: dest=%d add=%d)",
           getprogname(), mDest != nullptr, mAdd != nullptr);
    return true;
}
}   // namespace oneios_pui_snapshots

namespace oneios_pbui_loop_guard {
static bool hooked;
static bool gReturnsBool;
static std::atomic<uint64_t> gLastSnapshotDoneNs{0};
static std::atomic<uint64_t> gSuppressed{0};
static BOOL (*origInvalidateBool)(id, SEL, id);
static void (*origInvalidateVoid)(id, SEL, id);
static void (*origMarkFinished)(id, SEL);
static SEL selIsSnapshotting;
static SEL selUtf8;

static uint64_t nowNs() {
    struct timespec ts {};
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static bool shouldSuppress(id self, id reason) {
    if (!reason || !selUtf8 || !class_getInstanceMethod(object_getClass(reason), selUtf8)) return false;
    const char *cstr = ((const char *(*)(id, SEL))objc_msgSend)(reason, selUtf8);
    if (!cstr || strstr(cstr, "extendedRenderSessionDidChange") == nullptr) return false;
    BOOL snapshotting = NO;
    if (self && selIsSnapshotting && class_getInstanceMethod(object_getClass(self), selIsSnapshotting)) {
        snapshotting = ((BOOL (*)(id, SEL))objc_msgSend)(self, selIsSnapshotting);
    }
    uint64_t last = gLastSnapshotDoneNs.load(std::memory_order_relaxed);
    uint64_t now = nowNs();
    uint64_t sinceMs = (last && now > last) ? (now - last) / 1000000ULL : UINT64_MAX;
    if (snapshotting || sinceMs < 5000ULL) {
        unsigned long long count = (unsigned long long)(gSuppressed.fetch_add(1, std::memory_order_relaxed) + 1);
        if (count == 1 || (count & 31ULL) == 0) {
            os_log(OS_LOG_DEFAULT,
                   "OneiOS snapshots: suppressed PaperBoardUI extendedRenderSession re-snapshot #%llu "
                   "(snapshotting=%d, since_done_ms=%llu)",
                   count, (int)snapshotting, (unsigned long long)(sinceMs == UINT64_MAX ? 0ULL : sinceMs));
        }
        return true;
    }
    return false;
}

static BOOL hookInvalidateBool(id self, SEL selector, id reason) {
    if (shouldSuppress(self, reason)) return NO;
    return origInvalidateBool(self, selector, reason);
}

static void hookInvalidateVoid(id self, SEL selector, id reason) {
    if (shouldSuppress(self, reason)) return;
    origInvalidateVoid(self, selector, reason);
}

static void hookMarkFinished(id self, SEL selector) {
    gLastSnapshotDoneNs.store(nowNs(), std::memory_order_relaxed);
    origMarkFinished(self, selector);
}

static bool hook() {
    if (hooked) return true;
    Class cls = objc_getClass("PBUIPosterVariantViewController");
    Method mInv = cls ? class_getInstanceMethod(cls, sel_registerName("invalidateSnapshotPreconditions:")) : nullptr;
    if (!mInv) return false;
    selUtf8 = sel_registerName("UTF8String");
    selIsSnapshotting = sel_registerName("isSnapshotting");
    const char *enc = method_getTypeEncoding(mInv);
    gReturnsBool = (enc && (enc[0] == 'B' || enc[0] == 'c'));
    if (gReturnsBool) {
        origInvalidateBool = (BOOL (*)(id, SEL, id))method_setImplementation(mInv, (IMP)hookInvalidateBool);
    } else {
        origInvalidateVoid = (void (*)(id, SEL, id))method_setImplementation(mInv, (IMP)hookInvalidateVoid);
    }
    Method mMark = class_getInstanceMethod(cls, sel_registerName("_markSnapshottingFinished"));
    if (mMark) {
        origMarkFinished = (void (*)(id, SEL))method_setImplementation(mMark, (IMP)hookMarkFinished);
    }
    hooked = true;
    os_log(OS_LOG_DEFAULT, "OneiOS snapshots: PaperBoardUI extendedRenderSession loop guard hooked (bool=%d mark=%d)",
           (int)gReturnsBool, mMark != nullptr);
    return true;
}
}   // namespace oneios_pbui_loop_guard

namespace oneios_snapshots {
static bool gWantSpringBoard;
static bool gWantPoster;
static bool gWantPbuiGuard;

static bool tryHooks() {
    bool sbOk = !gWantSpringBoard || hook();
    bool puiOk = !gWantPoster || oneios_pui_snapshots::hook();
    bool pbuiOk = !gWantPbuiGuard || oneios_pbui_loop_guard::hook();
    return sbOk && puiOk && pbuiOk;
}

static void added(const struct mach_header *, intptr_t) { (void)tryHooks(); }
}   // namespace oneios_snapshots

__attribute__((constructor)) static void oneiosSnapshotFormat() {
    const char *prog = getprogname();
    bool isSpringBoard = prog && strcmp(prog, "SpringBoard") == 0;
    bool isPoster = isSpringBoard || (prog && (strcmp(prog, "PosterBoard") == 0 || strstr(prog, "Poster") != nullptr));
    if (!isPoster) return;
    char args[1024] = {};
    size_t size = sizeof(args) - 1;
    bool hasArgs = (sysctlbyname("kern.bootargs", args, &size, nullptr, 0) == 0);
    bool astcOff = !(hasArgs && strstr(args, "oneios-snapshot-astc=1"));
    oneios_snapshots::gWantSpringBoard = isSpringBoard && astcOff;
    oneios_snapshots::gWantPoster = isPoster && astcOff;
    oneios_snapshots::gWantPbuiGuard = isSpringBoard && !(hasArgs && strstr(args, "oneios-poster-resnap=1"));
    if (!oneios_snapshots::gWantSpringBoard && !oneios_snapshots::gWantPoster && !oneios_snapshots::gWantPbuiGuard) return;
    if (oneios_snapshots::tryHooks()) return;
    os_log(OS_LOG_DEFAULT, "OneiOS snapshots: waiting for snapshot classes as images load (%s)", prog ? prog : "?");
    _dyld_register_func_for_add_image(oneios_snapshots::added);   // calls it for every loaded image too
}
