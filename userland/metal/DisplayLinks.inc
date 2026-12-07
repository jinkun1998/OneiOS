// SPDX-License-Identifier: MIT
//
// OneiOS: UIKit's in-process animations at the panel's rate. Appended to the Metal plug-in's NativeAdrenoMetalPlugin.mm
// by userland/metal/build.sh (stage), as DisplayWide.inc is: the plug-in is the OneiOS code that every process with a
// Metal device loads (SpringBoard, Safari, WebKit's GPU process, the posters, backboardd: oneios-gpu-text lines of the
// 2026-11-24 gpumem session).
//
// Why: the in-process animation manager (the animations an app or SpringBoard runs in its own process, a home-screen
// page settling, an app's open and close) asks its CADisplayLink for 20..120 a second, 30 preferred. On a ProMotion
// iPhone the low rate saves power; here the panel refreshes at 120 whatever is drawn, so those frames came 33 ms apart.
// Ported from UniXNU-zizhan (qiumochen/UniXNU-zizhan, userland/ui_compat18.c display_link_rates, commit 42629e5, SPDX
// MIT; itself from hakios 7caa457): their moving fps 56.7-58.4 -> 95.3, the frame interval p50 after a release 33.2 ->
// 8.3 ms (docs/evidence/2026-11-04-g298-displaylink.txt there). Only the animation manager's links lose the rate they
// ask; every other link (the clock's, the motion effects') keeps it.
//
// iOS 27 (24A446's cache, `oneios-tool sym cstr`): the manager is AnimationKit's (`_TtC12AnimationKit25InProcess-
// AnimationManager`, with UIKit's nested `...InProcessAnimationManager...CADisplayBasedDisplay` and `DisplayObserver`),
// not UIKit's of iPadOS 18, so the target's class name is matched by the part "InProcessAnimationManager" (zizhan
// compared whole names). A link can be made three ways: +[CADisplayLink displayLinkWithTarget:selector:],
// +[CADisplayLink displayLinkWithDisplay:target:selector:] and -[CADisplay displayLinkWithTarget:selector:] (UIKit's
// display-based path, a guess from the class name): each that exists is hooked, marking is the same in all three.
//
// Switch: boot argument oneios-dl-full=0 (boot-args-add=oneios-dl-full=0 in the image set's xnuhost.conf) keeps every
// rate asked (docs/switches.md). In SpringBoard only, a link made before the plug-in loaded has no target class
// recorded; if it asks an interactive animation range (min >= 20, max >= 120, 30 <= preferred < 120: 20..120, 30 /
// 60..120, 60), it is raised to the panel's rate too. Other processes' pre-existing links keep their asked rate. The
// idle ranges SpringBoard's pre-existing links ask on a still screen (10..120, 10 and
// 15..120, 15: the clock's second hand, the ambient links) keep their rate: raising them (v0.1.49) redrew a still home
// screen at 98 fps (982 flushes in 10 s, backboardd 240% CPU, 16.8 GB of copies in 10 s, the SoC at 95 C). 1 Hz clock
// links (min < 10) and fixed low-rate links (_UIMotionEffectEngine 32..32, max < 120) stay untouched as before.
// With opt-in oneios-idle-dl-fps=N (clamped 1..=5; 0 = off by default), SpringBoard's unmarked pre-existing idle links
// asking 10..15 Hz preferred (10..120, 10 / 15..120, 15) are clamped to N..N, N so a still Home Screen does not render
// at 10 Hz forever on kgsl-svm hosts.
//
// What it logs (iOS's log, each process that loads the plug-in; lasting, a handful of lines a process):
//   "OneiOS display links: hooked (made M fps 1 range 1)"   M: the makers hooked, of 3
//   "OneiOS display links: <process> in-process animation link at the panel's rate (asked MIN..MAX, PREF)"  the first one
//   "OneiOS display links: <process> pre-existing animation link at the panel's rate (asked MIN..MAX, PREF)"  first unmarked one
//   "OneiOS display links: <process> idle link clamped to N Hz (asked MIN..MAX, PREF)"  first unmarked idle link when oneios-idle-dl-fps=N
//   "OneiOS display links: <process> kept: <class> asks MIN..MAX, PREF"   the first 4 other links that ask under 120: the
//                                                                         class to match if the animations stay slow
//                                                                         ("(made before the plug-in)" for the idle
//                                                                         10..120, 10 / 15..120, 15 pre-existing ones)
// nothing with oneios-dl-full=0.
#include <CoreFoundation/CoreFoundation.h>
#include <objc/runtime.h>
#include <os/log.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <atomic>

namespace oneios_display_links {
struct Range { float minimum, maximum, preferred; };   // CAFrameRateRange
typedef id (*Maker)(id, SEL, id, SEL);
static Maker madeOriginal, screenMadeOriginal;
static id (*withDisplayOriginal)(id, SEL, id, id, SEL);
static void (*fpsOriginal)(id, SEL, long);
static void (*rangeOriginal)(id, SEL, Range);
static char fullKey, classKey;
static unsigned idleDlFps = 0;
static std::atomic<bool> said{false}, saidPre{false}, saidIdle{false};
static std::atomic<unsigned> kept{0};

static bool full(id link) { return link && objc_getAssociatedObject(link, &fullKey) != nil; }

static unsigned parseIdleDlFps(const char *args) {
    static const char key[] = "oneios-idle-dl-fps=";
    const size_t len = sizeof(key) - 1;
    unsigned result = 0;
    for (const char *at = strstr(args, key); at; at = strstr(at + 1, key)) {
        if (at != args && at[-1] != ' ') continue;
        const char *val = at + len;
        if (*val < '0' || *val > '9') continue;
        char *end = nullptr;
        const unsigned long parsed = strtoul(val, &end, 10);
        if (end == val || (*end != 0 && *end != ' ')) continue;
        if (parsed == 0) {
            result = 0;
        } else {
            result = parsed > 5 ? 5 : (unsigned)parsed;
        }
    }
    return result;
}

// Links created before NativeAdrenoMetal loaded (SpringBoard's InProcessAnimationManager creates its CADisplayLink
// early, then updates its range on every animation: 20..120/30, 60..120/60) have no classKey. Scope this fallback
// strictly to SpringBoard so other processes (Safari, Photos, PosterBoard, video players) do not have unmarked
// 30/60 Hz links promoted to 120 Hz fixed. Raise only SpringBoard's interactive animation ranges (minimum >= 20,
// 30 <= preferred < 120, maximum >= 120). The idle ranges of a still screen (10..120/10, 15..120/15: SpringBoard's
// clock second hand and ambient links) keep theirs unless opt-in oneios-idle-dl-fps=N clamps them to N Hz; at 120 Hz
// they redrew a still home screen at 98 fps (v0.1.49). 1 Hz clocks (minimum < 10) and fixed low-rate links
// (maximum < 120) are untouched; every kept one is named by sayKept (its first 4 a process).
static bool preExistingAnimation(id link, const Range &asked) {
    if (!link || objc_getAssociatedObject(link, &classKey) != nil) return false;
    const char *prog = getprogname();
    if (!prog || strcmp(prog, "SpringBoard")) return false;
    return asked.maximum >= 120.0f && asked.minimum >= 20.0f && asked.preferred >= 30.0f && asked.preferred < 120.0f;
}

static bool preExistingIdle(id link, const Range &asked) {
    if (!idleDlFps || !link || objc_getAssociatedObject(link, &classKey) != nil) return false;
    const char *prog = getprogname();
    if (!prog || strcmp(prog, "SpringBoard")) return false;
    return asked.maximum >= 120.0f && asked.minimum >= 10.0f && asked.minimum <= 15.0f &&
           asked.preferred >= 10.0f && asked.preferred <= 15.0f;
}

static void sayPreExisting(const Range &asked) {
    if (saidPre.exchange(true)) return;
    os_log(OS_LOG_DEFAULT, "OneiOS display links: %{public}s pre-existing animation link at the panel's rate (asked %.0f..%.0f, %.0f)",
           getprogname(), asked.minimum, asked.maximum, asked.preferred);
}

static void sayIdle(const Range &asked, float clamped) {
    if (saidIdle.exchange(true)) return;
    os_log(OS_LOG_DEFAULT, "OneiOS display links: %{public}s idle link clamped to %.0f Hz (asked %.0f..%.0f, %.0f)",
           getprogname(), clamped, asked.minimum, asked.maximum, asked.preferred);
}

// Every link made after the plug-in loaded: the target's class (to name a kept link), and the mark when it is the manager's.
static id mark(id link, id target) {
    if (!link || !target) return link;
    Class of = object_getClass(target);
    objc_setAssociatedObject(link, &classKey, (id)of, OBJC_ASSOCIATION_ASSIGN);
    const char *name = class_getName(of);
    if (name && strstr(name, "InProcessAnimationManager"))   // AnimationKit's, UIKit's, and their nested classes
        objc_setAssociatedObject(link, &fullKey, (__bridge id)kCFBooleanTrue, OBJC_ASSOCIATION_ASSIGN);
    return link;
}

static void sayFirst(const Range &asked) {
    if (said.exchange(true)) return;
    os_log(OS_LOG_DEFAULT, "OneiOS display links: %{public}s in-process animation link at the panel's rate (asked %.0f..%.0f, %.0f)",
           getprogname(), asked.minimum, asked.maximum, asked.preferred);
}

static void sayKept(id link, const Range &asked) {
    const bool low = (asked.maximum > 0 && asked.maximum < 120) || (asked.preferred > 0 && asked.preferred < 120);
    if (!low || kept.load() >= 4 || kept.fetch_add(1) >= 4) return;
    Class of = (Class)objc_getAssociatedObject(link, &classKey);
    os_log(OS_LOG_DEFAULT, "OneiOS display links: %{public}s kept: %{public}s asks %.0f..%.0f, %.0f", getprogname(),
           of ? class_getName(of) : "(made before the plug-in)", asked.minimum, asked.maximum, asked.preferred);
}

static id made(id self, SEL selector, id target, SEL action) { return mark(madeOriginal(self, selector, target, action), target); }
static id withDisplay(id self, SEL selector, id display, id target, SEL action) {
    return mark(withDisplayOriginal(self, selector, display, target, action), target);
}
static id screenMade(id self, SEL selector, id target, SEL action) { return mark(screenMadeOriginal(self, selector, target, action), target); }

static void fps(id self, SEL selector, long asked) {
    if (full(self)) {
        sayFirst(Range{float(asked), float(asked), float(asked)});
        asked = 0;
    } else {
        sayKept(self, Range{float(asked), float(asked), float(asked)});
    }
    fpsOriginal(self, selector, asked);
}

static void range(id self, SEL selector, Range asked) {
    if (full(self)) {
        sayFirst(asked);
        asked = Range{0, 0, 0};   // CAFrameRateRangeDefault: the display's own rate
    } else if (preExistingAnimation(self, asked)) {
        sayPreExisting(asked);
        asked = Range{0, 0, 0};
    } else if (preExistingIdle(self, asked)) {
        const float hz = float(idleDlFps);
        sayIdle(asked, hz);
        asked = Range{hz, hz, hz};
    } else {
        sayKept(self, asked);
    }
    rangeOriginal(self, selector, asked);
}
}   // namespace oneios_display_links

__attribute__((constructor)) static void oneiosDisplayLinks() {
    using namespace oneios_display_links;
    if (!strcmp(getprogname(), "backboardd")) return;   // the render server runs no UIKit animations
    char args[1024] = {};
    size_t size = sizeof(args) - 1;
    const bool haveArgs = (sysctlbyname("kern.bootargs", args, &size, nullptr, 0) == 0);
    if (haveArgs && strstr(args, "oneios-dl-full=0")) return;
    idleDlFps = haveArgs ? parseIdleDlFps(args) : 0;
    Class link = objc_getClass("CADisplayLink");
    if (!link) return;
    Method f = class_getInstanceMethod(link, sel_registerName("setPreferredFramesPerSecond:"));
    Method r = class_getInstanceMethod(link, sel_registerName("setPreferredFrameRateRange:"));
    Method m = class_getClassMethod(link, sel_registerName("displayLinkWithTarget:selector:"));
    Method d = class_getClassMethod(link, sel_registerName("displayLinkWithDisplay:target:selector:"));
    Class display = objc_getClass("CADisplay");
    Method s = display ? class_getInstanceMethod(display, sel_registerName("displayLinkWithTarget:selector:")) : nullptr;
    const int makers = (m != nullptr) + (d != nullptr) + (s != nullptr);
    // Both setters and a maker, or nothing: a link marked with no setter hooked, or a setter with no marking, would be
    // half the change.
    if (!f || !r || !makers) {
        os_log(OS_LOG_DEFAULT, "OneiOS display links: not hooked (made %d fps %d range %d)", makers, f != nullptr, r != nullptr);
        return;
    }
    fpsOriginal = (void (*)(id, SEL, long))method_setImplementation(f, (IMP)fps);
    rangeOriginal = (void (*)(id, SEL, Range))method_setImplementation(r, (IMP)range);
    if (m) madeOriginal = (Maker)method_setImplementation(m, (IMP)made);
    if (d) withDisplayOriginal = (id (*)(id, SEL, id, id, SEL))method_setImplementation(d, (IMP)withDisplay);
    if (s) screenMadeOriginal = (Maker)method_setImplementation(s, (IMP)screenMade);
    os_log(OS_LOG_DEFAULT, "OneiOS display links: hooked (made %d fps 1 range 1)", makers);
}
