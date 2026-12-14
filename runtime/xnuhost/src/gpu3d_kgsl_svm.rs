// SPDX-License-Identifier: MIT
//! Pure-Rust virtio-gpu 3D DRM native context (`msm` protocol) renderer over Linux 4.14/4.19 KGSL SVM
//! (`KGSL_MEMFLAGS_USE_CPU_MAP`).
//!
//! Enables full Metal/Turnip 3D acceleration on stock Android 4.14/4.19 Qualcomm kernels (such as Xiaomi Mi A3 /
//! SM6125 Adreno 610v1) that lack `/dev/udmabuf`, `/dev/dma_heap/system`, and `KGSL_MEMFLAGS_VBO`:
//! - Each BO is allocated with `IOCTL_KGSL_GPUMEM_ALLOC_ID(KGSL_MEMFLAGS_USE_CPU_MAP)` and `mmap`'d at the exact
//!   guest-chosen GPU virtual address inside the context's disjoint VA slice, pinning `GPU VA == CPU VA` (SVM).
//! - Guest RAM pages (`Entry` segments) and KGSL SVM mappings stay coherent via 64-byte unrolled `u64` page-diff
//!   uploads (with 64 KiB-coalesced `TO_GPU` cache flushes) before `IOCTL_KGSL_GPU_COMMAND` and page-diff downloads on
//!   the background fence waiter thread strictly BEFORE retiring the virtio-gpu fence. Transfers above 256 KiB fan out
//!   in 256 KiB chunks across a persistent [`SyncPool`] (`kgsl-svm-sync-0..5`); `KGSL_MEMFLAGS_IOCOHERENT`
//!   skips `sync_cache` ioctls when accepted by the kernel. Non-mappable private BOs and `GEM_SET_NAME("idl")`
//!   cache-idle BOs skip host copies completely, and `MSM_BO_GPU_READONLY` / `GEM_SET_NAME("ro")` BOs skip downloads.
//! - Cross-context shared BOs (`BLOB_GUEST` display surfaces / IOSurfaces and multi-context attached BOs) flush
//!   in-flight submits before re-uploading so writers' pixels are always visible to readers across contexts.
//! - VA unmaps (`GEM_SET_IOVA(0)`, `detach`, `unref`) are deferred while submits are in-flight and flushed on demand
//!   before reusing an overlapping VA range so `MAP_FIXED_NOREPLACE` never collides.
pub mod fences;
pub mod uapi;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;

use xh_core::bytes::le;
use xh_core::thread::lock;

use crate::gpu3d::{self, Entry, Errno, Gpu3d, LogFn, POOL_GUARD, Pool, Retire};
use crate::gpu3d_kgsl::policy::{self, Action, Class, Frame, Mode, Policy};
use crate::gpu3d_kgsl::MidWatch;
use fences::{WaitJob, Waiter};
use uapi::*;

pub(crate) const PAGE_SIZE: u64 = 4096;
pub(crate) const HDR: usize = 16; // sizeof(struct vdrm_ccmd_req)
pub(crate) const PENDING_MAX: usize = 1 << 16;
const DEFAULT_SLICE_SIZE: u64 = 256 << 20;
const MIN_SLICE_SIZE: u64 = 64 << 20;
const MAX_SLICES: usize = 32;
pub(crate) const MAX_PRIORITIES: u32 = 1;
pub(crate) const IOC_OUT: u32 = 2 << 30;
pub(crate) const MAX_IOCTL_PAYLOAD: usize = 128;
pub(crate) const MAX_QUERY_LEN: usize = 4096;
const SYNC_CHUNK: usize = 4096;
const CHUNK_BYTES: u64 = 256 << 10;
const COALESCE_GAP: u64 = 64 << 10;

fn sync_worker_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get().saturating_sub(4).clamp(2, 3)).unwrap_or(2)
}

// ---- KGSL clock policy, interactive mid-tier floor, touch_wake, and PWR_CONSTRAINT ------------------------------------
const MIN_PWRLEVEL_PATH: &str = "/sys/class/kgsl/kgsl-3d0/min_pwrlevel";
const FREQS_PATHS: [&str; 2] =
    ["/sys/class/kgsl/kgsl-3d0/gpu_available_frequencies", "/sys/class/kgsl/kgsl-3d0/devfreq/available_frequencies"];
const TOUCH_WAKE_PATH: &str = "/sys/class/kgsl/kgsl-3d0/touch_wake";
const TOUCH_WAKE_COOLDOWN_NS: u64 = 50_000_000;
pub(crate) const UCLAMP_MID: u32 = 384;
const DEFAULT_PCORE_FIT_UCLAMP: u32 = 624;
/// KGSL `idle_timer` is ~80 ms; renew `KGSL_CONSTRAINT_PWR_MAX` well before it expires during sustained Top bursts.
pub(crate) const PWR_RENEW_INTERVAL_NS: u64 = 40_000_000;
/// Release `Top` boost (`PWR_CONSTRAINT`, `min_pwrlevel`, `GPU_VCPU_BOOST`) after 300 ms of total GPU inactivity because
/// `Policy::next_idle_deadline_ns()` only expires `Level::Mid`.
const TOP_IDLE_RELEASE_NS: u64 = 300_000_000;

/// Picks a P-core fit `uclamp.min` from `/sys/devices/system/cpu/cpu*/cpu_capacity`: `(p_cap * 3 / 4).clamp(384, 704)`
/// where `p_cap` is the largest Big/P-core cluster strictly between LITTLE (`min_cap`) and Prime (`max_cap`) with
/// `cap >= 512` and `n >= 2` (falling back to `max_cap` on 2-cluster SoCs). On SM8475 `[277x4, 832x3, 1024x1]`,
/// `832 * 3 / 4 = 624` stays above LITTLE (277) and below P-core 80% capacity margin (665) / WALT 95% (790) so
/// threads spread across cpu4..7 instead of triggering Prime misfit onto cpu7.
fn compute_pcore_fit_uclamp(capacities: &[u32]) -> u32 {
    let Some(&max_cap) = capacities.iter().max().filter(|&&c| c > 0) else {
        return DEFAULT_PCORE_FIT_UCLAMP;
    };
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for &cap in capacities {
        if cap > 0 {
            *counts.entry(cap).or_insert(0) += 1;
        }
    }
    let min_cap = *counts.keys().next().unwrap_or(&max_cap);
    let p_cap = counts
        .iter()
        .rev()
        .find_map(|(&cap, &n)| (cap > min_cap && cap < max_cap && cap >= 512 && n >= 2).then_some(cap))
        .unwrap_or(max_cap);
    (p_cap.saturating_mul(3) / 4).clamp(UCLAMP_MID, 704)
}

pub(crate) fn pcore_fit_uclamp() -> u32 {
    static FIT: OnceLock<u32> = OnceLock::new();
    *FIT.get_or_init(|| {
        let mut caps = Vec::with_capacity(8);
        for i in 0..32 {
            let path = format!("/sys/devices/system/cpu/cpu{i}/cpu_capacity");
            if let Ok(bytes) = xh_core::fs::read_bytes(&path, 31) {
                if let Ok(cap) = String::from_utf8_lossy(&bytes).trim().parse::<u32>() {
                    if cap > 0 {
                        caps.push(cap);
                    }
                }
            }
        }
        compute_pcore_fit_uclamp(&caps)
    })
}

static OPENED: AtomicBool = AtomicBool::new(false);
static TOUCH_WAKE_OK: AtomicBool = AtomicBool::new(false);
static LAST_TOUCH_WAKE_NS: AtomicU64 = AtomicU64::new(0);
static MID_WATCH: MidWatch = MidWatch::new();
static MID_WATCH_STARTED: AtomicBool = AtomicBool::new(false);

fn set_svm_uclamp(value: u32) {
    let value = value.min(1024);
    crate::cpu::GPU_VCPU_BOOST.store(value, Ordering::Relaxed);
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_KEEP_PARAMS (0x10) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20)
    const FLAGS: u64 = 0x08 | 0x10 | 0x20;
    if crate::cpu::UCLAMP_ALL.load(Ordering::Relaxed) {
        for v in crate::cpu::vcpus() {
            let tid = v.tid.load(Ordering::Acquire);
            if !v.started.load(Ordering::Acquire) || tid <= 0 {
                continue;
            }
            while crate::task::sched_setattr_uclamp(tid, FLAGS, value, 0) != 0
                && xh_core::sys::errno() == libc::EINTR
            {}
        }
    }
}

/// Gives hot `kgsl-svm` host threads P-core fit `uclamp.min` (keeping `SCHED_OTHER`) so upload, download,
/// `slow_worker`, and fence-waiter bursts avoid LITTLE cores without triggering Prime misfit.
pub(crate) fn boost_svm_thread_uclamp() {
    const FLAGS: u64 = 0x08 | 0x10 | 0x20;
    let uclamp = pcore_fit_uclamp();
    while crate::task::sched_setattr_uclamp(0, FLAGS, uclamp, 0) != 0
        && xh_core::sys::errno() == libc::EINTR
    {}
}

/// Applies interactive P-core `uclamp` on calling thread iff the KGSL SVM backend is active (no-op on `drm2kgsl`).
pub(crate) fn boost_thread_if_active() {
    if OPENED.load(Ordering::Acquire) {
        boost_svm_thread_uclamp();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuFloor {
    Orig,
    Mid,
    Top,
}

struct GpuFloorSysfs {
    orig_idx: usize,
    mid_idx: usize,
    mid_mhz: u64,
    floor: GpuFloor,
}

impl GpuFloorSysfs {
    fn target_idx(&self, floor: GpuFloor) -> usize {
        match floor {
            GpuFloor::Orig => self.orig_idx,
            GpuFloor::Mid => self.mid_idx,
            GpuFloor::Top => 0,
        }
    }
}

static GPU_FLOOR_SYSFS: Mutex<Option<GpuFloorSysfs>> = Mutex::new(None);
type ActivePolicy = (Weak<Mutex<PolicyCtrl>>, Weak<dyn KgslDev>);
static ACTIVE_POL: Mutex<Option<ActivePolicy>> = Mutex::new(None);

pub(crate) struct PolicyCtrl {
    pub(crate) pol: Policy,
    pub(crate) constrained_ctxt: Option<u32>,
    pub(crate) l3_ctxt: Option<u32>,
    pub(crate) last_render_ctxt: Option<u32>,
    pub(crate) use_sysfs: bool,
    pub(crate) last_pwr_renew_ns: u64,
    pub(crate) last_active_ns: u64,
    pub(crate) top_boost_held: bool,
    pub(crate) vcpu_uclamp: u32,
}

impl PolicyCtrl {
    pub(crate) fn new_deadline() -> Self {
        Self {
            pol: Policy::new(Mode::Deadline),
            constrained_ctxt: None,
            l3_ctxt: None,
            last_render_ctxt: None,
            use_sysfs: false,
            last_pwr_renew_ns: 0,
            last_active_ns: 0,
            top_boost_held: false,
            vcpu_uclamp: 0,
        }
    }
}

fn apply_gpu_floor(state: &mut GpuFloorSysfs, path: &str, floor: GpuFloor) -> bool {
    if state.floor == floor {
        return false;
    }
    let idx = state.target_idx(floor);
    if std::fs::write(path, format!("{idx}\n")).is_ok() {
        state.floor = floor;
        true
    } else {
        false
    }
}

fn set_gpu_floor(floor: GpuFloor) {
    let mut g = GPU_FLOOR_SYSFS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(m) = g.as_mut() else { return };
    apply_gpu_floor(m, MIN_PWRLEVEL_PATH, floor);
}

fn wake_mid_watchdog() {
    MID_WATCH.notify();
}

/// Updates a tracked KGSL constraint context slot to `target`, returning `(clear_old, set_new)`.
pub(crate) fn assign_ctxt(slot: &mut Option<u32>, target: Option<u32>) -> (Option<u32>, Option<u32>) {
    match target {
        Some(id) => {
            let prev = if *slot != Some(id) { slot.replace(id) } else { None };
            (prev, Some(id))
        }
        None => (None, None),
    }
}

#[derive(Default)]
pub(crate) struct ConstraintOps {
    pub(crate) floor: Option<GpuFloor>,
    pub(crate) uclamp: Option<u32>,
    pub(crate) clear_pwr: Option<u32>,
    pub(crate) set_pwr: Option<u32>,
    pub(crate) clear_l3: Option<u32>,
    pub(crate) set_l3: Option<u32>,
    pub(crate) wake_watch: bool,
}

impl ConstraintOps {
    pub(crate) fn apply(self, dev: &dyn KgslDev) {
        if let Some(floor) = self.floor {
            set_gpu_floor(floor);
        }
        if let Some(u) = self.uclamp {
            set_svm_uclamp(u);
        }
        if let Some(old) = self.clear_pwr {
            let _ = dev.set_pwr_constraint(old, false);
        }
        if let Some(new_id) = self.set_pwr {
            let _ = dev.set_pwr_constraint(new_id, true);
        }
        if let Some(old) = self.clear_l3 {
            let _ = dev.set_l3_constraint(old, false);
        }
        if let Some(new_id) = self.set_l3 {
            let _ = dev.set_l3_constraint(new_id, true);
        }
        if self.wake_watch {
            wake_mid_watchdog();
        }
    }
}

pub(crate) fn plan_policy_action(
    ctrl: &mut PolicyCtrl,
    action: Action,
    drawctxt_id: Option<u32>,
    now_ns: u64,
) -> ConstraintOps {
    let sysfs = ctrl.use_sysfs;
    let target = drawctxt_id.or(ctrl.last_render_ctxt);
    match action {
        Action::None => ConstraintOps::default(),
        Action::Governor => {
            ctrl.top_boost_held = false;
            ctrl.vcpu_uclamp = 0;
            ConstraintOps {
                floor: sysfs.then_some(GpuFloor::Orig),
                uclamp: sysfs.then_some(0),
                clear_pwr: ctrl.constrained_ctxt.take(),
                clear_l3: ctrl.l3_ctxt.take(),
                ..ConstraintOps::default()
            }
        }
        Action::Mid => {
            ctrl.top_boost_held = false;
            ctrl.vcpu_uclamp = UCLAMP_MID;
            ctrl.last_pwr_renew_ns = now_ns;
            let (clear_l3, set_l3) = assign_ctxt(&mut ctrl.l3_ctxt, target);
            ConstraintOps {
                floor: sysfs.then_some(GpuFloor::Mid),
                uclamp: sysfs.then_some(UCLAMP_MID),
                clear_pwr: ctrl.constrained_ctxt.take(),
                clear_l3,
                set_l3,
                wake_watch: sysfs,
                ..ConstraintOps::default()
            }
        }
        Action::Top => {
            let top_uclamp = pcore_fit_uclamp();
            ctrl.top_boost_held = true;
            ctrl.vcpu_uclamp = top_uclamp;
            ctrl.last_active_ns = ctrl.last_active_ns.max(now_ns);
            ctrl.last_pwr_renew_ns = now_ns;
            let (clear_pwr, set_pwr) = assign_ctxt(&mut ctrl.constrained_ctxt, target);
            let (clear_l3, set_l3) = assign_ctxt(&mut ctrl.l3_ctxt, target);
            ConstraintOps {
                floor: sysfs.then_some(GpuFloor::Top),
                uclamp: sysfs.then_some(top_uclamp),
                clear_pwr,
                set_pwr,
                clear_l3,
                set_l3,
                wake_watch: sysfs,
            }
        }
    }
}

/// Applies a policy transition without ever holding `State` or `PolicyCtrl` across KGSL/sysfs calls.
pub(crate) fn apply_policy_action(dev: &dyn KgslDev, pol: &Mutex<PolicyCtrl>, action: Action, drawctxt_id: Option<u32>) {
    if action == Action::None {
        return;
    }
    let ops = {
        let mut ctrl = lock(pol);
        plan_policy_action(&mut ctrl, action, drawctxt_id, xh_core::time::monotonic_ns())
    };
    ops.apply(dev);
}

#[derive(Clone, Copy)]
pub(crate) enum BoostSource {
    Touch,
    Anim,
}

/// Triggers an interactive boost (`touch_activity` or `Class::Front` hint) and re-arms `Top` if idle-released.
pub(crate) fn trigger_interactive_boost(
    dev: &dyn KgslDev,
    pol: &Mutex<PolicyCtrl>,
    source: BoostSource,
    target_ctxt: Option<u32>,
    now_ns: u64,
    nonblocking: bool,
) {
    let ops = {
        let mut ctrl = if nonblocking {
            let Ok(g) = pol.try_lock() else { return };
            g
        } else {
            lock(pol)
        };
        let action = match source {
            BoostSource::Touch => ctrl.pol.touch_activity(now_ns),
            BoostSource::Anim => ctrl.pol.anim_activity(now_ns),
        };
        if action != Action::None {
            plan_policy_action(&mut ctrl, action, target_ctxt, now_ns)
        } else if ctrl.pol.level == policy::Level::Top {
            ctrl.last_active_ns = ctrl.last_active_ns.max(now_ns);
            if !ctrl.top_boost_held {
                plan_policy_action(&mut ctrl, Action::Top, target_ctxt, now_ns)
            } else if target_ctxt.is_some() && (ctrl.constrained_ctxt.is_none() || ctrl.l3_ctxt.is_none()) {
                let (clear_pwr, set_pwr) = if ctrl.constrained_ctxt.is_none() {
                    assign_ctxt(&mut ctrl.constrained_ctxt, target_ctxt)
                } else {
                    (None, None)
                };
                let (clear_l3, set_l3) =
                    if ctrl.l3_ctxt.is_none() { assign_ctxt(&mut ctrl.l3_ctxt, target_ctxt) } else { (None, None) };
                ConstraintOps { clear_pwr, set_pwr, clear_l3, set_l3, ..ConstraintOps::default() }
            } else {
                ConstraintOps::default()
            }
        } else {
            ConstraintOps::default()
        }
    };
    ops.apply(dev);
}

/// Releases any held `PWR_CONSTRAINT` and `L3_PWR_CONSTRAINT` on `drawctxt_id` before destroying it.
pub(crate) fn clear_ctxt_constraint(dev: &dyn KgslDev, pol: &Mutex<PolicyCtrl>, drawctxt_id: u32) {
    let (clear_pwr, clear_l3) = {
        let mut ctrl = lock(pol);
        let pwr = if ctrl.constrained_ctxt == Some(drawctxt_id) {
            ctrl.constrained_ctxt = None;
            true
        } else {
            false
        };
        let l3 = if ctrl.l3_ctxt == Some(drawctxt_id) {
            ctrl.l3_ctxt = None;
            true
        } else {
            false
        };
        if ctrl.last_render_ctxt == Some(drawctxt_id) {
            ctrl.last_render_ctxt = None;
        }
        (pwr, l3)
    };
    if clear_pwr {
        let _ = dev.set_pwr_constraint(drawctxt_id, false);
    }
    if clear_l3 {
        let _ = dev.set_l3_constraint(drawctxt_id, false);
    }
}

fn probe_gpu_floor_sysfs(mid: Option<policy::MidLevel>) -> Option<GpuFloorSysfs> {
    let raw = xh_core::fs::read_bytes(MIN_PWRLEVEL_PATH, 31).ok()?;
    let orig_idx = String::from_utf8_lossy(&raw).trim().parse::<usize>().ok()?;
    let (mid_idx, mid_mhz) = match mid {
        Some(m) if orig_idx > m.pwrlevel_idx => (m.pwrlevel_idx, m.freq_hz / 1_000_000),
        Some(_) => return None,
        None if orig_idx > 0 => (orig_idx, 0),
        None => return None,
    };
    std::fs::write(MIN_PWRLEVEL_PATH, format!("{orig_idx}\n")).ok()?;
    Some(GpuFloorSysfs { orig_idx, mid_idx, mid_mhz, floor: GpuFloor::Orig })
}

fn probe_touch_wake() -> bool {
    std::fs::OpenOptions::new().write(true).open(TOUCH_WAKE_PATH).is_ok()
}

/// Advances idle/Top-release expiration at `now_ns` and applies any resulting drops outside locks.
fn watchdog_step(dev: &dyn KgslDev, pol: &Mutex<PolicyCtrl>, now_ns: u64) -> (bool, Option<u64>) {
    let (ops, acted, deadline_ns) = {
        let mut ctrl = lock(pol);
        if let Some(action) = ctrl.pol.expire_idle(now_ns) {
            (plan_policy_action(&mut ctrl, action, None, now_ns), true, None)
        } else if ctrl.pol.level == policy::Level::Top && ctrl.top_boost_held {
            let anim_until = if ctrl.pol.anim_hold_ns != 0 { ctrl.pol.anim_hold_until_ns } else { 0 };
            let top_dl = ctrl.last_active_ns.saturating_add(TOP_IDLE_RELEASE_NS).max(anim_until);
            if now_ns >= top_dl {
                ctrl.top_boost_held = false;
                ctrl.vcpu_uclamp = 0;
                let sysfs = ctrl.use_sysfs;
                let ops = ConstraintOps {
                    floor: sysfs.then_some(GpuFloor::Orig),
                    uclamp: sysfs.then_some(0),
                    clear_pwr: ctrl.constrained_ctxt.take(),
                    clear_l3: ctrl.l3_ctxt.take(),
                    ..ConstraintOps::default()
                };
                (ops, true, ctrl.pol.next_idle_deadline_ns())
            } else {
                let dl = match ctrl.pol.next_idle_deadline_ns() {
                    Some(d) => Some(d.min(top_dl)),
                    None => Some(top_dl),
                };
                (ConstraintOps::default(), false, dl)
            }
        } else {
            (ConstraintOps::default(), false, ctrl.pol.next_idle_deadline_ns())
        }
    };
    ops.apply(dev);
    (acted, deadline_ns)
}

fn mid_watchdog_main() {
    loop {
        let observed = MID_WATCH.generation();
        let (pol_a, dev_a) = {
            let mut ap = ACTIVE_POL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some((pol_w, dev_w)) = ap.as_ref() else {
                drop(ap);
                MID_WATCH.wait_if_current(observed, None);
                continue;
            };
            let (Some(pol_a), Some(dev_a)) = (pol_w.upgrade(), dev_w.upgrade()) else {
                *ap = None;
                continue;
            };
            (pol_a, dev_a)
        };
        let (acted, deadline_ns) = watchdog_step(dev_a.as_ref(), &pol_a, xh_core::time::monotonic_ns());
        drop(pol_a);
        drop(dev_a);
        if acted {
            continue;
        }
        let duration = match deadline_ns {
            None => None,
            Some(dl) => {
                let now_ns = xh_core::time::monotonic_ns();
                if dl <= now_ns {
                    continue;
                }
                Some(std::time::Duration::from_nanos(dl - now_ns))
            }
        };
        MID_WATCH.wait_if_current(observed, duration);
    }
}

/// Wakes KGSL (`touch_wake`) and arms/re-arms interactive floor (`Mid`/`Top`) on touch input when `kgsl-svm` is active.
pub fn touch_activity(gesture_start: bool) {
    if !OPENED.load(Ordering::Acquire) {
        return;
    }
    if crate::gpu3d_kgsl::OFF_LEVEL.load(Ordering::Relaxed)
        && (!onebridges::brightness::display_on() || crate::display::is_headless())
    {
        return;
    }
    let now_ns = xh_core::time::monotonic_ns();
    if TOUCH_WAKE_OK.load(Ordering::Relaxed) {
        let last = LAST_TOUCH_WAKE_NS.load(Ordering::Relaxed);
        if gesture_start || now_ns.saturating_sub(last) >= TOUCH_WAKE_COOLDOWN_NS {
            LAST_TOUCH_WAKE_NS.store(now_ns, Ordering::Relaxed);
            let _ = std::fs::write(TOUCH_WAKE_PATH, b"1\n");
        }
    }
    let (pol_opt, dev_opt) = {
        let Ok(ap) = ACTIVE_POL.try_lock() else { return };
        let Some((pw, dw)) = ap.as_ref() else { return };
        match (pw.upgrade(), dw.upgrade()) {
            (Some(p), Some(d)) => (p, d),
            _ => return,
        }
    };
    trigger_interactive_boost(dev_opt.as_ref(), &pol_opt, BoostSource::Touch, None, now_ns, true);
}

fn quiesce_pol(dev: &dyn KgslDev, pol: &Mutex<PolicyCtrl>) {
    let cleared = pol.try_lock().ok().map(|mut ctrl| {
        ctrl.top_boost_held = false;
        ctrl.vcpu_uclamp = 0;
        ctrl.pol.quiesce();
        (ctrl.constrained_ctxt.take(), ctrl.l3_ctxt.take())
    });
    if let Some((pwr_id, l3_id)) = cleared {
        if let Some(id) = pwr_id {
            let _ = dev.set_pwr_constraint(id, false);
        }
        if let Some(id) = l3_id {
            let _ = dev.set_l3_constraint(id, false);
        }
    }
}

/// Restores KGSL `min_pwrlevel` and releases any held `PWR_CONSTRAINT` / `L3_PWR_CONSTRAINT` immediately on teardown/quiesce.
pub fn quiesce() {
    if !OPENED.load(Ordering::Acquire) {
        return;
    }
    set_gpu_floor(GpuFloor::Orig);
    set_svm_uclamp(0);
    let pair =
        ACTIVE_POL.try_lock().ok().and_then(|ap| ap.as_ref().and_then(|(pw, dw)| pw.upgrade().zip(dw.upgrade())));
    if let Some((pol_a, dev_a)) = pair {
        quiesce_pol(dev_a.as_ref(), &pol_a);
    }
    wake_mid_watchdog();
}
pub(crate) const MSM_PREP_NOSYNC: u32 = 0x04;
/// Host `MemAvailable` kept free of SVM buffers: an allocation that would leave less is refused (`ENOMEM`) so the
/// guest's client loses its GPU device instead of the host running out of memory (`docs/gpu.md` 2.4e).
const HOST_FLOOR: u64 = 128 << 20;
/// `MemAvailable` is read again after this many bytes of SVM allocations, or after [`ROOM_RECHECK_US`].
const ROOM_RECHECK_BYTES: u64 = 32 << 20;
const ROOM_RECHECK_US: u64 = 1_000_000;

/// Minimum wire length of each `MSM_CCMD_*` request (indexed by `cmd`).
pub(crate) const CCMD_REQ_SIZE: [usize; 12] = [
    0,  // 0: invalid
    16, // 1: MSM_CCMD_NOP
    20, // 2: MSM_CCMD_IOCTL_SIMPLE
    40, // 3: MSM_CCMD_GEM_NEW
    32, // 4: MSM_CCMD_GEM_SET_IOVA (hdr 16 + iova 8 + res_id 4 + tail pad 4)
    24, // 5: MSM_CCMD_GEM_CPU_PREP
    24, // 6: MSM_CCMD_GEM_SET_NAME
    36, // 7: MSM_CCMD_GEM_SUBMIT
    32, // 8: MSM_CCMD_GEM_UPLOAD
    28, // 9: MSM_CCMD_SUBMITQUEUE_QUERY
    24, // 10: MSM_CCMD_WAIT_FENCE
    24, // 11: MSM_CCMD_SET_DEBUGINFO
];

pub(crate) const CCMD_NAMES: [&str; 12] = [
    "INVALID",
    "NOP",
    "IOCTL_SIMPLE",
    "GEM_NEW",
    "GEM_SET_IOVA",
    "GEM_CPU_PREP",
    "GEM_SET_NAME",
    "GEM_SUBMIT",
    "GEM_UPLOAD",
    "SUBMITQUEUE_QUERY",
    "WAIT_FENCE",
    "SET_DEBUGINFO",
];

pub(crate) fn now_us() -> u64 {
    xh_core::time::monotonic_ns() / 1000
}

pub(crate) fn align_up_page(size: u64) -> Option<u64> {
    Some(size.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1))
}

pub(crate) fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    if a_len == 0 || b_len == 0 {
        return false;
    }
    let a_end = a_start.saturating_add(a_len);
    let b_end = b_start.saturating_add(b_len);
    a_start < b_end && b_start < a_end
}

fn entries_overlap(a: &[Entry], b: &[Entry]) -> bool {
    a.iter().any(|ae| b.iter().any(|be| ranges_overlap(ae.addr, u64::from(ae.length), be.addr, u64::from(be.length))))
}

/// Logs renderer errors concisely: the first 64, then every 1000th.
macro_rules! err {
    ($s:expr, $($arg:tt)*) => {{
        let k = $s.errors.fetch_add(1, Ordering::Relaxed);
        if k < 64 || k % 1000 == 0 {
            ($s.log)(0, &format!($($arg)*));
        }
    }};
}

// ---- SVM mapping & guest RAM sync ------------------------------------------------------------------------------------
/// Owned KGSL SVM allocation + fixed-address CPU/GPU mapping.
///
/// Kept alive by `Arc<SvmMapping>` inside both [`CtxBo`] and in-flight [`WaitJob`] closures so KGSL never unmaps or
/// frees a BO while the GPU is still executing against it.
struct SvmMapping {
    id: u32,
    iova: u64,
    ptr: usize,
    mmapsize: u64,
    size: u64,
    use_writeback: bool,
    use_iocoherent: bool,
    dev: Arc<dyn KgslDev>,
    /// The renderer's count of KGSL bytes held (`mmapsize` of every live mapping).
    live: Arc<AtomicU64>,
    /// Per 4 KiB page: the fingerprint ([`page_hash`]) of the page as last synchronized (uploaded or written back),
    /// 0 when not known. An upload copies only pages whose guest fingerprint differs; a write-back copies only pages
    /// whose SVM fingerprint differs (the GPU wrote them).
    hashes: Box<[AtomicU64]>,
}

impl SvmMapping {
    #[inline]
    fn needs_sync_cache(&self) -> bool {
        self.use_writeback && !self.use_iocoherent
    }
}

impl Drop for SvmMapping {
    fn drop(&mut self) {
        if self.ptr != 0 && self.mmapsize > 0 {
            self.dev.munmap_svm(self.ptr as *mut u8, self.mmapsize);
        }
        if self.id != 0 {
            self.dev.free_id(self.id);
        }
        self.live.fetch_sub(self.mmapsize, Ordering::Relaxed);
    }
}

/// Immutable guest RAM mapping descriptor passed to sync workers.
#[derive(Clone, Copy)]
pub(crate) struct GuestRam {
    pub(crate) host: usize,
    pub(crate) phys: u64,
    pub(crate) size: u64,
}

/// Validates guest physical `Entry` segments against `[ram_phys, ram_phys + ram_size)` and returns their total length.
pub(crate) fn validate_entries(ram_phys: u64, ram_size: u64, entries: &[Entry]) -> Result<u64, Errno> {
    if entries.is_empty() {
        return Err(Errno(libc::EINVAL));
    }
    let mut total = 0u64;
    for e in entries {
        let len = u64::from(e.length);
        if len == 0
            || (e.addr | len) & (PAGE_SIZE - 1) != 0
            || e.addr < ram_phys
            || e.addr - ram_phys > ram_size
            || len > ram_size - (e.addr - ram_phys)
        {
            return Err(Errno(libc::EINVAL));
        }
        total = total.checked_add(len).ok_or(Errno(libc::EINVAL))?;
    }
    Ok(total)
}

pub(crate) fn coalesce_entries(entries: &[Entry]) -> Arc<[Entry]> {
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    for &e in entries {
        if let Some(last) = out.last_mut() {
            if last.addr.checked_add(u64::from(last.length)) == Some(e.addr) {
                if let Some(sum) = last.length.checked_add(e.length) {
                    last.length = sum;
                    continue;
                }
            }
        }
        out.push(e);
    }
    Arc::from(out)
}

/// Hints a streaming L1 read prefetch (non-temporal where supported) for `p`.
///
/// # Safety
/// `p` must point inside valid mapped memory (hardware ignores unmapped/faulting prefetches).
#[inline(always)]
unsafe fn prefetch_stream(p: *const u8) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `prfm pldl1strm` is a read-only architectural hint that never faults or writes memory.
    unsafe {
        std::arch::asm!("prfm pldl1strm, [{p}]", p = in(reg) p, options(nostack, preserves_flags, readonly));
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = p;
}

/// Scalar 4-lane xor-multiply-rotate 64-bit fingerprint of `p[..len]` (never 0).
///
/// # Safety
/// `p` must be valid for reads of `len` bytes.
#[cfg(any(not(target_arch = "aarch64"), test))]
#[inline]
unsafe fn page_hash_scalar(p: *const u8, len: usize) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h = [K, 0xc2b2_ae3d_27d4_eb4f, 0x1656_67b1_9e37_79f9, 0x27d4_eb2f_1656_67c5];
    let words = len / 8;
    let mut i = 0usize;
    while i + 4 <= words {
        for (l, lane) in h.iter_mut().enumerate() {
            // SAFETY: `(i + l) * 8 + 8 <= words * 8 <= len`.
            let w = unsafe { std::ptr::read_unaligned(p.add((i + l) * 8).cast::<u64>()) };
            *lane = (*lane ^ w).wrapping_mul(K).rotate_left(29);
        }
        i += 4;
    }
    while i < words {
        // SAFETY: `i * 8 + 8 <= words * 8 <= len`.
        let w = unsafe { std::ptr::read_unaligned(p.add(i * 8).cast::<u64>()) };
        h[0] = (h[0] ^ w).wrapping_mul(K).rotate_left(29);
        i += 1;
    }
    for j in words * 8..len {
        // SAFETY: `j < len`.
        h[1] = (h[1] ^ u64::from(unsafe { *p.add(j) })).wrapping_mul(K).rotate_left(29);
    }
    let mut x = h[0] ^ h[1].rotate_left(17) ^ h[2].rotate_left(31) ^ h[3].rotate_left(47) ^ len as u64;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x | 1
}

/// 128-bit AArch64 NEON XXH3-style 64-byte/iter fingerprint of `p[..len]` with branchless streaming prefetch (never 0).
///
/// # Safety
/// `p` must be valid for reads of `len` bytes.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn page_hash_neon(p: *const u8, len: usize) -> u64 {
    use core::arch::aarch64::{
        vaddq_u64, veorq_u64, vextq_u64, vgetq_lane_u64, vld1q_u64, vld1q_u8, vmlal_u32, vmovn_u64,
        vreinterpretq_u64_u8, vshrn_n_u64,
    };

    const S0: [u64; 2] = [0x9e37_79b9_7f4a_7c15, 0xc2b2_ae3d_27d4_eb4f];
    const I0: [u64; 2] = [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344];
    const I1: [u64; 2] = [0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89];
    const I2: [u64; 2] = [0x4528_21e6_38d0_1377, 0xbe54_66cf_34e9_0c6c];
    const I3: [u64; 2] = [0xc0ac_29b7_c97c_50dd, 0x3f84_d5b5_b547_0917];
    const K1_INIT: [u64; 2] = [0x1656_67b1_9e37_79f9, 0x27d4_eb2f_1656_67c5];
    const K2_INIT: [u64; 2] = [0xd6e8_feb8_6659_fd93, 0xa5a3_564e_27f8_865d];
    const K3_INIT: [u64; 2] = [0x517c_c1b7_2722_0a95, 0x94d0_49bb_1331_11eb];

    // SAFETY: stack constants are initialized 16-byte arrays.
    let step_k = unsafe { vld1q_u64(S0.as_ptr()) };
    // SAFETY: stack constants are initialized 16-byte arrays.
    let (mut acc0, mut acc1, mut acc2, mut acc3) =
        unsafe { (vld1q_u64(I0.as_ptr()), vld1q_u64(I1.as_ptr()), vld1q_u64(I2.as_ptr()), vld1q_u64(I3.as_ptr())) };
    // SAFETY: stack constants are initialized 16-byte arrays.
    let (mut k0, mut k1, mut k2, mut k3) = unsafe {
        (vld1q_u64(S0.as_ptr()), vld1q_u64(K1_INIT.as_ptr()), vld1q_u64(K2_INIT.as_ptr()), vld1q_u64(K3_INIT.as_ptr()))
    };

    macro_rules! mix16 {
        ($acc:expr, $ptr:expr, $key:expr) => {{
            let d = vreinterpretq_u64_u8(vld1q_u8($ptr));
            let x = veorq_u64(d, $key);
            let d_swap = vextq_u64::<1>(d, d);
            $acc = vaddq_u64($acc, d_swap);
            $acc = vmlal_u32($acc, vmovn_u64(x), vshrn_n_u64::<32>(x));
        }};
    }

    let aligned_end = len & !63;
    let fast_pre_end = aligned_end.saturating_sub(256);
    let mut off = 0usize;

    while off < fast_pre_end {
        // SAFETY: `off + 256 < len` and `off + 64 <= len`, and `prefetch_stream` ignores faults.
        unsafe {
            prefetch_stream(p.add(off + 256));
            mix16!(acc0, p.add(off), k0);
            mix16!(acc1, p.add(off + 16), k1);
            mix16!(acc2, p.add(off + 32), k2);
            mix16!(acc3, p.add(off + 48), k3);
            k0 = vaddq_u64(k0, step_k);
            k1 = vaddq_u64(k1, step_k);
            k2 = vaddq_u64(k2, step_k);
            k3 = vaddq_u64(k3, step_k);
        }
        off += 64;
    }

    while off < aligned_end {
        // SAFETY: `off + 64 <= aligned_end <= len`.
        unsafe {
            mix16!(acc0, p.add(off), k0);
            mix16!(acc1, p.add(off + 16), k1);
            mix16!(acc2, p.add(off + 32), k2);
            mix16!(acc3, p.add(off + 48), k3);
            k0 = vaddq_u64(k0, step_k);
            k1 = vaddq_u64(k1, step_k);
            k2 = vaddq_u64(k2, step_k);
            k3 = vaddq_u64(k3, step_k);
        }
        off += 64;
    }

    while off + 16 <= len {
        // SAFETY: `off + 16 <= len`.
        unsafe {
            mix16!(acc0, p.add(off), k0);
            k0 = vaddq_u64(k0, step_k);
        }
        off += 16;
    }

    let mut h_tail = 0x9e37_79b9_7f4a_7c15u64;
    while off + 8 <= len {
        // SAFETY: `off + 8 <= len`.
        let w = unsafe { std::ptr::read_unaligned(p.add(off).cast::<u64>()) };
        h_tail = (h_tail ^ w).wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(29);
        off += 8;
    }
    while off < len {
        // SAFETY: `off < len`.
        h_tail = (h_tail ^ u64::from(unsafe { *p.add(off) })).wrapping_mul(0x1656_67b1_9e37_79f9).rotate_left(13);
        off += 1;
    }

    // SAFETY: lane indices 0 and 1 are in bounds for `uint64x2_t`.
    let (a0, a1, a2, a3, a4, a5, a6, a7) = unsafe {
        (
            vgetq_lane_u64::<0>(acc0),
            vgetq_lane_u64::<1>(acc0),
            vgetq_lane_u64::<0>(acc1),
            vgetq_lane_u64::<1>(acc1),
            vgetq_lane_u64::<0>(acc2),
            vgetq_lane_u64::<1>(acc2),
            vgetq_lane_u64::<0>(acc3),
            vgetq_lane_u64::<1>(acc3),
        )
    };
    let mut x = a0
        ^ a1.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(7)
        ^ a2.wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(13)
        ^ a3.wrapping_mul(0x1656_67b1_9e37_79f9).rotate_left(19)
        ^ a4.wrapping_mul(0x27d4_eb2f_1656_67c5).rotate_left(29)
        ^ a5.wrapping_mul(0xd6e8_feb8_6659_fd93).rotate_left(37)
        ^ a6.wrapping_mul(0xa5a3_564e_27f8_865d).rotate_left(43)
        ^ a7.wrapping_mul(0x517c_c1b7_2722_0a95).rotate_left(53)
        ^ h_tail
        ^ (len as u64);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x | 1
}

#[cfg(target_arch = "aarch64")]
fn has_crc32() -> bool {
    static HAS_CRC32: AtomicU8 = AtomicU8::new(0);
    let cached = HAS_CRC32.load(Ordering::Relaxed);
    if cached != 0 {
        return cached == 2;
    }
    let supported = {
        #[cfg(any(target_os = "android", target_os = "linux"))]
        {
            const HWCAP_CRC32: libc::c_ulong = 1 << 7;
            // SAFETY: `getauxval(AT_HWCAP)` is a read-only process auxiliary vector lookup.
            (unsafe { libc::getauxval(libc::AT_HWCAP) } & HWCAP_CRC32) != 0
        }
        #[cfg(not(any(target_os = "android", target_os = "linux")))]
        {
            false
        }
    };
    HAS_CRC32.store(if supported { 2 } else { 1 }, Ordering::Relaxed);
    supported
}

/// 4-lane hardware ARMv8.1 CRC32C 64-byte/iter fingerprint of `p[..len]` with streaming prefetch (never 0).
///
/// # Safety
/// `p` must be valid for reads of `len` bytes, and caller must have verified `has_crc32()`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn page_hash_crc32(p: *const u8, len: usize) -> u64 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};

    let mut c0: u32 = 0x9e37_79b9;
    let mut c1: u32 = 0xc2b2_ae3d;
    let mut c2: u32 = 0x1656_67b1;
    let mut c3: u32 = 0x27d4_eb2f;

    let aligned_end = len & !63;
    let fast_pre_end = aligned_end.saturating_sub(256);
    let mut off = 0usize;

    while off < fast_pre_end {
        // SAFETY: `off + 256 < len` and `off + 64 <= len`, and `prefetch_stream` ignores faults.
        unsafe {
            prefetch_stream(p.add(off + 256));
            c0 = __crc32cd(c0, p.add(off).cast::<u64>().read_unaligned());
            c1 = __crc32cd(c1, p.add(off + 8).cast::<u64>().read_unaligned());
            c2 = __crc32cd(c2, p.add(off + 16).cast::<u64>().read_unaligned());
            c3 = __crc32cd(c3, p.add(off + 24).cast::<u64>().read_unaligned());
            c0 = __crc32cd(c0, p.add(off + 32).cast::<u64>().read_unaligned());
            c1 = __crc32cd(c1, p.add(off + 40).cast::<u64>().read_unaligned());
            c2 = __crc32cd(c2, p.add(off + 48).cast::<u64>().read_unaligned());
            c3 = __crc32cd(c3, p.add(off + 56).cast::<u64>().read_unaligned());
        }
        off += 64;
    }

    while off < aligned_end {
        // SAFETY: `off + 64 <= aligned_end <= len`.
        unsafe {
            c0 = __crc32cd(c0, p.add(off).cast::<u64>().read_unaligned());
            c1 = __crc32cd(c1, p.add(off + 8).cast::<u64>().read_unaligned());
            c2 = __crc32cd(c2, p.add(off + 16).cast::<u64>().read_unaligned());
            c3 = __crc32cd(c3, p.add(off + 24).cast::<u64>().read_unaligned());
            c0 = __crc32cd(c0, p.add(off + 32).cast::<u64>().read_unaligned());
            c1 = __crc32cd(c1, p.add(off + 40).cast::<u64>().read_unaligned());
            c2 = __crc32cd(c2, p.add(off + 48).cast::<u64>().read_unaligned());
            c3 = __crc32cd(c3, p.add(off + 56).cast::<u64>().read_unaligned());
        }
        off += 64;
    }

    while off + 8 <= len {
        // SAFETY: `off + 8 <= len`.
        unsafe {
            c0 = __crc32cd(c0, p.add(off).cast::<u64>().read_unaligned());
        }
        off += 8;
    }
    while off < len {
        // SAFETY: `off < len`.
        unsafe {
            c1 = __crc32cb(c1, *p.add(off));
        }
        off += 1;
    }

    let lo = u64::from(c0) | (u64::from(c1) << 32);
    let hi = u64::from(c2) | (u64::from(c3) << 32);
    let mut x = lo ^ hi.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29) ^ (len as u64);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x | 1
}

/// 64-bit fingerprint of `p[..len]` (never 0: 0 marks a page whose content is not known). Uses 4-lane hardware
/// `CRC32C` on ARMv8.1+ (falling back to NEON [`page_hash_neon`] when `HWCAP_CRC32` is absent) and
/// [`page_hash_scalar`] elsewhere.
///
/// # Safety
/// `p` must be valid for reads of `len` bytes.
#[inline]
unsafe fn page_hash(p: *const u8, len: usize) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        if has_crc32() {
            // SAFETY: caller guarantees `p` is readable for `len` bytes and `has_crc32()` verified `HWCAP_CRC32`.
            unsafe { page_hash_crc32(p, len) }
        } else {
            // SAFETY: caller guarantees `p` is readable for `len` bytes.
            unsafe { page_hash_neon(p, len) }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    // SAFETY: caller guarantees `p` is readable for `len` bytes.
    unsafe {
        page_hash_scalar(p, len)
    }
}

/// Copies `len` bytes from `src` to `dst` while computing the exact same 64-bit fingerprint as [`page_hash_scalar`].
///
/// # Safety
/// `src` must be valid for reads of `len` bytes, `dst` must be valid for writes of `len` bytes, and the two ranges
/// must not overlap.
#[cfg(not(target_arch = "aarch64"))]
#[inline]
unsafe fn copy_and_hash_scalar(src: *const u8, dst: *mut u8, len: usize) -> u64 {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h = [K, 0xc2b2_ae3d_27d4_eb4f, 0x1656_67b1_9e37_79f9, 0x27d4_eb2f_1656_67c5];
    let words = len / 8;
    let mut i = 0usize;
    while i + 4 <= words {
        for (l, lane) in h.iter_mut().enumerate() {
            let off = (i + l) * 8;
            // SAFETY: `off + 8 <= words * 8 <= len`; `src` and `dst` are valid and non-overlapping.
            let w = unsafe { std::ptr::read_unaligned(src.add(off).cast::<u64>()) };
            // SAFETY: as for the read: `off + 8 <= len` bytes of `dst`.
            unsafe { std::ptr::write_unaligned(dst.add(off).cast::<u64>(), w) };
            *lane = (*lane ^ w).wrapping_mul(K).rotate_left(29);
        }
        i += 4;
    }
    while i < words {
        let off = i * 8;
        // SAFETY: `off + 8 <= words * 8 <= len`; `src` and `dst` are valid and non-overlapping.
        let w = unsafe { std::ptr::read_unaligned(src.add(off).cast::<u64>()) };
        // SAFETY: as for the read: `off + 8 <= len` bytes of `dst`.
        unsafe { std::ptr::write_unaligned(dst.add(off).cast::<u64>(), w) };
        h[0] = (h[0] ^ w).wrapping_mul(K).rotate_left(29);
        i += 1;
    }
    for j in words * 8..len {
        // SAFETY: `j < len`; `src` and `dst` are valid and non-overlapping.
        let b = unsafe { *src.add(j) };
        // SAFETY: `j < len` bytes of `dst`.
        unsafe { *dst.add(j) = b };
        h[1] = (h[1] ^ u64::from(b)).wrapping_mul(K).rotate_left(29);
    }
    let mut x = h[0] ^ h[1].rotate_left(17) ^ h[2].rotate_left(31) ^ h[3].rotate_left(47) ^ len as u64;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x | 1
}

/// Copies `len` bytes from `src` to `dst` in one pass while computing the exact same fingerprint as [`page_hash_neon`].
///
/// # Safety
/// `src` must be valid for reads of `len` bytes, `dst` must be valid for writes of `len` bytes, and the two ranges
/// must not overlap.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn copy_and_hash_neon(src: *const u8, dst: *mut u8, len: usize) -> u64 {
    use core::arch::aarch64::{
        vaddq_u64, veorq_u64, vextq_u64, vgetq_lane_u64, vld1q_u64, vld1q_u8, vmlal_u32, vmovn_u64,
        vreinterpretq_u64_u8, vshrn_n_u64, vst1q_u8,
    };

    const S0: [u64; 2] = [0x9e37_79b9_7f4a_7c15, 0xc2b2_ae3d_27d4_eb4f];
    const I0: [u64; 2] = [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344];
    const I1: [u64; 2] = [0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89];
    const I2: [u64; 2] = [0x4528_21e6_38d0_1377, 0xbe54_66cf_34e9_0c6c];
    const I3: [u64; 2] = [0xc0ac_29b7_c97c_50dd, 0x3f84_d5b5_b547_0917];
    const K1_INIT: [u64; 2] = [0x1656_67b1_9e37_79f9, 0x27d4_eb2f_1656_67c5];
    const K2_INIT: [u64; 2] = [0xd6e8_feb8_6659_fd93, 0xa5a3_564e_27f8_865d];
    const K3_INIT: [u64; 2] = [0x517c_c1b7_2722_0a95, 0x94d0_49bb_1331_11eb];

    // SAFETY: stack constants are initialized 16-byte arrays.
    let step_k = unsafe { vld1q_u64(S0.as_ptr()) };
    // SAFETY: stack constants are initialized 16-byte arrays.
    let (mut acc0, mut acc1, mut acc2, mut acc3) =
        unsafe { (vld1q_u64(I0.as_ptr()), vld1q_u64(I1.as_ptr()), vld1q_u64(I2.as_ptr()), vld1q_u64(I3.as_ptr())) };
    // SAFETY: stack constants are initialized 16-byte arrays.
    let (mut k0, mut k1, mut k2, mut k3) = unsafe {
        (vld1q_u64(S0.as_ptr()), vld1q_u64(K1_INIT.as_ptr()), vld1q_u64(K2_INIT.as_ptr()), vld1q_u64(K3_INIT.as_ptr()))
    };

    macro_rules! mix_copy16 {
        ($acc:expr, $pos:expr, $key:expr) => {{
            let v = vld1q_u8(src.add($pos));
            vst1q_u8(dst.add($pos), v);
            let d = vreinterpretq_u64_u8(v);
            let x = veorq_u64(d, $key);
            let d_swap = vextq_u64::<1>(d, d);
            $acc = vaddq_u64($acc, d_swap);
            $acc = vmlal_u32($acc, vmovn_u64(x), vshrn_n_u64::<32>(x));
        }};
    }

    let aligned_end = len & !63;
    let fast_pre_end = aligned_end.saturating_sub(256);
    let mut off = 0usize;

    while off < fast_pre_end {
        // SAFETY: `off + 256 < len` and `off + 64 <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            prefetch_stream(src.add(off + 256));
            mix_copy16!(acc0, off, k0);
            mix_copy16!(acc1, off + 16, k1);
            mix_copy16!(acc2, off + 32, k2);
            mix_copy16!(acc3, off + 48, k3);
            k0 = vaddq_u64(k0, step_k);
            k1 = vaddq_u64(k1, step_k);
            k2 = vaddq_u64(k2, step_k);
            k3 = vaddq_u64(k3, step_k);
        }
        off += 64;
    }

    while off < aligned_end {
        // SAFETY: `off + 64 <= aligned_end <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            mix_copy16!(acc0, off, k0);
            mix_copy16!(acc1, off + 16, k1);
            mix_copy16!(acc2, off + 32, k2);
            mix_copy16!(acc3, off + 48, k3);
            k0 = vaddq_u64(k0, step_k);
            k1 = vaddq_u64(k1, step_k);
            k2 = vaddq_u64(k2, step_k);
            k3 = vaddq_u64(k3, step_k);
        }
        off += 64;
    }

    while off + 16 <= len {
        // SAFETY: `off + 16 <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            mix_copy16!(acc0, off, k0);
            k0 = vaddq_u64(k0, step_k);
        }
        off += 16;
    }

    let mut h_tail = 0x9e37_79b9_7f4a_7c15u64;
    while off + 8 <= len {
        // SAFETY: `off + 8 <= len`, `src` and `dst` are non-overlapping.
        let w = unsafe {
            let w = std::ptr::read_unaligned(src.add(off).cast::<u64>());
            std::ptr::write_unaligned(dst.add(off).cast::<u64>(), w);
            w
        };
        h_tail = (h_tail ^ w).wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(29);
        off += 8;
    }
    while off < len {
        // SAFETY: `off < len`, `src` and `dst` are non-overlapping.
        let b = unsafe {
            let b = *src.add(off);
            *dst.add(off) = b;
            b
        };
        h_tail = (h_tail ^ u64::from(b)).wrapping_mul(0x1656_67b1_9e37_79f9).rotate_left(13);
        off += 1;
    }

    // SAFETY: lane indices 0 and 1 are in bounds for `uint64x2_t`.
    let (a0, a1, a2, a3, a4, a5, a6, a7) = unsafe {
        (
            vgetq_lane_u64::<0>(acc0),
            vgetq_lane_u64::<1>(acc0),
            vgetq_lane_u64::<0>(acc1),
            vgetq_lane_u64::<1>(acc1),
            vgetq_lane_u64::<0>(acc2),
            vgetq_lane_u64::<1>(acc2),
            vgetq_lane_u64::<0>(acc3),
            vgetq_lane_u64::<1>(acc3),
        )
    };
    let mut x = a0
        ^ a1.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(7)
        ^ a2.wrapping_mul(0xc2b2_ae3d_27d4_eb4f).rotate_left(13)
        ^ a3.wrapping_mul(0x1656_67b1_9e37_79f9).rotate_left(19)
        ^ a4.wrapping_mul(0x27d4_eb2f_1656_67c5).rotate_left(29)
        ^ a5.wrapping_mul(0xd6e8_feb8_6659_fd93).rotate_left(37)
        ^ a6.wrapping_mul(0xa5a3_564e_27f8_865d).rotate_left(43)
        ^ a7.wrapping_mul(0x517c_c1b7_2722_0a95).rotate_left(53)
        ^ h_tail
        ^ (len as u64);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x | 1
}

/// Copies `len` bytes from `src` to `dst` in one pass while computing the exact same fingerprint as [`page_hash_crc32`].
///
/// # Safety
/// `src` and `dst` must be valid for `len` bytes, non-overlapping, and caller must have verified `has_crc32()`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn copy_and_hash_crc32(src: *const u8, dst: *mut u8, len: usize) -> u64 {
    use core::arch::aarch64::{__crc32cb, __crc32cd};

    let mut c0: u32 = 0x9e37_79b9;
    let mut c1: u32 = 0xc2b2_ae3d;
    let mut c2: u32 = 0x1656_67b1;
    let mut c3: u32 = 0x27d4_eb2f;

    macro_rules! copy_u64_crc {
        ($acc:expr, $pos:expr) => {{
            let w = src.add($pos).cast::<u64>().read_unaligned();
            dst.add($pos).cast::<u64>().write_unaligned(w);
            $acc = __crc32cd($acc, w);
        }};
    }

    let aligned_end = len & !63;
    let fast_pre_end = aligned_end.saturating_sub(256);
    let mut off = 0usize;

    while off < fast_pre_end {
        // SAFETY: `off + 256 < len` and `off + 64 <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            prefetch_stream(src.add(off + 256));
            copy_u64_crc!(c0, off);
            copy_u64_crc!(c1, off + 8);
            copy_u64_crc!(c2, off + 16);
            copy_u64_crc!(c3, off + 24);
            copy_u64_crc!(c0, off + 32);
            copy_u64_crc!(c1, off + 40);
            copy_u64_crc!(c2, off + 48);
            copy_u64_crc!(c3, off + 56);
        }
        off += 64;
    }

    while off < aligned_end {
        // SAFETY: `off + 64 <= aligned_end <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            copy_u64_crc!(c0, off);
            copy_u64_crc!(c1, off + 8);
            copy_u64_crc!(c2, off + 16);
            copy_u64_crc!(c3, off + 24);
            copy_u64_crc!(c0, off + 32);
            copy_u64_crc!(c1, off + 40);
            copy_u64_crc!(c2, off + 48);
            copy_u64_crc!(c3, off + 56);
        }
        off += 64;
    }

    while off + 8 <= len {
        // SAFETY: `off + 8 <= len`, `src` and `dst` are non-overlapping.
        unsafe {
            copy_u64_crc!(c0, off);
        }
        off += 8;
    }
    while off < len {
        // SAFETY: `off < len`, `src` and `dst` are non-overlapping.
        unsafe {
            let b = *src.add(off);
            *dst.add(off) = b;
            c1 = __crc32cb(c1, b);
        }
        off += 1;
    }

    let lo = u64::from(c0) | (u64::from(c1) << 32);
    let hi = u64::from(c2) | (u64::from(c3) << 32);
    let mut x = lo ^ hi.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29) ^ (len as u64);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x | 1
}

/// Copies `len` bytes from `src` to `dst` while computing the exact same 64-bit fingerprint as [`page_hash`].
/// Reading each word from `src` once avoids a slow WC/uncached readback from SVM memory after the copy.
///
/// # Safety
/// `src` must be valid for reads of `len` bytes, `dst` must be valid for writes of `len` bytes, and the two ranges
/// must not overlap.
#[inline]
unsafe fn copy_and_hash(src: *const u8, dst: *mut u8, len: usize) -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        if has_crc32() {
            // SAFETY: `src` and `dst` are valid non-overlapping `len`-byte slices and `has_crc32()` verified HWCAP_CRC32.
            unsafe { copy_and_hash_crc32(src, dst, len) }
        } else {
            // SAFETY: `src` and `dst` are valid non-overlapping `len`-byte slices.
            unsafe { copy_and_hash_neon(src, dst, len) }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    // SAFETY: `src` and `dst` are valid non-overlapping `len`-byte slices.
    unsafe {
        copy_and_hash_scalar(src, dst, len)
    }
}
/// The index of the fingerprint slot ([`SvmMapping::hashes`]) of the step at SVM offset `abs` of `step` bytes, when
/// that step is one whole page (or the mapping's last, shorter one); `None` for a piece of a page (entries not cut on
/// page boundaries), which takes the byte-compare path every time.
#[inline]
fn page_slot(svm: &SvmMapping, abs: u64, step: usize) -> Option<usize> {
    let whole = step as u64 == PAGE_SIZE || abs + step as u64 == svm.size;
    (abs % PAGE_SIZE == 0 && whole).then_some((abs / PAGE_SIZE) as usize).filter(|&i| i < svm.hashes.len())
}

/// Compares `a[..len]` and `b[..len]` in 64-byte (8 x `u64`) unrolled chunks, returning the byte offset of the first
/// mismatching byte or `None` when equal.
///
/// # Safety
/// Both `a` and `b` must be valid for reads of `len` bytes.
#[inline]
unsafe fn first_diff_u64(a: *const u8, b: *const u8, len: usize) -> Option<usize> {
    let mut off = 0usize;
    while off + 64 <= len {
        // SAFETY: `off + 64 <= len`, and caller guarantees `a` and `b` are readable for `len` bytes.
        unsafe {
            let ap = a.add(off).cast::<u64>();
            let bp = b.add(off).cast::<u64>();
            let d0 = ap.read_unaligned() ^ bp.read_unaligned();
            let d1 = ap.add(1).read_unaligned() ^ bp.add(1).read_unaligned();
            let d2 = ap.add(2).read_unaligned() ^ bp.add(2).read_unaligned();
            let d3 = ap.add(3).read_unaligned() ^ bp.add(3).read_unaligned();
            let d4 = ap.add(4).read_unaligned() ^ bp.add(4).read_unaligned();
            let d5 = ap.add(5).read_unaligned() ^ bp.add(5).read_unaligned();
            let d6 = ap.add(6).read_unaligned() ^ bp.add(6).read_unaligned();
            let d7 = ap.add(7).read_unaligned() ^ bp.add(7).read_unaligned();
            if (d0 | d1 | d2 | d3 | d4 | d5 | d6 | d7) != 0 {
                let diffs = [d0, d1, d2, d3, d4, d5, d6, d7];
                for (i, d) in diffs.into_iter().enumerate() {
                    if d != 0 {
                        let byte_in_word = (d.to_le().trailing_zeros() / 8) as usize;
                        return Some(off + i * 8 + byte_in_word);
                    }
                }
            }
        }
        off += 64;
    }
    while off + 8 <= len {
        // SAFETY: `off + 8 <= len`, and caller guarantees `a` and `b` are readable for `len` bytes.
        unsafe {
            let d = a.add(off).cast::<u64>().read_unaligned() ^ b.add(off).cast::<u64>().read_unaligned();
            if d != 0 {
                let byte_in_word = (d.to_le().trailing_zeros() / 8) as usize;
                return Some(off + byte_in_word);
            }
        }
        off += 8;
    }
    while off < len {
        // SAFETY: `off < len`, and caller guarantees `a` and `b` are readable for `len` bytes.
        unsafe {
            if *a.add(off) != *b.add(off) {
                return Some(off);
            }
        }
        off += 1;
    }
    None
}

/// Copies modified 4 KiB pages from guest RAM `entries` into `svm` over `[chunk_off, chunk_off + chunk_len)`,
/// flushing dirty runs coalesced across gaps `<= COALESCE_GAP` when `svm.needs_sync_cache()`.
/// Returns `(copied_bytes, scanned_bytes)`.
fn sync_guest_to_svm_range(
    entries: &[Entry],
    ram: GuestRam,
    svm: &SvmMapping,
    force_full: bool,
    chunk: SyncSlice,
) -> (u64, u64) {
    if svm.ptr == 0 || svm.size == 0 || chunk.len == 0 || chunk.svm_off >= svm.size {
        return (0, 0);
    }
    let limit = chunk.len.min(svm.size - chunk.svm_off);
    let need_cache = svm.needs_sync_cache();
    let mut svm_off = chunk.svm_off;
    let mut rem = limit;
    let mut entry_idx = chunk.entry_idx;
    let mut entry_pos = chunk.entry_pos;
    let mut run_lo = 0u64;
    let mut run_hi = 0u64;
    let mut copied = 0u64;
    let mut scanned = 0u64;

    while rem > 0 && entry_idx < entries.len() {
        let e = entries[entry_idx];
        let e_len = u64::from(e.length);
        if entry_pos >= e_len {
            entry_idx += 1;
            entry_pos = 0;
            continue;
        }
        let seg_len = (e_len - entry_pos).min(rem);
        if e.addr < ram.phys || e.addr - ram.phys > ram.size || entry_pos + seg_len > ram.size - (e.addr - ram.phys) {
            break;
        }
        let base_off = (e.addr - ram.phys) + entry_pos;
        if let Some(ne) = entries.get(entry_idx + 1) {
            if ne.length > 0
                && ne.addr >= ram.phys
                && ne.addr - ram.phys <= ram.size
                && u64::from(ne.length) <= ram.size - (ne.addr - ram.phys)
            {
                let next_base = (ram.host + (ne.addr - ram.phys) as usize) as *const u8;
                // SAFETY: `ne.addr..ne.addr+ne.length` lies within `[ram.phys, ram.phys + ram.size)` and prefetch ignores faults.
                unsafe {
                    prefetch_stream(next_base);
                    if ne.length >= 320 {
                        prefetch_stream(next_base.add(256));
                    }
                    if ne.length >= 576 {
                        prefetch_stream(next_base.add(512));
                    }
                    if ne.length >= 1088 {
                        prefetch_stream(next_base.add(1024));
                    }
                }
            }
        }
        if let Some(ne2) = entries.get(entry_idx + 2) {
            if ne2.length > 0
                && ne2.addr >= ram.phys
                && ne2.addr - ram.phys <= ram.size
                && u64::from(ne2.length) <= ram.size - (ne2.addr - ram.phys)
            {
                let base2 = (ram.host + (ne2.addr - ram.phys) as usize) as *const u8;
                // SAFETY: `ne2.addr..ne2.addr+ne2.length` lies within `[ram.phys, ram.phys + ram.size)` and prefetch ignores faults.
                unsafe {
                    prefetch_stream(base2);
                    if ne2.length >= 320 {
                        prefetch_stream(base2.add(256));
                    }
                }
            }
        }
        if let Some(ne3) = entries.get(entry_idx + 3) {
            if ne3.length > 0 && ne3.addr >= ram.phys && ne3.addr - ram.phys < ram.size {
                // SAFETY: `ne3.addr` lies within `[ram.phys, ram.phys + ram.size)` and prefetch ignores faults.
                unsafe { prefetch_stream((ram.host + (ne3.addr - ram.phys) as usize) as *const u8) };
            }
        }
        let mut pos = 0u64;
        while pos < seg_len {
            let step = (seg_len - pos).min(SYNC_CHUNK as u64) as usize;
            let g_ptr = (ram.host + (base_off + pos) as usize) as *const u8;
            let s_ptr = (svm.ptr + (svm_off + pos) as usize) as *mut u8;
            if pos + SYNC_CHUNK as u64 <= seg_len.saturating_sub(64) {
                // SAFETY: `pos + SYNC_CHUNK` is strictly inside the validated segment `[base_off, base_off + seg_len)`.
                unsafe { prefetch_stream(g_ptr.add(SYNC_CHUNK)) };
            }
            scanned += step as u64;

            // A whole page with a known fingerprint is compared by it: one read of the guest page, none of the SVM
            // copy. A page not known yet (0: new mapping, GEM_UPLOAD) is compared byte by byte and then fingerprinted.
            let slot = page_slot(svm, svm_off + pos, step);
            let known = slot.map_or(0, |i| svm.hashes[i].load(Ordering::Relaxed));
            let copy_off = match slot {
                _ if force_full => Some(0usize),
                Some(_) if known != 0 => {
                    // SAFETY: `g_ptr..g_ptr+step` validated within guest RAM.
                    let h = unsafe { page_hash(g_ptr, step) };
                    (known != h).then_some(0usize)
                }
                // SAFETY: `g_ptr..g_ptr+step` validated within guest RAM and `s_ptr..s_ptr+step` within `svm.size`.
                _ => unsafe { first_diff_u64(g_ptr, s_ptr, step) }.map(|d| d & !7),
            };

            if let Some(off) = copy_off {
                if off == 0 {
                    if let Some(i) = slot {
                        // Single-pass copy + fingerprint from cached guest RAM (avoids WC/uncached SVM readback).
                        // SAFETY: guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                        let h = unsafe { copy_and_hash(g_ptr, s_ptr, step) };
                        svm.hashes[i].store(h, Ordering::Relaxed);
                    } else {
                        // SAFETY: guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                        unsafe { std::ptr::copy_nonoverlapping(g_ptr, s_ptr, step) };
                    }
                } else {
                    // SAFETY: `off <= step`; guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                    unsafe { std::ptr::copy_nonoverlapping(g_ptr.add(off), s_ptr.add(off), step - off) };
                    if let Some(i) = slot {
                        // SAFETY: `s_ptr..s_ptr+step` lies within `svm.size`.
                        svm.hashes[i].store(unsafe { page_hash(s_ptr, step) }, Ordering::Relaxed);
                    }
                }
            } else if let Some(i) = slot.filter(|_| known == 0) {
                // The fingerprint of what the GPU will see (the copy, not the guest page, which may change).
                // SAFETY: `s_ptr..s_ptr+step` lies within `svm.size`.
                svm.hashes[i].store(unsafe { page_hash(s_ptr, step) }, Ordering::Relaxed);
            }
            if let Some(off) = copy_off {
                let n = step - off;
                let lo = svm_off + pos;
                let hi = lo + step as u64;
                if run_hi == 0 {
                    run_lo = lo;
                    run_hi = hi;
                } else if lo <= run_hi.saturating_add(COALESCE_GAP) {
                    run_hi = hi;
                } else {
                    if need_cache {
                        let _ = svm.dev.sync_cache(
                            svm.id,
                            run_lo,
                            run_hi - run_lo,
                            KGSL_GPUMEM_CACHE_TO_GPU | KGSL_GPUMEM_CACHE_RANGE,
                        );
                    }
                    run_lo = lo;
                    run_hi = hi;
                }
                copied += n as u64;
            }
            pos += step as u64;
        }
        svm_off += seg_len;
        rem -= seg_len;
        entry_pos += seg_len;
        if entry_pos >= e_len {
            entry_idx += 1;
            entry_pos = 0;
        }
    }

    if need_cache && run_hi > run_lo {
        let _ = svm.dev.sync_cache(svm.id, run_lo, run_hi - run_lo, KGSL_GPUMEM_CACHE_TO_GPU | KGSL_GPUMEM_CACHE_RANGE);
    }
    (copied, scanned)
}

/// Invalidates CPU caches (when `svm.needs_sync_cache()`) and copies modified 4 KiB pages from `svm` back into guest
/// RAM `entries` over `[chunk.svm_off, chunk.svm_off + chunk.len)`.
/// Returns `(copied_bytes, scanned_bytes, inv_us, dl_us)`.
fn sync_svm_to_guest_range(
    entries: &[Entry],
    ram: GuestRam,
    svm: &SvmMapping,
    chunk: SyncSlice,
) -> (u64, u64, u64, u64) {
    if svm.ptr == 0 || svm.size == 0 || chunk.len == 0 || chunk.svm_off >= svm.size {
        return (0, 0, 0, 0);
    }
    let limit = chunk.len.min(svm.size - chunk.svm_off);
    let inv_us = if svm.needs_sync_cache() {
        let t0 = now_us();
        let _ = svm.dev.sync_cache(svm.id, chunk.svm_off, limit, KGSL_GPUMEM_CACHE_FROM_GPU | KGSL_GPUMEM_CACHE_RANGE);
        now_us().saturating_sub(t0)
    } else {
        0
    };

    let t1 = now_us();
    let mut copied = 0u64;
    let mut scanned = 0u64;

    if (chunk.svm_off & (PAGE_SIZE - 1)) == 0 && (limit & (PAGE_SIZE - 1)) == 0 && chunk.entry_pos == 0 {
        let mut cur_entry_idx = chunk.entry_idx;
        let mut cur_entry_pos = 0u64;
        let mut cur_svm_off = chunk.svm_off;
        let mut off = 0u64;
        while off < limit {
            let s_ptr = (svm.ptr + (chunk.svm_off + off) as usize) as *const u8;
            if off + PAGE_SIZE < limit {
                // SAFETY: `chunk.svm_off + off + PAGE_SIZE < svm.size`.
                unsafe { prefetch_stream(s_ptr.add(SYNC_CHUNK)) };
            }
            scanned += PAGE_SIZE;

            let target_off = chunk.svm_off + off;
            let slot = page_slot(svm, target_off, SYNC_CHUNK);
            let prev_hash = slot.map_or(0, |i| svm.hashes[i].load(Ordering::Relaxed));
            // SAFETY: `s_ptr..s_ptr + SYNC_CHUNK` lies within `svm.size`.
            let now = slot.map(|i| (i, unsafe { page_hash(s_ptr, SYNC_CHUNK) }));
            let gpu_wrote = now.is_none_or(|(_, h)| prev_hash != h);
            let proven_dirty = prev_hash != 0 && now.is_some();
            if gpu_wrote {
                while cur_svm_off < target_off && cur_entry_idx < entries.len() {
                    let e_len = u64::from(entries[cur_entry_idx].length);
                    let avail = e_len.saturating_sub(cur_entry_pos);
                    let skip = (target_off - cur_svm_off).min(avail);
                    cur_svm_off += skip;
                    cur_entry_pos += skip;
                    if cur_entry_pos >= e_len {
                        cur_entry_idx += 1;
                        cur_entry_pos = 0;
                    }
                }
                let mut page_rem = PAGE_SIZE;
                let mut page_at = 0usize;
                while page_rem > 0 && cur_entry_idx < entries.len() {
                    let e = entries[cur_entry_idx];
                    let e_len = u64::from(e.length);
                    if cur_entry_pos >= e_len {
                        cur_entry_idx += 1;
                        cur_entry_pos = 0;
                        continue;
                    }
                    let take = (e_len - cur_entry_pos).min(page_rem);
                    if e.addr < ram.phys
                        || e.addr - ram.phys > ram.size
                        || cur_entry_pos + take > ram.size - (e.addr - ram.phys)
                    {
                        break;
                    }
                    let step = take as usize;
                    let g_ptr = (ram.host + ((e.addr - ram.phys) + cur_entry_pos) as usize) as *mut u8;
                    // SAFETY: `page_at + step <= SYNC_CHUNK`; `s_ptr` within `svm.size` and `g_ptr` within guest RAM.
                    let sp = unsafe { s_ptr.add(page_at) };
                    if proven_dirty {
                        // Whole-page fingerprint already proves GPU wrote this page since upload/last download:
                        // copy directly into guest RAM without pre-reading cold guest lines.
                        // SAFETY: `step <= page_rem`; guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                        unsafe { std::ptr::copy_nonoverlapping(sp, g_ptr, step) };
                        copied += step as u64;
                    } else {
                        // SAFETY: `sp` and `g_ptr` are valid for `step` bytes inside SVM mapping and guest RAM.
                        let diff = unsafe { first_diff_u64(sp, g_ptr, step) };
                        if let Some(diff_off) = diff {
                            let d_off = diff_off & !7;
                            let n = step - d_off;
                            // SAFETY: `d_off <= step`; guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                            unsafe { std::ptr::copy_nonoverlapping(sp.add(d_off), g_ptr.add(d_off), n) };
                            copied += n as u64;
                        }
                    }
                    cur_svm_off += take;
                    cur_entry_pos += take;
                    if cur_entry_pos >= e_len {
                        cur_entry_idx += 1;
                        cur_entry_pos = 0;
                    }
                    page_at += step;
                    page_rem -= take;
                }
                if let Some((i, h)) = now {
                    svm.hashes[i].store(h, Ordering::Relaxed);
                }
            }
            off += PAGE_SIZE;
        }
        let dl_us = now_us().saturating_sub(t1);
        return (copied, scanned, inv_us, dl_us);
    }

    let mut svm_off = chunk.svm_off;
    let mut rem = limit;
    let mut entry_idx = chunk.entry_idx;
    let mut entry_pos = chunk.entry_pos;

    while rem > 0 && entry_idx < entries.len() {
        let e = entries[entry_idx];
        let e_len = u64::from(e.length);
        if entry_pos >= e_len {
            entry_idx += 1;
            entry_pos = 0;
            continue;
        }
        let seg_len = (e_len - entry_pos).min(rem);
        if e.addr < ram.phys || e.addr - ram.phys > ram.size || entry_pos + seg_len > ram.size - (e.addr - ram.phys) {
            break;
        }
        let base_off = (e.addr - ram.phys) + entry_pos;
        let mut pos = 0u64;
        while pos < seg_len {
            let step = (seg_len - pos).min(SYNC_CHUNK as u64) as usize;
            let g_ptr = (ram.host + (base_off + pos) as usize) as *mut u8;
            let s_ptr = (svm.ptr + (svm_off + pos) as usize) as *const u8;
            if pos + SYNC_CHUNK as u64 <= seg_len.saturating_sub(64) {
                // SAFETY: `pos + SYNC_CHUNK` is strictly inside `[svm_off, svm_off + seg_len) <= svm.size`.
                unsafe { prefetch_stream(s_ptr.add(SYNC_CHUNK)) };
            }
            scanned += step as u64;

            // A whole page whose fingerprint is what was uploaded was not written by the GPU: it is left alone, so the
            // guest CPU's writes to it since the upload stand (a byte compare would put the old bytes back).
            let slot = page_slot(svm, svm_off + pos, step);
            // SAFETY: `s_ptr..s_ptr+step` lies within `svm.size`.
            let now = slot.map(|i| (i, unsafe { page_hash(s_ptr, step) }));
            let gpu_wrote = now.is_none_or(|(i, h)| svm.hashes[i].load(Ordering::Relaxed) != h);
            if gpu_wrote {
                // SAFETY: `g_ptr..g_ptr+step` validated within guest RAM and `s_ptr..s_ptr+step` within `svm.size`.
                if let Some(diff_off) = unsafe { first_diff_u64(s_ptr, g_ptr, step) } {
                    let off = diff_off & !7;
                    let n = step - off;
                    // SAFETY: `off <= step`; guest RAM and KGSL SVM occupy disjoint virtual address ranges.
                    unsafe { std::ptr::copy_nonoverlapping(s_ptr.add(off), g_ptr.add(off), n) };
                    copied += n as u64;
                }
                if let Some((i, h)) = now {
                    svm.hashes[i].store(h, Ordering::Relaxed);
                }
            }
            pos += step as u64;
        }
        svm_off += seg_len;
        rem -= seg_len;
        entry_pos += seg_len;
        if entry_pos >= e_len {
            entry_idx += 1;
            entry_pos = 0;
        }
    }
    let dl_us = now_us().saturating_sub(t1);
    (copied, scanned, inv_us, dl_us)
}

// ---- Persistent 4-thread SyncPool ------------------------------------------------------------------------------------
#[derive(Clone, Copy)]
struct SyncSlice {
    svm_off: u64,
    len: u64,
    entry_idx: usize,
    entry_pos: u64,
}

struct SyncChunk {
    bo_idx: usize,
    slice: SyncSlice,
}

struct UploadBo {
    svm: Arc<SvmMapping>,
    entries: Arc<[Entry]>,
    force_full: bool,
}

struct DownloadBo {
    svm: Arc<SvmMapping>,
    entries: Arc<[Entry]>,
    /// The guest's ownership of `entries` for this BO; the write-back is skipped once it has ended.
    life: Arc<BoLife>,
    is_scanout: bool,
}

/// Whether a context's BO still owns its guest pages. A write-back (SVM -> guest RAM) holds the read lock while it
/// copies, and [`BoLife::end`] takes the write lock, so once `end` returns no write-back of this BO runs or starts.
/// It ends when the guest unrefs the resource, detaches it, moves its GPU address, or destroys the context: after
/// an unref the guest frees those pages and reuses them (a kernel zone, a heap), and a late write-back of GPU
/// pixels into them corrupted the guest (`panic: Invalid ticket lock ... <0xff000000 ...>`, `docs/gpu.md` 2.4e).
struct BoLife(std::sync::RwLock<bool>);

impl BoLife {
    fn new() -> Arc<Self> {
        Arc::new(Self(std::sync::RwLock::new(true)))
    }

    /// Ends the ownership, waiting for a write-back that is copying now. Never called with `KgslSvm::st` held.
    fn end(&self) {
        *self.0.write().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    }
}

enum SyncOp {
    Upload(Vec<UploadBo>),
    Download(Vec<DownloadBo>),
}

#[derive(Default, Clone, Copy, Debug)]
struct SyncStats {
    copied_bytes: u64,
    scan_bytes: u64,
    total_us: u64,
    inv_us: u64,
    dl_us: u64,
    /// Write-backs skipped because the BO no longer owned its guest pages: BOs and their bytes.
    gone_bos: u64,
    gone_bytes: u64,
}

#[derive(Default)]
struct SyncTelemetry {
    scan_bytes: AtomicU64,
    up_imp_scan_bytes: AtomicU64,
    up_own_scan_bytes: AtomicU64,
    dl_scan_bytes: AtomicU64,
    upload_bytes: AtomicU64,
    download_bytes: AtomicU64,
    up_us: AtomicU64,
    inv_us: AtomicU64,
    dl_us: AtomicU64,
    /// Since the start: write-backs skipped because the BO no longer owned its guest pages ([`BoLife`]).
    gone_bos: AtomicU64,
    gone_bytes: AtomicU64,
    /// Superseded active BO mappings evicted on VA reuse.
    evicted_active: AtomicU64,
    /// PM4 command-stream narrowing counters (per 10 s reporting period).
    pm4_submits: AtomicU64,
    pm4_fallbacks: AtomicU64,
    pm4_hits_bos: AtomicU64,
    pm4_dl_hits_bos: AtomicU64,
    pm4_total_bos: AtomicU64,
}

impl SyncTelemetry {
    fn note_gone(&self, stats: &SyncStats) {
        if stats.gone_bos > 0 {
            self.gone_bos.fetch_add(stats.gone_bos, Ordering::Relaxed);
            self.gone_bytes.fetch_add(stats.gone_bytes, Ordering::Relaxed);
        }
    }

    fn record_download(&self, stats: &SyncStats) {
        if stats.copied_bytes > 0 {
            self.download_bytes.fetch_add(stats.copied_bytes, Ordering::Relaxed);
        }
        if stats.scan_bytes > 0 {
            self.scan_bytes.fetch_add(stats.scan_bytes, Ordering::Relaxed);
            self.dl_scan_bytes.fetch_add(stats.scan_bytes, Ordering::Relaxed);
        }
        if stats.inv_us > 0 {
            self.inv_us.fetch_add(stats.inv_us, Ordering::Relaxed);
        }
        if stats.dl_us > 0 {
            self.dl_us.fetch_add(stats.dl_us, Ordering::Relaxed);
        }
        self.note_gone(stats);
    }
}

struct SyncBatch {
    op: SyncOp,
    chunks: Vec<SyncChunk>,
    ram: GuestRam,
    cursor: AtomicUsize,
    copied_bytes: AtomicU64,
    scan_bytes: AtomicU64,
    inv_us: AtomicU64,
    dl_us: AtomicU64,
}

#[derive(Default)]
struct PoolState {
    generation: u64,
    batch: Option<Arc<SyncBatch>>,
    active_workers: usize,
    stop: bool,
}

struct SyncPoolShared {
    state: Mutex<PoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

fn wait_cv<'a, T>(cv: &Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Splits one BO `[0, svm_size)` into `CHUNK_BYTES` (256 KiB) work units with precomputed `(entry_idx, entry_pos)` cursors.
fn push_bo_chunks(chunks: &mut Vec<SyncChunk>, bo_idx: usize, svm_size: u64, entries: &[Entry]) {
    let mut svm_off = 0u64;
    let mut e_idx = 0usize;
    let mut e_pos = 0u64;

    while svm_off < svm_size && e_idx < entries.len() {
        let want = (svm_size - svm_off).min(CHUNK_BYTES);
        let start_idx = e_idx;
        let start_pos = e_pos;
        let mut rem = want;
        while rem > 0 && e_idx < entries.len() {
            let avail = u64::from(entries[e_idx].length) - e_pos;
            if rem < avail {
                e_pos += rem;
                rem = 0;
            } else {
                rem -= avail;
                e_idx += 1;
                e_pos = 0;
            }
        }
        let actual = want - rem;
        if actual == 0 {
            break;
        }
        chunks.push(SyncChunk {
            bo_idx,
            slice: SyncSlice { svm_off, len: actual, entry_idx: start_idx, entry_pos: start_pos },
        });
        svm_off += actual;
        if rem > 0 {
            break;
        }
    }
}

/// Builds 256 KiB work chunks across all BOs and orders largest chunks first (LPT) so worker tails stay balanced.
fn collect_lpt_chunks<'a>(bos: impl Iterator<Item = (&'a SvmMapping, &'a [Entry])>, est: usize) -> Vec<SyncChunk> {
    let mut chunks = Vec::with_capacity(est);
    for (bo_idx, (svm, entries)) in bos.enumerate() {
        if svm.ptr != 0 && svm.size > 0 {
            push_bo_chunks(&mut chunks, bo_idx, svm.size, entries);
        }
    }
    if chunks.len() > 1 {
        chunks.sort_unstable_by_key(|c| std::cmp::Reverse(c.slice.len));
    }
    chunks
}

fn run_batch_chunks(batch: &SyncBatch) {
    let mut copied = 0u64;
    let mut scanned = 0u64;
    let mut inv_us = 0u64;
    let mut dl_us = 0u64;
    loop {
        let idx = batch.cursor.fetch_add(1, Ordering::Relaxed);
        let Some(ch) = batch.chunks.get(idx) else { break };
        match &batch.op {
            SyncOp::Upload(bos) => {
                let bo = &bos[ch.bo_idx];
                let (c, s) = sync_guest_to_svm_range(&bo.entries, batch.ram, &bo.svm, bo.force_full, ch.slice);
                copied += c;
                scanned += s;
            }
            SyncOp::Download(bos) => {
                let bo = &bos[ch.bo_idx];
                let (c, s, i_us, d_us) = sync_svm_to_guest_range(&bo.entries, batch.ram, &bo.svm, ch.slice);
                copied += c;
                scanned += s;
                inv_us += i_us;
                dl_us += d_us;
            }
        }
    }
    if copied > 0 {
        batch.copied_bytes.fetch_add(copied, Ordering::Relaxed);
    }
    if scanned > 0 {
        batch.scan_bytes.fetch_add(scanned, Ordering::Relaxed);
    }
    if inv_us > 0 {
        batch.inv_us.fetch_add(inv_us, Ordering::Relaxed);
    }
    if dl_us > 0 {
        batch.dl_us.fetch_add(dl_us, Ordering::Relaxed);
    }
}

fn sync_worker_run(shared: &SyncPoolShared) {
    boost_svm_thread_uclamp();
    let mut last_gen = 0u64;
    loop {
        let batch = {
            let mut g = lock(&shared.state);
            loop {
                if g.stop {
                    return;
                }
                if g.generation != last_gen {
                    last_gen = g.generation;
                    if let Some(b) = g.batch.clone() {
                        g.active_workers += 1;
                        break b;
                    }
                }
                g = wait_cv(&shared.work_cv, g);
            }
        };

        run_batch_chunks(&batch);
        // Drop `Arc<SyncBatch>` before signalling completion so BO mappings are never held past batch return.
        drop(batch);

        let notify = {
            let mut g = lock(&shared.state);
            g.active_workers -= 1;
            g.active_workers == 0 && g.batch.is_none()
        };
        if notify {
            shared.done_cv.notify_all();
        }
    }
}

/// Persistent non-realtime sync worker pool (`kgsl-svm-sync-0..N`) for parallel 256 KiB page-diff upload/download.
struct SyncPool {
    shared: Arc<SyncPoolShared>,
    call_lock: Mutex<()>,
    threads: Vec<JoinHandle<()>>,
}

impl SyncPool {
    fn new() -> Result<Self, String> {
        let shared = Arc::new(SyncPoolShared {
            state: Mutex::new(PoolState::default()),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let workers = sync_worker_count();
        let mut pool = Self { shared, call_lock: Mutex::new(()), threads: Vec::with_capacity(workers) };
        for i in 0..workers {
            let s = pool.shared.clone();
            let name = format!("kgsl-svm-sync-{i}");
            let handle = xh_core::thread::spawn(&name, move || sync_worker_run(&s))
                .map_err(|e| format!("{name} thread: {}", xh_core::sys::error_text(&e)))?;
            pool.threads.push(handle);
        }
        Ok(pool)
    }

    fn dispatch_batch(&self, batch: &Arc<SyncBatch>) {
        let _guard = lock(&self.call_lock);
        {
            let mut g = lock(&self.shared.state);
            g.generation = g.generation.wrapping_add(1);
            g.batch = Some(batch.clone());
        }
        self.shared.work_cv.notify_all();

        // Calling thread pulls chunks immediately so chunk 0 incurs zero wakeup latency.
        run_batch_chunks(batch);

        // Clear batch so late-waking workers skip it, then wait until every active worker has dropped `Arc<SyncBatch>`.
        let mut g = lock(&self.shared.state);
        g.batch = None;
        while g.active_workers > 0 {
            g = wait_cv(&self.shared.done_cv, g);
        }
    }

    fn upload(&self, bos: Vec<UploadBo>, ram: GuestRam) -> SyncStats {
        let total_bytes: u64 = bos.iter().filter(|b| b.svm.ptr != 0).map(|b| b.svm.size).sum();
        if total_bytes == 0 {
            return SyncStats::default();
        }
        let t_start = now_us();

        if total_bytes <= CHUNK_BYTES {
            let mut copied = 0u64;
            let mut scanned = 0u64;
            for bo in &bos {
                let slice = SyncSlice { svm_off: 0, len: bo.svm.size, entry_idx: 0, entry_pos: 0 };
                let (c, s) = sync_guest_to_svm_range(&bo.entries, ram, &bo.svm, bo.force_full, slice);
                copied += c;
                scanned += s;
            }
            return SyncStats {
                copied_bytes: copied,
                scan_bytes: scanned,
                total_us: now_us().saturating_sub(t_start),
                inv_us: 0,
                dl_us: 0,
                ..SyncStats::default()
            };
        }

        let est = (total_bytes.div_ceil(CHUNK_BYTES) as usize).saturating_add(bos.len());
        let chunks = collect_lpt_chunks(bos.iter().map(|b| (b.svm.as_ref(), &b.entries[..])), est);
        if chunks.len() <= 1 {
            let mut copied = 0u64;
            let mut scanned = 0u64;
            for ch in &chunks {
                let bo = &bos[ch.bo_idx];
                let (c, s) = sync_guest_to_svm_range(&bo.entries, ram, &bo.svm, bo.force_full, ch.slice);
                copied += c;
                scanned += s;
            }
            return SyncStats {
                copied_bytes: copied,
                scan_bytes: scanned,
                total_us: now_us().saturating_sub(t_start),
                inv_us: 0,
                dl_us: 0,
                ..SyncStats::default()
            };
        }

        let batch = Arc::new(SyncBatch {
            op: SyncOp::Upload(bos),
            chunks,
            ram,
            cursor: AtomicUsize::new(0),
            copied_bytes: AtomicU64::new(0),
            scan_bytes: AtomicU64::new(0),
            inv_us: AtomicU64::new(0),
            dl_us: AtomicU64::new(0),
        });
        self.dispatch_batch(&batch);
        SyncStats {
            copied_bytes: batch.copied_bytes.load(Ordering::Relaxed),
            scan_bytes: batch.scan_bytes.load(Ordering::Relaxed),
            total_us: now_us().saturating_sub(t_start),
            inv_us: 0,
            dl_us: 0,
            ..SyncStats::default()
        }
    }

    /// Writes GPU results back into guest RAM for every BO that still owns its guest pages ([`BoLife`]); the others
    /// are skipped and counted (`gone_bos`, `gone_bytes`). The read locks are taken in address order (no deadlock
    /// with another write-back) and held until every copy is done.
    fn download(&self, bos: Vec<DownloadBo>, ram: GuestRam) -> SyncStats {
        let mut lives: Vec<Arc<BoLife>> = bos.iter().map(|b| b.life.clone()).collect();
        lives.sort_by_key(|l| Arc::as_ptr(l) as usize);
        lives.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let guards: Vec<_> =
            lives.iter().map(|l| l.0.read().unwrap_or_else(std::sync::PoisonError::into_inner)).collect();
        if guards.iter().all(|g| **g) {
            let stats = self.download_owned(bos, ram);
            drop(guards);
            return stats;
        }
        let gone: HashSet<usize> =
            lives.iter().zip(&guards).filter(|(_, g)| !***g).map(|(l, _)| Arc::as_ptr(l) as usize).collect();
        let (live, dropped): (Vec<DownloadBo>, Vec<DownloadBo>) =
            bos.into_iter().partition(|b| !gone.contains(&(Arc::as_ptr(&b.life) as usize)));
        let mut stats = self.download_owned(live, ram);
        drop(guards);
        stats.gone_bos = dropped.len() as u64;
        stats.gone_bytes = dropped.iter().map(|b| b.svm.size).sum();
        stats
    }

    fn download_owned(&self, bos: Vec<DownloadBo>, ram: GuestRam) -> SyncStats {
        let total_bytes: u64 = bos.iter().filter(|b| b.svm.ptr != 0).map(|b| b.svm.size).sum();
        if total_bytes == 0 {
            return SyncStats::default();
        }
        let t_start = now_us();

        if total_bytes <= CHUNK_BYTES {
            let mut copied = 0u64;
            let mut scanned = 0u64;
            let mut inv_us = 0u64;
            let mut dl_us = 0u64;
            for bo in &bos {
                let slice = SyncSlice { svm_off: 0, len: bo.svm.size, entry_idx: 0, entry_pos: 0 };
                let (c, s, i_us, d_us) = sync_svm_to_guest_range(&bo.entries, ram, &bo.svm, slice);
                copied += c;
                scanned += s;
                inv_us += i_us;
                dl_us += d_us;
            }
            return SyncStats {
                copied_bytes: copied,
                scan_bytes: scanned,
                total_us: now_us().saturating_sub(t_start),
                inv_us,
                dl_us,
                ..SyncStats::default()
            };
        }

        let est = (total_bytes.div_ceil(CHUNK_BYTES) as usize).saturating_add(bos.len());
        let chunks = collect_lpt_chunks(bos.iter().map(|b| (b.svm.as_ref(), &b.entries[..])), est);
        if chunks.len() <= 1 {
            let mut copied = 0u64;
            let mut scanned = 0u64;
            let mut inv_us = 0u64;
            let mut dl_us = 0u64;
            for ch in &chunks {
                let bo = &bos[ch.bo_idx];
                let (c, s, i_us, d_us) = sync_svm_to_guest_range(&bo.entries, ram, &bo.svm, ch.slice);
                copied += c;
                scanned += s;
                inv_us += i_us;
                dl_us += d_us;
            }
            return SyncStats {
                copied_bytes: copied,
                scan_bytes: scanned,
                total_us: now_us().saturating_sub(t_start),
                inv_us,
                dl_us,
                ..SyncStats::default()
            };
        }

        let batch = Arc::new(SyncBatch {
            op: SyncOp::Download(bos),
            chunks,
            ram,
            cursor: AtomicUsize::new(0),
            copied_bytes: AtomicU64::new(0),
            scan_bytes: AtomicU64::new(0),
            inv_us: AtomicU64::new(0),
            dl_us: AtomicU64::new(0),
        });
        self.dispatch_batch(&batch);

        let wall_us = now_us().saturating_sub(t_start);
        let sum_inv = batch.inv_us.load(Ordering::Relaxed);
        let sum_dl = batch.dl_us.load(Ordering::Relaxed);
        let sum_cpu = sum_inv.saturating_add(sum_dl);
        let (wall_inv_us, wall_dl_us) = if sum_cpu > 0 {
            let inv = ((u128::from(wall_us) * u128::from(sum_inv)) / u128::from(sum_cpu)) as u64;
            (inv, wall_us.saturating_sub(inv))
        } else {
            (0, wall_us)
        };
        SyncStats {
            copied_bytes: batch.copied_bytes.load(Ordering::Relaxed),
            scan_bytes: batch.scan_bytes.load(Ordering::Relaxed),
            total_us: wall_us,
            inv_us: wall_inv_us,
            dl_us: wall_dl_us,
            ..SyncStats::default()
        }
    }
}

impl Drop for SyncPool {
    fn drop(&mut self) {
        {
            let mut g = lock(&self.shared.state);
            g.stop = true;
        }
        self.shared.work_cv.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Copies `data` into guest RAM `entries` starting at logical byte offset `off`.
pub(crate) fn write_guest_entries(entries: &[Entry], ram_host: usize, ram_phys: u64, ram_size: u64, off: u64, data: &[u8]) {
    let mut cur = 0u64;
    let mut written = 0usize;
    let total = data.len();
    for e in entries {
        if written >= total {
            break;
        }
        let seg_len = u64::from(e.length);
        let seg_end = cur.saturating_add(seg_len);
        if seg_end <= off {
            cur = seg_end;
            continue;
        }
        let in_seg = off.saturating_sub(cur);
        let avail = (seg_len - in_seg) as usize;
        let take = (total - written).min(avail);
        if e.addr >= ram_phys && e.addr - ram_phys <= ram_size && in_seg + take as u64 <= ram_size - (e.addr - ram_phys)
        {
            let dst = (ram_host + (e.addr - ram_phys + in_seg) as usize) as *mut u8;
            // SAFETY: range validated within guest RAM mapping.
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().add(written), dst, take) };
        }
        written += take;
        cur = seg_end;
    }
}

fn read_guest_entries(entries: &[Entry], ram: GuestRam, off: u64, dst: &mut [u8]) -> bool {
    let mut cur = 0u64;
    let mut read_n = 0usize;
    let total = dst.len();
    for e in entries {
        if read_n >= total {
            break;
        }
        let seg_len = u64::from(e.length);
        let seg_end = cur.saturating_add(seg_len);
        if seg_end <= off {
            cur = seg_end;
            continue;
        }
        let in_seg = off.saturating_sub(cur);
        let avail = (seg_len - in_seg) as usize;
        let take = (total - read_n).min(avail);
        if e.addr < ram.phys || e.addr - ram.phys > ram.size || in_seg + take as u64 > ram.size - (e.addr - ram.phys) {
            return false;
        }
        let src = (ram.host + (e.addr - ram.phys + in_seg) as usize) as *const u8;
        // SAFETY: range validated within guest RAM mapping.
        unsafe { std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr().add(read_n), take) };
        read_n += take;
        cur = seg_end;
    }
    read_n == total
}

// ---- Per-resource and per-context state ------------------------------------------------------------------------------
enum ResKind {
    Shmem { off: u64, size: u64 },
    Guest { entries: Arc<[Entry]>, mappable: bool, imported_host: bool, owner_ctx: u32 },
}

struct Resource {
    kind: ResKind,
    size: u64,
    shared: bool,
    /// Equivalence-class ID for peer-scoped flushes (`0` = not shared).
    shared_group: u32,
    attach_count: u32,
}

#[derive(Clone, Copy)]
struct PendingGem {
    iova: u64,
    size: u64,
    alloc_size: u64,
    flags: u32,
}

struct CtxBo {
    size: u64,
    alloc_size: u64,
    iova: u64,
    mappable: bool,
    /// Host-imported buffer (`BLOB_FLAG_MAPPABLE` at creation or `BLOB_GUEST`): narrowed via PM4 descriptor scan.
    imported_host: bool,
    gpu_readonly: bool,
    cache_idle: bool,
    svm: Option<Arc<SvmMapping>>,
    uploaded_once: bool,
    /// True when this BO is a scanout resource or aliases guest pages of a scanout resource set via `SET_SCANOUT_BLOB`.
    is_scanout_target: bool,
    /// True after a submit ran while `mappable == false` and writable, so a later `GEM_SET_NAME("map")` must flush and
    /// download GPU results into guest RAM before the guest CPU reads or overwrites the mapping.
    submitted_unmapped: bool,
    /// The GPU address the guest gave this BO when the host could not back it (0: none); see [`Context::unbacked`].
    failed_iova: u64,
    /// This context's ownership of the BO's guest pages for write-backs ([`BoLife`]).
    life: Arc<BoLife>,
}

struct PendingSubmit {
    drawctxt_id: u32,
    kgsl_ts: u32,
    submit_start_us: u64,
    is_render: bool,
    frame: Frame,
    write_bos: Vec<DownloadBo>,
    keep_alive: Vec<Arc<SvmMapping>>,
}

fn download_and_record(
    sync_pool: &SyncPool,
    telemetry: &SyncTelemetry,
    scanout_write_gen: &AtomicU64,
    bos: Vec<DownloadBo>,
    ram: GuestRam,
) {
    let touches_scanout = bos.iter().any(|b| b.is_scanout);
    let stats = sync_pool.download(bos, ram);
    if touches_scanout {
        scanout_write_gen.fetch_add(1, Ordering::Release);
    }
    telemetry.record_download(&stats);
}

/// Runs post-retire write-back download before reporting end-to-end duration to `Policy::frame_done()` and
/// `frame_path::render_retired()`, then applies any resulting step-down action outside locks.
#[allow(clippy::too_many_arguments)]
fn finish_retired_submit(
    dev: &dyn KgslDev,
    pol: &Arc<Mutex<PolicyCtrl>>,
    sync_pool: &SyncPool,
    telemetry: &SyncTelemetry,
    scanout_write_gen: &AtomicU64,
    ram: GuestRam,
    write_bos: Vec<DownloadBo>,
    submit_start_us: u64,
    is_render: bool,
    frame: &Frame,
) {
    download_and_record(sync_pool, telemetry, scanout_write_gen, write_bos, ram);
    let done_us = now_us();
    let total_us = done_us.saturating_sub(submit_start_us);
    if is_render {
        crate::frame_path::render_retired(done_us, total_us);
    }
    let step_down = {
        let mut ctrl = lock(pol);
        ctrl.pol.frame_done(frame, total_us.min(u32::MAX as u64) as u32);
        ctrl.pol.take_step_down_action()
    };
    if let Some(action) = step_down {
        apply_policy_action(dev, pol, action, None);
    }
}

struct Context {
    name: String,
    cls: Class,
    hint: [u8; 3],
    va_slice_idx: usize,
    va_slice_base: u64,
    va_slice_size: u64,
    /// Context response shmem: `(res_id, pool_offset, size)`.
    shmem: Option<(u32, u64, u64)>,
    pending_gems: HashMap<u32, PendingGem>,
    objects: HashMap<u32, CtxBo>,
    /// Submitqueue `drawctxt_id` -> virtio ring index (`1..=MAX_PRIORITIES`).
    queues: HashMap<u32, u32>,
    /// Highest KGSL timestamp retired (after `sync_svm_to_guest`) per `drawctxt_id`.
    retired_ts: HashMap<u32, u32>,
    /// Submitted to KGSL via `GEM_SUBMIT`, waiting for the matching `submit_fence`.
    pending_ring: HashMap<u32, PendingSubmit>,
    /// Number of submits currently queued/running in [`Waiter`].
    in_flight: u32,
    /// True while [`Waiter`] is dropping `retired_mappings` outside `State` before clearing `in_flight`.
    draining_retired: bool,
    /// Unmapped BOs held alive until this context's in-flight submits finish.
    retired_mappings: Vec<Arc<SvmMapping>>,
    report_resets: bool,
    /// GPU ranges `(iova, len)` the guest believes hold a BO that the host failed to allocate or map. While any is
    /// left, this context's submits never reach KGSL: the GPU would read an unmapped address, and on SM6125 that
    /// translation fault is an XPU violation and a TrustZone reset of the phone. A range goes when the guest drops
    /// that BO or maps another BO over it.
    unbacked: Vec<(u64, u64)>,
    /// Submits refused for [`Context::unbacked`] or [`Context::gpu_fault`].
    refused: u64,
    /// The GPU address of a KGSL page fault taken while this context had work on the GPU ([`watch_gpu_faults`]):
    /// its submits are refused from then on (a lost device for the client) so the same shader does not fault again.
    gpu_fault: Option<u64>,
    /// BOs kept resident across submits because they were referenced by a `CP_SET_AMBLE` preamble/postamble.
    sticky_amble_bos: HashSet<u32>,
    sticky_amble_written: HashSet<u32>,
    /// Conservative sticky state for whether the context's latest `SP_*_CONFIG` uses GFX UAVs/storage writes.
    last_gfx_uav: bool,
}

pub(crate) fn iova_in_range(base: u64, slice_size: u64, iova: u64, size: u64) -> bool {
    iova & (PAGE_SIZE - 1) == 0 && iova >= base && size <= slice_size && iova - base <= slice_size - size
}

impl Context {
    fn has_busy_work(&self) -> bool {
        self.in_flight > 0 || !self.pending_ring.is_empty()
    }

    fn iova_in_slice(&self, iova: u64, size: u64) -> bool {
        iova_in_range(self.va_slice_base, self.va_slice_size, iova, size)
    }

    fn note_retired(&mut self, drawctxt_id: u32, kgsl_ts: u32) {
        self.retired_ts
            .entry(drawctxt_id)
            .and_modify(|prev| {
                if (kgsl_ts.wrapping_sub(*prev) as i32) > 0 {
                    *prev = kgsl_ts;
                }
            })
            .or_insert(kgsl_ts);
    }

    fn ts_retired(&self, drawctxt_id: u32, kgsl_ts: u32) -> bool {
        self.retired_ts.get(&drawctxt_id).is_some_and(|&r| (r.wrapping_sub(kgsl_ts) as i32) >= 0)
    }
}

struct State {
    ctx: HashMap<u32, Context>,
    res: HashMap<u32, Resource>,
    pool: Pool,
    used_slices: u32,
    next_shared_group: u32,
    since: u64,
    retired_said: u64,
    submits_period: u64,
    context_lines: u32,
    background: Option<String>,
    front: Option<String>,
    priority_on: bool,
    /// Mappings of submits whose timestamps KGSL never proved retired: kept mapped for the rest of the session.
    quarantine: HashMap<u32, Arc<SvmMapping>>,
    quarantine_bytes: u64,
    /// Guard mappings: zero-filled KGSL buffers at GPU addresses the GPU was seen reading though no BO is there
    /// ([`KNOWN_FAULT_VAS`], [`watch_gpu_faults`]). A BO that needs the range takes it ([`KgslSvm::evict_guards`]).
    guards: Vec<Arc<SvmMapping>>,
    /// Guards are kept at [`KNOWN_FAULT_VAS`] (set by `open` on the real device).
    guards_on: bool,
    /// Resource IDs passed to `CMD_SET_SCANOUT_BLOB` (scanout targets).
    scanout_blobs: HashSet<u32>,
    /// Since the start: BOs left without GPU memory, and submits refused for them.
    unbacked_total: u64,
    refused_total: u64,
}

impl State {
    fn is_scanout_match(&self, res_id: u32, entries: &[Entry], shared_group: u32) -> bool {
        if self.scanout_blobs.contains(&res_id) {
            return true;
        }
        self.scanout_blobs.iter().any(|&sid| {
            let Some(sr) = self.res.get(&sid) else {
                return false;
            };
            if shared_group != 0 && sr.shared_group == shared_group {
                return true;
            }
            if let ResKind::Guest { entries: s_entries, .. } = &sr.kind {
                return entries_overlap(entries, s_entries);
            }
            false
        })
    }

    fn invalidate_shared_group_uploads(&mut self, groups: &HashSet<u32>) {
        if groups.is_empty() {
            return;
        }
        for c in self.ctx.values_mut() {
            for (&rid, bo) in c.objects.iter_mut() {
                if bo.uploaded_once
                    && self.res.get(&rid).is_some_and(|r| r.shared_group != 0 && groups.contains(&r.shared_group))
                {
                    bo.uploaded_once = false;
                }
            }
        }
    }

    /// Keeps `maps` mapped for the rest of the session: they belong to a submit whose timestamp KGSL never proved
    /// retired, so the GPU may still read them. Returns `(buffers, MiB)` kept so far.
    fn quarantine(&mut self, maps: impl IntoIterator<Item = Arc<SvmMapping>>) -> (usize, u64) {
        for m in maps {
            let (id, bytes) = (m.id, m.mmapsize);
            if self.quarantine.insert(id, m).is_none() {
                self.quarantine_bytes += bytes;
            }
        }
        (self.quarantine.len(), self.quarantine_bytes >> 20)
    }
}

/// The host-memory check before SVM allocations ([`KgslSvm::check_room`]).
#[derive(Default)]
struct Room {
    /// `MemAvailable` at the last read, bytes.
    avail: u64,
    checked_us: u64,
    /// Bytes allocated since that read.
    since: u64,
    /// Allocations refused, since the start.
    refused: u64,
}

/// Shadow buffer for a `vdrm_ccmd_rsp` response before copying into `drm-host-pool`.
pub(crate) struct Rsp(pub(crate) Vec<u8>);

impl Rsp {
    pub(crate) fn set_ret(&mut self, ret: i32) {
        le::put_u32(&mut self.0, 4, ret as u32);
    }
}

/// Computes `(nslices, slice_size)` covering `[va_start, va_start + va_size)`.
pub(crate) fn compute_slice_geometry(va_size: u64) -> Result<(usize, u64), String> {
    let aligned = va_size & !(PAGE_SIZE - 1);
    if aligned < PAGE_SIZE {
        return Err(format!("SVM VA window too small ({va_size} bytes)"));
    }
    if let Ok(raw) = std::env::var("ONEIOS_KGSL_SVM_SLICE_MB") {
        if let Ok(mb) = raw.trim().parse::<u64>() {
            if mb > 0 {
                let want = mb.saturating_mul(1 << 20).max(MIN_SLICE_SIZE).min(aligned) & !(PAGE_SIZE - 1);
                let nslices = ((aligned / want) as usize).clamp(1, MAX_SLICES);
                return Ok((nslices, want));
            }
        }
    }
    if aligned >= DEFAULT_SLICE_SIZE {
        let count = aligned / DEFAULT_SLICE_SIZE;
        if count <= MAX_SLICES as u64 {
            Ok((count as usize, DEFAULT_SLICE_SIZE))
        } else {
            let slice_size = (aligned / MAX_SLICES as u64) & !(PAGE_SIZE - 1);
            Ok((MAX_SLICES, slice_size))
        }
    } else {
        Ok((1, aligned))
    }
}

pub(crate) fn select_cache_mode(probe_wb: bool, probe_ioc: bool) -> (bool, bool) {
    match std::env::var("ONEIOS_KGSL_SVM_CACHE").ok().as_deref().map(str::trim) {
        Some("wc") | Some("WC") => (false, false),
        Some("wb") | Some("WB") => (true, false),
        Some("ioc") | Some("IOC") => (true, probe_ioc),
        _ => (probe_wb, probe_wb && probe_ioc),
    }
}

// ---- KgslSvm renderer ------------------------------------------------------------------------------------------------
/// Pure-Rust virtio-gpu 3D (`msm` native context) renderer backed by KGSL SVM (`KGSL_MEMFLAGS_USE_CPU_MAP`).
pub struct KgslSvm {
    dev: Arc<dyn KgslDev>,
    probe: ProbeInfo,
    use_writeback: bool,
    use_iocoherent: bool,
    capset: [u8; CAPSET_SIZE],
    nslices: usize,
    slice_size: u64,
    ram_host: usize,
    ram_phys: u64,
    ram_size: u64,
    pool_host: usize,
    pool_size: u64,
    log: LogFn,
    errors: AtomicU32,
    st: Arc<Mutex<State>>,
    waiter: Waiter,
    sync_pool: Arc<SyncPool>,
    retire: Mutex<Option<Retire>>,
    telemetry: Arc<SyncTelemetry>,
    scanout_write_gen: Arc<AtomicU64>,
    /// KGSL bytes held by live mappings (all contexts, the quarantine too).
    live_bytes: Arc<AtomicU64>,
    room: Mutex<Room>,
    guards: Guards,
    /// Clock/priority policy state (never locked simultaneously with `st`).
    pol: Arc<Mutex<PolicyCtrl>>,
}

/// GPU addresses the Mi A3's GPU read on every boot although no BO was there (UCHE/SP read translation faults in the
/// consoles of 2026-12-01: `0x71505A900` in backboardd's slice 1 and `0x77A5A6000` in slice 7, which no client
/// used; each time the phone reset through TrustZone (`tz-xpu-uio`) seconds to minutes later). Turnip's VA layout is
/// the same on every boot, so the addresses are too. Guards are mapped there at the start ([`Guards`]).
const KNOWN_FAULT_VAS: [u64; 2] = [0x7_1505_a900, 0x7_7a5a_6000];
/// The largest guard; smaller windows (64 KiB, one page) are tried when BOs are near.
const GUARD_BYTES: u64 = 1 << 20;
/// Guards at most (each is real KGSL memory).
const GUARDS_MAX: usize = 16;

/// Makes guard mappings: zero-filled KGSL SVM buffers at GPU addresses the GPU reads although no BO is there, so the
/// read returns zeros instead of a translation fault (on SM6125 a fault has been followed by a TrustZone reset).
#[derive(Clone)]
struct Guards {
    dev: Arc<dyn KgslDev>,
    live: Arc<AtomicU64>,
    use_writeback: bool,
    use_iocoherent: bool,
    va_start: u64,
    va_size: u64,
}

impl Guards {
    /// Maps a guard around `addr` in a window no other mapping overlaps (1 MiB, 64 KiB, or the page); returns its range.
    fn map(&self, st: &mut State, addr: u64) -> Option<(u64, u64)> {
        let va_end = self.va_start.checked_add(self.va_size)?;
        if addr < self.va_start || addr >= va_end || st.guards.len() >= GUARDS_MAX {
            return None;
        }
        let mut used: Vec<(u64, u64)> =
            st.guards.iter().chain(st.quarantine.values()).map(|m| (m.iova, m.mmapsize)).collect();
        for c in st.ctx.values() {
            used.extend(c.objects.values().filter_map(|b| b.svm.as_ref()).map(|m| (m.iova, m.mmapsize)));
            used.extend(c.retired_mappings.iter().map(|m| (m.iova, m.mmapsize)));
        }
        let (base, len) = [GUARD_BYTES, 64 << 10, PAGE_SIZE].into_iter().find_map(|len| {
            let base = addr & !(len - 1);
            let free = base >= self.va_start
                && base + len <= va_end
                && !used.iter().any(|&(a, l)| ranges_overlap(a, l, base, len));
            free.then_some((base, len))
        })?;
        let flags = KGSL_MEMFLAGS_USE_CPU_MAP
            | if self.use_writeback { KGSL_CACHEMODE_WRITEBACK } else { KGSL_CACHEMODE_WRITECOMBINE }
            | if self.use_iocoherent { KGSL_MEMFLAGS_IOCOHERENT as u32 } else { 0 };
        let alloc = self.dev.alloc_svm(len, flags).ok()?;
        let mmapsize = alloc.mmapsize.max(len);
        let Ok(ptr) = self.dev.mmap_svm(alloc.id, base, mmapsize) else {
            self.dev.free_id(alloc.id);
            return None;
        };
        self.live.fetch_add(mmapsize, Ordering::Relaxed);
        st.guards.push(Arc::new(SvmMapping {
            id: alloc.id,
            iova: base,
            ptr: ptr as usize,
            mmapsize,
            size: len,
            use_writeback: self.use_writeback,
            use_iocoherent: self.use_iocoherent,
            dev: self.dev.clone(),
            live: self.live.clone(),
            hashes: Box::new([]),
        }));
        Some((base, len))
    }
}

fn contains_gpu_fault_marker(bytes: &[u8]) -> bool {
    bytes.windows(14).any(|w| w == b"GPU PAGE FAULT")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedGpuFault {
    addr: u64,
    drawctxt: Option<u32>,
}

/// The GPU address and optional `drawctxt` of a KGSL page-fault line of this process.
fn parse_gpu_fault(line: &str, pid: u32) -> Option<ParsedGpuFault> {
    let rest = line.split_once("GPU PAGE FAULT: addr = ")?.1;
    let mut words = rest.split_whitespace();
    let addr = u64::from_str_radix(words.next()?.trim_start_matches("0x"), 16).ok()?;
    // "pid= 8498": another process's fault is not ours to act on.
    let after = rest.split_once("pid=")?.1.split_whitespace().next()?;
    if after.parse::<u32>().ok()? != pid {
        return None;
    }
    let drawctxt = line
        .split_once("drawctxt=")
        .and_then(|(_, s)| s.split_whitespace().next())
        .and_then(|w| w.trim_end_matches(',').parse::<u32>().ok());
    Some(ParsedGpuFault { addr, drawctxt })
}

/// Extracts the trimmed KGSL fault detail substring (`"GPU PAGE FAULT: ..."`), bounded to at most 200 UTF-8 bytes
/// on a single line for lasting diagnostic logging.
fn gpu_fault_detail(line: &str) -> &str {
    let raw = match line.find("GPU PAGE FAULT: ") {
        Some(pos) => &line[pos..],
        None => line,
    }
    .trim();
    let first_line = raw.split(['\r', '\n']).next().unwrap_or(raw).trim();
    if first_line.len() <= 200 {
        return first_line;
    }
    let mut end = 200;
    while !first_line.is_char_boundary(end) {
        end -= 1;
    }
    &first_line[..end]
}

/// Whether a kernel record is a KGSL line that is not the fault line itself (the lines after it carry the faulting
/// block, the read/write and the fault syndrome).
fn is_kgsl_fault_followup(line: &str) -> bool {
    line.contains("kgsl") && !line.contains("GPU PAGE FAULT")
}

/// The text of a `/dev/kmsg` record (after the `prio,seq,ts,flags;` prefix), first line only, at most 200 bytes.
fn sanitize_kmsg_line(line: &str) -> &str {
    let body = line.split_once(';').map_or(line, |(_, b)| b);
    let first = body.split(['\r', '\n']).next().unwrap_or(body).trim();
    if first.len() <= 200 {
        return first;
    }
    let mut end = 200;
    while !first.is_char_boundary(end) {
        end -= 1;
    }
    &first[..end]
}

/// Marks the faulting context (by `drawctxt`, or every busy context as fallback when `drawctxt` is unknown) and the
/// owner of `addr`'s slice as having taken a GPU page fault so their submits are refused; returns a summary string.
fn note_gpu_fault(st: &mut State, fault: ParsedGpuFault, va_start: u64, slice_size: u64) -> String {
    let slice = fault.addr.checked_sub(va_start).map(|o| o / slice_size);
    let dc_owner = fault
        .drawctxt
        .and_then(|dc| st.ctx.iter().filter(|(_, c)| c.queues.contains_key(&dc)).map(|(&id, _)| id).min());
    let slice_owner =
        slice.and_then(|s| st.ctx.iter().filter(|(_, c)| c.va_slice_idx as u64 == s).map(|(&id, _)| id).min());

    let slice_desc =
        slice_owner.map_or_else(|| String::from("no context"), |id| format!("context {id} ({})", st.ctx[&id].name));
    let dc_prefix = match (fault.drawctxt, dc_owner) {
        (Some(dc), Some(id)) => format!("drawctxt {dc} (context {id} {}), ", st.ctx[&id].name),
        (Some(dc), None) => format!("drawctxt {dc} (unknown), "),
        (None, _) => String::new(),
    };

    let mut cut = Vec::new();
    if let Some(dc_id) = dc_owner {
        for target in std::iter::once(dc_id).chain(slice_owner.filter(|&so| so != dc_id)) {
            if let Some(c) = st.ctx.get_mut(&target) {
                if c.gpu_fault.is_none() {
                    c.gpu_fault = Some(fault.addr);
                    cut.push(format!("{target} ({})", c.name));
                }
            }
        }
    } else {
        for (&id, c) in st.ctx.iter_mut() {
            let owns = slice_owner == Some(id);
            if (c.has_busy_work() || owns) && c.gpu_fault.is_none() {
                c.gpu_fault = Some(fault.addr);
                cut.push(format!("{id} ({})", c.name));
            }
        }
    }
    cut.sort();
    format!(
        "{dc_prefix}slice {} ({slice_desc}); submits refused from now on for {}",
        slice.map_or_else(|| "-".to_owned(), |s| s.to_string()),
        if cut.is_empty() { "none new".to_owned() } else { cut.join(", ") }
    )
}

/// Follows the kernel log (`/dev/kmsg`, a blocking read per record; no polling) for KGSL page faults of this process.
/// On SM6125 a GPU translation fault is not recovered cleanly and the phone has reset by TrustZone in the minutes
/// after such faults (`docs/gpu.md` 2.4e). Each fault gets one xnuhost line naming the slice's context, and the
/// contexts with GPU work at that moment lose their device (their submits are refused), so a shader that read an
/// unmapped address does not run again. A lasting tool as well: the faults land in `xnuhost.log` beside the GPU lines.
fn watch_gpu_faults(st: Arc<Mutex<State>>, log: LogFn, va_start: u64, slice_size: u64, guards: Guards) {
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{Duration, Instant};
    let Ok(mut kmsg) = std::fs::File::open("/dev/kmsg") else { return };
    let _ = kmsg.seek(SeekFrom::End(0));
    let pid = std::process::id();
    let spawned = xh_core::thread::spawn("kgsl-svm-faults", move || {
        let mut buf = vec![0u8; 8192];
        let mut window_start = Instant::now();
        let mut burst = 0u32;
        let mut followup_left = 0u8;
        let mut followup_until: Option<Instant> = None;
        loop {
            // One record per read; back off and re-seek to the tail on ringbuffer overrun (EPIPE) or non-KGSL floods
            // (e.g. Samsung `[QCT]pc :` dmesg spam) so the watcher never burns a host core.
            let n = match kmsg.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                    let _ = kmsg.seek(SeekFrom::End(0));
                    std::thread::sleep(Duration::from_millis(50));
                    window_start = Instant::now();
                    burst = 0;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if !contains_gpu_fault_marker(&buf[..n]) {
                if followup_left > 0 && followup_until.is_some_and(|t| Instant::now() < t) {
                    let text = String::from_utf8_lossy(&buf[..n]);
                    if is_kgsl_fault_followup(&text) {
                        followup_left -= 1;
                        log(0, &format!("gpu: kgsl-svm: GPU fault context: {}", sanitize_kmsg_line(&text)));
                    }
                } else {
                    followup_left = 0;
                }
                burst = burst.saturating_add(1);
                if burst >= 256 {
                    if window_start.elapsed() < Duration::from_millis(50) {
                        let _ = kmsg.seek(SeekFrom::End(0));
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    window_start = Instant::now();
                    burst = 0;
                }
                continue;
            }
            burst = 0;
            window_start = Instant::now();
            let line = String::from_utf8_lossy(&buf[..n]);
            let Some(fault) = parse_gpu_fault(&line, pid) else { continue };
            followup_left = 6;
            followup_until = Some(Instant::now() + Duration::from_millis(250));
            let (what, guard) = {
                let mut g = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                (note_gpu_fault(&mut g, fault, va_start, slice_size), guards.map(&mut g, fault.addr))
            };
            let guard =
                guard.map_or_else(|| "no guard".to_owned(), |(b, l)| format!("guard [0x{b:x}, +{} KiB)", l >> 10));
            let detail = gpu_fault_detail(&line);
            log(0, &format!("gpu: kgsl-svm: GPU page fault at 0x{:x}: {what}; {guard} [{detail}]", fault.addr));
        }
    });
    if spawned.is_err() {
        log(0, "gpu: kgsl-svm: no GPU fault watcher (thread)");
    }
}

/// Configures hardware KGSL clock policy, interactive mid floor, `touch_wake`, and process priority classes for
/// both `kgsl-svm` and `kgsl-vbo`, returning `(priority_on, background, front)`.
pub(crate) fn init_kgsl_policy(
    dev: Arc<dyn KgslDev>,
    pol_ctrl: &Arc<Mutex<PolicyCtrl>>,
    label: &str,
    log: LogFn,
) -> (bool, Option<String>, Option<String>) {
    let mode = match std::env::var("ONEIOS_GPU_LEVEL").ok().as_deref() {
        Some("hold") => Mode::Hold,
        Some("governor") => Mode::Governor,
        _ => Mode::Deadline,
    };
    let mut freqs = Vec::new();
    let (mut top, mut bottom) = (0u64, 0u64);
    for path in FREQS_PATHS {
        if let Ok(text) = xh_core::fs::read_bytes(path, 511) {
            freqs = policy::parse_frequencies(&String::from_utf8_lossy(&text));
            for &hz in &freqs {
                top = top.max(hz);
                if bottom == 0 || hz < bottom {
                    bottom = hz;
                }
            }
            if !freqs.is_empty() {
                break;
            }
        }
    }
    let mut pol = Policy::new(mode);
    pol.down_at_bottom = crate::gpu3d_kgsl::DOWN_AT_BOTTOM.load(Ordering::Relaxed);
    let anim_hold_ms = std::env::var("ONEIOS_GPU_ANIM_HOLD_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or_else(|| crate::gpu3d_kgsl::ANIM_HOLD_MS.load(Ordering::Relaxed))
        .min(10_000);
    pol.anim_hold_ns = anim_hold_ms.saturating_mul(1_000_000);
    if top != 0 && bottom != 0 && top > bottom {
        pol.ratio_x16 = (top * 16 / bottom) as u32;
    }
    let mut mid_desc = String::new();
    if mode == Mode::Deadline {
        if !pol.down_at_bottom {
            if let Some(mid) = policy::pick_mid_level(&freqs) {
                if let Some(sysfs) = probe_gpu_floor_sysfs(Some(mid)) {
                    mid_desc = format!(
                        "; interactive mid {} MHz (pwrlevel {}, orig {}, Top min_pwrlevel 0)",
                        sysfs.mid_mhz, sysfs.mid_idx, sysfs.orig_idx
                    );
                    *GPU_FLOOR_SYSFS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sysfs);
                    pol.configure_mid(mid.mid_x16);
                }
            }
        } else if let Some(sysfs) = probe_gpu_floor_sysfs(None) {
            mid_desc = format!("; Top min_pwrlevel 0 (orig {})", sysfs.orig_idx);
            *GPU_FLOOR_SYSFS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sysfs);
        }
        if !MID_WATCH_STARTED.swap(true, Ordering::AcqRel) {
            let _ = std::thread::Builder::new().name("xh-gpu-svm-mid".into()).spawn(mid_watchdog_main);
        }
    }
    let tw = mode == Mode::Deadline && probe_touch_wake();
    TOUCH_WAKE_OK.store(tw, Ordering::Relaxed);
    let ratio_x16 = pol.ratio_x16;
    {
        let mut ctrl = lock(pol_ctrl);
        ctrl.pol = pol;
        ctrl.use_sysfs = true;
    }
    let prio_off = std::env::var("ONEIOS_GPU_PRIORITY").ok().as_deref() == Some("off");
    let bg = std::env::var("ONEIOS_GPU_BACKGROUND").ok();
    let front = std::env::var("ONEIOS_GPU_FRONT").ok();
    *ACTIVE_POL.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((Arc::downgrade(pol_ctrl), Arc::downgrade(&dev)));
    OPENED.store(true, Ordering::Release);
    let anim_desc = if anim_hold_ms != 0 { format!("; anim hold {anim_hold_ms} ms (gpu-anim-hold-ms)") } else { String::new() };
    let mode_desc = match mode {
        Mode::Hold => "hold (L3 constraint)".to_owned(),
        Mode::Governor => "governor".to_owned(),
        Mode::Deadline => format!(
            "by deadline (Governor <-> Mid ~63% on touch/burst <-> Top min_pwrlevel 0 on miss; L3 constraint; uclamp {UCLAMP_MID}/{})",
            pcore_fit_uclamp()
        ),
    };
    log(
        1,
        &format!(
            "gpu: {label} level: {mode_desc}; KGSL's clocks {}-{} MHz (top/lowest x{}.{:02}){mid_desc}; touch_wake={}; priority {}{anim_desc}",
            bottom / 1_000_000,
            top / 1_000_000,
            ratio_x16 / 16,
            ratio_x16 % 16 * 100 / 16,
            if tw { "on" } else { "off" },
            if prio_off { "off" } else { "on (render/front 4, others 8)" },
        ),
    );
    (!prio_off, bg, front)
}

/// Opens `/dev/kgsl-3d0` and creates a boxed [`KgslSvm`] renderer implementing [`Gpu3d`].
#[allow(clippy::too_many_arguments)]
pub fn open(
    _ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    let dev: Arc<dyn KgslDev> = Arc::new(RealKgsl::open()?);
    let renderer = open_with_dev(dev, ram_phys, ram_size, pool_host, pool_pa, pool_size, log)?;
    let (priority_on, background, front) = init_kgsl_policy(renderer.dev.clone(), &renderer.pol, "kgsl-svm", log);
    {
        let mut st = renderer.st();
        st.priority_on = priority_on;
        st.background = background;
        st.front = front;
    }

    let guards = renderer.guards.clone();
    {
        let mut st = renderer.st();
        st.guards_on = true;
        let made: Vec<String> = KNOWN_FAULT_VAS
            .iter()
            .filter_map(|&a| guards.map(&mut st, a))
            .map(|(b, l)| format!("[0x{b:x}, +{} KiB)", l >> 10))
            .collect();
        log(1, &format!("gpu: kgsl-svm: guards at GPU addresses read with no BO there: {}", made.join(", ")));
    }
    watch_gpu_faults(renderer.st.clone(), log, renderer.probe.va_start, renderer.slice_size, guards);
    Ok(Box::new(renderer))
}

/// Creates a [`KgslSvm`] renderer over an arbitrary [`KgslDev`] (used directly by unit tests).
#[allow(clippy::too_many_arguments)]
pub fn open_with_dev(
    dev: Arc<dyn KgslDev>,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<KgslSvm, String> {
    if pool_host.is_null() || pool_size <= POOL_GUARD {
        return Err("the pool must be mapped and larger than 2 MiB".into());
    }
    if pool_pa < ram_phys || pool_size > ram_size || pool_pa - ram_phys > ram_size - pool_size {
        return Err("the pool must lie within guest RAM".into());
    }
    let pool_offset = usize::try_from(pool_pa - ram_phys).map_err(|_| "pool offset overflows usize".to_owned())?;
    let ram_host =
        (pool_host as usize).checked_sub(pool_offset).ok_or_else(|| "pool_host below guest RAM base".to_owned())?;

    let probe = dev.probe()?;
    let (nslices, slice_size) = compute_slice_geometry(probe.va_size)?;
    let (use_writeback, use_iocoherent) = select_cache_mode(probe.use_writeback, probe.use_iocoherent);
    let capset = probe.encode_capset(MAX_PRIORITIES);
    let sync_pool = Arc::new(SyncPool::new()?);
    let waiter = Waiter::new(dev.clone())?;

    let va_gib = probe.va_size as f64 / ((1u64 << 30) as f64);
    let cache_mode = if use_iocoherent {
        "iocoherent"
    } else if use_writeback {
        "writeback+sync"
    } else {
        "writecombine"
    };
    let chip_desc = if probe.raw_chip_id != probe.chip_id {
        format!("0x{:x} (raw 0x{:x}, gpu id {})", probe.chip_id, probe.raw_chip_id, probe.gpu_id)
    } else {
        format!("0x{:x} (gpu id {})", probe.chip_id, probe.gpu_id)
    };
    log(
        1,
        &format!(
            "gpu: kgsl-svm on {KGSL_DEVICE_NODE}: chip {chip_desc}, SVM 0x{:x} + {:.2} GiB ({nslices} x {} MiB slices), \
             cache {cache_mode}; pool {} MiB",
            probe.va_start,
            va_gib,
            slice_size >> 20,
            pool_size >> 20,
        ),
    );

    let live_bytes = Arc::new(AtomicU64::new(0));
    let guards = Guards {
        dev: dev.clone(),
        live: live_bytes.clone(),
        use_writeback,
        use_iocoherent,
        va_start: probe.va_start,
        va_size: probe.va_size,
    };
    Ok(KgslSvm {
        dev,
        probe,
        use_writeback,
        use_iocoherent,
        capset,
        nslices,
        slice_size,
        ram_host,
        ram_phys,
        ram_size,
        pool_host: pool_host as usize,
        pool_size,
        log,
        errors: AtomicU32::new(0),
        st: Arc::new(Mutex::new(State {
            ctx: HashMap::new(),
            res: HashMap::new(),
            pool: Pool::new(pool_size),
            used_slices: 0,
            next_shared_group: 1,
            since: 0,
            retired_said: 0,
            submits_period: 0,
            context_lines: 0,
            background: None,
            front: None,
            priority_on: true,
            quarantine: HashMap::new(),
            quarantine_bytes: 0,
            guards: Vec::new(),
            guards_on: false,
            scanout_blobs: HashSet::new(),
            unbacked_total: 0,
            refused_total: 0,
        })),
        waiter,
        sync_pool,
        retire: Mutex::new(None),
        telemetry: Arc::new(SyncTelemetry::default()),
        scanout_write_gen: Arc::new(AtomicU64::new(0)),
        guards,
        live_bytes,
        room: Mutex::new(Room::default()),
        pol: Arc::new(Mutex::new(PolicyCtrl {
            pol: Policy::new(Mode::Deadline),
            constrained_ctxt: None,
            l3_ctxt: None,
            last_render_ctxt: None,
            use_sysfs: false,
            last_pwr_renew_ns: 0,
            last_active_ns: 0,
            top_boost_held: false,
            vcpu_uclamp: 0,
        })),
    })
}

// ---- Sound PM4 + bindless/descriptor narrowing (imported_host & large own-task BOs) -----------------------------------
const CP_TYPE4_PKT: u32 = 0x4000_0000;
const CP_TYPE7_PKT: u32 = 0x7000_0000;
const CP_LOAD_STATE6_GEOM: u32 = 0x32;
const CP_EXEC_CS: u32 = 0x33;
const CP_LOAD_STATE6_FRAG: u32 = 0x34;
const CP_LOAD_STATE6: u32 = 0x36;
const CP_INDIRECT_BUFFER_PFD: u32 = 0x37;
const CP_INDIRECT_BUFFER: u32 = 0x3f;
const CP_EXEC_CS_INDIRECT: u32 = 0x41;
const CP_SET_DRAW_STATE: u32 = 0x43;
const CP_SET_AMBLE: u32 = 0x55;
const CP_INDIRECT_BUFFER_CHAIN: u32 = 0x57;
const CP_CONTEXT_REG_BUNCH: u32 = 0x5c;
const CP_NON_CONTEXT_REG_BUNCH: u32 = 0x5d;

const SP_CONFIG_UAV_MASK: u32 = (1 << 2) | (0x7f << 22);

const PM4_MAX_DEPTH: usize = 6;
const PM4_MAX_DWORDS: usize = 262_144;
const BINDLESS_SET0_WINDOW_BYTES: u64 = 16 << 10;
const LARGE_BINDLESS_THRESHOLD: u64 = 64 << 10;
const LARGE_BINDLESS_MAX_BYTES: usize = 32 << 20;
const INDIRECT_DESC_WINDOW_BYTES: u64 = 16 << 10;
const DESC_MAX_BYTES: usize = 2 << 20;

#[inline]
fn is_pm4_narrowable(bo: &CtxBo) -> bool {
    // Only imported host IOSurface/dmabuf BOs may be narrowed: metal2vulkan-runtime suballocates Metal buffers,
    // UBOs, and Argument Buffers out of 4 MiB own-task pools with 64-bit BDA pointers and shader writes without
    // SP_CONFIG_UAV_MASK, so own-task BOs must always remain coherent.
    bo.imported_host
}

#[inline]
fn is_readonly_pkt7_op(op: u32) -> bool {
    matches!(
        op,
        0x10 // CP_NOP
        | 0x13 // CP_WAIT_FOR_ME
        | 0x14 // CP_WAIT_MEM_GTE
        | 0x17 // CP_THREAD_CONTROL
        | 0x19 // CP_DRAW_PRED_ENABLE_GLOBAL
        | 0x1a // CP_DRAW_PRED_ENABLE_LOCAL
        | 0x1d // CP_SKIP_IB2_ENABLE_GLOBAL
        | 0x22 // CP_SKIP_IB2_ENABLE_LOCAL
        | 0x24 // CP_DRAW_AUTO
        | 0x26 // CP_WAIT_FOR_IDLE
        | 0x28 // CP_DRAW_INDIRECT
        | 0x29 // CP_DRAW_INDX_INDIRECT
        | 0x2a // CP_DRAW_INDIRECT_MULTI
        | 0x2e // CP_SET_BIN_DATA5_OFFSET
        | 0x2f // CP_SET_BIN_DATA5
        | CP_EXEC_CS
        | CP_INDIRECT_BUFFER_PFD
        | 0x38 // CP_DRAW_INDX_OFFSET
        | 0x3c // CP_WAIT_REG_MEM
        | CP_INDIRECT_BUFFER
        | CP_EXEC_CS_INDIRECT
        | 0x42 // CP_MEM_TO_REG
        | CP_SET_DRAW_STATE
        | 0x44 // CP_COND_EXEC
        | 0x47 // CP_COND_REG_EXEC
        | 0x4e // CP_DRAW_PRED_SET
        | CP_SET_AMBLE
        | CP_INDIRECT_BUFFER_CHAIN
        | 0x63 // CP_SET_MODE
        | 0x64 // CP_SET_VISIBILITY_OVERRIDE
        | 0x65 // CP_SET_MARKER
    )
}

#[inline]
fn is_gfx_sp_config_reg(reg: u32) -> bool {
    matches!(reg, 0xa823 | 0xa83b | 0xa863 | 0xa894 | 0xab04)
}

/// Strict allowlist of read-only 64-bit address registers (low dword offset in `a6xx.xml`). Any register outside
/// this allowlist is conservatively treated as GPU-writable.
#[inline]
fn is_readonly_addr_reg(reg: u32) -> bool {
    matches!(reg, 0x9e04 | 0x9e06)
        || ((0xa010..0xa090).contains(&reg) && (reg - 0xa010) % 4 == 0)
        || matches!(reg, 0xa81c | 0xa834 | 0xa85c | 0xa88d | 0xa983 | 0xa9b4)
        || matches!(reg, 0xa8a0 | 0xa8a2 | 0xa8a4 | 0xa8a6 | 0xa9e0 | 0xa9e2)
        || matches!(reg, 0xa8a8 | 0xa8aa | 0xa8ac | 0xa8ae | 0xa9e4 | 0xa9e6)
        || matches!(reg, 0xa9f2 | 0xa9f8 | 0xab1a)
        || ((0xa9e8..0xa9f8).contains(&reg) && (reg - 0xa9e8) % 2 == 0)
        || ((0xab0a..0xab1a).contains(&reg) && (reg - 0xab0a) % 2 == 0)
        || ((0xb9c0..0xb9d0).contains(&reg) && (reg - 0xb9c0) % 2 == 0)
        || ((0xbb20..0xbb30).contains(&reg) && (reg - 0xbb20) % 2 == 0)
        || matches!(reg, 0xb180 | 0xb302)
        || matches!(reg, 0xb4c2 | 0xb4c5 | 0xb4c8 | 0xb4ca | 0xb2c2 | 0xb2c5 | 0xb2c8 | 0xb2ca)
        || matches!(reg, 0xb821 | 0xb9a1)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DescKind {
    ReadOnly,
    GfxBindless,
    Writable,
}

/// Classifies descriptor base registers into `(kind, is_set1_plus)`.
#[inline]
fn bindless_or_desc_reg_kind(reg: u32, is_a7xx: bool) -> Option<(DescKind, bool)> {
    if matches!(reg, 0xa8a8 | 0xa8aa | 0xa8ac | 0xa8ae | 0xa9e4 | 0xa9e6) {
        return Some((DescKind::ReadOnly, false));
    }
    if is_a7xx {
        if reg == 0xab0a {
            return Some((DescKind::GfxBindless, false));
        }
        if (0xab0c..0xab1a).contains(&reg) && (reg - 0xab0a) % 2 == 0 {
            return Some((DescKind::GfxBindless, true));
        }
    } else {
        if matches!(reg, 0xab10 | 0xbb20 | 0xab0a) {
            return Some((DescKind::GfxBindless, false));
        }
        if matches!(reg, 0xab0c | 0xab0e)
            || ((0xab12..0xab1a).contains(&reg) && (reg - 0xab10) % 2 == 0)
            || ((0xbb22..0xbb30).contains(&reg) && (reg - 0xbb20) % 2 == 0)
        {
            return Some((DescKind::GfxBindless, true));
        }
    }
    if matches!(reg, 0xa9e8 | 0xb9c0) {
        return Some((DescKind::Writable, false));
    }
    if ((0xa9ea..0xa9f8).contains(&reg) && (reg - 0xa9e8) % 2 == 0)
        || ((0xb9c2..0xb9d0).contains(&reg) && (reg - 0xb9c0) % 2 == 0)
    {
        return Some((DescKind::Writable, true));
    }
    if reg == 0xa9f8 || reg == 0xab1a || (!is_a7xx && reg == 0xa9f2) {
        return Some((DescKind::Writable, false));
    }
    None
}

struct BoSpan {
    start: u64,
    end: u64,
    res_id: u32,
    imported_host: bool,
    prefer_guest: bool,
    entries: Option<Arc<[Entry]>>,
    svm: Arc<SvmMapping>,
}

fn find_bo(bos: &[BoSpan], va: u64) -> Option<usize> {
    let idx = bos.partition_point(|b| b.start <= va);
    if idx > 0 && va < bos[idx - 1].end {
        Some(idx - 1)
    } else {
        None
    }
}

#[inline]
fn find_bo_bounded(bos: &[BoSpan], min_va: u64, max_va: u64, va: u64) -> Option<usize> {
    if va < min_va || va >= max_va {
        return None;
    }
    find_bo(bos, va)
}

fn read_bo_span_bytes<'b>(bo: &'b BoSpan, ram: GuestRam, off: u64, bytes: usize) -> Option<Cow<'b, [u8]>> {
    let bo_len = bo.end - bo.start;
    if off > bo_len || (bytes as u64) > bo_len - off || bytes % 4 != 0 {
        return None;
    }
    if !bo.prefer_guest && off + bytes as u64 <= bo.svm.size && bo.svm.ptr != 0 {
        if bytes == 0 {
            return Some(Cow::Borrowed(&[]));
        }
        // SAFETY: `off + bytes <= bo.svm.size` validated and `bo.svm` holds mmap alive.
        return Some(Cow::Borrowed(unsafe {
            std::slice::from_raw_parts((bo.svm.ptr + off as usize) as *const u8, bytes)
        }));
    }
    let entries = bo.entries.as_ref()?;
    if bytes == 0 {
        return Some(Cow::Borrowed(&[]));
    }
    let mut cur = 0u64;
    for e in entries.iter() {
        let seg_len = u64::from(e.length);
        let seg_end = cur.saturating_add(seg_len);
        if seg_end <= off {
            cur = seg_end;
            continue;
        }
        let in_off = off - cur;
        if (bytes as u64) <= seg_len - in_off {
            if e.addr < ram.phys
                || e.addr - ram.phys > ram.size
                || in_off + bytes as u64 > ram.size - (e.addr - ram.phys)
            {
                return None;
            }
            let ptr = (ram.host + ((e.addr - ram.phys) + in_off) as usize) as *const u8;
            // SAFETY: `[off, off + bytes)` lies within one validated guest RAM entry.
            return Some(Cow::Borrowed(unsafe { std::slice::from_raw_parts(ptr, bytes) }));
        }
        break;
    }
    let mut raw = vec![0u8; bytes];
    if !read_guest_entries(entries, ram, off, &mut raw) {
        return None;
    }
    Some(Cow::Owned(raw))
}

fn read_bo_bytes<'b>(bo: &'b BoSpan, ram: GuestRam, va: u64, dwords: usize) -> Option<Cow<'b, [u8]>> {
    let off = va.checked_sub(bo.start)?;
    let bytes = dwords.checked_mul(4)?;
    read_bo_span_bytes(bo, ram, off, bytes)
}

#[inline]
fn scan_64b_slots(slice: &[u8], on_va: &mut impl FnMut(u64)) {
    for slot in slice.chunks_exact(64) {
        let lo0 = le::u32(slot, 0);
        let hi1 = le::u32(slot, 4);
        let ubo_addr = u64::from(lo0) | ((u64::from(hi1) & 0x1_ffff) << 32);
        if ubo_addr != 0 {
            on_va(ubo_addr);
        }
        let lo4 = le::u32(slot, 16);
        let hi5 = le::u32(slot, 20);
        let addr0 = u64::from(lo4) | ((u64::from(hi5) & 0x1_ffff) << 32);
        if addr0 != 0 {
            on_va(addr0);
            if (hi5 >> 17) != 0 {
                on_va(u64::from(lo4) | (u64::from(hi5) << 32));
            }
        }
        let lo7 = le::u32(slot, 28);
        let hi8 = le::u32(slot, 32);
        if (lo7 | hi8) != 0 {
            on_va(u64::from(lo7) | (u64::from(hi8) << 32));
        }
        let lo9 = le::u32(slot, 36);
        let hi10 = le::u32(slot, 40);
        if (lo9 | hi10) != 0 {
            on_va(u64::from(lo9) | (u64::from(hi10) << 32));
        }
    }
}

/// Zero-allocation O(N) linear scan over 64-byte `a6xx_tex_const` slots inside a `set 1+` (`HeapSet`) BO.
fn scan_large_bindless_bo(bo: &BoSpan, start_off: u64, ram: GuestRam, mut on_va: impl FnMut(u64)) -> bool {
    let bo_len = bo.end - bo.start;
    let start = start_off & !3;
    if start >= bo_len {
        return true;
    }
    if bo.prefer_guest || bo.svm.ptr == 0 || bo_len > bo.svm.size {
        let Some(entries) = &bo.entries else { return false };
        let mut cur = 0u64;
        for e in entries.iter() {
            if cur >= bo_len {
                break;
            }
            let e_len = u64::from(e.length).min(bo_len - cur);
            let e_end = cur + e_len;
            if e_end <= start {
                cur = e_end;
                continue;
            }
            let in_start = start.saturating_sub(cur);
            let len = (e_len - in_start) as usize;
            if e.addr < ram.phys
                || e.addr - ram.phys > ram.size
                || in_start + len as u64 > ram.size - (e.addr - ram.phys)
            {
                return false;
            }
            let ptr = (ram.host + ((e.addr - ram.phys) + in_start) as usize) as *const u8;
            // SAFETY: range validated within guest RAM mapping and dword-aligned to `start & !3`.
            let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
            scan_64b_slots(slice, &mut on_va);
            cur = e_end;
        }
        true
    } else {
        let len = (bo_len - start) as usize;
        // SAFETY: `start + len == bo_len <= bo.svm.size` validated and `bo.svm` holds mmap alive.
        let slice = unsafe { std::slice::from_raw_parts((bo.svm.ptr + start as usize) as *const u8, len) };
        scan_64b_slots(slice, &mut on_va);
        true
    }
}

struct Pm4Refs {
    referenced: HashSet<u32>,
    written: HashSet<u32>,
    amble_referenced: HashSet<u32>,
    amble_written: HashSet<u32>,
    saw_gfx_config: bool,
    gfx_has_uav: bool,
}

struct Pm4WalkCtx<'a> {
    bos: &'a [BoSpan],
    min_va: u64,
    max_va: u64,
    ram: GuestRam,
    is_a7xx: bool,
    seen_ibs: HashSet<(u64, usize)>,
    desc_spans: Vec<(usize, u64, u64, DescKind, bool)>,
    large_bindless: Vec<(usize, u64, DescKind, bool)>,
    referenced: HashSet<u32>,
    written: HashSet<u32>,
    gfx_bindless_refs: Vec<(u32, bool)>,
    amble_referenced: HashSet<u32>,
    amble_written: HashSet<u32>,
    saw_gfx_config: bool,
    gfx_has_uav: bool,
    total_dwords: usize,
}

impl<'a> Pm4WalkCtx<'a> {
    fn record_va(&mut self, va: u64, writable: bool, in_amble: bool) {
        if va == 0 {
            return;
        }
        if let Some(idx) = find_bo_bounded(self.bos, self.min_va, self.max_va, va) {
            let res_id = self.bos[idx].res_id;
            self.referenced.insert(res_id);
            if writable {
                self.written.insert(res_id);
            }
            if in_amble {
                self.amble_referenced.insert(res_id);
                if writable {
                    self.amble_written.insert(res_id);
                }
            }
        }
    }

    fn record_va_with_kind(&mut self, va: u64, kind: DescKind, in_amble: bool) {
        if va == 0 {
            return;
        }
        if let Some(idx) = find_bo_bounded(self.bos, self.min_va, self.max_va, va) {
            let res_id = self.bos[idx].res_id;
            self.referenced.insert(res_id);
            if in_amble {
                self.amble_referenced.insert(res_id);
            }
            match kind {
                DescKind::ReadOnly => {}
                DescKind::Writable => {
                    self.written.insert(res_id);
                    if in_amble {
                        self.amble_written.insert(res_id);
                    }
                }
                DescKind::GfxBindless => self.gfx_bindless_refs.push((res_id, in_amble)),
            }
        }
    }

    fn queue_span_len(&mut self, va: u64, max_bytes: u64, kind: DescKind, in_amble: bool) {
        if va == 0 || max_bytes < 8 {
            return;
        }
        if let Some(idx) = find_bo_bounded(self.bos, self.min_va, self.max_va, va) {
            let bo = &self.bos[idx];
            let start_off = va - bo.start;
            let len = (bo.end - va).min(max_bytes) & !3;
            if len >= 8 {
                self.desc_spans.push((idx, start_off, start_off + len, kind, in_amble));
            }
        }
    }

    fn queue_bindless(&mut self, va: u64, kind: DescKind, is_set1_plus: bool, in_amble: bool) {
        if va == 0 {
            return;
        }
        if let Some(idx) = find_bo_bounded(self.bos, self.min_va, self.max_va, va) {
            let bo = &self.bos[idx];
            let rem = bo.end - va;
            let start_off = va - bo.start;
            if is_set1_plus && rem > LARGE_BINDLESS_THRESHOLD {
                self.large_bindless.push((idx, start_off, kind, in_amble));
            } else {
                let len = rem.min(BINDLESS_SET0_WINDOW_BYTES) & !3;
                if len >= 8 {
                    self.desc_spans.push((idx, start_off, start_off + len, kind, in_amble));
                }
            }
        }
    }

    fn emit_reg(&mut self, last_reg: &mut Option<(u32, u32)>, reg: u32, val: u32, in_amble: bool) {
        if is_gfx_sp_config_reg(reg) {
            self.saw_gfx_config = true;
            if (val & SP_CONFIG_UAV_MASK) != 0 {
                self.gfx_has_uav = true;
            }
        }
        if let Some((prev_reg, prev_val)) = *last_reg {
            let pair = if prev_reg + 1 == reg {
                Some((prev_reg, prev_val, val))
            } else if prev_reg == reg + 1 {
                Some((reg, val, prev_val))
            } else {
                None
            };
            if let Some((lo_reg, lo, hi)) = pair {
                let raw_va = u64::from(lo) | (u64::from(hi) << 32);
                self.record_va(raw_va, !is_readonly_addr_reg(lo_reg), in_amble);
                if let Some((kind, is_set1_plus)) = bindless_or_desc_reg_kind(lo_reg, self.is_a7xx) {
                    let desc_va = u64::from(lo & !3) | (u64::from(hi) << 32);
                    self.record_va(desc_va, false, in_amble);
                    self.queue_bindless(desc_va, kind, is_set1_plus, in_amble);
                }
            }
        }
        *last_reg = Some((reg, val));
    }

    fn walk_stream(&mut self, va: u64, dwords: usize, depth: usize, in_amble: bool) -> bool {
        if dwords == 0 {
            return true;
        }
        if depth > PM4_MAX_DEPTH || self.total_dwords.saturating_add(dwords) > PM4_MAX_DWORDS {
            return false;
        }
        if !self.seen_ibs.insert((va, dwords)) {
            return true;
        }
        let Some(bo_idx) = find_bo_bounded(self.bos, self.min_va, self.max_va, va) else { return false };
        let bos = self.bos;
        let Some(bytes) = read_bo_bytes(&bos[bo_idx], self.ram, va, dwords) else {
            return false;
        };
        let raw: &[u8] = &bytes;
        self.total_dwords += dwords;

        let mut i = 0usize;
        let mut last_reg: Option<(u32, u32)> = None;
        while i < dwords {
            let hdr = le::u32(raw, i * 4);
            let pkt_type = hdr & 0xf000_0000;
            if pkt_type == CP_TYPE4_PKT {
                let n = (hdr & 0x7f) as usize;
                let base_reg = (hdr >> 8) & 0x3_ffff;
                if i + 1 + n > dwords {
                    return false;
                }
                if n == 0 {
                    last_reg = None;
                } else {
                    let p = &raw[(i + 1) * 4..(i + 1 + n) * 4];
                    for k in 0..n {
                        self.emit_reg(&mut last_reg, base_reg + k as u32, le::u32(p, k * 4), in_amble);
                    }
                }
                i += 1 + n;
            } else if pkt_type == CP_TYPE7_PKT {
                last_reg = None;
                let n = (hdr & 0x3fff) as usize;
                let op = (hdr >> 16) & 0x7f;
                if i + 1 + n > dwords {
                    return false;
                }
                let p = &raw[(i + 1) * 4..(i + 1 + n) * 4];
                let pw = |k: usize| le::u32(p, k * 4);
                match op {
                    CP_CONTEXT_REG_BUNCH | CP_NON_CONTEXT_REG_BUNCH => {
                        if n % 2 != 0 {
                            return false;
                        }
                        let mut crb_last = None;
                        for k in (0..n).step_by(2) {
                            self.emit_reg(&mut crb_last, pw(k) & 0x3_ffff, pw(k + 1), in_amble);
                        }
                    }
                    CP_INDIRECT_BUFFER | CP_INDIRECT_BUFFER_CHAIN | CP_INDIRECT_BUFFER_PFD => {
                        if n < 3 {
                            return false;
                        }
                        let sub_va = u64::from(pw(0)) | (u64::from(pw(1)) << 32);
                        let sub_dw = (pw(2) & 0xfffff) as usize;
                        self.record_va(sub_va, false, in_amble);
                        if sub_dw != 0 && !self.walk_stream(sub_va, sub_dw, depth + 1, in_amble) {
                            return false;
                        }
                    }
                    CP_SET_AMBLE => {
                        if n < 3 {
                            return false;
                        }
                        let sub_va = u64::from(pw(0)) | (u64::from(pw(1)) << 32);
                        let sub_dw = (pw(2) & 0xfffff) as usize;
                        if sub_va != 0 {
                            self.record_va(sub_va, false, true);
                            if sub_dw != 0 && !self.walk_stream(sub_va, sub_dw, depth + 1, true) {
                                return false;
                            }
                        }
                    }
                    CP_SET_DRAW_STATE => {
                        let mut g = 0usize;
                        while g + 2 < n {
                            let d0 = pw(g);
                            let sub_dw = (d0 & 0xffff) as usize;
                            if sub_dw != 0 && (d0 & (0x2_0000 | 0x4_0000)) == 0 {
                                let sub_va = u64::from(pw(g + 1)) | (u64::from(pw(g + 2)) << 32);
                                self.record_va(sub_va, false, in_amble);
                                if !self.walk_stream(sub_va, sub_dw, depth + 1, in_amble) {
                                    return false;
                                }
                            }
                            g += 3;
                        }
                    }
                    CP_LOAD_STATE6_GEOM | CP_LOAD_STATE6_FRAG | CP_LOAD_STATE6 => {
                        if n < 3 {
                            return false;
                        }
                        let p0 = pw(0);
                        let state_type = (p0 >> 14) & 3;
                        let state_src = (p0 >> 16) & 3;
                        let state_block = (p0 >> 18) & 0xf;
                        let num_unit = u64::from((p0 >> 22) & 0x3ff);
                        if state_src == 2 {
                            let desc_va = u64::from(pw(1) & !3) | (u64::from(pw(2)) << 32);
                            self.record_va(desc_va, false, in_amble);
                            let (bytes, kind) = if state_block >= 0xe || state_type == 3 {
                                (num_unit * 64, DescKind::Writable)
                            } else if state_block <= 0x5 {
                                match state_type {
                                    0 => (0, DescKind::ReadOnly),
                                    1 => (num_unit * 64, DescKind::ReadOnly),
                                    2 => (num_unit * 8, DescKind::ReadOnly),
                                    _ => (BINDLESS_SET0_WINDOW_BYTES, DescKind::Writable),
                                }
                            } else if (0x8..=0xd).contains(&state_block) {
                                match state_type {
                                    0 => (0, DescKind::ReadOnly),
                                    1 => (
                                        num_unit * 16,
                                        if state_block == 0xd { DescKind::Writable } else { DescKind::GfxBindless },
                                    ),
                                    2 => (num_unit * 8, DescKind::ReadOnly),
                                    _ => (BINDLESS_SET0_WINDOW_BYTES, DescKind::Writable),
                                }
                            } else {
                                (BINDLESS_SET0_WINDOW_BYTES, DescKind::Writable)
                            };
                            if bytes >= 8 {
                                self.queue_span_len(desc_va, bytes, kind, in_amble);
                            }
                        } else if state_src == 0 {
                            let kind =
                                if state_block >= 0xe || state_type == 3 || (state_block == 0xd && state_type == 1) {
                                    DescKind::Writable
                                } else if (0x8..=0xc).contains(&state_block) && state_type == 1 {
                                    DescKind::GfxBindless
                                } else {
                                    DescKind::ReadOnly
                                };
                            for k in 3..n.saturating_sub(1) {
                                let lo = pw(k);
                                let hi = pw(k + 1);
                                self.record_va_with_kind(
                                    u64::from(lo) | ((u64::from(hi) & 0x1_ffff) << 32),
                                    kind,
                                    in_amble,
                                );
                                self.record_va_with_kind(u64::from(lo) | (u64::from(hi) << 32), kind, in_amble);
                            }
                        }
                    }
                    _ => {
                        let writable = !is_readonly_pkt7_op(op);
                        for k in 0..n.saturating_sub(1) {
                            let lo = pw(k);
                            let hi = pw(k + 1);
                            self.record_va(u64::from(lo) | (u64::from(hi) << 32), writable, in_amble);
                            self.record_va(u64::from(lo & !3) | ((u64::from(hi) & 0x1_ffff) << 32), writable, in_amble);
                        }
                    }
                }
                i += 1 + n;
            } else {
                return false;
            }
        }
        true
    }
}

fn merge_desc_spans(spans: &mut Vec<(usize, u64, u64, bool, bool)>) {
    if spans.len() <= 1 {
        return;
    }
    spans.sort_unstable();
    let mut write_idx = 0usize;
    for read_idx in 1..spans.len() {
        let cur = spans[read_idx];
        let prev = &mut spans[write_idx];
        if cur.0 == prev.0 && cur.3 == prev.3 && cur.4 == prev.4 && cur.1 <= prev.2 {
            prev.2 = prev.2.max(cur.2);
        } else {
            write_idx += 1;
            spans[write_idx] = cur;
        }
    }
    spans.truncate(write_idx + 1);
}

/// Small-vector + HashSet hybrid for command-buffer resource IDs in a submit (avoids heap allocation for <= 8 cmd BOs).
struct CmdBoSet {
    inline: [u32; 8],
    len: usize,
    overflow: Option<HashSet<u32>>,
}

impl CmdBoSet {
    fn new() -> Self {
        Self { inline: [0u32; 8], len: 0, overflow: None }
    }

    fn insert(&mut self, id: u32, hint_cap: usize) {
        if let Some(set) = self.overflow.as_mut() {
            set.insert(id);
        } else if !self.inline[..self.len].contains(&id) {
            if self.len < self.inline.len() {
                self.inline[self.len] = id;
                self.len += 1;
            } else {
                let mut set = HashSet::with_capacity(hint_cap);
                set.extend(self.inline.iter().copied());
                set.insert(id);
                self.overflow = Some(set);
            }
        }
    }

    #[inline]
    fn contains(&self, id: &u32) -> bool {
        match &self.overflow {
            Some(set) => set.contains(id),
            None => self.inline[..self.len].contains(id),
        }
    }
}

/// Snapshots mapped BO address ranges and immutable backing handles under `self.st` for lock-free PM4 walking.
fn snapshot_bo_spans(c: &Context, res: &HashMap<u32, Resource>, cmd_bo_res_ids: &CmdBoSet) -> Vec<BoSpan> {
    let mut bos = Vec::with_capacity(c.objects.len());
    for (&res_id, bo) in &c.objects {
        let Some(svm) = bo.svm.as_ref() else { continue };
        if bo.iova == 0 || bo.alloc_size == 0 {
            continue;
        }
        let r = res.get(&res_id);
        let shared = r.is_some_and(|r| r.shared);
        let entries = r.and_then(|r| match &r.kind {
            ResKind::Guest { entries, .. } => Some(entries.clone()),
            _ => None,
        });
        let prefer_guest = bo.mappable || shared || cmd_bo_res_ids.contains(&res_id);
        bos.push(BoSpan {
            start: bo.iova,
            end: bo.iova.saturating_add(bo.alloc_size),
            res_id,
            imported_host: bo.imported_host,
            prefer_guest,
            entries,
            svm: svm.clone(),
        });
    }
    bos
}

/// Walks IB1 -> IB2 -> DrawState -> Amble -> bindless/LOAD_STATE6 descriptors to find referenced and written BOs.
/// Returns `None` (safe full-scan fallback) on any malformed packet, missing BO, or cap hit.
fn collect_pm4_referenced_bos_from_spans(
    mut bos: Vec<BoSpan>,
    ram: GuestRam,
    kcmds: &[CmdIb],
    is_a7xx: bool,
    prev_gfx_uav: bool,
) -> Option<Pm4Refs> {
    bos.sort_unstable_by_key(|b| b.start);
    let min_va = bos.first().map_or(u64::MAX, |b| b.start);
    let max_va = bos.iter().map(|b| b.end).max().unwrap_or(0);

    let mut walk = Pm4WalkCtx {
        bos: &bos,
        min_va,
        max_va,
        ram,
        is_a7xx,
        seen_ibs: HashSet::new(),
        desc_spans: Vec::new(),
        large_bindless: Vec::new(),
        referenced: HashSet::new(),
        written: HashSet::new(),
        gfx_bindless_refs: Vec::new(),
        amble_referenced: HashSet::new(),
        amble_written: HashSet::new(),
        saw_gfx_config: false,
        gfx_has_uav: false,
        total_dwords: 0,
    };

    for cmd in kcmds {
        if cmd.size == 0 || cmd.size % 4 != 0 {
            return None;
        }
        walk.record_va(cmd.gpuaddr, false, false);
        if !walk.walk_stream(cmd.gpuaddr, (cmd.size / 4) as usize, 0, false) {
            return None;
        }
    }

    let effective_gfx_uav = if walk.saw_gfx_config { walk.gfx_has_uav } else { prev_gfx_uav };
    if effective_gfx_uav {
        for (res_id, in_amble) in std::mem::take(&mut walk.gfx_bindless_refs) {
            walk.written.insert(res_id);
            if in_amble {
                walk.amble_written.insert(res_id);
            }
        }
    } else {
        walk.gfx_bindless_refs.clear();
    }

    let resolve_kind = |kind: DescKind| match kind {
        DescKind::ReadOnly => false,
        DescKind::Writable => true,
        DescKind::GfxBindless => effective_gfx_uav,
    };

    let mut depth0_spans: Vec<(usize, u64, u64, bool, bool)> = walk
        .desc_spans
        .drain(..)
        .map(|(bo_idx, start_off, end_off, kind, in_amble)| (bo_idx, start_off, end_off, resolve_kind(kind), in_amble))
        .collect();
    merge_desc_spans(&mut depth0_spans);

    let bos_ref = walk.bos;
    let mut desc_bytes_seen = 0usize;
    let mut depth1_spans: Vec<(usize, u64, u64, bool, bool)> = Vec::new();
    for (bo_idx, start_off, end_off, is_writable, in_amble) in depth0_spans {
        let span_bytes = (end_off - start_off) as usize;
        desc_bytes_seen = desc_bytes_seen.saturating_add(span_bytes);
        if desc_bytes_seen > DESC_MAX_BYTES {
            return None;
        }
        let bytes = read_bo_span_bytes(bos_ref.get(bo_idx)?, walk.ram, start_off, span_bytes)?;
        let n_dw = bytes.len() / 4;
        for k in 0..n_dw.saturating_sub(1) {
            let dw0 = le::u32(&bytes, k * 4);
            let dw1 = le::u32(&bytes, (k + 1) * 4);
            let cand_masked = u64::from(dw0) | ((u64::from(dw1) & 0x1_ffff) << 32);
            let cand_raw = u64::from(dw0) | (u64::from(dw1) << 32);
            for cand in [cand_masked, cand_raw] {
                if cand == 0 {
                    continue;
                }
                if let Some(target_idx) = find_bo_bounded(bos_ref, walk.min_va, walk.max_va, cand) {
                    walk.record_va(cand, is_writable, in_amble);
                    let target = &bos_ref[target_idx];
                    if target_idx != bo_idx
                        && !target.imported_host
                        && (target.end - target.start) <= INDIRECT_DESC_WINDOW_BYTES
                    {
                        let cand_off = cand - target.start;
                        let cand_len = (target.end - cand).min(INDIRECT_DESC_WINDOW_BYTES) & !3;
                        if cand_len >= 8 {
                            depth1_spans.push((target_idx, cand_off, cand_off + cand_len, is_writable, in_amble));
                        }
                    }
                }
                if cand_raw == cand_masked {
                    break;
                }
            }
        }
    }

    merge_desc_spans(&mut depth1_spans);
    for (bo_idx, start_off, end_off, is_writable, in_amble) in depth1_spans {
        let span_bytes = (end_off - start_off) as usize;
        desc_bytes_seen = desc_bytes_seen.saturating_add(span_bytes);
        if desc_bytes_seen > DESC_MAX_BYTES {
            return None;
        }
        let bytes = read_bo_span_bytes(bos_ref.get(bo_idx)?, walk.ram, start_off, span_bytes)?;
        let n_dw = bytes.len() / 4;
        for k in 0..n_dw.saturating_sub(1) {
            let dw0 = le::u32(&bytes, k * 4);
            let dw1 = le::u32(&bytes, (k + 1) * 4);
            let cand_masked = u64::from(dw0) | ((u64::from(dw1) & 0x1_ffff) << 32);
            let cand_raw = u64::from(dw0) | (u64::from(dw1) << 32);
            for cand in [cand_masked, cand_raw] {
                if cand != 0 {
                    walk.record_va(cand, is_writable, in_amble);
                }
                if cand_raw == cand_masked {
                    break;
                }
            }
        }
    }

    let mut large_scans: Vec<(usize, bool, bool, u64)> = walk
        .large_bindless
        .drain(..)
        .map(|(bo_idx, start_off, kind, in_amble)| (bo_idx, resolve_kind(kind), in_amble, start_off))
        .collect();
    if !large_scans.is_empty() {
        large_scans.sort_unstable();
        let mut unique_large: Vec<(usize, bool, bool, u64)> = Vec::with_capacity(large_scans.len());
        for entry in large_scans {
            if let Some(last) = unique_large.last() {
                if last.0 == entry.0 && last.1 == entry.1 && last.2 == entry.2 {
                    continue;
                }
            }
            unique_large.push(entry);
        }
        let mut large_bytes = 0usize;
        for &(bo_idx, _, _, start_off) in &unique_large {
            let bo = &bos_ref[bo_idx];
            let aligned_start = start_off & !3;
            large_bytes = large_bytes.saturating_add((bo.end - bo.start).saturating_sub(aligned_start) as usize);
            if large_bytes > LARGE_BINDLESS_MAX_BYTES {
                return None;
            }
        }
        for (bo_idx, is_writable, in_amble, start_off) in unique_large {
            if !scan_large_bindless_bo(bos_ref.get(bo_idx)?, start_off, walk.ram, |va| {
                walk.record_va(va, is_writable, in_amble);
            }) {
                return None;
            }
        }
    }

    Some(Pm4Refs {
        referenced: walk.referenced,
        written: walk.written,
        amble_referenced: walk.amble_referenced,
        amble_written: walk.amble_written,
        saw_gfx_config: walk.saw_gfx_config,
        gfx_has_uav: walk.gfx_has_uav,
    })
}

struct GatheredSubmitBos {
    uploads: Vec<UploadBo>,
    write_bos: Vec<DownloadBo>,
    keep_alive: Vec<Arc<SvmMapping>>,
    pm4_hits: u64,
    pm4_dl_hits: u64,
    up_imp_planned: u64,
    up_own_planned: u64,
}

/// Gathers BOs to upload/download for `ctx_id` under `self.st`, skipping unreferenced narrowable BOs, sole-writer
/// scanout render targets already uploaded once, and read-only downloads. Checks peer contexts lazily only when
/// `ctx_id` has an active scanout candidate with `shared_group != 0`.
fn gather_submit_bos(
    ctx: &mut HashMap<u32, Context>,
    ctx_id: u32,
    res: &HashMap<u32, Resource>,
    cmd_bo_res_ids: &CmdBoSet,
    pm4_refs: Option<&Pm4Refs>,
) -> Result<GatheredSubmitBos, Errno> {
    let mut scanout_groups = Vec::new();
    {
        let c = ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        for (&res_id, bo) in &c.objects {
            if bo.svm.is_none()
                || !bo.is_scanout_target
                || !bo.uploaded_once
                || bo.cache_idle
                || cmd_bo_res_ids.contains(&res_id)
            {
                continue;
            }
            if let Some(r) = res.get(&res_id) {
                if r.attach_count <= 1 && r.shared_group != 0 && !scanout_groups.contains(&r.shared_group) {
                    scanout_groups.push(r.shared_group);
                }
            }
        }
    }

    let mut peer_held_groups = Vec::new();
    if !scanout_groups.is_empty() {
        for (&oid, oc) in ctx.iter() {
            if oid == ctx_id {
                continue;
            }
            for rid in oc.objects.keys() {
                if let Some(sr) = res.get(rid) {
                    if sr.shared_group != 0
                        && scanout_groups.contains(&sr.shared_group)
                        && !peer_held_groups.contains(&sr.shared_group)
                    {
                        peer_held_groups.push(sr.shared_group);
                    }
                }
            }
            if peer_held_groups.len() == scanout_groups.len() {
                break;
            }
        }
    }

    let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
    let mut uploads = Vec::with_capacity(c.objects.len());
    let mut write_bos = Vec::with_capacity(c.objects.len());
    let mut keep_alive = Vec::with_capacity(c.objects.len());
    let mut pm4_hits = 0u64;
    let mut pm4_dl_hits = 0u64;
    let mut up_imp_planned = 0u64;
    let mut up_own_planned = 0u64;

    for (&res_id, bo) in c.objects.iter_mut() {
        let Some(svm) = bo.svm.clone() else { continue };
        keep_alive.push(svm.clone());

        let is_cmd_bo = cmd_bo_res_ids.contains(&res_id);
        if is_cmd_bo {
            bo.cache_idle = false;
        }
        if bo.cache_idle {
            continue;
        }
        let Some(r) = res.get(&res_id) else { continue };
        let ResKind::Guest { entries, .. } = &r.kind else { continue };

        let is_narrow = is_pm4_narrowable(bo);
        if is_narrow {
            if !is_cmd_bo {
                if let Some(pm4) = pm4_refs {
                    let sticky_ref = c.sticky_amble_bos.contains(&res_id);
                    if !pm4.referenced.contains(&res_id) && !sticky_ref {
                        continue;
                    }
                }
            }
            if bo.mappable || r.shared {
                pm4_hits += 1;
            }
        }

        let is_written = !is_narrow
            || pm4_refs.is_none_or(|pm4| pm4.written.contains(&res_id) || c.sticky_amble_written.contains(&res_id));

        let sole_scanout_writer = bo.is_scanout_target
            && bo.uploaded_once
            && !is_cmd_bo
            && r.attach_count <= 1
            && (r.shared_group == 0 || !peer_held_groups.contains(&r.shared_group));
        let needs_sync = !sole_scanout_writer && (bo.mappable || r.shared || is_cmd_bo);
        if needs_sync {
            if bo.imported_host {
                up_imp_planned += svm.size;
            } else {
                up_own_planned += svm.size;
            }
            let force_full = !bo.uploaded_once && !svm.use_writeback;
            uploads.push(UploadBo { svm: svm.clone(), entries: entries.clone(), force_full });
            bo.uploaded_once = true;
        }
        if (bo.mappable || r.shared) && !bo.gpu_readonly && is_written {
            if is_narrow {
                pm4_dl_hits += 1;
            }
            write_bos.push(DownloadBo {
                svm,
                entries: entries.clone(),
                life: bo.life.clone(),
                is_scanout: bo.is_scanout_target,
            });
        }
        if !bo.mappable && !bo.gpu_readonly && is_written {
            bo.submitted_unmapped = true;
        }
    }

    Ok(GatheredSubmitBos { uploads, write_bos, keep_alive, pm4_hits, pm4_dl_hits, up_imp_planned, up_own_planned })
}

impl KgslSvm {
    /// Probed device metadata (tests and diagnostics).
    pub fn probe_info(&self) -> ProbeInfo {
        self.probe
    }

    /// Pending fences in the background waiter (tests).
    pub fn fences_pending(&self) -> usize {
        self.waiter.pending()
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn guest_ram(&self) -> GuestRam {
        GuestRam { host: self.ram_host, phys: self.ram_phys, size: self.ram_size }
    }

    fn retire_now(&self, ctx_id: u32, ring: u32, fence: u64) {
        let cb = self.retire.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(cb) = cb {
            cb(ctx_id, ring, fence);
        }
    }

    // ---- drm-host-pool access ----------------------------------------------------------------------------------------
    fn pool_ptr(&self, off: u64, len: usize) -> Option<*mut u8> {
        (off <= self.pool_size && (len as u64) <= self.pool_size - off)
            .then(|| (self.pool_host + off as usize) as *mut u8)
    }

    fn pool_write(&self, off: u64, bytes: &[u8]) {
        if let Some(p) = self.pool_ptr(off, bytes.len()) {
            // SAFETY: range validated within `drm-host-pool`, which lives as long as the renderer.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
        }
    }

    fn pool_zero(&self, off: u64, len: usize) {
        if let Some(p) = self.pool_ptr(off, len) {
            // SAFETY: range validated within `drm-host-pool`.
            unsafe { std::ptr::write_bytes(p, 0, len) };
        }
    }

    fn pool_read32(&self, off: u64) -> u32 {
        match self.pool_ptr(off, 4) {
            // SAFETY: inside `drm-host-pool`; single volatile read because guest may mutate shmem.
            Some(p) => unsafe { std::ptr::read_volatile(p.cast::<u32>()) },
            None => 0,
        }
    }

    fn pool_word(&self, off: u64) -> Option<&AtomicU32> {
        let p = self.pool_ptr(off, 4).filter(|p| (*p as usize) & 3 == 0)?;
        // SAFETY: aligned 32-bit word inside `drm-host-pool` shared with guest; accessed atomically here.
        Some(unsafe { &*p.cast::<AtomicU32>() })
    }

    fn bump_async_error(&self, c: &Context) {
        if let Some(w) = c.shmem.and_then(|(_, off, _)| self.pool_word(off + SHMEM_ASYNC_ERROR as u64)) {
            w.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn bump_global_faults(&self, c: &Context) -> u32 {
        c.shmem
            .and_then(|(_, off, _)| self.pool_word(off + SHMEM_GLOBAL_FAULTS as u64))
            .map_or(0, |w| w.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn read_global_faults(&self, c: &Context) -> u32 {
        c.shmem
            .and_then(|(_, off, _)| self.pool_word(off + SHMEM_GLOBAL_FAULTS as u64))
            .map_or(0, |w| w.load(Ordering::SeqCst))
    }

    fn rsp(&self, c: &Context, req: &[u8], len: usize) -> Result<Rsp, Errno> {
        let Some((_, _, size)) = c.shmem else { return Err(Errno(libc::ENOMEM)) };
        let room = size.saturating_sub(SHMEM_HDR_SIZE as u64);
        let off = u64::from(le::u32(req, 12));
        if off > room || (len as u64) > room - off {
            err!(self, "gpu: kgsl-svm: response at {off} of {len} bytes outside shmem ({room} bytes)");
            return Err(Errno(libc::ENOMEM));
        }
        let mut buf = vec![0u8; len];
        le::put_u32(&mut buf, 0, len as u32);
        Ok(Rsp(buf))
    }

    fn respond(&self, c: &Context, req: &[u8], rsp: Option<Rsp>) {
        let Some((_, base, _)) = c.shmem else { return };
        if let Some(mut r) = rsp {
            let at = base + SHMEM_HDR_SIZE as u64 + u64::from(le::u32(req, 12));
            let guest_len = self.pool_read32(at) as usize;
            let n = r.0.len().min(guest_len);
            if n >= 4 {
                le::put_u32(&mut r.0, 0, n as u32);
                self.pool_write(at, &r.0[..n]);
            }
        }
        if let Some(w) = self.pool_word(base + SHMEM_SEQNO as u64) {
            w.swap(le::u32(req, 8), Ordering::SeqCst);
        }
    }

    // ---- Parked & in-flight submit flushing (NEVER called with `self.st` locked!) ------------------------------------
    /// Completes any submits that were submitted via `GEM_SUBMIT` without an intervening `submit_fence`, waiting on
    /// KGSL and downloading their modified BOs into guest RAM.
    fn finish_parked_submits(&self, parked: Vec<(u32, PendingSubmit)>) {
        if parked.is_empty() {
            return;
        }
        let ram = self.guest_ram();
        for (ctx_id, p) in parked {
            if let Err(e) = fences::wait_retired(self.dev.as_ref(), p.drawctxt_id, p.kgsl_ts) {
                // Never free what the GPU may still read: keep this submit's buffers (and the context's retired
                // ones) mapped for the session, and skip the download of a result that is not there.
                let (n, mib) = {
                    let mut st = self.st();
                    let older = st.ctx.get_mut(&ctx_id).map(|c| std::mem::take(&mut c.retired_mappings));
                    st.quarantine(p.keep_alive.into_iter().chain(older.into_iter().flatten()))
                };
                err!(
                    self,
                    "gpu: kgsl-svm: context {ctx_id}: timestamp {} of draw context {} not retired ({e}); {n} buffers ({mib} MiB) stay mapped",
                    p.kgsl_ts,
                    p.drawctxt_id
                );
                continue;
            }
            finish_retired_submit(
                self.dev.as_ref(),
                &self.pol,
                &self.sync_pool,
                &self.telemetry,
                &self.scanout_write_gen,
                ram,
                p.write_bos,
                p.submit_start_us,
                p.is_render,
                &p.frame,
            );
            let retired_drop = {
                let mut st = self.st();
                if let Some(c) = st.ctx.get_mut(&ctx_id) {
                    c.note_retired(p.drawctxt_id, p.kgsl_ts);
                    if !c.has_busy_work() {
                        std::mem::take(&mut c.retired_mappings)
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            };
            drop(retired_drop);
            drop(p.keep_alive);
        }
    }

    /// Flushes all parked and queued/in-flight submits for `ctx_id`, then drains its `retired_mappings`.
    /// Must be called WITHOUT holding `self.st`.
    fn flush_ctx(&self, ctx_id: u32) {
        let parked: Vec<(u32, PendingSubmit)> = {
            let mut st = self.st();
            st.ctx
                .get_mut(&ctx_id)
                .map(|c| c.pending_ring.drain().map(|(_, p)| (ctx_id, p)).collect())
                .unwrap_or_default()
        };
        self.finish_parked_submits(parked);
        self.waiter.flush_context(ctx_id);
        let dropped = {
            let mut st = self.st();
            st.ctx
                .get_mut(&ctx_id)
                .filter(|c| !c.has_busy_work())
                .map(|c| std::mem::take(&mut c.retired_mappings))
                .unwrap_or_default()
        };
        drop(dropped);
    }

    /// Flushes all parked and queued/in-flight submits across every context, then drains retired mappings.
    /// Must be called WITHOUT holding `self.st`.
    fn flush_everything(&self) {
        let parked: Vec<(u32, PendingSubmit)> = {
            let mut st = self.st();
            let mut out = Vec::new();
            for (&cid, c) in st.ctx.iter_mut() {
                for (_, p) in c.pending_ring.drain() {
                    out.push((cid, p));
                }
            }
            out
        };
        self.finish_parked_submits(parked);
        self.waiter.flush_all();
        let dropped: Vec<Arc<SvmMapping>> = {
            let mut st = self.st();
            let mut out = Vec::new();
            for c in st.ctx.values_mut() {
                if !c.has_busy_work() {
                    out.append(&mut c.retired_mappings);
                }
            }
            out
        };
        drop(dropped);
    }

    // ---- SVM allocation + fixed-VA mapping with overlap flush --------------------------------------------------------
    /// Allocates a KGSL SVM buffer of `alloc_size` bytes and maps it at exact `iova` for context `ctx_id`.
    /// Must be called WITHOUT holding `self.st` so overlapping retired mappings can be flushed cleanly.
    fn alloc_and_map_svm(
        &self,
        ctx_id: u32,
        alloc_size: u64,
        iova: u64,
        gpu_readonly: bool,
    ) -> Result<Arc<SvmMapping>, Errno> {
        // First clear any retired mapping (or stale active mapping) overlapping `[iova, iova + alloc_size)`.
        self.clear_overlapping_va(ctx_id, iova, alloc_size);
        self.evict_guards(iova, alloc_size);

        let mut flags = KGSL_MEMFLAGS_USE_CPU_MAP
            | if self.use_writeback { KGSL_CACHEMODE_WRITEBACK } else { KGSL_CACHEMODE_WRITECOMBINE };
        if self.use_iocoherent {
            flags |= KGSL_MEMFLAGS_IOCOHERENT as u32;
        }
        if gpu_readonly {
            flags |= KGSL_MEMFLAGS_GPUREADONLY;
        }
        self.check_room(alloc_size)?;
        let alloc = match self.dev.alloc_svm(alloc_size, flags) {
            Ok(a) => a,
            Err(Errno(libc::ENOMEM)) => {
                self.flush_everything();
                self.dev.alloc_svm(alloc_size, flags)?
            }
            Err(e) => return Err(e),
        };
        let mmapsize = alloc.mmapsize.max(alloc_size);

        // If KGSL padded `mmapsize` beyond `alloc_size` (e.g. guard page), clear any overlap for the full mmap span.
        if mmapsize > alloc_size {
            self.clear_overlapping_va(ctx_id, iova, mmapsize);
            self.evict_guards(iova, mmapsize);
        }

        let ptr = match self.mmap_svm_with_retry(ctx_id, alloc.id, iova, mmapsize) {
            Ok(p) => p,
            Err(e) => {
                self.dev.free_id(alloc.id);
                return Err(e);
            }
        };

        self.live_bytes.fetch_add(mmapsize, Ordering::Relaxed);
        // The guest has put a new BO over any range it once believed backed: that BO is gone.
        if let Some(c) = self.st().ctx.get_mut(&ctx_id) {
            c.unbacked.retain(|&(a, l)| !ranges_overlap(a, l, iova, mmapsize));
        }
        Ok(Arc::new(SvmMapping {
            id: alloc.id,
            iova,
            ptr: ptr as usize,
            mmapsize,
            size: alloc_size,
            use_writeback: self.use_writeback,
            use_iocoherent: self.use_iocoherent,
            dev: self.dev.clone(),
            live: self.live_bytes.clone(),
            hashes: (0..alloc_size.div_ceil(PAGE_SIZE)).map(|_| AtomicU64::new(0)).collect(),
        }))
    }

    /// Maps `alloc_id` at `iova`+`mmapsize`, flushing retired/in-flight submits and evicting superseded active BOs on
    /// `EEXIST`/`ENOMEM` before falling back to a full flush. Must be called WITHOUT holding `self.st`.
    fn mmap_svm_with_retry(&self, ctx_id: u32, alloc_id: u32, iova: u64, mmapsize: u64) -> Result<*mut u8, Errno> {
        let is_retryable = |e: Errno| e.0 == libc::EEXIST || e.0 == libc::ENOMEM;

        match self.dev.mmap_svm(alloc_id, iova, mmapsize) {
            Ok(p) => return Ok(p),
            Err(e) if !is_retryable(e) => return Err(e),
            Err(_) => {}
        }

        self.flush_ctx(ctx_id);
        match self.dev.mmap_svm(alloc_id, iova, mmapsize) {
            Ok(p) => return Ok(p),
            Err(e2) if !is_retryable(e2) => return Err(e2),
            Err(_) => {}
        }

        let evicted = self.evict_overlapping_active(ctx_id, iova, mmapsize);
        if evicted > 0 {
            self.log_evicted_active(ctx_id, evicted, iova, mmapsize);
            match self.dev.mmap_svm(alloc_id, iova, mmapsize) {
                Ok(p) => return Ok(p),
                Err(e3) if !is_retryable(e3) => return Err(e3),
                Err(_) => {}
            }
        }

        self.flush_everything();
        match self.dev.mmap_svm(alloc_id, iova, mmapsize) {
            Ok(p) => Ok(p),
            Err(final_e) => {
                let overlap_active = self.st().ctx.get(&ctx_id).is_some_and(|c| {
                    c.objects
                        .values()
                        .filter_map(|b| b.svm.as_ref())
                        .any(|m| ranges_overlap(m.iova, m.mmapsize, iova, mmapsize))
                });
                err!(
                    self,
                    "gpu: kgsl-svm: context {ctx_id}: mmap_svm iova=0x{iova:x} mmapsize=0x{mmapsize:x} failed ({final_e}, overlap_active={overlap_active})"
                );
                Err(final_e)
            }
        }
    }

    /// Maps a guard at each [`KNOWN_FAULT_VAS`] address that neither a guard nor a BO covers (real devices only: the
    /// guards are made by `open`, so a renderer without them never starts any).
    fn reguard_known(&self) {
        let mut st = self.st();
        if !st.guards_on {
            return;
        }
        for &a in &KNOWN_FAULT_VAS {
            let covered =
                st.guards.iter().chain(st.quarantine.values()).any(|m| ranges_overlap(m.iova, m.mmapsize, a, 1))
                    || st.ctx.values().any(|c| {
                        c.objects
                            .values()
                            .filter_map(|b| b.svm.as_ref())
                            .chain(c.retired_mappings.iter())
                            .any(|m| ranges_overlap(m.iova, m.mmapsize, a, 1))
                    });
            if !covered {
                if let Some((b, l)) = self.guards.map(&mut st, a) {
                    (self.log)(
                        1,
                        &format!("gpu: kgsl-svm: guard [0x{b:x}, +{} KiB) mapped again for 0x{a:x}", l >> 10),
                    );
                }
            }
        }
    }

    /// Gives `[iova, iova + len)` to a BO: guard mappings there are dropped (the BO backs the range from now on).
    fn evict_guards(&self, iova: u64, len: u64) {
        let gone: Vec<Arc<SvmMapping>> = {
            let mut st = self.st();
            if !st.guards.iter().any(|g| ranges_overlap(g.iova, g.mmapsize, iova, len)) {
                return;
            }
            let (gone, keep) =
                std::mem::take(&mut st.guards).into_iter().partition(|g| ranges_overlap(g.iova, g.mmapsize, iova, len));
            st.guards = keep;
            gone
        };
        for g in &gone {
            (self.log)(
                1,
                &format!(
                    "gpu: kgsl-svm: guard [0x{:x}, +{} KiB) given to a BO at 0x{iova:x}",
                    g.iova,
                    g.mmapsize >> 10
                ),
            );
        }
    }

    fn log_evicted_active(&self, ctx_id: u32, evicted: usize, iova: u64, len: u64) {
        if evicted == 0 {
            return;
        }
        let n = self.telemetry.evicted_active.fetch_add(evicted as u64, Ordering::Relaxed) + evicted as u64;
        if n <= 5 || n % 200 == 0 {
            (self.log)(
                1,
                &format!(
                    "gpu: kgsl-svm: context {ctx_id}: evicted {evicted} superseded active BO(s) overlapping 0x{iova:x}+0x{len:x} (total {n})"
                ),
            );
        }
    }

    /// Ensures no retired (or idle) or superseded active mapping in `ctx_id` overlaps `[iova, iova + len)`. Must be
    /// called WITHOUT holding `self.st`.
    fn clear_overlapping_va(&self, ctx_id: u32, iova: u64, len: u64) {
        let (busy, overlaps_retired, overlaps_active, drop_now) = {
            let mut st = self.st();
            let Some(c) = st.ctx.get_mut(&ctx_id) else { return };
            let busy = c.has_busy_work() || c.draining_retired;
            let mut drop_now = Vec::new();
            if !busy {
                drop_now.append(&mut c.retired_mappings);
            }
            let overlaps_retired =
                c.draining_retired || c.retired_mappings.iter().any(|m| ranges_overlap(m.iova, m.mmapsize, iova, len));
            let overlaps_active = c
                .objects
                .values()
                .filter_map(|b| b.svm.as_ref())
                .any(|m| ranges_overlap(m.iova, m.mmapsize, iova, len));
            (busy, overlaps_retired, overlaps_active, drop_now)
        };
        drop(drop_now);
        if !overlaps_retired && !overlaps_active {
            return;
        }
        if busy {
            self.flush_ctx(ctx_id);
        }
        if overlaps_active {
            let evicted = self.evict_overlapping_active(ctx_id, iova, len);
            if evicted > 0 {
                self.log_evicted_active(ctx_id, evicted, iova, len);
            }
        }
    }

    /// Drops any active `CtxBo` SVM mappings in `ctx_id` overlapping `[iova, iova + len)` so a recycled VA can map
    /// before a deferred `RESOURCE_UNREF` arrives. Must ONLY be called after `self.flush_ctx(ctx_id)` has retired all
    /// in-flight KGSL submits for `ctx_id`, and NEVER while holding `self.st`.
    fn evict_overlapping_active(&self, ctx_id: u32, iova: u64, len: u64) -> usize {
        let mut ended: Vec<Arc<BoLife>> = Vec::new();
        let mut drop_svms: Vec<Arc<SvmMapping>> = Vec::new();
        {
            let mut st = self.st();
            let Some(c) = st.ctx.get_mut(&ctx_id) else {
                return 0;
            };
            for (&res_id, bo) in &mut c.objects {
                if bo.svm.as_ref().is_some_and(|m| ranges_overlap(m.iova, m.mmapsize, iova, len)) {
                    let Some(m) = bo.svm.take() else { continue };
                    bo.iova = 0;
                    bo.uploaded_once = false;
                    bo.submitted_unmapped = false;
                    c.sticky_amble_bos.remove(&res_id);
                    c.sticky_amble_written.remove(&res_id);
                    ended.push(std::mem::replace(&mut bo.life, BoLife::new()));
                    drop_svms.push(m);
                }
            }
        }
        let count = drop_svms.len();
        for life in ended {
            life.end();
        }
        drop(drop_svms);
        count
    }

    /// Refuses (`ENOMEM`) an SVM allocation of `size` bytes that would leave the host under [`HOST_FLOOR`] of
    /// `MemAvailable`. Every SVM buffer is host memory beside the guest's locked RAM; past the floor the next KGSL page
    /// allocation ends in the OOM killer (or, with nothing killable, a kernel panic). `MemAvailable` is read again
    /// after [`ROOM_RECHECK_BYTES`] of allocations or [`ROOM_RECHECK_US`], and lowered by what was allocated since.
    fn check_room(&self, size: u64) -> Result<(), Errno> {
        let mut r = lock(&self.room);
        let now = now_us();
        if r.checked_us == 0
            || now.saturating_sub(r.checked_us) >= ROOM_RECHECK_US
            || r.since.saturating_add(size) >= ROOM_RECHECK_BYTES
        {
            let Some(avail) = self.dev.host_available() else { return Ok(()) };
            *r = Room { avail, checked_us: now, since: 0, refused: r.refused };
        }
        let left = r.avail.saturating_sub(r.since);
        if left < size.saturating_add(HOST_FLOOR) {
            r.refused += 1;
            let n = r.refused;
            drop(r);
            err!(
                self,
                "gpu: kgsl-svm: host MemAvailable {} MiB: a {} KiB GPU buffer refused (keeps {} MiB free; refusal {n})",
                left >> 20,
                size >> 10,
                HOST_FLOOR >> 20
            );
            return Err(Errno(libc::ENOMEM));
        }
        r.since += size;
        Ok(())
    }

    /// Records that context `ctx_id`'s guest uses `[iova, iova + len)` for a BO the host could not back; its submits
    /// are refused from now until the range goes ([`Context::unbacked`]).
    fn note_unbacked(&self, ctx_id: u32, iova: u64, len: u64, what: &str, e: Errno) {
        let mut st = self.st();
        st.unbacked_total += 1;
        let Some(c) = st.ctx.get_mut(&ctx_id) else { return };
        if iova != 0 && !c.unbacked.contains(&(iova, len)) {
            c.unbacked.push((iova, len));
        }
        self.bump_async_error(c);
        err!(
            self,
            "gpu: kgsl-svm: context {ctx_id} ({}): {what} at 0x{iova:x} + {} KiB has no GPU memory ({e}); its submits are refused until the guest drops it",
            c.name,
            len >> 10
        );
    }

    // ---- MSM CCMD handlers (called WITHOUT holding `self.st` so flushes/ioctls never deadlock) -----------------------
    fn msm_param(&self, c: &mut Context, param: u32) -> u64 {
        match param {
            MSM_PARAM_GPU_ID => u64::from(self.probe.gpu_id),
            MSM_PARAM_CHIP_ID => self.probe.chip_id,
            MSM_PARAM_GMEM_SIZE => u64::from(self.probe.gmem_size),
            MSM_PARAM_GMEM_BASE => self.probe.gmem_base,
            MSM_PARAM_VA_START => c.va_slice_base,
            MSM_PARAM_VA_SIZE => c.va_slice_size,
            MSM_PARAM_PRIORITIES => u64::from(MAX_PRIORITIES),
            MSM_PARAM_HIGHEST_BANK_BIT => u64::from(self.probe.highest_bank_bit),
            MSM_PARAM_UCHE_TRAP_BASE => self.probe.uche_trap_base,
            MSM_PARAM_FAULTS => {
                c.report_resets = true;
                u64::from(self.read_global_faults(c))
            }
            MSM_PARAM_TIMESTAMP
            | MSM_PARAM_SUSPENDS
            | MSM_PARAM_MAX_FREQ
            | MSM_PARAM_PP_PGTABLE
            | MSM_PARAM_RAYTRACING
            | MSM_PARAM_UBWC_SWIZZLE
            | MSM_PARAM_MACROTILE_MODE => 0,
            _ => 0,
        }
    }

    fn ccmd_ioctl_simple(&self, ctx_id: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        let ioctl_cmd = le::u32(req, 16);
        let payload_len = ((ioctl_cmd >> 16) & 0x3fff) as usize;
        let req_len = 20usize.checked_add(payload_len).ok_or(Errno(libc::EINVAL))?;
        if len != req_len || payload_len > MAX_IOCTL_PAYLOAD {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: invalid IOCTL_SIMPLE len {len} != {req_len}");
            return Err(Errno(libc::EINVAL));
        }

        let has_out = (ioctl_cmd & IOC_OUT) != 0;
        let rsp_len = 8 + if has_out { payload_len } else { 0 };
        let mut payload = vec![0u8; payload_len];
        payload.copy_from_slice(&req[20..20 + payload_len]);

        let nr = ioctl_cmd & 0xff;
        let iocnr = nr.checked_sub(DRM_COMMAND_BASE);

        match iocnr {
            Some(DRM_MSM_GET_PARAM) => {
                let mut st = self.st();
                let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, rsp_len)?;
                if payload_len < 24 {
                    rsp.set_ret(-libc::EINVAL);
                } else {
                    let param = le::u32(&payload, 4);
                    let val = self.msm_param(c, param);
                    le::put_u64(&mut payload, 8, val);
                    rsp.set_ret(0);
                    if has_out {
                        rsp.0[8..8 + payload_len].copy_from_slice(&payload);
                    }
                }
                Ok(Some(rsp))
            }
            Some(DRM_MSM_SET_PARAM) => {
                let st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, rsp_len)?;
                rsp.set_ret(0);
                if has_out {
                    rsp.0[8..8 + payload_len].copy_from_slice(&payload);
                }
                Ok(Some(rsp))
            }
            Some(DRM_MSM_SUBMITQUEUE_NEW) => {
                if payload_len < 12 {
                    let st = self.st();
                    let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    let mut rsp = self.rsp(c, req, rsp_len)?;
                    rsp.set_ret(-libc::EINVAL);
                    return Ok(Some(rsp));
                }
                let _prio = le::u32(&payload, 4);
                let (cls, prio_on) = {
                    let st = self.st();
                    let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    (c.cls, st.priority_on)
                };
                let mut flags = KGSL_CONTEXT_SAVE_GMEM
                    | KGSL_CONTEXT_NO_GMEM_ALLOC
                    | KGSL_CONTEXT_PREAMBLE
                    | KGSL_CONTEXT_USER_GENERATED_TS
                    | KGSL_CONTEXT_PWR_CONSTRAINT;
                if prio_on {
                    let prio = policy::kgsl_priority(cls);
                    flags |= (prio << KGSL_CONTEXT_PRIORITY_SHIFT) & KGSL_CONTEXT_PRIORITY_MASK;
                }
                let created = self.dev.drawctxt_create(flags);

                let mut st = self.st();
                let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, rsp_len)?;
                match created {
                    Ok(drawctxt_id) => {
                        let ring_idx = MAX_PRIORITIES;
                        c.queues.insert(drawctxt_id, ring_idx);
                        le::put_u32(&mut payload, 8, drawctxt_id);
                        rsp.set_ret(0);
                    }
                    Err(e) => {
                        err!(self, "gpu: kgsl-svm: context {ctx_id}: DRAWCTXT_CREATE failed: {e}");
                        rsp.set_ret(-e.0);
                    }
                }
                if has_out {
                    rsp.0[8..8 + payload_len].copy_from_slice(&payload);
                }
                Ok(Some(rsp))
            }
            Some(DRM_MSM_SUBMITQUEUE_CLOSE) => {
                if payload_len < 4 {
                    let st = self.st();
                    let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    let mut rsp = self.rsp(c, req, rsp_len)?;
                    rsp.set_ret(-libc::EINVAL);
                    return Ok(Some(rsp));
                }
                let drawctxt_id = le::u32(&payload, 0);
                // Flush in-flight work before destroying the draw context so waiter never races destroy.
                self.flush_ctx(ctx_id);
                let removed = {
                    let mut st = self.st();
                    let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    c.retired_ts.remove(&drawctxt_id);
                    c.queues.remove(&drawctxt_id).is_some()
                };
                if removed {
                    clear_ctxt_constraint(self.dev.as_ref(), &self.pol, drawctxt_id);
                    self.dev.drawctxt_destroy(drawctxt_id);
                }
                let st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, rsp_len)?;
                rsp.set_ret(0);
                if has_out {
                    rsp.0[8..8 + payload_len].copy_from_slice(&payload);
                }
                Ok(Some(rsp))
            }
            _ => {
                err!(self, "gpu: kgsl-svm: context {ctx_id}: unsupported IOCTL_SIMPLE 0x{ioctl_cmd:08x}");
                let st = self.st();
                let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                let mut rsp = self.rsp(c, req, rsp_len)?;
                rsp.set_ret(-libc::EINVAL);
                Ok(Some(rsp))
            }
        }
    }

    fn ccmd_gem_new(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let iova = le::u64(req, 16);
        let size = le::u64(req, 24);
        let flags = le::u32(req, 32);
        let blob_id = le::u32(req, 36);

        let mut st = self.st();
        let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        let Some(alloc_size) = align_up_page(size).filter(|&s| s > 0) else {
            self.bump_async_error(c);
            return Err(Errno(libc::EINVAL));
        };
        if blob_id == 0 || c.pending_gems.contains_key(&blob_id) || c.pending_gems.len() >= PENDING_MAX {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: invalid GEM_NEW blob_id={blob_id}");
            self.bump_async_error(c);
            return Err(Errno(libc::EINVAL));
        }
        c.pending_gems.insert(blob_id, PendingGem { iova, size, alloc_size, flags: flags & !MSM_BO_GUEST_ALLOC });
        Ok(None)
    }

    fn ccmd_gem_set_iova(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let iova = le::u64(req, 16);
        let res_id = le::u32(req, 24);

        // Inspect current state under lock, then drop lock before any unmap/flush/alloc/mmap.
        enum Plan {
            AlreadyMapped,
            Unmap(Option<Arc<SvmMapping>>),
            OutOfSlice(u64),
            Map { alloc_size: u64, gpu_readonly: bool, old_svm: Option<Arc<SvmMapping>> },
        }

        // The BO's old write-back ownership, ended (outside `st`) when its mapping goes or moves.
        let mut ended: Option<Arc<BoLife>> = None;
        let plan = {
            let mut st = self.st();
            let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let busy = c.has_busy_work();
            let (slice_base, slice_size) = (c.va_slice_base, c.va_slice_size);
            let Some(bo) = c.objects.get_mut(&res_id) else {
                // Matches drm2kgsl_renderer.c: unknown res_id (e.g. 2D boot framebuffer) is ignored, not escalated.
                err!(
                    self,
                    "gpu: kgsl-svm: context {ctx_id} ({}): GEM_SET_IOVA unknown res_id={res_id} (ignored)",
                    c.name
                );
                return Ok(None);
            };
            if bo.failed_iova != 0 && bo.failed_iova != iova {
                // The guest moves or drops a BO the host never backed: its old range is no longer in use.
                let failed = std::mem::take(&mut bo.failed_iova);
                c.unbacked.retain(|&(a, _)| a != failed);
            }
            if iova == 0 {
                bo.iova = 0;
                bo.uploaded_once = false;
                bo.submitted_unmapped = false;
                let old = bo.svm.take();
                ended = Some(std::mem::replace(&mut bo.life, BoLife::new()));
                if busy {
                    if let Some(m) = old {
                        c.retired_mappings.push(m);
                    }
                    Plan::Unmap(None)
                } else {
                    Plan::Unmap(old)
                }
            } else if bo.iova == iova && bo.svm.is_some() {
                Plan::AlreadyMapped
            } else if !iova_in_range(slice_base, slice_size, iova, bo.alloc_size) {
                let alloc_size = bo.alloc_size;
                err!(
                    self,
                    "gpu: kgsl-svm: context {ctx_id}: GEM_SET_IOVA res_id={res_id} iova=0x{iova:x} size=0x{alloc_size:x} outside slice [0x{slice_base:x}, +0x{slice_size:x})"
                );
                bo.failed_iova = iova;
                Plan::OutOfSlice(alloc_size)
            } else {
                let alloc_size = bo.alloc_size;
                let gpu_readonly = bo.gpu_readonly;
                let old = bo.svm.take();
                ended = Some(std::mem::replace(&mut bo.life, BoLife::new()));
                bo.iova = 0;
                bo.uploaded_once = false;
                bo.submitted_unmapped = false;
                let drop_old = if busy {
                    if let Some(m) = old {
                        c.retired_mappings.push(m);
                    }
                    None
                } else {
                    old
                };
                Plan::Map { alloc_size, gpu_readonly, old_svm: drop_old }
            }
        };
        if let Some(life) = ended {
            life.end();
        }

        match plan {
            Plan::AlreadyMapped => Ok(None),
            Plan::OutOfSlice(alloc_size) => {
                self.note_unbacked(ctx_id, iova, alloc_size, &format!("res {res_id}"), Errno(libc::ERANGE));
                Ok(None)
            }
            Plan::Unmap(old) => {
                drop(old);
                Ok(None)
            }
            Plan::Map { alloc_size, gpu_readonly, old_svm } => {
                drop(old_svm);
                match self.alloc_and_map_svm(ctx_id, alloc_size, iova, gpu_readonly) {
                    Ok(svm) => {
                        let mut st = self.st();
                        if let Some(bo) = st.ctx.get_mut(&ctx_id).and_then(|c| c.objects.get_mut(&res_id)) {
                            bo.iova = iova;
                            bo.svm = Some(svm);
                            bo.uploaded_once = false;
                            bo.submitted_unmapped = false;
                            bo.failed_iova = 0;
                        }
                        Ok(None)
                    }
                    Err(e) => {
                        err!(
                            self,
                            "gpu: kgsl-svm: context {ctx_id}: GEM_SET_IOVA res_id={res_id} iova=0x{iova:x} map failed: {e}"
                        );
                        if let Some(bo) = self.st().ctx.get_mut(&ctx_id).and_then(|c| c.objects.get_mut(&res_id)) {
                            bo.failed_iova = iova;
                        }
                        self.note_unbacked(ctx_id, iova, alloc_size, &format!("res {res_id}"), e);
                        Ok(None)
                    }
                }
            }
        }
    }

    fn ccmd_gem_cpu_prep(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let _res_id = le::u32(req, 16);
        let op = le::u32(req, 20);
        let st = self.st();
        let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        let mut rsp = self.rsp(c, req, 8)?;
        if (op & MSM_PREP_NOSYNC) == 0 && c.has_busy_work() {
            rsp.set_ret(-libc::EBUSY);
        } else {
            rsp.set_ret(0);
        }
        Ok(Some(rsp))
    }

    fn ccmd_gem_set_name(&self, ctx_id: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        let res_id = le::u32(req, 16);
        let name_len = le::u32(req, 20) as usize;
        let take = name_len.min(len.saturating_sub(24));
        let mut raw = &req[24..24 + take];
        while raw.last() == Some(&0) {
            raw = &raw[..raw.len() - 1];
        }

        let mut download: Option<DownloadBo> = None;
        {
            let mut st = self.st();
            let State { ctx, res, .. } = &mut *st;
            let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            if let Some(bo) = c.objects.get_mut(&res_id) {
                match raw {
                    b"map" => {
                        bo.mappable = true;
                        bo.cache_idle = false;
                        // Flush any GPU writes produced while non-mappable so guest reads/next submit see GPU data.
                        if std::mem::take(&mut bo.submitted_unmapped) && !bo.gpu_readonly {
                            if let (Some(svm), Some(ResKind::Guest { entries, .. })) =
                                (bo.svm.clone(), res.get(&res_id).map(|r| &r.kind))
                            {
                                download = Some(DownloadBo {
                                    svm,
                                    entries: entries.clone(),
                                    life: bo.life.clone(),
                                    is_scanout: bo.is_scanout_target,
                                });
                            }
                        }
                    }
                    b"idl" => {
                        bo.cache_idle = true;
                    }
                    b"act" => {
                        bo.cache_idle = false;
                    }
                    b"ro" => {
                        bo.gpu_readonly = true;
                    }
                    _ => {}
                }
            }
        }
        if let Some(dl) = download {
            self.flush_ctx(ctx_id);
            download_and_record(
                &self.sync_pool,
                &self.telemetry,
                &self.scanout_write_gen,
                vec![dl],
                self.guest_ram(),
            );
        }
        Ok(None)
    }

    fn ccmd_gem_upload(&self, ctx_id: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        let res_id = le::u32(req, 16);
        let pad = le::u32(req, 20);
        let off = u64::from(le::u32(req, 24));
        let upload_len = le::u32(req, 28) as usize;
        if pad != 0 || upload_len > len.saturating_sub(32) {
            return Err(Errno(libc::EINVAL));
        }

        let (svm, entries, is_scanout) = {
            let st = self.st();
            let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let bo = c.objects.get(&res_id).ok_or(Errno(libc::ENOENT))?;
            if off.checked_add(upload_len as u64).is_none_or(|end| end > bo.size.max(bo.alloc_size)) {
                return Err(Errno(libc::EFAULT));
            }
            let entries = match st.res.get(&res_id).map(|r| &r.kind) {
                Some(ResKind::Guest { entries, .. }) => Some(entries.clone()),
                _ => None,
            };
            (bo.svm.clone(), entries, bo.is_scanout_target)
        };

        let payload = &req[32..32 + upload_len];
        if let Some(entries) = entries {
            write_guest_entries(&entries, self.ram_host, self.ram_phys, self.ram_size, off, payload);
        }
        if let Some(svm) = svm {
            if off + upload_len as u64 <= svm.size && svm.ptr != 0 {
                // SAFETY: `off + upload_len <= svm.size` checked above; `svm` is pinned by `Arc`.
                unsafe {
                    std::ptr::copy_nonoverlapping(payload.as_ptr(), (svm.ptr + off as usize) as *mut u8, upload_len);
                }
                // Both copies changed outside the page fingerprints: mark those pages unknown (compared byte by byte).
                if upload_len > 0 {
                    let first = (off / PAGE_SIZE) as usize;
                    let last = ((off + upload_len as u64 - 1) / PAGE_SIZE) as usize;
                    for slot in svm.hashes.iter().take(last + 1).skip(first) {
                        slot.store(0, Ordering::Relaxed);
                    }
                }
                if svm.needs_sync_cache() && upload_len > 0 {
                    let _ = self.dev.sync_cache(
                        svm.id,
                        off,
                        upload_len as u64,
                        KGSL_GPUMEM_CACHE_TO_GPU | KGSL_GPUMEM_CACHE_RANGE,
                    );
                }
            }
        }
        if upload_len > 0 && is_scanout {
            self.scanout_write_gen.fetch_add(1, Ordering::Release);
        }
        Ok(None)
    }

    fn ccmd_gem_submit(&self, ctx_id: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        thread_local! {
            static SUBMIT_BOOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        SUBMIT_BOOSTED.with(|b| {
            if !b.get() {
                b.set(true);
                boost_svm_thread_uclamp();
            }
        });
        let queue_id = le::u32(req, 20);
        let nr_bos = le::u32(req, 24) as usize;
        let nr_cmds = le::u32(req, 28) as usize;
        let fence = le::u32(req, 32);

        let bos_bytes = nr_bos.checked_mul(16).ok_or(Errno(libc::ENOSPC))?;
        let cmds_bytes = nr_cmds.checked_mul(32).ok_or(Errno(libc::ENOSPC))?;
        let need = 36usize.checked_add(bos_bytes).and_then(|v| v.checked_add(cmds_bytes)).ok_or(Errno(libc::ENOSPC))?;
        if need > len {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: GEM_SUBMIT out of bounds (bos={nr_bos}, cmds={nr_cmds})");
            return Err(Errno(libc::ENOSPC));
        }
        if nr_cmds == 0 {
            return Ok(None);
        }

        let bos_off = 36;
        let cmds_off = 36 + bos_bytes;

        // Flush this context's own pending/in-flight submits first so per-context cache/upload state is idle.
        if self.st().ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?.has_busy_work() {
            self.flush_ctx(ctx_id);
        }

        // Lock 1 (brief): validate queue/faults, build IB list, and snapshot BO spans for lock-free PM4 walking.
        let ram = self.guest_ram();
        let is_a7xx = self.probe.gpu_id >= 700;
        let (ring_idx, kcmds, cmd_bo_res_ids, prev_gfx_uav, narrowable_total, bos) = {
            let mut st = self.st();
            let State { ctx, res, refused_total, .. } = &mut *st;
            let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let Some(&ring_idx) = c.queues.get(&queue_id) else {
                err!(self, "gpu: kgsl-svm: context {ctx_id}: unknown submitqueue {queue_id}");
                return Err(Errno(libc::EINVAL));
            };
            if let Some((a, l)) = c.unbacked.first().copied().or(c.gpu_fault.map(|a| (a, 0))) {
                c.refused += 1;
                let (n, ranges) = (c.refused, c.unbacked.len());
                self.bump_async_error(c);
                self.bump_global_faults(c);
                let name = c.name.clone();
                *refused_total += 1;
                drop(st);
                if n == 1 || n % 100 == 0 {
                    err!(
                        self,
                        "gpu: kgsl-svm: context {ctx_id} ({name}): submit {n} refused: {ranges} BOs without GPU memory, or a GPU page fault (first 0x{a:x} + {} KiB)",
                        l >> 10
                    );
                }
                return Ok(None);
            }

            let mut kcmds = Vec::with_capacity(nr_cmds);
            let mut cmd_bo_res_ids = CmdBoSet::new();
            for i in 0..nr_cmds {
                let off = cmds_off + i * 32;
                let cmd_type = le::u32(req, off);
                if cmd_type != MSM_SUBMIT_CMD_BUF && cmd_type != MSM_SUBMIT_CMD_IB_TARGET_BUF {
                    continue;
                }
                let submit_idx = le::u32(req, off + 4) as usize;
                let submit_offset = le::u32(req, off + 8);
                let cmd_size = le::u32(req, off + 12);
                if submit_idx >= nr_bos {
                    err!(self, "gpu: kgsl-svm: context {ctx_id}: submit_idx {submit_idx} >= nr_bos {nr_bos}");
                    return Err(Errno(libc::EINVAL));
                }
                let res_id = le::u32(req, bos_off + submit_idx * 16 + 4);
                let Some(bo) = c.objects.get(&res_id) else {
                    err!(self, "gpu: kgsl-svm: context {ctx_id}: cmd bo res_id={res_id} missing");
                    return Err(Errno(libc::EINVAL));
                };
                let Some(svm) = bo.svm.as_ref() else {
                    err!(self, "gpu: kgsl-svm: context {ctx_id}: cmd bo res_id={res_id} unmapped");
                    return Err(Errno(libc::EINVAL));
                };
                if u64::from(submit_offset) > bo.alloc_size
                    || u64::from(cmd_size) > bo.alloc_size - u64::from(submit_offset)
                {
                    err!(
                        self,
                        "gpu: kgsl-svm: context {ctx_id}: submit range out of bounds res_id={res_id} off=0x{submit_offset:x} sz=0x{cmd_size:x} alloc=0x{:x}",
                        bo.alloc_size
                    );
                    return Err(Errno(libc::EINVAL));
                }
                cmd_bo_res_ids.insert(res_id, nr_cmds);
                kcmds.push(CmdIb {
                    id: svm.id,
                    gpuaddr: bo.iova + u64::from(submit_offset),
                    size: u64::from(cmd_size),
                    offset: u64::from(submit_offset),
                    flags: KGSL_CMDLIST_IB,
                });
            }

            if kcmds.is_empty() {
                return Ok(None);
            }

            let narrowable_total = c
                .objects
                .iter()
                .filter(|(rid, bo)| {
                    let is_cmd = cmd_bo_res_ids.contains(rid);
                    let shared = res.get(rid).is_some_and(|r| r.shared);
                    bo.svm.is_some() && (!bo.cache_idle || is_cmd) && (bo.mappable || shared) && is_pm4_narrowable(bo)
                })
                .count() as u64;
            let prev_gfx_uav = c.last_gfx_uav;
            let bos = if narrowable_total > 0 { snapshot_bo_spans(c, res, &cmd_bo_res_ids) } else { Vec::new() };
            (ring_idx, kcmds, cmd_bo_res_ids, prev_gfx_uav, narrowable_total, bos)
        };

        // Unlocked: walk PM4 command streams and descriptors without holding `self.st`.
        let pm4_refs = if !bos.is_empty() {
            collect_pm4_referenced_bos_from_spans(bos, ram, &kcmds, is_a7xx, prev_gfx_uav)
        } else {
            None
        };

        // Lock 2 (brief): apply sticky amble refs (only for BOs still attached), discover busy shared peers, and
        // gather upload/download BOs directly when no peer flushes are needed.
        let (cls, deadline_us, report_resets, peer_ctxs, fast_gathered) = {
            let mut st = self.st();
            let State { ctx, res, .. } = &mut *st;
            let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            if let Some(ref pm4) = pm4_refs {
                for &rid in &pm4.amble_referenced {
                    if c.objects.contains_key(&rid) {
                        c.sticky_amble_bos.insert(rid);
                    }
                }
                for &rid in &pm4.amble_written {
                    if c.objects.contains_key(&rid) {
                        c.sticky_amble_written.insert(rid);
                    }
                }
                if pm4.saw_gfx_config {
                    c.last_gfx_uav = pm4.gfx_has_uav;
                }
            }

            let mut my_groups = HashSet::new();
            for (&res_id, bo) in &c.objects {
                if bo.svm.is_none() {
                    continue;
                }
                let is_cmd = cmd_bo_res_ids.contains(&res_id);
                if bo.cache_idle && !is_cmd {
                    continue;
                }
                if is_pm4_narrowable(bo) && !is_cmd {
                    let sticky_ref = c.sticky_amble_bos.contains(&res_id);
                    if let Some(pm4) = &pm4_refs {
                        if !pm4.referenced.contains(&res_id) && !sticky_ref {
                            continue;
                        }
                    }
                }
                if let Some(r) = res.get(&res_id) {
                    if r.shared && r.shared_group != 0 {
                        my_groups.insert(r.shared_group);
                    }
                }
            }

            let cls = c.cls;
            let deadline_us = u32::from(c.hint[2]) * policy::HINT_DEADLINE_US;
            let report_resets = c.report_resets;

            let mut peer_ctxs = Vec::new();
            if !my_groups.is_empty() {
                for (&other_id, oc) in ctx.iter() {
                    if other_id == ctx_id || !oc.has_busy_work() {
                        continue;
                    }
                    let shares_group = oc.objects.iter().any(|(rid, obo)| {
                        obo.svm.is_some()
                            && !obo.cache_idle
                            && res
                                .get(rid)
                                .is_some_and(|r| r.shared_group != 0 && my_groups.contains(&r.shared_group))
                    });
                    if shares_group {
                        peer_ctxs.push(other_id);
                    }
                }
            }

            let fast_gathered = if peer_ctxs.is_empty() {
                Some(gather_submit_bos(ctx, ctx_id, res, &cmd_bo_res_ids, pm4_refs.as_ref())?)
            } else {
                None
            };
            (cls, deadline_us, report_resets, peer_ctxs, fast_gathered)
        };

        let GatheredSubmitBos {
            uploads,
            write_bos,
            keep_alive,
            pm4_hits,
            pm4_dl_hits,
            up_imp_planned,
            up_own_planned,
        } = match fast_gathered {
            Some(g) => g,
            None => {
                // Flush only busy peer contexts sharing active equivalence groups with this submit, then take Lock 3.
                for peer_id in peer_ctxs {
                    self.flush_ctx(peer_id);
                }
                let mut st = self.st();
                let State { ctx, res, .. } = &mut *st;
                gather_submit_bos(ctx, ctx_id, res, &cmd_bo_res_ids, pm4_refs.as_ref())?
            }
        };

        if narrowable_total > 0 {
            self.telemetry.pm4_total_bos.fetch_add(narrowable_total, Ordering::Relaxed);
            self.telemetry.pm4_hits_bos.fetch_add(pm4_hits, Ordering::Relaxed);
            self.telemetry.pm4_dl_hits_bos.fetch_add(pm4_dl_hits, Ordering::Relaxed);
            if pm4_refs.is_some() {
                self.telemetry.pm4_submits.fetch_add(1, Ordering::Relaxed);
            } else {
                self.telemetry.pm4_fallbacks.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Check for guilty GPU reset on this draw context before submitting (matches drm2kgsl_renderer.c).
        if report_resets {
            if let Ok(status) = self.dev.reset_stat(queue_id) {
                if status != KGSL_CTX_STAT_NO_ERROR && status != KGSL_CTX_STAT_INNOCENT_CONTEXT_RESET_EXT {
                    let st = self.st();
                    if let Some(c) = st.ctx.get(&ctx_id) {
                        let count = self.bump_global_faults(c);
                        let blame =
                            if status == KGSL_CTX_STAT_GUILTY_CONTEXT_RESET_EXT { "guilty" } else { "involved" };
                        err!(
                            self,
                            "gpu: kgsl-svm: queue {queue_id}: GPU reset with context {ctx_id} {blame} (fault {count})"
                        );
                    }
                }
            }
        }

        // Diff-upload modified 4 KiB pages into KGSL SVM buffers outside the state lock (parallelized for > 1 MiB).
        let submit_start_us = now_us();
        let up_stats = self.sync_pool.upload(uploads, ram);
        if up_stats.copied_bytes > 0 {
            self.telemetry.upload_bytes.fetch_add(up_stats.copied_bytes, Ordering::Relaxed);
        }
        if up_stats.scan_bytes > 0 {
            self.telemetry.scan_bytes.fetch_add(up_stats.scan_bytes, Ordering::Relaxed);
        }
        if up_imp_planned > 0 {
            self.telemetry.up_imp_scan_bytes.fetch_add(up_imp_planned, Ordering::Relaxed);
        }
        if up_own_planned > 0 {
            self.telemetry.up_own_scan_bytes.fetch_add(up_own_planned, Ordering::Relaxed);
        }
        if up_stats.total_us > 0 {
            self.telemetry.up_us.fetch_add(up_stats.total_us, Ordering::Relaxed);
        }

        // A known fault address whose BO went away gets its guard back before the GPU runs again.
        self.reguard_known();

        // Advance clock policy outside `self.st` before issuing KGSL work.
        let now_ns = xh_core::time::monotonic_ns();
        let (frame, ops) = {
            let mut ctrl = lock(&self.pol);
            if cls != Class::Background {
                ctrl.last_render_ctxt = Some(queue_id);
            }
            let (action, frame) = ctrl.pol.frame_start(cls, now_ns, deadline_us);
            ctrl.last_active_ns = now_ns;
            let ops = if action != Action::None {
                plan_policy_action(&mut ctrl, action, Some(queue_id), now_ns)
            } else if ctrl.pol.level == policy::Level::Top && cls != Class::Background {
                if !ctrl.top_boost_held {
                    plan_policy_action(&mut ctrl, Action::Top, Some(queue_id), now_ns)
                } else if ctrl.constrained_ctxt != Some(queue_id)
                    || ctrl.l3_ctxt != Some(queue_id)
                    || now_ns.saturating_sub(ctrl.last_pwr_renew_ns) >= PWR_RENEW_INTERVAL_NS
                {
                    ctrl.last_pwr_renew_ns = now_ns;
                    let (clear_pwr, set_pwr) = assign_ctxt(&mut ctrl.constrained_ctxt, Some(queue_id));
                    let (clear_l3, set_l3) = assign_ctxt(&mut ctrl.l3_ctxt, Some(queue_id));
                    ConstraintOps { clear_pwr, set_pwr, clear_l3, set_l3, ..ConstraintOps::default() }
                } else {
                    ConstraintOps::default()
                }
            } else if ctrl.pol.level == policy::Level::Mid && cls != Class::Background {
                if ctrl.l3_ctxt != Some(queue_id)
                    || now_ns.saturating_sub(ctrl.last_pwr_renew_ns) >= PWR_RENEW_INTERVAL_NS
                {
                    ctrl.last_pwr_renew_ns = now_ns;
                    let (clear_l3, set_l3) = assign_ctxt(&mut ctrl.l3_ctxt, Some(queue_id));
                    ConstraintOps { clear_l3, set_l3, ..ConstraintOps::default() }
                } else {
                    ConstraintOps::default()
                }
            } else {
                ConstraintOps::default()
            };
            (frame, ops)
        };
        ops.apply(self.dev.as_ref());
        let is_render = cls == Class::Render;

        // Bias guest seqno by +1 so ts=0 (KGSL's reserved unused timestamp) is never submitted.
        let kgsl_ts = fence.wrapping_add(1);
        if let Err(e) = self.dev.gpu_command(queue_id, kgsl_ts, &kcmds) {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: GPU_COMMAND failed: {e}");
            let st = self.st();
            if let Some(c) = st.ctx.get(&ctx_id) {
                self.bump_async_error(c);
            }
            return Ok(None); // async error, not a protocol error
        }
        if is_render {
            crate::frame_path::render_submit(submit_start_us);
        }

        let mut st = self.st();
        st.submits_period += 1;
        if let Some(c) = st.ctx.get_mut(&ctx_id) {
            c.pending_ring.insert(
                ring_idx,
                PendingSubmit {
                    drawctxt_id: queue_id,
                    kgsl_ts,
                    submit_start_us,
                    is_render,
                    frame,
                    write_bos,
                    keep_alive,
                },
            );
        }
        Ok(None)
    }

    fn ccmd_submitqueue_query(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let _queue_id = le::u32(req, 16);
        let param = le::u32(req, 20);
        let req_len = (le::u32(req, 24) as usize).min(MAX_QUERY_LEN);

        let st = self.st();
        let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        let mut rsp = self.rsp(c, req, 12 + req_len)?;
        rsp.set_ret(0);
        if param == MSM_SUBMITQUEUE_PARAM_FAULTS && req_len >= 4 {
            let faults = self.read_global_faults(c);
            le::put_u32(&mut rsp.0, 8, 4);
            le::put_u32(&mut rsp.0, 12, faults);
        } else {
            le::put_u32(&mut rsp.0, 8, 0);
        }
        Ok(Some(rsp))
    }

    fn ccmd_wait_fence(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let queue_id = le::u32(req, 16);
        let fence = le::u32(req, 20);
        let kgsl_ts = fence.wrapping_add(1);

        let already_retired = {
            let st = self.st();
            let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            c.ts_retired(queue_id, kgsl_ts)
        };

        let ret = if already_retired {
            0
        } else {
            match self.dev.wait_timestamp(queue_id, kgsl_ts, 0) {
                Ok(()) => {
                    // GPU finished this timestamp: flush waiter so shadow downloads complete before guest reads RAM.
                    self.flush_ctx(ctx_id);
                    0
                }
                Err(e) => -e.0,
            }
        };

        let st = self.st();
        let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
        let mut rsp = self.rsp(c, req, 8)?;
        rsp.set_ret(ret);
        Ok(Some(rsp))
    }

    fn dispatch(&self, ctx_id: u32, cmd: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        match cmd {
            MSM_CCMD_NOP | MSM_CCMD_SET_DEBUGINFO => Ok(None),
            MSM_CCMD_IOCTL_SIMPLE => self.ccmd_ioctl_simple(ctx_id, req, len),
            MSM_CCMD_GEM_NEW => self.ccmd_gem_new(ctx_id, req),
            MSM_CCMD_GEM_SET_IOVA => self.ccmd_gem_set_iova(ctx_id, req),
            MSM_CCMD_GEM_CPU_PREP => self.ccmd_gem_cpu_prep(ctx_id, req),
            MSM_CCMD_GEM_SET_NAME => self.ccmd_gem_set_name(ctx_id, req, len),
            MSM_CCMD_GEM_SUBMIT => self.ccmd_gem_submit(ctx_id, req, len),
            MSM_CCMD_GEM_UPLOAD => self.ccmd_gem_upload(ctx_id, req, len),
            MSM_CCMD_SUBMITQUEUE_QUERY => self.ccmd_submitqueue_query(ctx_id, req),
            MSM_CCMD_WAIT_FENCE => self.ccmd_wait_fence(ctx_id, req),
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn report(&self, now: u64) {
        let mut st = self.st();
        if st.since == 0 {
            st.since = now;
            return;
        }
        if now.saturating_sub(st.since) < 10_000_000 {
            return;
        }
        let secs = (now - st.since) / 1_000_000;
        let figs = self.waiter.figures();
        let retired = figs.retired.load(Ordering::Relaxed);
        let sum_us = figs.sum_us.swap(0, Ordering::Relaxed);
        let max_us = figs.max_us.swap(0, Ordering::Relaxed);
        let gpu_us = figs.gpu_us.swap(0, Ordering::Relaxed);
        let fences_n = retired.saturating_sub(st.retired_said);
        let submits = std::mem::take(&mut st.submits_period);
        let up_us = self.telemetry.up_us.swap(0, Ordering::Relaxed);
        let inv_us = self.telemetry.inv_us.swap(0, Ordering::Relaxed);
        let dl_us = self.telemetry.dl_us.swap(0, Ordering::Relaxed);
        let scan_kib = self.telemetry.scan_bytes.swap(0, Ordering::Relaxed) >> 10;
        let up_imp_kib = self.telemetry.up_imp_scan_bytes.swap(0, Ordering::Relaxed) >> 10;
        let up_own_kib = self.telemetry.up_own_scan_bytes.swap(0, Ordering::Relaxed) >> 10;
        let dl_scan_kib = self.telemetry.dl_scan_bytes.swap(0, Ordering::Relaxed) >> 10;
        let up_kib = self.telemetry.upload_bytes.swap(0, Ordering::Relaxed) >> 10;
        let dl_kib = self.telemetry.download_bytes.swap(0, Ordering::Relaxed) >> 10;
        let pm4_submits = self.telemetry.pm4_submits.swap(0, Ordering::Relaxed);
        let pm4_fb = self.telemetry.pm4_fallbacks.swap(0, Ordering::Relaxed);
        let pm4_hits = self.telemetry.pm4_hits_bos.swap(0, Ordering::Relaxed);
        let pm4_dl_hits = self.telemetry.pm4_dl_hits_bos.swap(0, Ordering::Relaxed);
        let pm4_total = self.telemetry.pm4_total_bos.swap(0, Ordering::Relaxed);
        st.retired_said = retired;
        st.since = now;
        let safety = format!(
            "kgsl {} MiB held; unbacked BOs {}, submits refused {}, not retired {} ({} MiB kept mapped), buffers refused for host memory {}, write-backs skipped for dropped BOs {} ({} KiB)",
            self.live_bytes.load(Ordering::Relaxed) >> 20,
            st.unbacked_total,
            st.refused_total,
            figs.not_retired.load(Ordering::Relaxed),
            st.quarantine_bytes >> 20,
            lock(&self.room).refused,
            self.telemetry.gone_bos.load(Ordering::Relaxed),
            self.telemetry.gone_bytes.load(Ordering::Relaxed) >> 10,
        );
        drop(st);

        let (lvl, ups, downs, misses) = {
            let ctrl = lock(&self.pol);
            let lvl = match ctrl.pol.level {
                policy::Level::Governor => "gov",
                policy::Level::Mid => "mid",
                policy::Level::Top => "top",
            };
            (lvl, ctrl.pol.ups, ctrl.pol.downs, ctrl.pol.misses)
        };

        if fences_n != 0 || submits != 0 {
            // Pages read and found unchanged (by fingerprint or byte compare), so neither copied up nor back.
            let same_kib = scan_kib.saturating_sub(up_kib + dl_kib);
            let mean_us = sum_us.checked_div(fences_n).unwrap_or(0);
            let gpu_mean = gpu_us.checked_div(fences_n).unwrap_or(0);
            let up_mean = up_us.checked_div(submits).unwrap_or(0);
            let dl_den = if fences_n != 0 { fences_n } else { submits };
            let inv_mean = inv_us.checked_div(dl_den).unwrap_or(0);
            let dl_mean = dl_us.checked_div(dl_den).unwrap_or(0);
            (self.log)(
                1,
                &format!(
                    "gpu: {secs} s host: kgsl-svm fences {fences_n}, mean {mean_us} us max {max_us} us \
                     (gpu {gpu_mean} us, up {up_mean} us, inv {inv_mean} us, dl {dl_mean} us); \
                     submits {submits}, scan {scan_kib} KiB [up imp {up_imp_kib} own {up_own_kib}, dl {dl_scan_kib}] \
                     (unchanged {same_kib} KiB), upload {up_kib} KiB, download {dl_kib} KiB; \
                     pm4 {pm4_hits}/{pm4_total} up {pm4_dl_hits}/{pm4_total} dl BOs ({pm4_submits} ok, {pm4_fb} fb); \
                     level {lvl} (ups {ups} downs {downs} misses {misses}); {safety}"
                ),
            );
        }
    }
}

impl Gpu3d for KgslSvm {
    fn capset_count(&self) -> u32 {
        1
    }

    fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
        (index == 0).then_some((gpu3d::CAPSET_DRM, 0, CAPSET_SIZE as u32))
    }

    fn capset(&self, id: u32, _version: u32, out: &mut [u8]) -> usize {
        if id != gpu3d::CAPSET_DRM || out.len() < self.capset.len() {
            return 0;
        }
        out[..self.capset.len()].copy_from_slice(&self.capset);
        self.capset.len()
    }

    fn ctx_create(&self, ctx_id: u32, capset: u32, name: &[u8]) -> Result<(), Errno> {
        if capset != gpu3d::CAPSET_DRM {
            return Err(Errno(libc::EINVAL));
        }
        let mut st = self.st();
        if st.ctx.contains_key(&ctx_id) {
            return Err(Errno(libc::EEXIST));
        }
        let slice_idx = (0..self.nslices).find(|&i| (st.used_slices & (1u32 << i)) == 0).ok_or_else(|| {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: out of VA slices ({} active)", self.nslices);
            Errno(libc::ENOMEM)
        })?;
        st.used_slices |= 1u32 << slice_idx;
        let va_slice_base = self.probe.va_start + (slice_idx as u64) * self.slice_size;
        let va_slice_size = self.slice_size;

        let name = String::from_utf8_lossy(name).into_owned();
        let cls = policy::class_of(name.as_bytes(), 0, 0, false, st.background.as_deref(), st.front.as_deref());
        st.context_lines += 1;
        let k = st.context_lines;
        if k <= 400 || k % 100 == 0 {
            (self.log)(
                1,
                &format!(
                    "gpu: context {ctx_id} {name}: kgsl-svm slice {slice_idx} [0x{va_slice_base:x}, +{} MiB)",
                    va_slice_size >> 20
                ),
            );
        }

        st.ctx.insert(
            ctx_id,
            Context {
                name,
                cls,
                hint: [0; 3],
                va_slice_idx: slice_idx,
                va_slice_base,
                va_slice_size,
                shmem: None,
                pending_gems: HashMap::new(),
                objects: HashMap::new(),
                queues: HashMap::new(),
                retired_ts: HashMap::new(),
                pending_ring: HashMap::new(),
                in_flight: 0,
                draining_retired: false,
                retired_mappings: Vec::new(),
                report_resets: false,
                unbacked: Vec::new(),
                refused: 0,
                gpu_fault: None,
                sticky_amble_bos: HashSet::new(),
                sticky_amble_written: HashSet::new(),
                last_gfx_uav: true,
            },
        );
        Ok(())
    }

    fn ctx_destroy(&self, ctx_id: u32) {
        // Flush any parked or in-flight submits first so all SvmMappings drop before the VA slice is reused.
        self.flush_ctx(ctx_id);

        let (gone, queues, slice_idx) = {
            let mut st = self.st();
            let Some(mut c) = st.ctx.remove(&ctx_id) else { return };
            let slice_idx = c.va_slice_idx;
            let mut removed_groups = HashSet::new();
            for &res_id in c.objects.keys() {
                if let Some(r) = st.res.get_mut(&res_id) {
                    r.attach_count = r.attach_count.saturating_sub(1);
                    if r.shared_group != 0 {
                        removed_groups.insert(r.shared_group);
                    }
                }
            }
            st.invalidate_shared_group_uploads(&removed_groups);
            let queues: Vec<u32> = c.queues.keys().copied().collect();
            c.queues.clear();
            (c, queues, slice_idx)
        };

        // Destroy draw contexts and drop all SvmMappings outside `self.st` BEFORE returning the VA slice to new contexts.
        for drawctxt_id in queues {
            clear_ctxt_constraint(self.dev.as_ref(), &self.pol, drawctxt_id);
            self.dev.drawctxt_destroy(drawctxt_id);
        }
        for bo in gone.objects.values() {
            bo.life.end();
        }
        drop(gone);
        self.st().used_slices &= !(1u32 << slice_idx);
    }

    fn hint(&self, ctx_id: u32, hint: [u8; 3]) {
        let (entered_front, front_queue) = {
            let mut st = self.st();
            let State { ctx, background, front, .. } = &mut *st;
            let Some(c) = ctx.get_mut(&ctx_id) else { return };
            // Unfenced submissions without HINT_VALID preserve the context's last valid classification.
            if (c.hint[0] & policy::HINT_VALID) != 0 && (hint[0] & policy::HINT_VALID) == 0 {
                return;
            }
            let prev_cls = c.cls;
            if c.hint[0] != hint[0] || c.hint[1] != hint[1] {
                c.cls = policy::class_of(
                    c.name.as_bytes(),
                    hint[0],
                    hint[1],
                    false,
                    background.as_deref(),
                    front.as_deref(),
                );
            }
            c.hint = hint;
            let entered = c.cls == Class::Front && prev_cls != Class::Front;
            let q = if entered { c.queues.keys().copied().next() } else { None };
            (entered, q)
        };
        if entered_front {
            let display_on = !crate::gpu3d_kgsl::OFF_LEVEL.load(Ordering::Relaxed)
                || (onebridges::brightness::display_on() && !crate::display::is_headless());
            if display_on {
                trigger_interactive_boost(
                    self.dev.as_ref(),
                    &self.pol,
                    BoostSource::Anim,
                    front_queue,
                    xh_core::time::monotonic_ns(),
                    false,
                );
            }
        }
    }

    fn submit(&self, ctx_id: u32, commands: &[u8]) -> Result<(), Errno> {
        if !self.st().ctx.contains_key(&ctx_id) {
            return Err(Errno(libc::EINVAL));
        }
        let size = commands.len();
        let mut at = 0usize;
        while size - at >= HDR {
            let h = &commands[at..];
            let cmd = le::u32(h, 0);
            let len = le::u32(h, 4) as usize;
            let rsp_off = le::u32(h, 12);
            // MSM native-context wire protocol requires 4-byte alignment (drm2kgsl_renderer.c: ccmd_alignment = 4).
            if len > size - at || len < HDR || len % 4 != 0 || rsp_off % 4 != 0 {
                err!(
                    self,
                    "gpu: kgsl-svm: context {ctx_id}: invalid ccmd len {len} (rsp_off {rsp_off}) in {} left",
                    size - at
                );
                return Err(Errno(libc::EINVAL));
            }
            let Some(&need) = CCMD_REQ_SIZE.get(cmd as usize).filter(|&&n| n != 0) else {
                err!(self, "gpu: kgsl-svm: context {ctx_id}: unknown ccmd {cmd}");
                return Err(Errno(libc::EINVAL));
            };
            let mut req = vec![0u8; len.max(need)];
            req[..len].copy_from_slice(&h[..len]);

            match self.dispatch(ctx_id, cmd, &req, len) {
                Ok(rsp) => {
                    let st = self.st();
                    if let Some(c) = st.ctx.get(&ctx_id) {
                        self.respond(c, &req, rsp);
                    }
                }
                Err(e) => {
                    (self.log)(
                        2,
                        &format!("gpu: kgsl-svm: context {ctx_id}: {} failed: {e}", CCMD_NAMES[cmd as usize]),
                    );
                    return Err(e);
                }
            }
            at += len;
        }
        if at != size {
            err!(self, "gpu: kgsl-svm: context {ctx_id}: {} trailing bytes after last ccmd", size - at);
            return Err(Errno(libc::EINVAL));
        }
        self.report(now_us());
        Ok(())
    }

    fn submit_fence(&self, ctx_id: u32, ring: u32, fence: u64) -> Result<(), Errno> {
        if ring > MAX_PRIORITIES {
            return Err(Errno(libc::EINVAL));
        }
        enum FenceAction {
            RetireNow,
            FollowInFlight { is_render: bool },
            WaitSubmit(PendingSubmit),
        }
        let action = {
            let mut st = self.st();
            let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            if ring == 0 {
                FenceAction::RetireNow
            } else if let Some(pending) = c.pending_ring.remove(&ring) {
                c.in_flight += 1;
                FenceAction::WaitSubmit(pending)
            } else if c.in_flight > 0 {
                // Keep FIFO fence ordering behind earlier in-flight submits on this context.
                FenceAction::FollowInFlight { is_render: c.cls == Class::Render }
            } else {
                FenceAction::RetireNow
            }
        };

        match action {
            FenceAction::RetireNow => {
                self.retire_now(ctx_id, ring, fence);
                Ok(())
            }
            FenceAction::FollowInFlight { is_render } => {
                self.waiter.enqueue(WaitJob {
                    ctx_id,
                    ring_idx: ring,
                    virtio_fence: fence,
                    drawctxt_id: 0,
                    kgsl_ts: 0,
                    is_render,
                    on_done: Box::new(|_| {}),
                });
                Ok(())
            }
            FenceAction::WaitSubmit(pending) => {
                let st = self.st.clone();
                let sync_pool = self.sync_pool.clone();
                let telemetry = self.telemetry.clone();
                let scanout_write_gen = self.scanout_write_gen.clone();
                let dev = self.dev.clone();
                let pol = self.pol.clone();
                let ram = self.guest_ram();
                let PendingSubmit {
                    drawctxt_id,
                    kgsl_ts,
                    submit_start_us,
                    is_render,
                    frame,
                    write_bos,
                    keep_alive,
                } = pending;

                let log = self.log;
                let on_done = Box::new(move |retired: bool| {
                    if !retired {
                        // KGSL never said this submit finished: keep its buffers and the context's retired ones mapped
                        // for the session (a GPU read of a freed address resets SM6125 through TrustZone).
                        let (n, mib) = {
                            let mut g = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            let older = g.ctx.get_mut(&ctx_id).map(|c| {
                                c.in_flight = c.in_flight.saturating_sub(1);
                                std::mem::take(&mut c.retired_mappings)
                            });
                            g.quarantine(keep_alive.into_iter().chain(older.into_iter().flatten()))
                        };
                        log(
                            0,
                            &format!(
                                "gpu: kgsl-svm: context {ctx_id}: timestamp {kgsl_ts} of draw context {drawctxt_id} not retired; {n} buffers ({mib} MiB) stay mapped"
                            ),
                        );
                        return;
                    }
                    finish_retired_submit(
                        dev.as_ref(),
                        &pol,
                        &sync_pool,
                        &telemetry,
                        &scanout_write_gen,
                        ram,
                        write_bos,
                        submit_start_us,
                        is_render,
                        &frame,
                    );
                    let dropped_retired = {
                        let mut g = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(c) = g.ctx.get_mut(&ctx_id) {
                            c.note_retired(drawctxt_id, kgsl_ts);
                            if c.in_flight <= 1 && c.pending_ring.is_empty() {
                                c.draining_retired = true;
                                std::mem::take(&mut c.retired_mappings)
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        }
                    };
                    drop(dropped_retired);
                    drop(keep_alive);
                    let extra_retired = {
                        let mut g = st.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(c) = g.ctx.get_mut(&ctx_id) {
                            c.in_flight = c.in_flight.saturating_sub(1);
                            c.draining_retired = false;
                            if !c.has_busy_work() && !c.retired_mappings.is_empty() {
                                std::mem::take(&mut c.retired_mappings)
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        }
                    };
                    drop(extra_retired);
                });

                self.waiter.enqueue(WaitJob {
                    ctx_id,
                    ring_idx: ring,
                    virtio_fence: fence,
                    drawctxt_id,
                    kgsl_ts,
                    is_render,
                    on_done,
                });
                Ok(())
            }
        }
    }

    fn create_blob(
        &self,
        ctx_id: u32,
        res: u32,
        blob_mem: u32,
        flags: u32,
        blob_id: u64,
        size: u64,
        entries: &[Entry],
    ) -> Result<(), Errno> {
        if res == 0 {
            return Err(Errno(libc::EINVAL));
        }

        match blob_mem {
            gpu3d::BLOB_HOST3D => {
                let mut st = self.st();
                if st.res.contains_key(&res) {
                    return Err(Errno(libc::EINVAL));
                }
                let State { ctx, res: res_map, pool, .. } = &mut *st;
                let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                if blob_id != 0
                    || flags != gpu3d::BLOB_FLAG_MAPPABLE
                    || c.shmem.is_some()
                    || size < SHMEM_HDR_SIZE as u64
                    || size > u32::MAX as u64
                {
                    err!(
                        self,
                        "gpu: kgsl-svm: context {ctx_id}: shmem blob {res} refused (blob_id={blob_id}, flags=0x{flags:x}, size={size})"
                    );
                    return Err(Errno(libc::EINVAL));
                }
                let Some(off) = pool.alloc(size) else { return Err(Errno(libc::ENOMEM)) };
                self.pool_zero(off, size as usize);
                let mut hdr = [0u8; SHMEM_HDR_SIZE];
                le::put_u32(&mut hdr, SHMEM_RSP_MEM_OFFSET, SHMEM_HDR_SIZE as u32);
                self.pool_write(off, &hdr);
                c.shmem = Some((res, off, size));
                res_map.insert(
                    res,
                    Resource {
                        kind: ResKind::Shmem { off, size },
                        size,
                        shared: false,
                        shared_group: 0,
                        attach_count: 1,
                    },
                );
                Ok(())
            }
            gpu3d::BLOB_HOST3D_GUEST => {
                if blob_id == 0 || blob_id > u32::MAX as u64 {
                    return Err(Errno(libc::EINVAL));
                }
                let total_entry_bytes = validate_entries(self.ram_phys, self.ram_size, entries)?;
                let alloc_size = align_up_page(size).ok_or(Errno(libc::EINVAL))?;
                if total_entry_bytes < alloc_size {
                    err!(
                        self,
                        "gpu: kgsl-svm: context {ctx_id}: blob {res} entries ({total_entry_bytes}) < size ({alloc_size})"
                    );
                    return Err(Errno(libc::EINVAL));
                }

                // Pop the matching pending GEM_NEW and validate VA slice bounds under lock.
                let gem = {
                    let mut st = self.st();
                    if st.res.contains_key(&res) {
                        return Err(Errno(libc::EINVAL));
                    }
                    let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    let Some(g) = c.pending_gems.get(&(blob_id as u32)).copied() else {
                        err!(self, "gpu: kgsl-svm: context {ctx_id}: blob {res} has no GEM_NEW for blob_id={blob_id}");
                        return Err(Errno(libc::ENOENT));
                    };
                    if g.alloc_size != alloc_size {
                        err!(
                            self,
                            "gpu: kgsl-svm: context {ctx_id}: blob {res} size 0x{alloc_size:x} != GEM_NEW 0x{:x}",
                            g.alloc_size
                        );
                        return Err(Errno(libc::EINVAL));
                    }
                    if g.iova != 0 && !c.iova_in_slice(g.iova, alloc_size) {
                        err!(
                            self,
                            "gpu: kgsl-svm: context {ctx_id}: blob {res} iova 0x{:x}+0x{alloc_size:x} outside slice [0x{:x}, +0x{:x})",
                            g.iova,
                            c.va_slice_base,
                            c.va_slice_size
                        );
                        self.bump_async_error(c);
                        return Err(Errno(libc::EINVAL));
                    }
                    c.pending_gems.remove(&(blob_id as u32));
                    g
                };

                let mappable = (flags & gpu3d::BLOB_FLAG_MAPPABLE) != 0;
                let imported_host = mappable;
                let gpu_readonly = (gem.flags & MSM_BO_GPU_READONLY) != 0;

                // Allocate and map the KGSL SVM object outside `self.st` so overlapping retired VAs can flush cleanly.
                let svm = if gem.iova != 0 {
                    match self.alloc_and_map_svm(ctx_id, alloc_size, gem.iova, gpu_readonly) {
                        Ok(m) => Some(m),
                        Err(e) => {
                            // The guest chose `gem.iova` at GEM_NEW and may already name it in command streams.
                            self.note_unbacked(ctx_id, gem.iova, alloc_size, &format!("blob {res}"), e);
                            return Err(e);
                        }
                    }
                } else {
                    None
                };

                let mut st = self.st();
                if st.res.contains_key(&res) || !st.ctx.contains_key(&ctx_id) {
                    drop(st);
                    drop(svm);
                    return Err(Errno(libc::EINVAL));
                }
                let entries_arc = coalesce_entries(entries);
                let mut shared = false;
                let mut shared_group = 0u32;
                if mappable {
                    let mut overlap_ids = Vec::new();
                    let mut merge_groups = Vec::new();
                    let mut target_group = 0u32;
                    for (&eid, existing) in st.res.iter() {
                        if let ResKind::Guest { entries: other_entries, mappable: true, owner_ctx, .. } = &existing.kind
                        {
                            if *owner_ctx != ctx_id && entries_overlap(&entries_arc, other_entries) {
                                overlap_ids.push(eid);
                                if existing.shared_group != 0 {
                                    merge_groups.push(existing.shared_group);
                                    if target_group == 0 || existing.shared_group < target_group {
                                        target_group = existing.shared_group;
                                    }
                                }
                            }
                        }
                    }
                    if !overlap_ids.is_empty() {
                        shared = true;
                        if target_group == 0 {
                            target_group = st.next_shared_group;
                            st.next_shared_group = st.next_shared_group.wrapping_add(1).max(1);
                        }
                        shared_group = target_group;
                        for eid in overlap_ids {
                            if let Some(er) = st.res.get_mut(&eid) {
                                er.shared = true;
                                er.shared_group = target_group;
                            }
                        }
                        if merge_groups.iter().any(|&g| g != target_group) {
                            for existing in st.res.values_mut() {
                                if existing.shared_group != 0
                                    && existing.shared_group != target_group
                                    && merge_groups.contains(&existing.shared_group)
                                {
                                    existing.shared_group = target_group;
                                }
                            }
                        }
                    }
                }
                let is_scanout_target =
                    !st.scanout_blobs.is_empty() && st.is_scanout_match(res, &entries_arc, shared_group);
                st.res.insert(
                    res,
                    Resource {
                        kind: ResKind::Guest { entries: entries_arc, mappable, imported_host, owner_ctx: ctx_id },
                        size: alloc_size,
                        shared,
                        shared_group,
                        attach_count: 1,
                    },
                );
                if let Some(c) = st.ctx.get_mut(&ctx_id) {
                    c.objects.insert(
                        res,
                        CtxBo {
                            size: gem.size,
                            alloc_size,
                            iova: gem.iova,
                            mappable,
                            imported_host,
                            gpu_readonly,
                            cache_idle: false,
                            svm,
                            uploaded_once: false,
                            is_scanout_target,
                            submitted_unmapped: false,
                            failed_iova: 0,
                            life: BoLife::new(),
                        },
                    );
                }
                Ok(())
            }
            gpu3d::BLOB_GUEST => {
                let total_entry_bytes = validate_entries(self.ram_phys, self.ram_size, entries)?;
                let alloc_size = align_up_page(size.max(total_entry_bytes)).ok_or(Errno(libc::EINVAL))?;
                if total_entry_bytes < size {
                    return Err(Errno(libc::EINVAL));
                }
                let mut st = self.st();
                if st.res.contains_key(&res) {
                    return Err(Errno(libc::EINVAL));
                }
                let shared_group = st.next_shared_group;
                st.next_shared_group = st.next_shared_group.wrapping_add(1).max(1);
                st.res.insert(
                    res,
                    Resource {
                        kind: ResKind::Guest {
                            entries: coalesce_entries(entries),
                            mappable: true,
                            imported_host: true,
                            owner_ctx: 0,
                        },
                        size: alloc_size,
                        shared: true,
                        shared_group,
                        attach_count: 0,
                    },
                );
                Ok(())
            }
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn map_blob(&self, res: u32) -> Result<(u64, u32), Errno> {
        match self.st().res.get(&res).map(|r| &r.kind) {
            Some(ResKind::Shmem { off, .. }) => Ok((*off, gpu3d::MAP_CACHE_CACHED)),
            _ => Err(Errno(libc::EINVAL)),
        }
    }

    fn attach(&self, ctx_id: u32, res: u32, on: bool) -> Result<(), Errno> {
        let mut ended: Option<Arc<BoLife>> = None;
        let drop_svm = {
            let mut st = self.st();
            let mut cleared_group = 0u32;
            let drop_svm = {
                let State { ctx, res: res_map, next_shared_group, scanout_blobs, .. } = &mut *st;
                let (Some(c), Some(r)) = (ctx.get_mut(&ctx_id), res_map.get_mut(&res)) else {
                    return Err(Errno(libc::EINVAL));
                };
                let ResKind::Guest { mappable, imported_host, ref entries, .. } = r.kind else {
                    return Ok(());
                };
                if !on {
                    let mut drop_svm = None;
                    c.sticky_amble_bos.remove(&res);
                    c.sticky_amble_written.remove(&res);
                    if let Some(bo) = c.objects.remove(&res) {
                        r.attach_count = r.attach_count.saturating_sub(1);
                        if r.shared_group != 0 {
                            cleared_group = r.shared_group;
                        }
                        ended = Some(bo.life.clone());
                        if bo.failed_iova != 0 {
                            c.unbacked.retain(|&(a, _)| a != bo.failed_iova);
                        }
                        if let Some(m) = bo.svm {
                            if c.has_busy_work() {
                                c.retired_mappings.push(m);
                            } else {
                                drop_svm = Some(m);
                            }
                        }
                    }
                    drop_svm
                } else {
                    if c.objects.contains_key(&res) {
                        return Ok(());
                    }
                    r.attach_count = r.attach_count.saturating_add(1);
                    if r.attach_count > 1 {
                        r.shared = true;
                        if r.shared_group == 0 {
                            r.shared_group = *next_shared_group;
                            *next_shared_group = next_shared_group.wrapping_add(1).max(1);
                        }
                    }
                    let alloc_size = align_up_page(r.size).ok_or(Errno(libc::EINVAL))?;
                    let r_size = r.size;
                    let r_shared = r.shared;
                    let r_group = r.shared_group;
                    let entries_arc = entries.clone();
                    let is_scanout_target = scanout_blobs.contains(&res)
                        || scanout_blobs.iter().any(|&sid| {
                            res_map.get(&sid).is_some_and(|sr| {
                                (r_group != 0 && sr.shared_group == r_group)
                                    || matches!(
                                        &sr.kind,
                                        ResKind::Guest { entries: se, .. } if entries_overlap(&entries_arc, se)
                                    )
                            })
                        });
                    c.objects.insert(
                        res,
                        CtxBo {
                            size: r_size,
                            alloc_size,
                            iova: 0,
                            mappable: mappable || r_shared,
                            imported_host,
                            gpu_readonly: false,
                            cache_idle: false,
                            svm: None,
                            uploaded_once: false,
                            is_scanout_target,
                            submitted_unmapped: false,
                            failed_iova: 0,
                            life: BoLife::new(),
                        },
                    );
                    None
                }
            };
            if cleared_group != 0 {
                st.invalidate_shared_group_uploads(&HashSet::from([cleared_group]));
            }
            drop_svm
        };
        if let Some(life) = ended {
            life.end();
        }
        drop(drop_svm);
        Ok(())
    }

    fn unref(&self, res: u32) {
        let mut ended: Vec<Arc<BoLife>> = Vec::new();
        let drop_svms = {
            let mut st = self.st();
            let Some(r) = st.res.remove(&res) else { return };
            st.scanout_blobs.remove(&res);
            let mut drop_svms = Vec::new();
            for c in st.ctx.values_mut() {
                c.sticky_amble_bos.remove(&res);
                c.sticky_amble_written.remove(&res);
                if let Some(bo) = c.objects.remove(&res) {
                    ended.push(bo.life.clone());
                    if bo.failed_iova != 0 {
                        c.unbacked.retain(|&(a, _)| a != bo.failed_iova);
                    }
                    if let Some(m) = bo.svm {
                        if c.has_busy_work() {
                            c.retired_mappings.push(m);
                        } else {
                            drop_svms.push(m);
                        }
                    }
                }
                if c.shmem.is_some_and(|(s, _, _)| s == res) {
                    c.shmem = None;
                }
            }
            if let ResKind::Shmem { off, size } = r.kind {
                st.pool.release(off, size);
            }
            drop_svms
        };
        // The guest frees the pages once this returns: no write-back may reach them after it.
        for life in ended {
            life.end();
        }
        drop(drop_svms);
    }

    fn set_retire(&self, retire: Retire) {
        *self.retire.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(retire.clone());
        self.waiter.set_retire(retire);
    }

    fn shutdown(&self) {
        if lock(&self.pol).use_sysfs {
            quiesce();
        }
    }

    fn note_scanout(&self, scanout_res: u32) {
        if scanout_res == 0 {
            return;
        }
        let mut st = self.st();
        if !st.scanout_blobs.insert(scanout_res) {
            return;
        }
        let Some((s_group, s_entries)) = st.res.get(&scanout_res).and_then(|r| match &r.kind {
            ResKind::Guest { entries, .. } => Some((r.shared_group, entries.clone())),
            ResKind::Shmem { .. } => None,
        }) else {
            return;
        };
        let State { ctx, res, .. } = &mut *st;
        for c in ctx.values_mut() {
            for (&rid, bo) in c.objects.iter_mut() {
                if bo.is_scanout_target {
                    continue;
                }
                if rid == scanout_res {
                    bo.is_scanout_target = true;
                    continue;
                }
                if let Some(r) = res.get(&rid) {
                    let same_group = s_group != 0 && r.shared_group == s_group;
                    let overlap = match &r.kind {
                        ResKind::Guest { entries, .. } => entries_overlap(entries, &s_entries),
                        ResKind::Shmem { .. } => false,
                    };
                    if same_group || overlap {
                        bo.is_scanout_target = true;
                    }
                }
            }
        }
    }

    fn concurrent_submit(&self) -> bool {
        true
    }

    fn scanout_write_gen(&self) -> Option<u64> {
        Some(self.scanout_write_gen.load(Ordering::Acquire))
    }
}

impl Drop for KgslSvm {
    fn drop(&mut self) {
        self.flush_everything();
        if lock(&self.pol).use_sysfs {
            quiesce();
        }
        let (ctxs, queues): (Vec<Context>, Vec<u32>) = {
            let mut st = self.st();
            let mut ctxs = Vec::new();
            let mut queues = Vec::new();
            for (_, mut c) in st.ctx.drain() {
                queues.extend(c.queues.keys().copied());
                c.queues.clear();
                ctxs.push(c);
            }
            (ctxs, queues)
        };
        for drawctxt_id in queues {
            clear_ctxt_constraint(self.dev.as_ref(), &self.pol, drawctxt_id);
            self.dev.drawctxt_destroy(drawctxt_id);
        }
        drop(ctxs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32 as StdAtomicU32};
    use std::sync::Condvar;
    use xh_core::ioctl::{iow, iowr};

    const TEST_RAM_PHYS: u64 = 0x8000_0000;
    const TEST_RAM_SIZE: u64 = 16 << 20;
    const TEST_POOL_OFF: u64 = 8 << 20;
    const TEST_POOL_SIZE: u64 = 4 << 20;
    const TEST_VA_START: u64 = 0x7_0000_0000;
    const TEST_VA_SIZE: u64 = 0x1_0000_0000; // 4 GiB -> 16 x 256 MiB slices

    fn silent_log(_level: u8, _line: &str) {}

    /// Heap-backed fake KGSL device simulating SVM mappings, VA collision detection, and programmable GPU writes.
    struct MockKgsl {
        probe: ProbeInfo,
        next_id: StdAtomicU32,
        next_ctxt: StdAtomicU32,
        inner: Mutex<MockInner>,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
        /// When non-zero, `gate` only blocks `wait_timestamp` for this `drawctxt_id`.
        gate_ctxt: StdAtomicU32,
        /// `host_available`'s answer (bytes).
        avail: AtomicU64,
        /// Errno every `wait_timestamp` returns (0: retired).
        wait_err: std::sync::atomic::AtomicI32,
        /// Number of upcoming `mmap_svm` calls that fail with `ENOMEM` before mapping normally.
        mmap_enomem_count: StdAtomicU32,
    }

    struct MockAlloc {
        data: Box<[u8]>,
        iova: Option<u64>,
        mmapsize: u64,
    }

    type SubmitHook = Box<dyn Fn(&[CmdIb], &mut HashMap<u32, MockAlloc>) + Send>;

    #[derive(Default)]
    struct MockInner {
        allocs: HashMap<u32, MockAlloc>,
        mapped_vas: Vec<(u32, u64, u64)>,      // (id, iova, mmapsize)
        mmap_calls: Vec<(u32, u64, u64, i32)>, // (id, iova, mmapsize, errno; 0 = Ok)
        drawctxts: HashSet<u32>,
        drawctxt_flags: HashMap<u32, u32>,
        pwr_constraints: Vec<(u32, bool)>,
        l3_constraints: Vec<(u32, bool)>,
        waited_ctxts: Vec<u32>,
        sync_calls: Vec<(u32, u64, u64, u32)>,
        submits: Vec<(u32, u32, Vec<CmdIb>)>,
        /// Optional hook executed during `gpu_command`: receives `(cmds, &mut allocs)` to simulate GPU shader writes.
        on_submit: Option<SubmitHook>,
    }

    impl MockKgsl {
        fn new() -> Arc<Self> {
            Self::with_gate(None)
        }

        fn with_iocoherent(use_iocoherent: bool) -> Arc<Self> {
            let mut probe = Self::default_probe();
            probe.use_iocoherent = use_iocoherent;
            Arc::new(Self {
                probe,
                next_id: StdAtomicU32::new(1),
                next_ctxt: StdAtomicU32::new(1),
                inner: Mutex::new(MockInner::default()),
                gate: None,
                gate_ctxt: StdAtomicU32::new(0),
                avail: AtomicU64::new(8 << 30),
                wait_err: std::sync::atomic::AtomicI32::new(0),
                mmap_enomem_count: StdAtomicU32::new(0),
            })
        }

        fn with_gpu_id(gpu_id: u32) -> Arc<Self> {
            let mut probe = Self::default_probe();
            probe.gpu_id = gpu_id;
            Arc::new(Self {
                probe,
                next_id: StdAtomicU32::new(1),
                next_ctxt: StdAtomicU32::new(1),
                inner: Mutex::new(MockInner::default()),
                gate: None,
                gate_ctxt: StdAtomicU32::new(0),
                avail: AtomicU64::new(8 << 30),
                wait_err: std::sync::atomic::AtomicI32::new(0),
                mmap_enomem_count: StdAtomicU32::new(0),
            })
        }

        fn default_probe() -> ProbeInfo {
            ProbeInfo {
                chip_id: 0x0601_0000,
                raw_chip_id: 0x0601_0001,
                gpu_id: 610,
                gmem_size: 256 << 10,
                gmem_base: 0x0010_0000,
                highest_bank_bit: 14,
                uche_trap_base: 0x01ff_ffff_f000,
                va_start: TEST_VA_START,
                va_size: TEST_VA_SIZE,
                use_writeback: true,
                use_iocoherent: false,
            }
        }

        fn with_gate(gate: Option<Arc<(Mutex<bool>, Condvar)>>) -> Arc<Self> {
            Arc::new(Self {
                probe: Self::default_probe(),
                next_id: StdAtomicU32::new(1),
                next_ctxt: StdAtomicU32::new(1),
                inner: Mutex::new(MockInner::default()),
                gate,
                gate_ctxt: StdAtomicU32::new(0),
                avail: AtomicU64::new(8 << 30),
                wait_err: std::sync::atomic::AtomicI32::new(0),
                mmap_enomem_count: StdAtomicU32::new(0),
            })
        }

        fn set_on_submit(&self, f: impl Fn(&[CmdIb], &mut HashMap<u32, MockAlloc>) + Send + 'static) {
            self.inner.lock().unwrap().on_submit = Some(Box::new(f));
        }
    }

    impl KgslDev for MockKgsl {
        fn probe(&self) -> Result<ProbeInfo, String> {
            Ok(self.probe)
        }

        fn alloc_svm(&self, size: u64, _flags: u32) -> Result<AllocResult, Errno> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let mmapsize = align_up_page(size).ok_or(Errno(libc::EINVAL))?;
            let data = vec![0u8; mmapsize as usize].into_boxed_slice();
            self.inner.lock().unwrap().allocs.insert(id, MockAlloc { data, iova: None, mmapsize });
            Ok(AllocResult { id, mmapsize })
        }

        fn mmap_svm(&self, id: u32, iova: u64, mmapsize: u64) -> Result<*mut u8, Errno> {
            if self.mmap_enomem_count.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                self.inner.lock().unwrap().mmap_calls.push((id, iova, mmapsize, libc::ENOMEM));
                return Err(Errno(libc::ENOMEM));
            }
            let mut g = self.inner.lock().unwrap();
            if g.mapped_vas.iter().any(|&(_, a, l)| ranges_overlap(a, l, iova, mmapsize)) {
                g.mmap_calls.push((id, iova, mmapsize, libc::EEXIST));
                return Err(Errno(libc::EEXIST));
            }
            let alloc = g.allocs.get_mut(&id).ok_or(Errno(libc::ENOENT))?;
            if mmapsize > alloc.mmapsize {
                g.mmap_calls.push((id, iova, mmapsize, libc::EINVAL));
                return Err(Errno(libc::EINVAL));
            }
            alloc.iova = Some(iova);
            let ptr = alloc.data.as_mut_ptr();
            g.mapped_vas.push((id, iova, mmapsize));
            g.mmap_calls.push((id, iova, mmapsize, 0));
            Ok(ptr)
        }

        fn munmap_svm(&self, ptr: *mut u8, _mmapsize: u64) {
            let mut g = self.inner.lock().unwrap();
            let mut unmapped_id = None;
            for (&id, alloc) in &mut g.allocs {
                if alloc.data.as_mut_ptr() == ptr {
                    alloc.iova = None;
                    unmapped_id = Some(id);
                    break;
                }
            }
            if let Some(id) = unmapped_id {
                g.mapped_vas.retain(|&(mid, _, _)| mid != id);
            }
        }

        fn gpuobj_gpuaddr(&self, id: u32) -> Result<u64, Errno> {
            self.inner.lock().unwrap().allocs.get(&id).and_then(|a| a.iova).ok_or(Errno(libc::ENOENT))
        }

        fn free_id(&self, id: u32) {
            let mut g = self.inner.lock().unwrap();
            g.mapped_vas.retain(|&(mid, _, _)| mid != id);
            g.allocs.remove(&id);
        }

        fn sync_cache(&self, id: u32, offset: u64, length: u64, op: u32) -> Result<(), Errno> {
            self.inner.lock().unwrap().sync_calls.push((id, offset, length, op));
            Ok(())
        }

        fn drawctxt_create(&self, flags: u32) -> Result<u32, Errno> {
            let id = self.next_ctxt.fetch_add(1, Ordering::Relaxed);
            let mut g = self.inner.lock().unwrap();
            g.drawctxts.insert(id);
            g.drawctxt_flags.insert(id, flags);
            Ok(id)
        }

        fn drawctxt_destroy(&self, drawctxt_id: u32) {
            self.inner.lock().unwrap().drawctxts.remove(&drawctxt_id);
        }

        fn set_pwr_constraint(&self, drawctxt_id: u32, on: bool) -> Result<(), Errno> {
            self.inner.lock().unwrap().pwr_constraints.push((drawctxt_id, on));
            Ok(())
        }

        fn set_l3_constraint(&self, drawctxt_id: u32, on: bool) -> Result<(), Errno> {
            self.inner.lock().unwrap().l3_constraints.push((drawctxt_id, on));
            Ok(())
        }

        fn gpu_command(&self, drawctxt_id: u32, timestamp: u32, cmds: &[CmdIb]) -> Result<(), Errno> {
            let mut g = self.inner.lock().unwrap();
            if !g.drawctxts.contains(&drawctxt_id) {
                return Err(Errno(libc::EINVAL));
            }
            g.submits.push((drawctxt_id, timestamp, cmds.to_vec()));
            let hook = g.on_submit.take();
            if let Some(ref f) = hook {
                f(cmds, &mut g.allocs);
            }
            g.on_submit = hook;
            Ok(())
        }

        fn wait_timestamp(&self, drawctxt_id: u32, _timestamp: u32, timeout_ms: u32) -> Result<(), Errno> {
            self.inner.lock().unwrap().waited_ctxts.push(drawctxt_id);
            let e = self.wait_err.load(Ordering::SeqCst);
            if e != 0 {
                return Err(Errno(e));
            }
            let gated = self.gate_ctxt.load(Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                if gated == 0 || gated == drawctxt_id {
                    let mut g = gate.0.lock().unwrap();
                    if timeout_ms == 0 {
                        return if *g { Ok(()) } else { Err(Errno(libc::ETIMEDOUT)) };
                    }
                    while !*g {
                        g = gate.1.wait(g).unwrap();
                    }
                }
            }
            Ok(())
        }

        fn reset_stat(&self, _drawctxt_id: u32) -> Result<u32, Errno> {
            Ok(KGSL_CTX_STAT_NO_ERROR)
        }

        fn host_available(&self) -> Option<u64> {
            Some(self.avail.load(Ordering::SeqCst))
        }
    }

    struct Harness {
        _ram: Box<[u8]>,
        ram_ptr: *mut u8,
        dev: Arc<MockKgsl>,
        gpu: KgslSvm,
    }

    impl Harness {
        fn new(dev: Arc<MockKgsl>) -> Self {
            let mut ram = vec![0u8; TEST_RAM_SIZE as usize].into_boxed_slice();
            let ram_ptr = ram.as_mut_ptr();
            // SAFETY: `TEST_POOL_OFF + TEST_POOL_SIZE <= TEST_RAM_SIZE`.
            let pool_host = unsafe { ram_ptr.add(TEST_POOL_OFF as usize) };
            let gpu = open_with_dev(
                dev.clone(),
                TEST_RAM_PHYS,
                TEST_RAM_SIZE,
                pool_host,
                TEST_RAM_PHYS + TEST_POOL_OFF,
                TEST_POOL_SIZE,
                silent_log,
            )
            .expect("open_with_dev");
            Self { _ram: ram, ram_ptr, dev, gpu }
        }

        fn guest_slice(&self, off: u64, len: usize) -> &[u8] {
            // SAFETY: test offsets stay within `TEST_RAM_SIZE`.
            unsafe { std::slice::from_raw_parts(self.ram_ptr.add(off as usize), len) }
        }

        fn guest_slice_mut(&mut self, off: u64, len: usize) -> &mut [u8] {
            // SAFETY: test offsets stay within `TEST_RAM_SIZE`.
            unsafe { std::slice::from_raw_parts_mut(self.ram_ptr.add(off as usize), len) }
        }

        fn shmem_slice(&self, pool_off: u64, len: usize) -> &[u8] {
            self.guest_slice(TEST_POOL_OFF + pool_off, len)
        }

        fn shmem_slice_mut(&mut self, pool_off: u64, len: usize) -> &mut [u8] {
            self.guest_slice_mut(TEST_POOL_OFF + pool_off, len)
        }

        fn open_ctx(&mut self, ctx_id: u32, shmem_res: u32) -> u64 {
            self.open_ctx_named(ctx_id, shmem_res, b"test")
        }

        fn open_ctx_named(&mut self, ctx_id: u32, shmem_res: u32, name: &[u8]) -> u64 {
            self.gpu.ctx_create(ctx_id, gpu3d::CAPSET_DRM, name).expect("ctx_create");
            self.gpu
                .create_blob(ctx_id, shmem_res, gpu3d::BLOB_HOST3D, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[])
                .expect("create shmem");
            let (pool_off, cache) = self.gpu.map_blob(shmem_res).expect("map shmem");
            assert_eq!(cache, gpu3d::MAP_CACHE_CACHED);
            assert_eq!(le::u32(self.shmem_slice(pool_off, 16), SHMEM_RSP_MEM_OFFSET), SHMEM_HDR_SIZE as u32);
            pool_off
        }

        fn get_param(&mut self, ctx_id: u32, pool_off: u64, seqno: u32, param: u32) -> u64 {
            let ioctl_cmd = iowr(b'd', (DRM_COMMAND_BASE + DRM_MSM_GET_PARAM) as u8, 24);
            let mut cmd = vec![0u8; 44];
            le::put_u32(&mut cmd, 0, MSM_CCMD_IOCTL_SIMPLE);
            le::put_u32(&mut cmd, 4, 44);
            le::put_u32(&mut cmd, 8, seqno);
            le::put_u32(&mut cmd, 12, 0);
            le::put_u32(&mut cmd, 16, ioctl_cmd);
            le::put_u32(&mut cmd, 20, 0x10); // MSM_PIPE_3D0
            le::put_u32(&mut cmd, 24, param);

            // Guest writes expected response length at `rsp_mem[0]`.
            le::put_u32(self.shmem_slice_mut(pool_off + SHMEM_HDR_SIZE as u64, 4), 0, 32);
            self.gpu.submit(ctx_id, &cmd).expect("GET_PARAM submit");

            let shmem = self.shmem_slice(pool_off, 64);
            assert_eq!(le::u32(shmem, SHMEM_SEQNO), seqno);
            assert_eq!(le::u32(shmem, SHMEM_HDR_SIZE + 4) as i32, 0);
            le::u64(shmem, SHMEM_HDR_SIZE + 8 + 8)
        }

        fn submitqueue_new(&mut self, ctx_id: u32, pool_off: u64, seqno: u32) -> u32 {
            let ioctl_cmd = iowr(b'd', (DRM_COMMAND_BASE + DRM_MSM_SUBMITQUEUE_NEW) as u8, 12);
            let mut cmd = vec![0u8; 32];
            le::put_u32(&mut cmd, 0, MSM_CCMD_IOCTL_SIMPLE);
            le::put_u32(&mut cmd, 4, 32);
            le::put_u32(&mut cmd, 8, seqno);
            le::put_u32(&mut cmd, 12, 0);
            le::put_u32(&mut cmd, 16, ioctl_cmd);

            le::put_u32(self.shmem_slice_mut(pool_off + SHMEM_HDR_SIZE as u64, 4), 0, 20);
            self.gpu.submit(ctx_id, &cmd).expect("SUBMITQUEUE_NEW");

            let shmem = self.shmem_slice(pool_off, 64);
            assert_eq!(le::u32(shmem, SHMEM_SEQNO), seqno);
            assert_eq!(le::u32(shmem, SHMEM_HDR_SIZE + 4) as i32, 0);
            le::u32(shmem, SHMEM_HDR_SIZE + 8 + 8)
        }

        fn gem_new(&self, ctx_id: u32, seqno: u32, iova: u64, size: u64, flags: u32, blob_id: u32) {
            let mut cmd = vec![0u8; 40];
            le::put_u32(&mut cmd, 0, MSM_CCMD_GEM_NEW);
            le::put_u32(&mut cmd, 4, 40);
            le::put_u32(&mut cmd, 8, seqno);
            le::put_u32(&mut cmd, 12, 0);
            le::put_u64(&mut cmd, 16, iova);
            le::put_u64(&mut cmd, 24, size);
            le::put_u32(&mut cmd, 32, flags | MSM_BO_GUEST_ALLOC);
            le::put_u32(&mut cmd, 36, blob_id);
            self.gpu.submit(ctx_id, &cmd).expect("GEM_NEW");
        }

        fn gem_set_iova(&self, ctx_id: u32, seqno: u32, res_id: u32, iova: u64) {
            let mut cmd = vec![0u8; 32];
            le::put_u32(&mut cmd, 0, MSM_CCMD_GEM_SET_IOVA);
            le::put_u32(&mut cmd, 4, 32);
            le::put_u32(&mut cmd, 8, seqno);
            le::put_u32(&mut cmd, 12, 0);
            le::put_u64(&mut cmd, 16, iova);
            le::put_u32(&mut cmd, 24, res_id);
            self.gpu.submit(ctx_id, &cmd).expect("GEM_SET_IOVA");
        }

        fn gem_set_name(&self, ctx_id: u32, seqno: u32, res_id: u32, name: &[u8]) {
            let padded = (name.len() + 3) & !3;
            let len = 24 + padded;
            let mut cmd = vec![0u8; len];
            le::put_u32(&mut cmd, 0, MSM_CCMD_GEM_SET_NAME);
            le::put_u32(&mut cmd, 4, len as u32);
            le::put_u32(&mut cmd, 8, seqno);
            le::put_u32(&mut cmd, 12, 0);
            le::put_u32(&mut cmd, 16, res_id);
            le::put_u32(&mut cmd, 20, name.len() as u32);
            cmd[24..24 + name.len()].copy_from_slice(name);
            self.gpu.submit(ctx_id, &cmd).expect("GEM_SET_NAME");
        }

        fn gem_submit(
            &self,
            ctx_id: u32,
            seqno: u32,
            queue_id: u32,
            fence: u32,
            bos: &[(u32, u32)],
            cmds: &[(u32, u32, u32)],
        ) {
            let len = 36 + bos.len() * 16 + cmds.len() * 32;
            let mut buf = vec![0u8; len];
            le::put_u32(&mut buf, 0, MSM_CCMD_GEM_SUBMIT);
            le::put_u32(&mut buf, 4, len as u32);
            le::put_u32(&mut buf, 8, seqno);
            le::put_u32(&mut buf, 12, 0);
            le::put_u32(&mut buf, 16, 0x10);
            le::put_u32(&mut buf, 20, queue_id);
            le::put_u32(&mut buf, 24, bos.len() as u32);
            le::put_u32(&mut buf, 28, cmds.len() as u32);
            le::put_u32(&mut buf, 32, fence);
            for (i, &(flags, res_id)) in bos.iter().enumerate() {
                let off = 36 + i * 16;
                le::put_u32(&mut buf, off, flags);
                le::put_u32(&mut buf, off + 4, res_id);
            }
            let cmd_base = 36 + bos.len() * 16;
            for (i, &(submit_idx, submit_off, size)) in cmds.iter().enumerate() {
                let off = cmd_base + i * 32;
                le::put_u32(&mut buf, off, MSM_SUBMIT_CMD_BUF);
                le::put_u32(&mut buf, off + 4, submit_idx);
                le::put_u32(&mut buf, off + 8, submit_off);
                le::put_u32(&mut buf, off + 12, size);
            }
            self.gpu.submit(ctx_id, &buf).expect("GEM_SUBMIT");
        }
    }

    #[test]
    fn probe_capset_and_params() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev);

        assert_eq!(h.gpu.capset_count(), 1);
        assert_eq!(h.gpu.capset_info(0), Some((gpu3d::CAPSET_DRM, 0, CAPSET_SIZE as u32)));
        let mut cap = vec![0u8; CAPSET_SIZE];
        assert_eq!(h.gpu.capset(gpu3d::CAPSET_DRM, 0, &mut cap), CAPSET_SIZE);
        assert_eq!(le::u32(&cap, cap::CONTEXT_TYPE), VIRTGPU_DRM_CONTEXT_MSM);
        assert_eq!(le::u32(&cap, cap::HAS_CACHED_COHERENT), 1);
        assert_eq!(le::u32(&cap, cap::PRIORITIES), 1);
        assert_eq!(le::u64(&cap, cap::VA_START), TEST_VA_START);
        assert_eq!(le::u64(&cap, cap::VA_SIZE), TEST_VA_SIZE);
        assert_eq!(le::u64(&cap, cap::CHIP_ID), 0x0601_0000);
        assert_eq!(le::u32(&cap, cap::GPU_ID), 610);

        let shmem_off = h.open_ctx(1, 10);
        assert_eq!(h.get_param(1, shmem_off, 1, MSM_PARAM_VA_START), TEST_VA_START);
        assert_eq!(h.get_param(1, shmem_off, 2, MSM_PARAM_VA_SIZE), 256 << 20);
        assert_eq!(h.get_param(1, shmem_off, 3, MSM_PARAM_CHIP_ID), 0x0601_0000);
        assert_eq!(h.get_param(1, shmem_off, 4, MSM_PARAM_GPU_ID), 610);

        let q = h.submitqueue_new(1, shmem_off, 5);
        assert_eq!(q, 1);

        // Close submitqueue via IOCTL_SIMPLE.
        let close_cmd = iow(b'd', (DRM_COMMAND_BASE + DRM_MSM_SUBMITQUEUE_CLOSE) as u8, 4);
        let mut cbuf = vec![0u8; 24];
        le::put_u32(&mut cbuf, 0, MSM_CCMD_IOCTL_SIMPLE);
        le::put_u32(&mut cbuf, 4, 24);
        le::put_u32(&mut cbuf, 8, 6);
        le::put_u32(&mut cbuf, 12, 0);
        le::put_u32(&mut cbuf, 16, close_cmd);
        le::put_u32(&mut cbuf, 20, q);
        le::put_u32(h.shmem_slice_mut(shmem_off + SHMEM_HDR_SIZE as u64, 4), 0, 8);
        h.gpu.submit(1, &cbuf).expect("SUBMITQUEUE_CLOSE");
        assert!(!h.dev.inner.lock().unwrap().drawctxts.contains(&q));
    }

    #[test]
    fn gem_submit_upload_gpu_write_and_download_before_retire() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let shmem_off = h.open_ctx(1, 10);
        let va_start = h.get_param(1, shmem_off, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, shmem_off, 2);

        // Create a 2-page mappable BO backed by guest RAM at offset 0x10000.
        let bo_iova = va_start + 0x10000;
        let bo_guest_off = 0x10000u64;
        h.gem_new(1, 3, bo_iova, 8192, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                8192,
                &[Entry::new(TEST_RAM_PHYS + bo_guest_off, 8192)],
            )
            .expect("create BO");

        // Write a command header in page 0 of guest RAM.
        le::put_u32(h.guest_slice_mut(bo_guest_off, 4), 0, 0x7000_cafe);

        // Mock GPU verifies page 0 upload and writes result magic into page 1 of the SVM buffer.
        dev.set_on_submit(move |cmds, allocs| {
            assert_eq!(cmds.len(), 1);
            let alloc = allocs.get_mut(&cmds[0].id).expect("cmd alloc");
            assert_eq!(le::u32(&alloc.data, 0), 0x7000_cafe, "guest page 0 must be uploaded before GPU_COMMAND");
            le::put_u32(&mut alloc.data, 4096, 0xdead_beef);
        });

        // Verify guest RAM ALREADY contains 0xdead_beef inside the retire callback!
        let saw_download_in_retire = Arc::new(AtomicBool::new(false));
        let ram_addr = h.ram_ptr as usize;
        let flag = saw_download_in_retire.clone();
        h.gpu.set_retire(Arc::new(move |ctx, ring, fence| {
            assert_eq!((ctx, ring, fence), (1, 1, 42));
            // SAFETY: `bo_guest_off + 4096` lies inside the test RAM buffer, alive until after `flush_all`.
            let word = unsafe { std::ptr::read((ram_addr + bo_guest_off as usize + 4096) as *const u32) };
            if word == 0xdead_beef {
                flag.store(true, Ordering::SeqCst);
            }
        }));

        h.gem_submit(1, 4, q, 7, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 42).expect("submit_fence");
        h.gpu.waiter.flush_all();

        assert!(saw_download_in_retire.load(Ordering::SeqCst), "download must complete BEFORE retire fires");
        assert_eq!(le::u32(h.guest_slice(bo_guest_off + 4096, 4), 0), 0xdead_beef);
        // Verify KGSL timestamp was biased by +1 (7 -> 8).
        assert_eq!(dev.inner.lock().unwrap().submits[0].1, 8);
    }

    #[test]
    fn cross_context_blob_guest_iosurface_sharing() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        // Ctx 0 creates a shared display/IOSurface BLOB_GUEST at guest RAM offset 0x40000.
        let surf_guest_off = 0x40000u64;
        h.gpu
            .create_blob(
                0,
                100,
                gpu3d::BLOB_GUEST,
                gpu3d::BLOB_FLAG_GUEST_HANDLE,
                0,
                4096,
                &[Entry::new(TEST_RAM_PHYS + surf_guest_off, 4096)],
            )
            .expect("create BLOB_GUEST");

        // Ctx 1 and Ctx 2 get disjoint VA slices.
        let sh1 = h.open_ctx(1, 10);
        let sh2 = h.open_ctx(2, 20);
        let va1 = h.get_param(1, sh1, 1, MSM_PARAM_VA_START);
        let va2 = h.get_param(2, sh2, 1, MSM_PARAM_VA_START);
        assert_ne!(va1, va2);
        let q1 = h.submitqueue_new(1, sh1, 2);
        let q2 = h.submitqueue_new(2, sh2, 2);

        // Both contexts attach res 100 and bind it inside their own VA slice.
        h.gpu.attach(1, 100, true).expect("attach ctx1");
        h.gpu.attach(2, 100, true).expect("attach ctx2");
        let surf_va1 = va1 + 0x20000;
        let surf_va2 = va2 + 0x30000;
        h.gem_set_iova(1, 3, 100, surf_va1);
        h.gem_set_iova(2, 3, 100, surf_va2);

        // Ctx 1 submits GPU work that renders pixel pattern `0xa1b2_c3d4` into res 100.
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get_mut(&cmds[0].id).expect("ctx1 surf");
            le::put_u32(&mut alloc.data, 0, 0xa1b2_c3d4);
        });
        h.gem_submit(1, 4, q1, 1, &[(MSM_SUBMIT_BO_WRITE, 100)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence ctx1");

        // Immediately submit on Ctx 2 reading res 100; KgslSvm must flush ctx 1 first and upload its pixels to ctx 2!
        let ctx2_saw_pixel = Arc::new(AtomicBool::new(false));
        let flag = ctx2_saw_pixel.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get(&cmds[0].id).expect("ctx2 surf");
            if le::u32(&alloc.data, 0) == 0xa1b2_c3d4 {
                flag.store(true, Ordering::SeqCst);
            }
        });
        h.gem_submit(2, 4, q2, 1, &[(MSM_SUBMIT_BO_READ, 100)], &[(0, 0, 16)]);
        h.gpu.submit_fence(2, 1, 2).expect("fence ctx2");
        h.gpu.waiter.flush_all();

        assert!(ctx2_saw_pixel.load(Ordering::SeqCst), "ctx 2 must observe pixels written by ctx 1");
        assert_eq!(le::u32(h.guest_slice(surf_guest_off, 4), 0), 0xa1b2_c3d4);
    }

    #[test]
    fn deferred_va_unmap_reuses_same_va_without_collision() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 10);
        let va_start = h.get_param(1, sh, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, sh, 2);

        let reuse_va = va_start + 0x50000;
        h.gem_new(1, 3, reuse_va, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x50000, 4096)],
            )
            .expect("create BO 1");

        // Submit BO 1 while waiter gate holds the submit in-flight.
        h.gem_submit(1, 4, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("submit_fence");

        // Unmap BO 1 while submit is still in-flight -> must defer unmap in `retired_mappings`.
        h.gem_set_iova(1, 5, 11, 0);
        assert_eq!(h.gpu.st().ctx[&1].retired_mappings.len(), 1);

        // Release gate from a helper thread right after we ask to reuse `reuse_va` (proving `create_blob` flushes cleanly).
        let gate2 = gate.clone();
        let unblocker = std::thread::spawn(move || {
            let mut g = gate2.0.lock().unwrap();
            *g = true;
            gate2.1.notify_all();
        });

        h.gem_new(1, 6, reuse_va, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x60000, 4096)],
            )
            .expect("reusing same VA after GEM_SET_IOVA(0) must succeed without EEXIST");
        unblocker.join().expect("unblocker join");

        assert!(h.gpu.st().ctx[&1].retired_mappings.is_empty());
        assert_eq!(h.gpu.st().ctx[&1].objects[&12].iova, reuse_va);
    }

    #[test]
    fn ctx_destroy_releases_slice_and_mappings_for_reuse() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        let sh1 = h.open_ctx(1, 10);
        let va1 = h.get_param(1, sh1, 1, MSM_PARAM_VA_START);
        let q1 = h.submitqueue_new(1, sh1, 2);
        h.gem_new(1, 3, va1 + 0x10000, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x10000, 4096)],
            )
            .expect("create BO");
        assert_eq!(dev.inner.lock().unwrap().allocs.len(), 1);
        assert!(dev.inner.lock().unwrap().drawctxts.contains(&q1));

        // Destroy context 1 -> draw context, SVM mappings, and VA slice 0 must all be freed immediately.
        h.gpu.ctx_destroy(1);
        h.gpu.unref(10);
        h.gpu.unref(11);
        assert!(dev.inner.lock().unwrap().allocs.is_empty());
        assert!(dev.inner.lock().unwrap().mapped_vas.is_empty());
        assert!(dev.inner.lock().unwrap().drawctxts.is_empty());

        // Creating a new context immediately reclaims slice 0 (same `va_start`).
        let sh2 = h.open_ctx(2, 20);
        let va2 = h.get_param(2, sh2, 1, MSM_PARAM_VA_START);
        assert_eq!(va2, va1, "destroyed context's VA slice must be immediately reusable");
    }

    #[test]
    fn non_mappable_and_gpu_readonly_skip_redundant_copies() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 10);
        let va_start = h.get_param(1, sh, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, sh, 2);

        // Res 11: mappable + GPU_READONLY command buffer (uploaded when dirty, NEVER downloaded).
        let cmd_va = va_start + 0x10000;
        let cmd_guest_off = 0x10000u64;
        h.gem_new(1, 3, cmd_va, 4096, MSM_BO_CACHED_COHERENT | MSM_BO_GPU_READONLY, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + cmd_guest_off, 4096)],
            )
            .expect("create cmd BO");
        le::put_u32(h.guest_slice_mut(cmd_guest_off, 4), 0, 0x7000_1234);

        // Res 12: non-mappable private device-local BO (NEVER uploaded or downloaded).
        let priv_va = va_start + 0x20000;
        let priv_guest_off = 0x20000u64;
        h.gem_new(1, 4, priv_va, 8192, MSM_BO_WC, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                0, // not MAPPABLE
                2,
                8192,
                &[Entry::new(TEST_RAM_PHYS + priv_guest_off, 8192)],
            )
            .expect("create private BO");
        le::put_u32(h.guest_slice_mut(priv_guest_off, 4), 0, 0x5555_5555);

        dev.set_on_submit(move |cmds, allocs| {
            // Mutate only the non-mappable private BO (the GPU_READONLY cmd BO is read-only to hardware).
            let cmd_id = cmds[0].id;
            for (&id, alloc) in allocs.iter_mut() {
                if id != cmd_id {
                    le::put_u32(&mut alloc.data, 64, 0x9999_9999);
                }
            }
        });

        h.gem_submit(
            1,
            5,
            q,
            1,
            &[(MSM_SUBMIT_BO_READ, 11), (MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 12)],
            &[(0, 0, 16)],
        );
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        // Only the 4 KiB dirty command buffer was uploaded; 0 bytes downloaded (private BO skipped, cmd BO is GPU_READONLY)!
        assert_eq!(h.gpu.telemetry.upload_bytes.load(Ordering::Relaxed), 4096);
        assert_eq!(h.gpu.telemetry.download_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(le::u32(h.guest_slice(priv_guest_off + 64, 4), 0), 0);

        // Second submit with no guest RAM edits to cmd BO -> 0 bytes uploaded!
        h.gpu.telemetry.upload_bytes.store(0, Ordering::Relaxed);
        h.gem_submit(1, 6, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(h.gpu.telemetry.upload_bytes.load(Ordering::Relaxed), 0);

        // Also confirm a GPU_READONLY BO is never downloaded even if its backing somehow changed.
        dev.set_on_submit(move |cmds, allocs| {
            le::put_u32(&mut allocs.get_mut(&cmds[0].id).unwrap().data, 64, 0x7777_7777);
        });
        h.gem_submit(1, 7, q, 3, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 3).expect("fence 3");
        h.gpu.waiter.flush_all();
        assert_eq!(h.gpu.telemetry.download_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(le::u32(h.guest_slice(cmd_guest_off + 64, 4), 0), 0);
    }

    #[test]
    fn ccmd_upload_wait_fence_cpu_prep_and_submitqueue_query() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 10);
        let va_start = h.get_param(1, sh, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, sh, 2);

        // NOP, GEM_SET_NAME, SET_DEBUGINFO accept cleanly.
        let mut nop = vec![0u8; 16];
        le::put_u32(&mut nop, 0, MSM_CCMD_NOP);
        le::put_u32(&mut nop, 4, 16);
        le::put_u32(&mut nop, 8, 3);
        h.gpu.submit(1, &nop).expect("NOP");

        let mut dbg = vec![0u8; 32];
        le::put_u32(&mut dbg, 0, MSM_CCMD_SET_DEBUGINFO);
        le::put_u32(&mut dbg, 4, 32);
        le::put_u32(&mut dbg, 8, 4);
        le::put_u32(&mut dbg, 16, 4);
        le::put_u32(&mut dbg, 20, 4);
        dbg[24..28].copy_from_slice(b"app\0");
        dbg[28..32].copy_from_slice(b"cmd\0");
        h.gpu.submit(1, &dbg).expect("SET_DEBUGINFO");

        // Create BO + GEM_UPLOAD into it.
        let bo_va = va_start + 0x10000;
        let bo_off = 0x10000u64;
        h.gem_new(1, 5, bo_va, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + bo_off, 4096)],
            )
            .expect("create BO");

        let mut up = vec![0u8; 36];
        le::put_u32(&mut up, 0, MSM_CCMD_GEM_UPLOAD);
        le::put_u32(&mut up, 4, 36);
        le::put_u32(&mut up, 8, 6);
        le::put_u32(&mut up, 16, 11);
        le::put_u32(&mut up, 24, 128);
        le::put_u32(&mut up, 28, 4);
        le::put_u32(&mut up, 32, 0x1357_2468);
        h.gpu.submit(1, &up).expect("GEM_UPLOAD");
        assert_eq!(le::u32(h.guest_slice(bo_off + 128, 4), 0), 0x1357_2468);

        // Submit while gate is closed -> WAIT_FENCE returns -ETIMEDOUT and CPU_PREP returns -EBUSY.
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get_mut(&cmds[0].id).expect("bo");
            le::put_u32(&mut alloc.data, 256, 0xfeed_face);
        });
        h.gem_submit(1, 7, q, 9, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 9).expect("fence");

        let mut wf = vec![0u8; 24];
        le::put_u32(&mut wf, 0, MSM_CCMD_WAIT_FENCE);
        le::put_u32(&mut wf, 4, 24);
        le::put_u32(&mut wf, 8, 8);
        le::put_u32(&mut wf, 16, q);
        le::put_u32(&mut wf, 20, 9);
        le::put_u32(h.shmem_slice_mut(sh + SHMEM_HDR_SIZE as u64, 4), 0, 8);
        h.gpu.submit(1, &wf).expect("WAIT_FENCE busy");
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 4) as i32, -libc::ETIMEDOUT);

        let mut cp = vec![0u8; 24];
        le::put_u32(&mut cp, 0, MSM_CCMD_GEM_CPU_PREP);
        le::put_u32(&mut cp, 4, 24);
        le::put_u32(&mut cp, 8, 9);
        le::put_u32(&mut cp, 16, 11);
        le::put_u32(&mut cp, 20, 0x01); // MSM_PREP_READ
        le::put_u32(h.shmem_slice_mut(sh + SHMEM_HDR_SIZE as u64, 4), 0, 8);
        h.gpu.submit(1, &cp).expect("CPU_PREP busy");
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 4) as i32, -libc::EBUSY);

        // Open gate -> WAIT_FENCE flushes shadow download and returns 0 with updated guest RAM!
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        le::put_u32(&mut wf, 8, 10);
        le::put_u32(h.shmem_slice_mut(sh + SHMEM_HDR_SIZE as u64, 4), 0, 8);
        h.gpu.submit(1, &wf).expect("WAIT_FENCE done");
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 4) as i32, 0);
        assert_eq!(le::u32(h.guest_slice(bo_off + 256, 4), 0), 0xfeed_face);

        // SUBMITQUEUE_QUERY returns ret=0, faults=0.
        let mut sq = vec![0u8; 28];
        le::put_u32(&mut sq, 0, MSM_CCMD_SUBMITQUEUE_QUERY);
        le::put_u32(&mut sq, 4, 28);
        le::put_u32(&mut sq, 8, 11);
        le::put_u32(&mut sq, 16, q);
        le::put_u32(&mut sq, 20, MSM_SUBMITQUEUE_PARAM_FAULTS);
        le::put_u32(&mut sq, 24, 4);
        le::put_u32(h.shmem_slice_mut(sh + SHMEM_HDR_SIZE as u64, 4), 0, 16);
        h.gpu.submit(1, &sq).expect("SUBMITQUEUE_QUERY");
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 4) as i32, 0);
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 8), 4);
        assert_eq!(le::u32(h.shmem_slice(sh, 32), SHMEM_HDR_SIZE + 12), 0);
    }

    #[test]
    fn unlisted_context_bo_syncs_for_darwin_turnip_ib2() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 1);
        let q = h.submitqueue_new(1, sh, 1);
        let va = h.get_param(1, sh, 2, MSM_PARAM_VA_START);

        // IB1 BO (res 10) listed in GEM_SUBMIT.bos; IB2/target BO (res 11) is mapped in the same context
        // but NOT listed in GEM_SUBMIT.bos (matches Darwin Turnip `tu_knl_darwin_virtgpu.cc`).
        let ib1_off = 0x10000u64;
        let ib2_off = 0x20000u64;
        let ib1_va = va + 0x10_0000;
        let ib2_va = va + 0x20_0000;
        h.gem_new(1, 3, ib1_va, 16 << 10, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                10,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                16 << 10,
                &[Entry::new(TEST_RAM_PHYS + ib1_off, 16 << 10)],
            )
            .expect("create IB1 BO");
        h.gem_new(1, 4, ib2_va, 16 << 10, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                16 << 10,
                &[Entry::new(TEST_RAM_PHYS + ib2_off, 16 << 10)],
            )
            .expect("create IB2 BO");
        le::put_u32(h.guest_slice_mut(ib1_off, 4), 0, 0x7000_0001);
        le::put_u32(h.guest_slice_mut(ib2_off, 4), 0, 0x1122_3344);

        let seen_ib2 = Arc::new(AtomicU32::new(0));
        let seen_ib2_c = seen_ib2.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let ib1_id = cmds[0].id;
            let ib2_alloc = allocs.iter_mut().find(|(&id, _)| id != ib1_id).expect("IB2 alloc").1;
            seen_ib2_c.store(le::u32(&ib2_alloc.data, 0), Ordering::SeqCst);
            le::put_u32(&mut ib2_alloc.data, 64, 0x9988_7766);
        });

        // Submit listing ONLY res 10 (IB1) in `bos[]`!
        h.gem_submit(1, 5, q, 1, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 10)], &[(0, 0, 256)]);
        h.gpu.submit_fence(1, 1, 7).expect("submit_fence");
        h.gpu.waiter.flush_all();

        assert_eq!(seen_ib2.load(Ordering::SeqCst), 0x1122_3344, "unlisted IB2 BO must be uploaded before GPU_COMMAND");
        assert_eq!(
            le::u32(h.guest_slice(ib2_off + 64, 4), 0),
            0x9988_7766,
            "unlisted target BO writes must be downloaded before retire"
        );
    }

    #[test]
    fn sync_pool_parallel_upload_and_download_multi_mib_coherence() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 1);
        let q = h.submitqueue_new(1, sh, 1);
        let va = h.get_param(1, sh, 2, MSM_PARAM_VA_START);

        // 6 MiB BO split across 3 non-equal guest RAM segments (2.5 MiB + 1.5 MiB + 2 MiB = 6 MiB > 4 MiB),
        // exercising SyncPool 1 MiB chunk partitioning across entry boundaries on both upload and download.
        let bo_size = 6u64 << 20;
        let seg0_off = 0x0010_0000u64;
        let seg0_len = (2u64 << 20) + (512 << 10);
        let seg1_off = seg0_off + seg0_len;
        let seg1_len = (1u64 << 20) + (512 << 10);
        let seg2_off = seg1_off + seg1_len;
        let seg2_len = 2u64 << 20;
        assert_eq!(seg0_len + seg1_len + seg2_len, bo_size);

        let entries = [
            Entry::new(TEST_RAM_PHYS + seg0_off, seg0_len as u32),
            Entry::new(TEST_RAM_PHYS + seg1_off, seg1_len as u32),
            Entry::new(TEST_RAM_PHYS + seg2_off, seg2_len as u32),
        ];
        let bo_va = va + (1 << 20);
        h.gem_new(1, 3, bo_va, bo_size, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(1, 10, gpu3d::BLOB_HOST3D_GUEST, gpu3d::BLOB_FLAG_MAPPABLE, 1, bo_size, &entries)
            .expect("create 6 MiB BO");

        // Write unique markers into every 1 MiB chunk (including mid-page offsets so `first_diff_u64` partial copy is exercised).
        let upload_offsets: [usize; 6] = [
            0,
            (1 << 20) + 123,
            (2 << 20) + 4096 + 512,
            (3 << 20) + 2048 + 77,
            (4 << 20) + 8192 + 4088,
            (5 << 20) + 65536 + 17,
        ];
        for (i, &off) in upload_offsets.iter().enumerate() {
            le::put_u32(h.guest_slice_mut(seg0_off + off as u64, 4), 0, 0xa000_0000 | (i as u32));
        }

        // Mock GPU verifies every uploaded marker across all 6 chunks, then writes GPU output markers into each chunk.
        let download_offsets: [usize; 6] = [
            4096 + 256,
            (1 << 20) + 8192 + 19,
            (2 << 20) + 512 * 1024 - 8, // right across seg0/seg1 boundary
            (3 << 20) + 4096 + 3000,
            (4 << 20) + 16384 + 64,
            (5 << 20) + (1 << 20) - 4, // very last u32 of the 6 MiB BO
        ];
        let up_check = upload_offsets;
        let dl_write = download_offsets;
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get_mut(&cmds[0].id).expect("6 MiB alloc");
            for (i, &off) in up_check.iter().enumerate() {
                assert_eq!(
                    le::u32(&alloc.data, off),
                    0xa000_0000 | (i as u32),
                    "upload marker {i} at 0x{off:x} must match"
                );
            }
            for (i, &off) in dl_write.iter().enumerate() {
                le::put_u32(&mut alloc.data, off, 0xb000_0000 | (i as u32));
            }
        });

        h.gem_submit(1, 4, q, 1, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 10)], &[(0, 0, 64)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        // Every GPU-written marker across all 6 chunks must be bit-exact in guest RAM.
        for (i, &off) in download_offsets.iter().enumerate() {
            assert_eq!(
                le::u32(h.guest_slice(seg0_off + off as u64, 4), 0),
                0xb000_0000 | (i as u32),
                "download marker {i} at 0x{off:x} must match"
            );
        }
        // Verify all 6 MiB were scanned on both upload and download (12 MiB total).
        assert_eq!(h.gpu.telemetry.scan_bytes.load(Ordering::Relaxed), 2 * bo_size);
        // Verify FROM_GPU cache invalidations were split into `bo_size / CHUNK_BYTES` chunk calls.
        let syncs = dev.inner.lock().unwrap().sync_calls.clone();
        let from_gpu: Vec<_> = syncs
            .iter()
            .filter(|&&(_, _, _, op)| op == (KGSL_GPUMEM_CACHE_FROM_GPU | KGSL_GPUMEM_CACHE_RANGE))
            .collect();
        let expected_chunks = bo_size.div_ceil(CHUNK_BYTES) as usize;
        assert_eq!(
            from_gpu.len(),
            expected_chunks,
            "6 MiB BO download must split FROM_GPU invalidations into CHUNK_BYTES chunks"
        );
        assert!(from_gpu.iter().all(|&&(_, _, len, _)| len == CHUNK_BYTES));
    }

    #[test]
    fn gem_set_name_lifecycle_map_idl_act_ro_and_unknown() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 1);
        let q = h.submitqueue_new(1, sh, 1);
        let va = h.get_param(1, sh, 2, MSM_PARAM_VA_START);

        // Res 10: command buffer (mappable + gpu_readonly).
        let cmd_off = 0x10000u64;
        h.gem_new(1, 3, va + 0x10000, 4096, MSM_BO_CACHED_COHERENT | MSM_BO_GPU_READONLY, 1);
        h.gpu
            .create_blob(
                1,
                10,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + cmd_off, 4096)],
            )
            .expect("create cmd BO");

        // Res 11: starts non-mappable (flag 0) -> skipped on submit until `"map"`.
        let data_off = 0x20000u64;
        h.gem_new(1, 4, va + 0x20000, 4096, MSM_BO_WC, 2);
        h.gpu
            .create_blob(1, 11, gpu3d::BLOB_HOST3D_GUEST, 0, 2, 4096, &[Entry::new(TEST_RAM_PHYS + data_off, 4096)])
            .expect("create data BO");

        // Arbitrary debug name (including trailing NULs) is ignored cleanly.
        h.gem_set_name(1, 5, 11, b"tu_buffer_debug\0\0");
        le::put_u32(h.guest_slice_mut(data_off, 4), 0, 0x1111_1111);
        let data_seen = Arc::new(AtomicU32::new(0));
        let seen_c = data_seen.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let cmd_id = cmds[0].id;
            let data_alloc = allocs.iter_mut().find(|(&id, _)| id != cmd_id).unwrap().1;
            seen_c.store(le::u32(&data_alloc.data, 0), Ordering::SeqCst);
            le::put_u32(&mut data_alloc.data, 64, 0x2222_2222);
        });
        h.gem_submit(1, 6, q, 1, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        assert_eq!(data_seen.load(Ordering::SeqCst), 0, "non-mappable BO must not upload before 'map'");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0, "non-mappable BO must not download before 'map'");

        // `"map"` downloads earlier GPU writes immediately and enables future mappable sync (and clears cache_idle).
        h.gem_set_name(1, 7, 11, b"map\0");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0x2222_2222, "'map' must download earlier GPU writes");
        le::put_u32(h.guest_slice_mut(data_off, 4), 0, 0x1111_1111);
        h.gem_submit(1, 8, q, 2, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(data_seen.load(Ordering::SeqCst), 0x1111_1111, "'map' must enable upload");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0x2222_2222, "'map' must enable download");

        // `"idl"` parks BO idle: keeps SVM mapped, skips both upload and download.
        h.gem_set_name(1, 9, 11, b"idl");
        assert!(h.gpu.st().ctx[&1].objects[&11].svm.is_some(), "'idl' must keep SVM mapped");
        le::put_u32(h.guest_slice_mut(data_off, 4), 0, 0x3333_3333);
        let seen_c = data_seen.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let cmd_id = cmds[0].id;
            let data_alloc = allocs.iter_mut().find(|(&id, _)| id != cmd_id).unwrap().1;
            seen_c.store(le::u32(&data_alloc.data, 0), Ordering::SeqCst);
            le::put_u32(&mut data_alloc.data, 64, 0x4444_4444);
        });
        h.gem_submit(1, 10, q, 3, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 3).expect("fence 3");
        h.gpu.waiter.flush_all();
        assert_eq!(data_seen.load(Ordering::SeqCst), 0x1111_1111, "'idl' must skip upload");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0x2222_2222, "'idl' must skip download");

        // `"act"` reactivates sync: both upload and download resume immediately.
        h.gem_set_name(1, 11, 11, b"act\0");
        h.gem_submit(1, 12, q, 4, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 4).expect("fence 4");
        h.gpu.waiter.flush_all();
        assert_eq!(data_seen.load(Ordering::SeqCst), 0x3333_3333, "'act' must re-enable upload");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0x4444_4444, "'act' must re-enable download");

        // `"ro"` marks GPU-readonly: uploads still work, downloads are skipped.
        h.gem_set_name(1, 13, 11, b"ro");
        le::put_u32(h.guest_slice_mut(data_off, 4), 0, 0x5555_5555);
        let seen_c = data_seen.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let cmd_id = cmds[0].id;
            let data_alloc = allocs.iter_mut().find(|(&id, _)| id != cmd_id).unwrap().1;
            seen_c.store(le::u32(&data_alloc.data, 0), Ordering::SeqCst);
            le::put_u32(&mut data_alloc.data, 64, 0x6666_6666);
        });
        h.gem_submit(1, 14, q, 5, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 5).expect("fence 5");
        h.gpu.waiter.flush_all();
        assert_eq!(data_seen.load(Ordering::SeqCst), 0x5555_5555, "'ro' must still upload");
        assert_eq!(le::u32(h.guest_slice(data_off + 64, 4), 0), 0x4444_4444, "'ro' must skip download");

        // Submitting an idle BO as a command buffer clears `cache_idle` and uploads it.
        h.gem_set_name(1, 15, 10, b"idl");
        le::put_u32(h.guest_slice_mut(cmd_off, 4), 0, 0x7777_7777);
        let cmd_seen = Arc::new(AtomicU32::new(0));
        let cmd_seen_c = cmd_seen.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let cmd_alloc = allocs.get(&cmds[0].id).unwrap();
            cmd_seen_c.store(le::u32(&cmd_alloc.data, 0), Ordering::SeqCst);
        });
        h.gem_submit(1, 16, q, 6, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 6).expect("fence 6");
        h.gpu.waiter.flush_all();
        assert_eq!(cmd_seen.load(Ordering::SeqCst), 0x7777_7777, "cmd BO must upload even if previously 'idl'");
        assert!(!h.gpu.st().ctx[&1].objects[&10].cache_idle, "cmd BO submit must clear cache_idle");
    }

    #[test]
    fn coalesced_to_gpu_sync_runs_and_iocoherent_skip() {
        // Part 1: writeback+sync coalesces runs <= 64 KiB apart and splits runs > 64 KiB apart.
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 1);
        let q = h.submitqueue_new(1, sh, 1);
        let va = h.get_param(1, sh, 2, MSM_PARAM_VA_START);

        let bo_size = 512u64 << 10;
        let bo_off = 0x10_0000u64;
        h.gem_new(1, 3, va + 0x10_0000, bo_size, MSM_BO_CACHED_COHERENT | MSM_BO_GPU_READONLY, 1);
        h.gpu
            .create_blob(
                1,
                10,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                bo_size,
                &[Entry::new(TEST_RAM_PHYS + bo_off, bo_size as u32)],
            )
            .expect("create 512 KiB BO");

        // Dirty pages at 0 KiB and 64 KiB (gap = 60 KiB <= 64 KiB -> coalesced into [0, 68 KiB)),
        // plus a third dirty page at 256 KiB (gap = 188 KiB > 64 KiB -> separate run [256 KiB, 260 KiB)).
        le::put_u32(h.guest_slice_mut(bo_off, 4), 0, 0x1234_0001);
        le::put_u32(h.guest_slice_mut(bo_off + (64 << 10), 4), 0, 0x1234_0002);
        le::put_u32(h.guest_slice_mut(bo_off + (256 << 10), 4), 0, 0x1234_0003);

        h.gem_submit(1, 4, q, 1, &[(MSM_SUBMIT_BO_READ, 10)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        let mut to_gpu: Vec<(u64, u64)> = dev
            .inner
            .lock()
            .unwrap()
            .sync_calls
            .iter()
            .filter(|&&(_, _, _, op)| op == (KGSL_GPUMEM_CACHE_TO_GPU | KGSL_GPUMEM_CACHE_RANGE))
            .map(|&(_, off, len, _)| (off, len))
            .collect();
        to_gpu.sort_unstable();
        assert_eq!(
            to_gpu,
            vec![(0, (64 << 10) + PAGE_SIZE), (256 << 10, PAGE_SIZE)],
            "dirty pages <= 64 KiB apart must coalesce, while > 64 KiB gaps must issue separate TO_GPU ranges"
        );

        // Part 2: use_iocoherent = true skips ALL sync_cache ioctls (upload, download, and GEM_UPLOAD).
        let ioc_dev = MockKgsl::with_iocoherent(true);
        let mut ih = Harness::new(ioc_dev.clone());
        assert!(ih.gpu.use_iocoherent);
        let ish = ih.open_ctx(1, 1);
        let iq = ih.submitqueue_new(1, ish, 1);
        let iva = ih.get_param(1, ish, 2, MSM_PARAM_VA_START);

        let ibo_off = 0x10_0000u64;
        ih.gem_new(1, 3, iva + 0x10_0000, 16 << 10, MSM_BO_CACHED_COHERENT, 1);
        ih.gpu
            .create_blob(
                1,
                10,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                16 << 10,
                &[Entry::new(TEST_RAM_PHYS + ibo_off, 16 << 10)],
            )
            .expect("create iocoherent BO");

        // GEM_UPLOAD + page-diff upload + GPU write + page-diff download -> ZERO sync_cache calls!
        let mut up = vec![0u8; 36];
        le::put_u32(&mut up, 0, MSM_CCMD_GEM_UPLOAD);
        le::put_u32(&mut up, 4, 36);
        le::put_u32(&mut up, 8, 4);
        le::put_u32(&mut up, 16, 10);
        le::put_u32(&mut up, 24, 0);
        le::put_u32(&mut up, 28, 4);
        le::put_u32(&mut up, 32, 0xcafe_babe);
        ih.gpu.submit(1, &up).expect("GEM_UPLOAD");

        le::put_u32(ih.guest_slice_mut(ibo_off + 4096, 4), 0, 0x1357_9bdf);
        ioc_dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get_mut(&cmds[0].id).unwrap();
            assert_eq!(le::u32(&alloc.data, 0), 0xcafe_babe);
            assert_eq!(le::u32(&alloc.data, 4096), 0x1357_9bdf);
            le::put_u32(&mut alloc.data, 8192, 0xdead_c0de);
        });
        ih.gem_submit(1, 5, iq, 1, &[(MSM_SUBMIT_BO_READ | MSM_SUBMIT_BO_WRITE, 10)], &[(0, 0, 16)]);
        ih.gpu.submit_fence(1, 1, 1).expect("fence");
        ih.gpu.waiter.flush_all();

        assert_eq!(le::u32(ih.guest_slice(ibo_off + 8192, 4), 0), 0xdead_c0de);
        assert!(
            ioc_dev.inner.lock().unwrap().sync_calls.is_empty(),
            "use_iocoherent=true must skip all sync_cache ioctls"
        );
    }

    /// A cmd BO mapped in context 1 at `va + 0x10000` (res 11, guest RAM 0x10000) and its queue.
    fn ctx_with_cmd_bo(h: &mut Harness) -> (u64, u64, u32) {
        let sh = h.open_ctx(1, 10);
        let va = h.get_param(1, sh, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, sh, 2);
        h.gem_new(1, 3, va + 0x10000, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x10000, 4096)],
            )
            .expect("create cmd BO");
        (sh, va, q)
    }

    fn retired_log(h: &Harness) -> Arc<Mutex<Vec<u64>>> {
        let retired = Arc::new(Mutex::new(Vec::new()));
        let r = retired.clone();
        h.gpu.set_retire(Arc::new(move |_, _, fence| r.lock().unwrap().push(fence)));
        retired
    }

    #[test]
    fn a_blob_the_host_cannot_back_keeps_the_context_off_the_gpu() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (sh, va, q) = ctx_with_cmd_bo(&mut h);
        let retired = retired_log(&h);

        // The host is short of memory: the next BO (the guest already chose its address) is refused, not allocated.
        dev.avail.store(HOST_FLOOR + 4096, Ordering::SeqCst);
        *lock(&h.gpu.room) = Room::default();
        h.gem_new(1, 4, va + 0x20000, 8192, MSM_BO_CACHED_COHERENT, 2);
        let made = h.gpu.create_blob(
            1,
            12,
            gpu3d::BLOB_HOST3D_GUEST,
            gpu3d::BLOB_FLAG_MAPPABLE,
            2,
            8192,
            &[Entry::new(TEST_RAM_PHYS + 0x20000, 8192)],
        );
        assert_eq!(made, Err(Errno(libc::ENOMEM)));
        assert_eq!(dev.inner.lock().unwrap().allocs.len(), 1, "only the cmd BO holds KGSL memory");
        assert_eq!(lock(&h.gpu.room).refused, 1);

        // A submit that may read 0x...20000 never reaches KGSL; the client sees a fault and its fence retires.
        h.gem_submit(1, 5, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");
        h.gpu.waiter.flush_all();
        assert!(dev.inner.lock().unwrap().submits.is_empty(), "no GPU_COMMAND with an unbacked BO");
        assert_eq!(*retired.lock().unwrap(), vec![70]);
        assert_eq!(h.get_param(1, sh, 6, MSM_PARAM_FAULTS), 1);
        assert!(le::u32(h.shmem_slice(sh, 64), SHMEM_ASYNC_ERROR) >= 2);

        // Memory is back and the guest puts a new BO over that range: the old BO is gone, submits flow again.
        dev.avail.store(8 << 30, Ordering::SeqCst);
        *lock(&h.gpu.room) = Room::default();
        h.gem_new(1, 7, va + 0x20000, 8192, MSM_BO_CACHED_COHERENT, 3);
        h.gpu
            .create_blob(
                1,
                13,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                3,
                8192,
                &[Entry::new(TEST_RAM_PHYS + 0x20000, 8192)],
            )
            .expect("create BO again");
        h.gem_submit(1, 8, q, 8, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 80).expect("submit_fence");
        h.gpu.waiter.flush_all();
        assert_eq!(dev.inner.lock().unwrap().submits.len(), 1);
        assert_eq!(h.gpu.live_bytes.load(Ordering::Relaxed), 4096 + 8192);
    }

    #[test]
    fn a_failed_set_iova_refuses_submits_until_the_guest_drops_the_address() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);

        // A BO created without an address, then given one the host cannot map (outside the context's slice).
        h.gem_new(1, 4, 0, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x30000, 4096)],
            )
            .expect("create BO");
        h.gem_set_iova(1, 5, 12, va + TEST_VA_SIZE);
        h.gem_submit(1, 6, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert!(dev.inner.lock().unwrap().submits.is_empty());
        assert_eq!(h.gpu.st().ctx[&1].refused, 1);

        // The guest takes the address back (SET_IOVA 0): nothing unbacked is left.
        h.gem_set_iova(1, 7, 12, 0);
        h.gem_submit(1, 8, q, 8, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert_eq!(dev.inner.lock().unwrap().submits.len(), 1);
        h.gpu.submit_fence(1, 1, 80).expect("submit_fence");
        h.gpu.waiter.flush_all();

        // Same for a detach of a BO whose mapping failed.
        h.gem_set_iova(1, 9, 12, va + TEST_VA_SIZE);
        assert_eq!(h.gpu.st().ctx[&1].unbacked.len(), 1);
        h.gpu.attach(1, 12, false).expect("detach");
        assert!(h.gpu.st().ctx[&1].unbacked.is_empty());
    }

    #[test]
    fn buffers_of_a_submit_that_never_retires_stay_mapped() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let retired = retired_log(&h);

        // KGSL invalidated the context: the wait never says the timestamp retired.
        dev.wait_err.store(libc::EDEADLK, Ordering::SeqCst);
        h.gem_submit(1, 4, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");
        h.gpu.waiter.flush_all();
        assert_eq!(*retired.lock().unwrap(), vec![70], "the guest's fence still retires");
        assert_eq!(h.gpu.waiter.figures().not_retired.load(Ordering::Relaxed), 1);

        // The guest frees the BO: its KGSL memory stays mapped (the GPU may still read it).
        h.gpu.unref(11);
        assert_eq!(dev.inner.lock().unwrap().allocs.len(), 1);
        assert_eq!(dev.inner.lock().unwrap().mapped_vas.len(), 1);
        assert_eq!(h.gpu.st().quarantine_bytes, 4096);

        // The parked path (a submit flushed before its fence arrives) keeps its buffers the same way.
        dev.wait_err.store(libc::ETIMEDOUT, Ordering::SeqCst);
        h.gem_new(1, 5, va + 0x40000, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                14,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x40000, 4096)],
            )
            .expect("create cmd BO 2");
        h.gem_submit(1, 6, q, 8, &[(MSM_SUBMIT_BO_READ, 14)], &[(0, 0, 16)]);
        h.gpu.ctx_destroy(1);
        h.gpu.unref(14);
        assert_eq!(dev.inner.lock().unwrap().allocs.len(), 2);
        assert_eq!(h.gpu.st().quarantine_bytes, 8192);
    }

    #[test]
    fn no_write_back_into_guest_pages_of_a_bo_the_guest_dropped() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);

        // A second mappable BO (a render target) at guest RAM 0x20000, and one that stays (0x30000).
        for (seq, blob, res, off) in [(4u32, 2u32, 12u32, 0x20000u64), (5, 3, 13, 0x30000)] {
            h.gem_new(1, seq, va + off, 4096, MSM_BO_CACHED_COHERENT, blob);
            h.gpu
                .create_blob(
                    1,
                    res,
                    gpu3d::BLOB_HOST3D_GUEST,
                    gpu3d::BLOB_FLAG_MAPPABLE,
                    u64::from(blob),
                    4096,
                    &[Entry::new(TEST_RAM_PHYS + off, 4096)],
                )
                .expect("create BO");
        }
        // The GPU fills both with opaque-black pixels.
        let svm_ids: Vec<u32> = {
            let st = h.gpu.st();
            [12u32, 13].iter().map(|r| st.ctx[&1].objects[r].svm.as_ref().unwrap().id).collect()
        };
        dev.set_on_submit(move |_, allocs| {
            for id in &svm_ids {
                for px in allocs.get_mut(id).unwrap().data.chunks_mut(4) {
                    px.copy_from_slice(&0xff00_0000u32.to_le_bytes());
                }
            }
        });
        h.gem_submit(1, 6, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");

        // While the submit runs, the guest drops BO 12 and its kernel reuses the pages (a zone's lock word).
        h.gpu.unref(12);
        le::put_u32(h.guest_slice_mut(0x20000, 4), 0, 0x1234_5678);

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        assert_eq!(le::u32(h.guest_slice(0x20000, 4), 0), 0x1234_5678, "a dropped BO's pages are not written");
        assert_eq!(le::u32(h.guest_slice(0x30000, 4), 0), 0xff00_0000, "a live BO still gets the GPU's pixels");
        assert_eq!(h.gpu.telemetry.gone_bos.load(Ordering::Relaxed), 1);
        assert_eq!(h.gpu.telemetry.gone_bytes.load(Ordering::Relaxed), 4096);
    }

    #[test]
    fn bo_life_end_waits_for_a_write_back_in_progress() {
        let life = BoLife::new();
        let reader = life.0.read().unwrap();
        let l2 = life.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let e2 = ended.clone();
        let t = std::thread::spawn(move || {
            l2.end();
            e2.store(true, Ordering::SeqCst);
        });
        // The writer cannot finish while a write-back holds the read lock.
        std::thread::yield_now();
        assert!(!ended.load(Ordering::SeqCst));
        drop(reader);
        t.join().unwrap();
        assert!(ended.load(Ordering::SeqCst));
        assert!(!*life.0.read().unwrap());
    }

    #[test]
    fn page_hash_sees_every_byte_and_is_never_zero() {
        for len in [1usize, 7, 31, PAGE_SIZE as usize] {
            let mut buf = vec![0u8; len];
            // SAFETY: `buf` is readable for `len` bytes.
            let base = unsafe { page_hash(buf.as_ptr(), len) };
            // SAFETY: `buf` is readable for `len` bytes.
            let base_scalar = unsafe { page_hash_scalar(buf.as_ptr(), len) };
            assert_ne!(base, 0, "len {len}");
            assert_ne!(base_scalar, 0, "len {len}");
            for &at in &[0usize, len / 2, len - 1] {
                buf[at] ^= 0x80;
                // SAFETY: `buf` is readable for `len` bytes.
                assert_ne!(unsafe { page_hash(buf.as_ptr(), len) }, base, "len {len} byte {at}");
                // SAFETY: `buf` is readable for `len` bytes.
                assert_ne!(unsafe { page_hash_scalar(buf.as_ptr(), len) }, base_scalar, "scalar len {len} byte {at}");
                buf[at] ^= 0x80;
            }
        }
        let mut page = vec![0u8; PAGE_SIZE as usize];
        // SAFETY: `page` is readable for its length.
        let base = unsafe { page_hash(page.as_ptr(), page.len()) };
        assert_ne!(base, 0);
        for at in [0usize, 7, 8, 1000, 2048, 4095] {
            page[at] ^= 0x80;
            // SAFETY: as above.
            assert_ne!(unsafe { page_hash(page.as_ptr(), page.len()) }, base, "byte {at}");
            page[at] ^= 0x80;
        }
        // Two words swapped is another page.
        page[0] = 1;
        page[8] = 2;
        // SAFETY: as above.
        let a = unsafe { page_hash(page.as_ptr(), page.len()) };
        // SAFETY: as above.
        let a_scalar = unsafe { page_hash_scalar(page.as_ptr(), page.len()) };
        page.swap(0, 8);
        // SAFETY: as above.
        assert_ne!(unsafe { page_hash(page.as_ptr(), page.len()) }, a);
        // SAFETY: as above.
        assert_ne!(unsafe { page_hash_scalar(page.as_ptr(), page.len()) }, a_scalar);
    }

    #[test]
    fn copy_and_hash_matches_copy_plus_page_hash() {
        for &len in &[0usize, 1, 7, 8, 15, 31, 32, 33, 63, 64, 100, PAGE_SIZE as usize] {
            let src: Vec<u8> = (0..len).map(|i| ((i as u32).wrapping_mul(131).wrapping_add(17) & 0xff) as u8).collect();
            let mut dst1 = vec![0xaau8; len];
            let mut dst2 = vec![0x55u8; len];
            // SAFETY: non-overlapping slices of length `len`.
            let h1 = unsafe { copy_and_hash(src.as_ptr(), dst1.as_mut_ptr(), len) };
            dst2.copy_from_slice(&src);
            // SAFETY: `dst2` is readable for `len` bytes.
            let h2 = unsafe { page_hash(dst2.as_ptr(), len) };
            assert_eq!(dst1, dst2, "copied bytes mismatch at len={len}");
            assert_eq!(h1, h2, "hash mismatch at len={len}");
            assert_ne!(h1, 0);
        }
    }

    /// Context 1 with a cmd BO (res 11) and a mappable 2-page BO (res 12) at guest RAM 0x20000.
    fn ctx_with_target(h: &mut Harness) -> (u64, u32, u32) {
        let (_sh, va, q) = ctx_with_cmd_bo(h);
        h.gem_new(1, 4, va + 0x20000, 8192, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                8192,
                &[Entry::new(TEST_RAM_PHYS + 0x20000, 8192)],
            )
            .expect("create target");
        let id = h.gpu.st().ctx[&1].objects[&12].svm.as_ref().unwrap().id;
        (va, q, id)
    }

    #[test]
    fn a_cpu_write_during_a_submit_survives_the_write_back_of_pages_the_gpu_did_not_write() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let (_va, q, id) = ctx_with_target(&mut h);
        le::put_u32(h.guest_slice_mut(0x20000, 4), 0, 0x0000_0001);

        // The GPU writes only page 1 of the target.
        dev.set_on_submit(move |_, allocs| le::put_u32(&mut allocs.get_mut(&id).unwrap().data, 4096, 0xff00_0000));
        h.gem_submit(1, 5, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");

        // While it runs, the guest CPU writes page 0 (the next frame's vertices).
        le::put_u32(h.guest_slice_mut(0x20000, 4), 0, 0x0000_0002);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        assert_eq!(le::u32(h.guest_slice(0x20000, 4), 0), 2, "the CPU's write is not put back to the old bytes");
        assert_eq!(le::u32(h.guest_slice(0x21000, 4), 0), 0xff00_0000, "the GPU's page is written back");

        // The next submit uploads the CPU's page 0 and nothing else.
        let up0 = h.gpu.telemetry.upload_bytes.load(Ordering::Relaxed);
        h.gem_submit(1, 6, q, 8, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert_eq!(h.gpu.telemetry.upload_bytes.load(Ordering::Relaxed) - up0, PAGE_SIZE);
        assert_eq!(le::u32(&dev.inner.lock().unwrap().allocs[&id].data, 0), 2);
        h.gpu.submit_fence(1, 1, 80).expect("submit_fence");
        h.gpu.waiter.flush_all();
    }

    #[test]
    fn unchanged_pages_are_neither_uploaded_nor_written_back() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_va, q, id) = ctx_with_target(&mut h);
        for (i, page) in [0x20000u64, 0x21000].iter().enumerate() {
            le::put_u32(h.guest_slice_mut(*page, 4), 0, 0x100 + i as u32);
        }
        let t = &h.gpu.telemetry;
        let submit = |h: &Harness, seq: u32, fence: u32| {
            h.gem_submit(1, seq, q, fence, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
            h.gpu.submit_fence(1, 1, u64::from(fence)).expect("submit_fence");
            h.gpu.waiter.flush_all();
        };
        submit(&h, 5, 7);
        let (up1, dl1) = (t.upload_bytes.load(Ordering::Relaxed), t.download_bytes.load(Ordering::Relaxed));
        assert!(up1 >= 8, "the first upload brings the guest's words");
        assert_eq!(dl1, 0, "nothing written by the GPU, nothing written back");

        // Nothing changed: the second submit copies nothing either way.
        submit(&h, 6, 8);
        assert_eq!(t.upload_bytes.load(Ordering::Relaxed), up1);
        assert_eq!(t.download_bytes.load(Ordering::Relaxed), 0);

        // The GPU changes one word: exactly its page comes back, and the next upload sends nothing.
        dev.set_on_submit(move |_, allocs| le::put_u32(&mut allocs.get_mut(&id).unwrap().data, 4100, 0xabcd));
        submit(&h, 7, 9);
        assert_eq!(le::u32(h.guest_slice(0x21004, 4), 0), 0xabcd);
        assert_eq!(t.upload_bytes.load(Ordering::Relaxed), up1);
        dev.inner.lock().unwrap().on_submit = None;
        submit(&h, 8, 10);
        assert_eq!(t.upload_bytes.load(Ordering::Relaxed), up1, "the GPU's own page is not sent back up");
    }

    #[test]
    fn kgsl_page_fault_lines_are_parsed_for_this_process_only() {
        let line = "3,4321,673394823,-;kgsl kgsl-3d0: |kgsl_iommu_fault_handler| GPU PAGE FAULT: addr = 71505A900 pid= 8498 name=xnuhost";
        assert!(contains_gpu_fault_marker(line.as_bytes()));
        assert!(!contains_gpu_fault_marker(b"4,100,12345,-;[QCT]pc : 0000000189cb6d14"));
        assert!(!contains_gpu_fault_marker(b""));
        assert!(!contains_gpu_fault_marker(b"GPU PAGE FAUL"));
        assert_eq!(parse_gpu_fault(line, 8498), Some(ParsedGpuFault { addr: 0x7_1505_a900, drawctxt: None }));
        assert_eq!(parse_gpu_fault(line, 1), None);
        assert_eq!(parse_gpu_fault("kgsl kgsl-3d0: ---- nearby memory ----", 8498), None);
        assert_eq!(gpu_fault_detail(line), "GPU PAGE FAULT: addr = 71505A900 pid= 8498 name=xnuhost");
        let long = format!(
            "3,1,2,-;GPU PAGE FAULT: addr = 1fc3cc9940 pid= 123 name=xnuhost ctx=4 ttbr0=abc {}",
            "X".repeat(220)
        );
        let trunc = gpu_fault_detail(&long);
        assert!(trunc.starts_with("GPU PAGE FAULT: addr = 1fc3cc9940") && trunc.len() == 200);
        assert_eq!(gpu_fault_detail("  plain detail\nsecond line  "), "plain detail");
    }

    #[test]
    fn kgsl_page_fault_lines_parse_drawctxt_when_present() {
        let with_dc =
            "3,1,2,-;kgsl kgsl-3d0: |kgsl_iommu_fault_handler| GPU PAGE FAULT: addr = 71505A900 pid= 8498 name=xnuhost drawctxt=5";
        assert_eq!(parse_gpu_fault(with_dc, 8498), Some(ParsedGpuFault { addr: 0x7_1505_a900, drawctxt: Some(5) }));

        let spaced =
            "3,1,2,-;kgsl kgsl-3d0: |kgsl_iommu_fault_handler| GPU PAGE FAULT: addr = 0x77A5A6000 pid= 8498 name=xnuhost drawctxt= 12 context=0";
        assert_eq!(parse_gpu_fault(spaced, 8498), Some(ParsedGpuFault { addr: 0x7_7a5a_6000, drawctxt: Some(12) }));

        let comma = "3,1,2,-;GPU PAGE FAULT: addr = 71505A900 pid= 8498 drawctxt=7, fault=1";
        assert_eq!(parse_gpu_fault(comma, 8498), Some(ParsedGpuFault { addr: 0x7_1505_a900, drawctxt: Some(7) }));
        assert_eq!(parse_gpu_fault(with_dc, 1), None);

        let invalid_dc = "3,1,2,-;GPU PAGE FAULT: addr = 71505A900 pid= 8498 drawctxt=-1";
        assert_eq!(parse_gpu_fault(invalid_dc, 8498), Some(ParsedGpuFault { addr: 0x7_1505_a900, drawctxt: None }));
    }

    #[test]
    fn kgsl_fault_followup_lines_are_recognised_and_sanitized() {
        assert!(is_kgsl_fault_followup("3,1,2,-;kgsl kgsl-3d0: FSYNR0 = 0x1"));
        assert!(!is_kgsl_fault_followup("3,1,2,-;kgsl: GPU PAGE FAULT: addr = 1"));
        assert!(!is_kgsl_fault_followup("3,1,2,-;[QCT]pc : 0"));
        assert_eq!(sanitize_kmsg_line("3,1,2,-;kgsl kgsl-3d0: block=SP\nextra"), "kgsl kgsl-3d0: block=SP");
        assert_eq!(sanitize_kmsg_line(&format!("a;{}", "X".repeat(300))).len(), 200);
    }

    #[test]
    fn a_gpu_page_fault_cuts_off_the_contexts_with_work_on_the_gpu() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let (_sh, _va, q) = ctx_with_cmd_bo(&mut h);
        h.gpu.ctx_create(2, gpu3d::CAPSET_DRM, b"idle").expect("ctx 2");

        // Context 1 has a submit on the GPU when the fault (outside every client's slice) is logged.
        h.gem_submit(1, 4, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");
        let what = note_gpu_fault(
            &mut h.gpu.st(),
            ParsedGpuFault { addr: 0x7_7a5a_6000, drawctxt: None },
            TEST_VA_START,
            256 << 20,
        );
        assert!(what.starts_with("slice 7 (no context)"), "{what}");
        assert!(what.contains("1 (test)") && !what.contains("idle"), "{what}");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        // Its next submit never reaches KGSL; context 2 (no work then) is untouched.
        let before = dev.inner.lock().unwrap().submits.len();
        h.gem_submit(1, 5, q, 8, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert_eq!(dev.inner.lock().unwrap().submits.len(), before);
        assert!(h.gpu.st().ctx[&2].gpu_fault.is_none());
    }

    #[test]
    fn a_gpu_page_fault_with_drawctxt_cuts_off_only_the_faulting_context() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        // Context 1 (innocent busy bystander) has an in-flight submit on q1.
        let (_sh1, _va1, q1) = ctx_with_cmd_bo(&mut h);
        h.gem_submit(1, 4, q1, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence ctx1");

        // Context 2 owns drawctxt q2 and a cmd BO in slice 1.
        let sh2 = h.open_ctx(2, 20);
        let va2 = h.get_param(2, sh2, 1, MSM_PARAM_VA_START);
        let q2 = h.submitqueue_new(2, sh2, 2);
        h.gem_new(2, 3, va2 + 0x10000, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                2,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x20000, 4096)],
            )
            .expect("create ctx2 cmd BO");

        // Fault occurs in slice 7 (no slice owner) on q2 while ctx 1 has work in flight.
        let what = note_gpu_fault(
            &mut h.gpu.st(),
            ParsedGpuFault { addr: 0x7_7a5a_6000, drawctxt: Some(q2) },
            TEST_VA_START,
            256 << 20,
        );
        assert!(what.contains(&format!("drawctxt {q2} (context 2 test)")), "{what}");
        assert!(what.contains("slice 7 (no context)"), "{what}");
        assert!(h.gpu.st().ctx[&1].gpu_fault.is_none(), "innocent busy ctx 1 must NOT be cut off");
        assert_eq!(h.gpu.st().ctx[&2].gpu_fault, Some(0x7_7a5a_6000));

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        let before = dev.inner.lock().unwrap().submits.len();
        h.gem_submit(1, 5, q1, 8, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 80).expect("submit_fence ctx1 after fault");
        h.gpu.waiter.flush_all();
        assert_eq!(dev.inner.lock().unwrap().submits.len(), before + 1, "ctx 1 must continue submitting");

        h.gem_submit(2, 4, q2, 9, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);
        assert_eq!(dev.inner.lock().unwrap().submits.len(), before + 1, "faulting ctx 2 must be refused");
    }

    #[test]
    fn guards_cover_known_fault_addresses_yield_to_bos_and_come_back() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, _va, q) = ctx_with_cmd_bo(&mut h);
        h.gpu.st().guards_on = true;
        h.gpu.reguard_known();
        let ranges = |h: &Harness| h.gpu.st().guards.iter().map(|g| (g.iova, g.mmapsize)).collect::<Vec<_>>();
        assert_eq!(ranges(&h), vec![(0x7_1500_0000, GUARD_BYTES), (0x7_7a50_0000, GUARD_BYTES)]);
        // The guard reads as zeros.
        let g = h.gpu.st().guards[1].clone();
        assert_eq!(dev.inner.lock().unwrap().allocs[&g.id].data[0x6000], 0);
        drop(g);

        // A client in slice 1 puts a BO over the first one: the BO gets the range.
        let sh2 = h.open_ctx(2, 20);
        let va2 = h.get_param(2, sh2, 1, MSM_PARAM_VA_START);
        assert_eq!(va2, 0x7_1000_0000);
        h.gem_new(2, 2, 0x7_1500_0000, 64 << 10, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                2,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                64 << 10,
                &[Entry::new(TEST_RAM_PHYS + 0x40000, 64 << 10)],
            )
            .expect("BO over a guard");
        assert_eq!(ranges(&h), vec![(0x7_7a50_0000, GUARD_BYTES)]);

        // The BO goes; before the GPU runs again the address is guarded again (a window beside nothing else).
        h.gpu.unref(21);
        h.gem_submit(1, 4, q, 7, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert_eq!(ranges(&h), vec![(0x7_7a50_0000, GUARD_BYTES), (0x7_1500_0000, GUARD_BYTES)]);
        h.gpu.submit_fence(1, 1, 70).expect("submit_fence");
        h.gpu.waiter.flush_all();
    }

    #[test]
    fn a_fault_gets_a_guard_in_a_window_free_of_bos() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, _q) = ctx_with_cmd_bo(&mut h);
        // The cmd BO sits at va + 0x10000: a fault one page above it gets a 64 KiB-or-smaller window, never the BO's.
        let guards = h.gpu.guards.clone();
        let got = guards.map(&mut h.gpu.st(), va + 0x11800).expect("guard");
        assert!(!ranges_overlap(got.0, got.1, va + 0x10000, 4096), "{got:x?}");
        assert!(ranges_overlap(got.0, got.1, va + 0x11800, 1));
        // Outside the SVM window: no guard.
        assert!(guards.map(&mut h.gpu.st(), 0x1000).is_none());
    }

    #[test]
    fn page_hash_avalanche_and_permutation_sensitivity() {
        for len in [0usize, 1, 7, 13, 63, 65, 4095, 4096] {
            let mut buf = vec![0u8; len];
            // SAFETY: `buf` is valid for reads of `len` bytes.
            let h0 = unsafe { page_hash(buf.as_ptr(), len) };
            assert_ne!(h0, 0, "hash must never be 0 for len={len}");
            if len > 0 {
                for &at in &[0usize, len / 3, (len * 2) / 3, len - 1] {
                    buf[at] ^= 0x01;
                    // SAFETY: `buf` is valid for reads of `len` bytes.
                    let h1 = unsafe { page_hash(buf.as_ptr(), len) };
                    assert_ne!(h1, 0);
                    assert_ne!(h1, h0, "bit flip missed at byte {at} for len={len}");
                    buf[at] ^= 0x01;
                }
            }
        }

        // Single-bit flips across all 4 NEON 16-byte stripes + tail, 8-byte lane swap, and 64-byte stripe swap.
        let mut page = vec![0u8; PAGE_SIZE as usize];
        // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
        let base = unsafe { page_hash(page.as_ptr(), page.len()) };
        for at in [0usize, 8, 16, 24, 32, 40, 48, 56, 64, 512, 1024, 4095] {
            page[at] ^= 0x40;
            // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
            assert_ne!(unsafe { page_hash(page.as_ptr(), page.len()) }, base, "bit flip at {at}");
            page[at] ^= 0x40;
        }

        page[0] = 0x11;
        page[8] = 0x22;
        // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
        let lane_a = unsafe { page_hash(page.as_ptr(), page.len()) };
        page.swap(0, 8);
        // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
        assert_ne!(unsafe { page_hash(page.as_ptr(), page.len()) }, lane_a, "8-byte lane swap must change hash");

        page[64] = 0x77;
        // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
        let stripe_a = unsafe { page_hash(page.as_ptr(), page.len()) };
        for k in 0..64 {
            page.swap(k, 64 + k);
        }
        // SAFETY: `page` is valid for reads of `PAGE_SIZE` bytes.
        assert_ne!(unsafe { page_hash(page.as_ptr(), page.len()) }, stripe_a, "64-byte stripe swap must change hash");
    }

    #[test]
    fn coalesce_entries_merges_adjacent_and_keeps_disjoint() {
        let entries = [
            Entry::new(0x8000_0000, 4096),
            Entry::new(0x8000_1000, 4096),
            Entry::new(0x8000_2000, 8192),
            Entry::new(0x8001_0000, 4096),
            Entry::new(0x8001_1000, 0xffff_f000),
            Entry::new(0x9001_0000, 4096),
        ];
        let merged = coalesce_entries(&entries);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].addr, 0x8000_0000);
        assert_eq!(merged[0].length, 16384);
        assert_eq!(merged[1].addr, 0x8001_0000);
        assert_eq!(merged[1].length, 4096);
        assert_eq!(merged[2].addr, 0x8001_1000);
        assert_eq!(merged[2].length, 0xffff_f000);
        assert_eq!(merged[3].addr, 0x9001_0000);
        assert_eq!(merged[3].length, 4096);
    }

    #[test]
    fn mmap_svm_retries_on_enomem_and_recovers() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, _q) = ctx_with_cmd_bo(&mut h);
        dev.mmap_enomem_count.store(1, Ordering::SeqCst);

        h.gem_new(1, 5, va + 0x30000, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x30000, 4096)],
            )
            .expect("create_blob must retry and succeed after transient ENOMEM");
        assert_eq!(dev.mmap_enomem_count.load(Ordering::SeqCst), 0);
        assert!(h.gpu.st().ctx[&1].unbacked.is_empty());
    }

    #[test]
    fn create_blob_reusing_superseded_active_iova_evicts_and_maps() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh = h.open_ctx(1, 10);
        let va = h.get_param(1, sh, 1, MSM_PARAM_VA_START);
        let q = h.submitqueue_new(1, sh, 2);

        let reused_va = va + 0x40000;
        h.gem_new(1, 3, reused_va, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                20,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x40000, 4096)],
            )
            .expect("create BO 20");

        // Submit BO 20 and leave it attached in `c.objects` without calling `unref(20)`.
        h.gem_submit(1, 4, q, 1, &[(MSM_SUBMIT_BO_READ, 20)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 10).expect("submit_fence 10");

        // Recycle the same IOVA for BO 21 before Droid-VM's deferred RESOURCE_UNREF for BO 20 arrives.
        h.gem_new(1, 5, reused_va, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x50000, 4096)],
            )
            .expect("create_blob reusing superseded active IOVA must evict and succeed");

        {
            let st = h.gpu.st();
            let c = &st.ctx[&1];
            assert!(c.objects[&21].svm.is_some());
            assert!(c.objects[&20].svm.is_none());
            assert_eq!(c.objects[&20].iova, 0);
            assert!(c.unbacked.is_empty());
        }

        h.gpu.unref(20);
        h.gem_submit(1, 6, q, 2, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 20).expect("submit_fence 20");
        h.gpu.waiter.flush_all();
        assert_eq!(dev.inner.lock().unwrap().submits.len(), 2);
        assert!(!h.gpu.st().ctx[&1].objects.contains_key(&20));
        assert_eq!(h.gpu.live_bytes.load(Ordering::Relaxed), 4096);
    }

    #[test]
    fn two_contexts_importing_same_guest_pages_mark_shared_and_flush() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        let sh1 = h.open_ctx(1, 10);
        let sh2 = h.open_ctx(2, 20);
        let va1 = h.get_param(1, sh1, 1, MSM_PARAM_VA_START);
        let va2 = h.get_param(2, sh2, 1, MSM_PARAM_VA_START);
        let q1 = h.submitqueue_new(1, sh1, 2);
        let q2 = h.submitqueue_new(2, sh2, 2);

        let shared_off = 0x40000u64;
        h.gem_new(1, 3, va1 + 0x20000, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + shared_off, 4096)],
            )
            .expect("ctx1 import");
        assert!(!h.gpu.st().res[&11].shared, "single-context BO starts non-shared");

        // Context 2 imports the exact same guest pages as a distinct resource ID.
        h.gem_new(2, 3, va2 + 0x30000, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                2,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + shared_off, 4096)],
            )
            .expect("ctx2 import");
        {
            let st = h.gpu.st();
            assert!(st.res[&11].shared, "existing overlapping BO must be marked shared");
            assert!(st.res[&21].shared, "new overlapping BO must be marked shared");
        }

        // Context 1 renders `0xcafe_babe` into res 11 without submitting its fence yet (`pending_ring` busy).
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get_mut(&cmds[0].id).expect("ctx1 surf");
            le::put_u32(&mut alloc.data, 0, 0xcafe_babe);
        });
        h.gem_submit(1, 4, q1, 1, &[(MSM_SUBMIT_BO_WRITE, 11)], &[(0, 0, 16)]);
        assert_eq!(le::u32(h.guest_slice(shared_off, 4), 0), 0, "parked submit has not downloaded yet");

        // Context 2 immediately submits reading res 21; must flush ctx 1 first and upload `0xcafe_babe` to res 21!
        let ctx2_saw_pixel = Arc::new(AtomicBool::new(false));
        let flag = ctx2_saw_pixel.clone();
        dev.set_on_submit(move |cmds, allocs| {
            let alloc = allocs.get(&cmds[0].id).expect("ctx2 surf");
            if le::u32(&alloc.data, 0) == 0xcafe_babe {
                flag.store(true, Ordering::SeqCst);
            }
        });
        h.gem_submit(2, 4, q2, 1, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);
        h.gpu.submit_fence(2, 1, 2).expect("fence ctx2");
        h.gpu.waiter.flush_all();

        assert!(h.gpu.st().ctx[&1].pending_ring.is_empty(), "ctx 2 submit must flush ctx 1");
        assert!(ctx2_saw_pixel.load(Ordering::SeqCst), "ctx 2 must observe pixels written by ctx 1");
        assert_eq!(le::u32(h.guest_slice(shared_off, 4), 0), 0xcafe_babe);
    }

    #[test]
    fn lazy_map_after_gpu_write_downloads_svm_to_guest_before_returning() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);

        // Create an initially unmapped BO (flags = 0 -> bo.mappable == false), plus a second one for parked test.
        let off12 = 0x20000u64;
        h.gem_new(1, 4, va + 0x20000, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(1, 12, gpu3d::BLOB_HOST3D_GUEST, 0, 2, 4096, &[Entry::new(TEST_RAM_PHYS + off12, 4096)])
            .expect("create unmapped BO 12");
        let id12 = h.gpu.st().ctx[&1].objects[&12].svm.as_ref().unwrap().id;
        assert!(!h.gpu.st().ctx[&1].objects[&12].mappable);

        // GPU writes `0xfeed_face` into BO 12 while `mappable == false`; retire does NOT download yet.
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id12).unwrap().data, 0, 0xfeed_face);
        });
        h.gem_submit(1, 5, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 10).expect("submit_fence 10");
        h.gpu.waiter.flush_all();
        assert_eq!(le::u32(h.guest_slice(off12, 4), 0), 0, "unmapped BO must not download on retire");
        assert!(h.gpu.st().ctx[&1].objects[&12].submitted_unmapped);

        // Lazy `GEM_SET_NAME("map\0")` must download `0xfeed_face` to guest RAM before returning.
        h.gem_set_name(1, 6, 12, b"map\0");
        assert!(h.gpu.st().ctx[&1].objects[&12].mappable);
        assert!(!h.gpu.st().ctx[&1].objects[&12].submitted_unmapped);
        assert_eq!(le::u32(h.guest_slice(off12, 4), 0), 0xfeed_face);

        // Next submit must preserve `0xfeed_face` (not overwrite SVM with zeroes).
        let saw_after_map = Arc::new(AtomicU32::new(0));
        let flag = saw_after_map.clone();
        dev.set_on_submit(move |_, allocs| {
            flag.store(le::u32(&allocs[&id12].data, 0), Ordering::SeqCst);
        });
        h.gem_submit(1, 7, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 20).expect("submit_fence 20");
        h.gpu.waiter.flush_all();
        assert_eq!(saw_after_map.load(Ordering::SeqCst), 0xfeed_face);

        // Also verify `GEM_SET_NAME("map\0")` flushes a parked in-flight submit before downloading.
        let off13 = 0x30000u64;
        h.gem_new(1, 8, va + 0x30000, 4096, MSM_BO_CACHED_COHERENT, 3);
        h.gpu
            .create_blob(1, 13, gpu3d::BLOB_HOST3D_GUEST, 0, 3, 4096, &[Entry::new(TEST_RAM_PHYS + off13, 4096)])
            .expect("create unmapped BO 13");
        let id13 = h.gpu.st().ctx[&1].objects[&13].svm.as_ref().unwrap().id;
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id13).unwrap().data, 0, 0x1234_5678);
        });
        h.gem_submit(1, 9, q, 3, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gem_set_name(1, 10, 13, b"map\0");
        assert!(h.gpu.st().ctx[&1].pending_ring.is_empty());
        assert_eq!(le::u32(h.guest_slice(off13, 4), 0), 0x1234_5678);
    }

    fn pkt4(reg: u32, n: u32) -> u32 {
        CP_TYPE4_PKT | (n & 0x7f) | ((reg & 0x3_ffff) << 8)
    }

    fn pkt7(op: u32, n: u32) -> u32 {
        CP_TYPE7_PKT | (n & 0x3fff) | ((op & 0x7f) << 16)
    }

    fn write_words(buf: &mut [u8], words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            le::put_u32(buf, i * 4, w);
        }
    }

    #[test]
    fn pm4_narrows_imported_host_bos_and_picks_up_delayed_cpu_writes() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);

        // BO 12: unreferenced imported_host BO (must be skipped by PM4 narrowing).
        // BO 13: referenced imported_host BO via bindless TEX_MEMOBJ with DEPTH bits in hi dword.
        // BO 14: non-imported descriptor table ("map").
        // BO 15: non-imported DrawState BO ("map").
        // BO 16: non-imported IB2 BO ("map").
        // BO 17: delayed imported_host BO (unused in submit 1, referenced via RB_A2D_DEST in submit 2).
        let defs = [
            (12u32, 0x20000u64, gpu3d::BLOB_FLAG_MAPPABLE, false),
            (13, 0x30000, gpu3d::BLOB_FLAG_MAPPABLE, false),
            (14, 0x40000, 0, true),
            (15, 0x50000, 0, true),
            (16, 0x60000, 0, true),
            (17, 0x70000, gpu3d::BLOB_FLAG_MAPPABLE, false),
        ];
        for (idx, &(res, off, flags, do_map)) in defs.iter().enumerate() {
            let blob_id = (idx + 2) as u32;
            h.gem_new(1, 10 + blob_id, va + off, 4096, MSM_BO_CACHED_COHERENT, blob_id);
            h.gpu
                .create_blob(
                    1,
                    res,
                    gpu3d::BLOB_HOST3D_GUEST,
                    flags,
                    blob_id as u64,
                    4096,
                    &[Entry::new(TEST_RAM_PHYS + off, 4096)],
                )
                .expect("create bo");
            if do_map {
                h.gem_set_name(1, 20 + blob_id, res, b"map\0");
            }
        }

        // Write sentinel values into all 3 imported_host BOs in guest RAM.
        le::put_u32(h.guest_slice_mut(0x20000, 4), 0, 0x1111_2222);
        le::put_u32(h.guest_slice_mut(0x30000, 4), 0, 0xaaaa_bbbb);
        le::put_u32(h.guest_slice_mut(0x70000, 4), 0, 0x4444_5555);

        let bo13_iova = va + 0x30000;
        let desc_iova = va + 0x40000;
        let ds_iova = va + 0x50000;
        let ib2_iova = va + 0x60000;
        let bo17_iova = va + 0x70000;

        // BO 14 (descriptor table): TEX_MEMOBJ_4/5 at dwords 4..=5 pointing to BO 13 with non-zero DEPTH bits.
        let mut desc_words = [0u32; 8];
        desc_words[4] = bo13_iova as u32;
        desc_words[5] = ((bo13_iova >> 32) as u32) | (0x55 << 17);
        write_words(h.guest_slice_mut(0x40000, 32), &desc_words);

        // BO 15 (DrawState): Type-4 SP_GFX_BINDLESS_BASE[0] (0xab0a) pointing to descriptor table BO 14.
        let ds_words = [pkt4(0xab0a, 2), (desc_iova as u32) | 1, (desc_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x50000, ds_words.len() * 4), &ds_words);

        // BO 16 (IB2): CP_SET_DRAW_STATE calling DrawState BO 15.
        let ib2_words = [pkt7(CP_SET_DRAW_STATE, 3), ds_words.len() as u32, ds_iova as u32, (ds_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x60000, ib2_words.len() * 4), &ib2_words);

        // cmd_bo (res 11, off 0x10000): CP_INDIRECT_BUFFER to IB2 BO 16.
        let ib1_words = [pkt7(CP_INDIRECT_BUFFER, 3), ib2_iova as u32, (ib2_iova >> 32) as u32, ib2_words.len() as u32];
        write_words(h.guest_slice_mut(0x10000, ib1_words.len() * 4), &ib1_words);

        let id12 = h.gpu.st().ctx[&1].objects[&12].svm.as_ref().unwrap().id;
        let id13 = h.gpu.st().ctx[&1].objects[&13].svm.as_ref().unwrap().id;
        let id17 = h.gpu.st().ctx[&1].objects[&17].svm.as_ref().unwrap().id;

        let seen = Arc::new(Mutex::new((0u32, 0u32, 0u32)));
        let seen1 = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            *seen1.lock().unwrap() =
                (le::u32(&allocs[&id12].data, 0), le::u32(&allocs[&id13].data, 0), le::u32(&allocs[&id17].data, 0));
        });

        h.gem_submit(1, 30, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_words.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("submit_fence 1");
        h.gpu.waiter.flush_all();

        let (v12, v13, v17) = *seen.lock().unwrap();
        assert_eq!(v12, 0, "unreferenced imported_host BO 12 must NOT be uploaded");
        assert_eq!(v13, 0xaaaa_bbbb, "bindless-referenced imported_host BO 13 must be uploaded");
        assert_eq!(v17, 0, "unreferenced imported_host BO 17 must NOT be uploaded in submit 1");
        assert_eq!(h.gpu.telemetry.pm4_submits.load(Ordering::Relaxed), 1);
        assert_eq!(h.gpu.telemetry.pm4_fallbacks.load(Ordering::Relaxed), 0);

        // Delayed CPU write in BO 17, then submit 2 adds Type-4 0x8c18 (RB_A2D_DEST_BUFFER_BASE) in IB2 referencing BO 17.
        le::put_u32(h.guest_slice_mut(0x70000, 4), 0, 0x6666_7777);
        let ib2_phase2 = [pkt4(0x8c18, 2), bo17_iova as u32, (bo17_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x60000, ib2_phase2.len() * 4), &ib2_phase2);
        let ib1_phase2 =
            [pkt7(CP_INDIRECT_BUFFER, 3), ib2_iova as u32, (ib2_iova >> 32) as u32, ib2_phase2.len() as u32];
        write_words(h.guest_slice_mut(0x10000, ib1_phase2.len() * 4), &ib1_phase2);

        let seen17 = Arc::new(AtomicU32::new(0));
        let seen17_c = seen17.clone();
        dev.set_on_submit(move |_, allocs| {
            seen17_c.store(le::u32(&allocs[&id17].data, 0), Ordering::SeqCst);
            le::put_u32(&mut allocs.get_mut(&id17).unwrap().data, 0, 0x8888_9999);
        });

        h.gem_submit(1, 31, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_phase2.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 2).expect("submit_fence 2");
        h.gpu.waiter.flush_all();

        assert_eq!(seen17.load(Ordering::SeqCst), 0x6666_7777, "delayed CPU write must upload once referenced");
        assert_eq!(le::u32(h.guest_slice(0x70000, 4), 0), 0x8888_9999, "GPU write to BO 17 must download");
    }

    #[test]
    fn pm4_malformed_packet_falls_back_to_all_imported_host_bos() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);

        let off12 = 0x20000u64;
        h.gem_new(1, 4, va + off12, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                1,
                12,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + off12, 4096)],
            )
            .expect("create BO 12");
        le::put_u32(h.guest_slice_mut(off12, 4), 0, 0xaaaa_1234);
        // Invalid top nibble (neither Type-4 nor Type-7) triggers safe fallback.
        le::put_u32(h.guest_slice_mut(0x10000, 4), 0, 0xdead_beef);

        let id12 = h.gpu.st().ctx[&1].objects[&12].svm.as_ref().unwrap().id;
        let saw = Arc::new(AtomicU32::new(0));
        let saw_c = saw.clone();
        dev.set_on_submit(move |_, allocs| {
            saw_c.store(le::u32(&allocs[&id12].data, 0), Ordering::SeqCst);
        });

        h.gem_submit(1, 5, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("submit_fence 1");
        h.gpu.waiter.flush_all();

        assert_eq!(saw.load(Ordering::SeqCst), 0xaaaa_1234);
        assert_eq!(h.gpu.telemetry.pm4_fallbacks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shared_group_flush_ignores_unrelated_busy_context() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());

        // Ctx 1 & Ctx 2 share group A (guest off 0x30000); Ctx 3 & Ctx 4 share unrelated group B (0x60000).
        let s1 = h.open_ctx(1, 10);
        let q1 = h.submitqueue_new(1, s1, 1);
        let va1 = h.get_param(1, s1, 2, MSM_PARAM_VA_START);

        let s2 = h.open_ctx(2, 20);
        let q2 = h.submitqueue_new(2, s2, 1);
        let va2 = h.get_param(2, s2, 2, MSM_PARAM_VA_START);

        let s3 = h.open_ctx(3, 30);
        let q3 = h.submitqueue_new(3, s3, 1);
        let va3 = h.get_param(3, s3, 2, MSM_PARAM_VA_START);

        let s4 = h.open_ctx(4, 40);
        let _q4 = h.submitqueue_new(4, s4, 1);
        let va4 = h.get_param(4, s4, 2, MSM_PARAM_VA_START);

        // Give each context a cmd BO and overlapping group BOs.
        let setup_cmd = |ctx: u32, res: u32, va: u64, off: u64| {
            h.gem_new(ctx, 10, va, 4096, MSM_BO_CACHED_COHERENT, 1);
            h.gpu
                .create_blob(
                    ctx,
                    res,
                    gpu3d::BLOB_HOST3D_GUEST,
                    gpu3d::BLOB_FLAG_MAPPABLE,
                    1,
                    4096,
                    &[Entry::new(TEST_RAM_PHYS + off, 4096)],
                )
                .expect("cmd bo");
        };
        setup_cmd(1, 11, va1, 0x10000);
        setup_cmd(2, 21, va2, 0x20000);
        setup_cmd(3, 31, va3, 0x40000);
        setup_cmd(4, 41, va4, 0x50000);

        let setup_shared = |ctx: u32, res: u32, va_off: u64, ram_off: u64| {
            h.gem_new(ctx, 11, va_off, 4096, MSM_BO_CACHED_COHERENT, 2);
            h.gpu
                .create_blob(
                    ctx,
                    res,
                    gpu3d::BLOB_HOST3D_GUEST,
                    gpu3d::BLOB_FLAG_MAPPABLE,
                    2,
                    4096,
                    &[Entry::new(TEST_RAM_PHYS + ram_off, 4096)],
                )
                .expect("shared bo");
        };
        setup_shared(1, 12, va1 + 0x10000, 0x30000);
        setup_shared(2, 22, va2 + 0x10000, 0x30000);
        setup_shared(3, 32, va3 + 0x10000, 0x60000);
        setup_shared(4, 42, va4 + 0x10000, 0x60000);

        // Verify disjoint shared groups were assigned.
        {
            let st = h.gpu.st();
            assert_ne!(st.res[&12].shared_group, 0);
            assert_eq!(st.res[&12].shared_group, st.res[&22].shared_group);
            assert_ne!(st.res[&32].shared_group, 0);
            assert_eq!(st.res[&32].shared_group, st.res[&42].shared_group);
            assert_ne!(st.res[&12].shared_group, st.res[&32].shared_group);
        }

        // Gate ONLY q3 so Waiter holds ctx 3 in flight while gate is closed.
        dev.gate_ctxt.store(q3, Ordering::SeqCst);
        h.gem_submit(3, 20, q3, 1, &[(MSM_SUBMIT_BO_READ, 31)], &[(0, 0, 16)]);
        h.gpu.submit_fence(3, 1, 1).expect("ctx 3 submit_fence");

        // Now ctx 1 submits work on group A WHILE ctx 3 (group B) is blocked on `gate`.
        // Peer-scoped flush must NOT touch ctx 3 or hang on `gate`.
        h.gem_submit(1, 20, q1, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        assert!(h.gpu.waiter.pending() >= 1, "ctx 3 must still be gated");
        assert!(!*gate.0.lock().unwrap(), "gate still closed during ctx 1 submit");
        {
            let inner = dev.inner.lock().unwrap();
            assert!(inner.submits.iter().any(|&(q, _, _)| q == q1));
        }

        // Release gate and drain ctx 3 and ctx 1.
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        // Now verify same-group peer flushing: ctx 2 parks a GPU write into group A (0x30000),
        // then ctx 1 submits and must flush ctx 2 first to see `0x7777_8888`.
        let id1_grp = h.gpu.st().ctx[&1].objects[&12].svm.as_ref().unwrap().id;
        let id2_grp = h.gpu.st().ctx[&2].objects[&22].svm.as_ref().unwrap().id;
        dev.set_on_submit(move |cmds, allocs| {
            let cmd_id = cmds[0].id;
            if let Some(a) = allocs.get_mut(&id2_grp) {
                if cmd_id != id1_grp {
                    le::put_u32(&mut a.data, 0, 0x7777_8888);
                }
            }
        });
        h.gem_submit(2, 21, q2, 1, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);

        let saw_from_ctx1 = Arc::new(AtomicU32::new(0));
        let saw_c = saw_from_ctx1.clone();
        // Keep invalid PM4 so both group-A BOs remain in scope; ctx 2 write happens on ctx 2 above, now check ctx 1.
        dev.set_on_submit(move |_, allocs| {
            saw_c.store(le::u32(&allocs[&id1_grp].data, 0), Ordering::SeqCst);
        });
        // Flush ctx 2 via ctx 1's submit (parked submit on ctx 2 uses wait_retired -> records wait on q2).
        h.gem_submit(1, 21, q1, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 2).expect("ctx 1 fence 2");
        h.gpu.waiter.flush_all();

        assert_eq!(saw_from_ctx1.load(Ordering::SeqCst), 0x7777_8888, "ctx 1 must observe ctx 2's flushed write");
        assert!(dev.inner.lock().unwrap().waited_ctxts.contains(&q2));
        let _ = q1;
    }

    #[test]
    fn kgsl_svm_priority_and_pwr_constraint_boost_and_step_down() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        let sh_bb = h.open_ctx_named(1, 10, b"xnu:backboardd");
        let q_bb = h.submitqueue_new(1, sh_bb, 1);
        let va_bb = h.get_param(1, sh_bb, 2, MSM_PARAM_VA_START);
        h.gem_new(1, 3, va_bb, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x10000, 4096)],
            )
            .expect("bb cmd bo");

        let sh_bg = h.open_ctx_named(2, 20, b"xnu:photoanalysisd");
        let q_bg = h.submitqueue_new(2, sh_bg, 1);

        {
            let inner = dev.inner.lock().unwrap();
            let f_bb = inner.drawctxt_flags[&q_bb];
            let f_bg = inner.drawctxt_flags[&q_bg];
            assert_ne!(f_bb & KGSL_CONTEXT_PWR_CONSTRAINT, 0);
            assert_eq!((f_bb & KGSL_CONTEXT_PRIORITY_MASK) >> KGSL_CONTEXT_PRIORITY_SHIFT, 4);
            assert_ne!(f_bg & KGSL_CONTEXT_PWR_CONSTRAINT, 0);
            assert_eq!((f_bg & KGSL_CONTEXT_PRIORITY_MASK) >> KGSL_CONTEXT_PRIORITY_SHIFT, 8);
        }

        // Prime a governor overrun + down_frames=1 so frame 1 boosts Top (`true`) and retires fast -> steps down (`false`).
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.gov_us = 50_000;
            ctrl.pol.down_frames = 1;
            ctrl.pol.down_need = 1;
        }
        h.gem_submit(1, 4, q_bb, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        let constraints = dev.inner.lock().unwrap().pwr_constraints.clone();
        assert!(constraints.contains(&(q_bb, true)), "missing Top boost constraint on {constraints:?}");
        assert!(constraints.contains(&(q_bb, false)), "missing step-down release constraint on {constraints:?}");
    }

    #[allow(clippy::too_many_arguments)]
    fn create_test_bo(
        h: &mut Harness,
        ctx: u32,
        seq: &mut u32,
        res: u32,
        blob_id: u32,
        iova: u64,
        ram_off: u64,
        size: u64,
        flags: u32,
        map: bool,
    ) -> u32 {
        *seq += 1;
        h.gem_new(ctx, *seq, iova, size, MSM_BO_CACHED_COHERENT, blob_id);
        h.gpu
            .create_blob(
                ctx,
                res,
                gpu3d::BLOB_HOST3D_GUEST,
                flags,
                u64::from(blob_id),
                size,
                &[Entry::new(TEST_RAM_PHYS + ram_off, size as u32)],
            )
            .expect("create test BO");
        if map {
            *seq += 1;
            h.gem_set_name(ctx, *seq, res, b"map\0");
        }
        h.gpu.st().ctx[&ctx].objects[&res].svm.as_ref().unwrap().id
    }

    #[test]
    fn pm4_keeps_all_own_task_bos_coherent_and_narrows_only_imported_host() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // Both small and large unreferenced own-task "map" BOs must always sync unconditionally (metal2vulkan-runtime
        // suballocates UBOs / Argument Buffers from 4 MiB pools with 64-bit BDA pointers).
        let id_small = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 64 << 10, 0, true);
        let id_big_own = create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x10_0000, 0x10_0000, 512 << 10, 0, true);
        // Unreferenced imported_host BO: skipped by PM4 narrowing.
        let id_imp_skip = create_test_bo(
            &mut h,
            1,
            &mut seq,
            14,
            4,
            va + 0x20_0000,
            0x20_0000,
            512 << 10,
            gpu3d::BLOB_FLAG_MAPPABLE,
            false,
        );

        le::put_u32(h.guest_slice_mut(0x2_0000, 4), 0, 0x1111_1111);
        le::put_u32(h.guest_slice_mut(0x10_0000, 4), 0, 0x2222_2222);
        le::put_u32(h.guest_slice_mut(0x20_0000, 4), 0, 0x3333_3333);

        // Reference an unrelated address inside id_small so PM4 walk succeeds cleanly while id_big_own & id_imp_skip
        // remain unreferenced by IB1.
        let used_iova = va + 0x2_0000;
        let ib1 = [pkt4(0xa010, 2), used_iova as u32, (used_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x1_0000, ib1.len() * 4), &ib1);

        let seen = Arc::new(Mutex::new((0u32, 0u32, 0u32)));
        let seen_c = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            *seen_c.lock().unwrap() = (
                le::u32(&allocs[&id_small].data, 0),
                le::u32(&allocs[&id_big_own].data, 0),
                le::u32(&allocs[&id_imp_skip].data, 0),
            );
        });

        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        let (v_small, v_big_own, v_imp_skip) = *seen.lock().unwrap();
        assert_eq!(v_small, 0x1111_1111, "small own-task BO must sync unconditionally");
        assert_eq!(v_big_own, 0x2222_2222, "large unreferenced own-task BO must ALSO stay coherent");
        assert_eq!(v_imp_skip, 0, "unreferenced imported_host BO must be skipped by PM4 narrowing");
        assert_eq!(h.gpu.telemetry.pm4_fallbacks.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn pm4_read_only_vs_written_skips_download_for_sampled_surfaces_and_honors_uav_and_compute() {
        let dev = MockKgsl::with_gpu_id(730);
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        let id_a =
            create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, false);
        let id_b =
            create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x3_0000, 0x3_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, false);
        let _id_desc = create_test_bo(&mut h, 1, &mut seq, 14, 4, va + 0x4_0000, 0x4_0000, 4096, 0, true);

        let a_iova = va + 0x2_0000;
        let b_iova = va + 0x3_0000;
        let desc_iova = va + 0x4_0000;

        // Descriptor table (set 0) references BO A at TEX_MEMOBJ dw[4..=5].
        let mut desc = [0u32; 8];
        desc[4] = a_iova as u32;
        desc[5] = (a_iova >> 32) as u32;
        write_words(h.guest_slice_mut(0x4_0000, desc.len() * 4), &desc);

        // Phase A: CP_CONTEXT_REG_BUNCH emits SP_PS_CONFIG (0xab04) with UAV=0, SP_GFX_BINDLESS_BASE[0] -> BO A, RB_MRT[0] -> BO B.
        le::put_u32(h.guest_slice_mut(0x2_0000, 4), 0, 0xaaaa_0001);
        let ib_a = [
            pkt7(CP_CONTEXT_REG_BUNCH, 10),
            0xab04,
            1 << 8, // ENABLED=1, BINDLESS_UAV=0, NUAV=0
            0xab0a,
            desc_iova as u32,
            0xab0b,
            (desc_iova >> 32) as u32,
            0x8825,
            b_iova as u32,
            0x8826,
            (b_iova >> 32) as u32,
        ];
        write_words(h.guest_slice_mut(0x1_0000, ib_a.len() * 4), &ib_a);
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id_a).unwrap().data, 0, 0xdead_a001);
            le::put_u32(&mut allocs.get_mut(&id_b).unwrap().data, 0, 0xb00b_0001);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib_a.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        assert_eq!(le::u32(h.guest_slice(0x2_0000, 4), 0), 0xaaaa_0001, "sampled BO A (UAV=0) must NOT download");
        assert_eq!(le::u32(h.guest_slice(0x3_0000, 4), 0), 0xb00b_0001, "RB_MRT BO B must download");

        // Phase B: SP_PS_CONFIG (0xab04) with BINDLESS_UAV (bit 2) MUST download BO A.
        let ib_b = [
            pkt7(CP_CONTEXT_REG_BUNCH, 6),
            0xab04,
            (1 << 8) | (1 << 2),
            0xab0a,
            desc_iova as u32,
            0xab0b,
            (desc_iova >> 32) as u32,
        ];
        write_words(h.guest_slice_mut(0x1_0000, ib_b.len() * 4), &ib_b);
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id_a).unwrap().data, 0, 0xfeed_a002);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib_b.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(le::u32(h.guest_slice(0x2_0000, 4), 0), 0xfeed_a002, "BINDLESS_UAV=1 must download BO A");

        // Phase C: Compute SP_CS_BINDLESS_BASE[0] (0xa9e8) + CP_EXEC_CS MUST download BO A even after UAV=0 gfx state.
        let ib_c = [
            pkt4(0xab04, 1),
            1 << 8,
            pkt4(0xa9e8, 2),
            desc_iova as u32,
            (desc_iova >> 32) as u32,
            pkt7(CP_EXEC_CS, 4),
            0,
            1,
            1,
            1,
        ];
        write_words(h.guest_slice_mut(0x1_0000, ib_c.len() * 4), &ib_c);
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id_a).unwrap().data, 0, 0xc0de_a003);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 3, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib_c.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 3).expect("fence 3");
        h.gpu.waiter.flush_all();
        assert_eq!(le::u32(h.guest_slice(0x2_0000, 4), 0), 0xc0de_a003, "compute bindless BO A must download");
    }

    #[test]
    fn pm4_load_state6_exact_length_and_merged_desc_spans_avoid_fallback() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // Large cmd BO (32 KiB) so 20 draws fit cleanly.
        let _id_ib = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 32 << 10, 0, true);
        // 128 KiB descriptor pool BO containing 12 sets at 1 KiB spacing + 256-byte UBO/shader tables.
        let _id_pool = create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x4_0000, 0x4_0000, 128 << 10, 0, true);
        let id_used = create_test_bo(
            &mut h,
            1,
            &mut seq,
            14,
            4,
            va + 0x10_0000,
            0x10_0000,
            4096,
            gpu3d::BLOB_FLAG_MAPPABLE,
            false,
        );
        let id_stale = create_test_bo(
            &mut h,
            1,
            &mut seq,
            15,
            5,
            va + 0x11_0000,
            0x11_0000,
            4096,
            gpu3d::BLOB_FLAG_MAPPABLE,
            false,
        );

        le::put_u32(h.guest_slice_mut(0x10_0000, 4), 0, 0x7777_0001);
        le::put_u32(h.guest_slice_mut(0x11_0000, 4), 0, 0x8888_0002);

        let pool_iova = va + 0x4_0000;
        let used_iova = va + 0x10_0000;
        let stale_iova = va + 0x11_0000;

        // Place valid descriptor referencing `id_used` at pool+0x10, and stale descriptor referencing `id_stale` at pool+0x5000 (20 KiB past set 0!).
        let pool_slice = h.guest_slice_mut(0x4_0000, 128 << 10);
        le::put_u32(pool_slice, 0x10, used_iova as u32);
        le::put_u32(pool_slice, 0x14, (used_iova >> 32) as u32);
        le::put_u32(pool_slice, 0x5000, stale_iova as u32);
        le::put_u32(pool_slice, 0x5004, (stale_iova >> 32) as u32);

        let mut ib_words = Vec::new();
        // 12 overlapping SP_GFX_BINDLESS_BASE[0] sets in 1 KiB steps (0x0 .. 0x2c00 -> all strictly < 0x5000 even with 16 KiB window at 0x0, wait: 0x2c00 + 16 KiB = 0x6c00!).
        // Use 64-byte spacing across 12 sets (0x0 .. 0x2c0) plus 20 CP_LOAD_STATE6_FRAG loads so total span stays < 16.7 KiB (< 20 KiB stale offset).
        for idx in 0..12u64 {
            let sva = pool_iova + idx * 64;
            ib_words.extend_from_slice(&[pkt4(0xab0a, 2), sva as u32, (sva >> 32) as u32]);
        }
        for _ in 0..20u32 {
            // ST6_SHADER (skipped)
            let sh_va = pool_iova + 0x400;
            let h_sh = (2 << 16) | (0xc << 18) | (16 << 22);
            ib_words.extend_from_slice(&[pkt7(CP_LOAD_STATE6_FRAG, 3), h_sh, sh_va as u32, (sh_va >> 32) as u32]);
            // ST6_UBO (1 unit = 8 B)
            let ubo_va = pool_iova + 0x500;
            let h_ubo = (2 << 14) | (2 << 16) | (0x4 << 18) | (1 << 22);
            ib_words.extend_from_slice(&[pkt7(CP_LOAD_STATE6_FRAG, 3), h_ubo, ubo_va as u32, (ubo_va >> 32) as u32]);
        }
        write_words(h.guest_slice_mut(0x2_0000, ib_words.len() * 4), &ib_words);

        let seen = Arc::new(Mutex::new((0u32, 0u32)));
        let seen_c = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            *seen_c.lock().unwrap() = (le::u32(&allocs[&id_used].data, 0), le::u32(&allocs[&id_stale].data, 0));
        });

        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 12)], &[(0, 0, (ib_words.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        let (v_used, v_stale) = *seen.lock().unwrap();
        assert_eq!(h.gpu.telemetry.pm4_fallbacks.load(Ordering::Relaxed), 0, "merged spans must not trigger fallback");
        assert_eq!(h.gpu.telemetry.pm4_submits.load(Ordering::Relaxed), 1);
        assert_eq!(v_used, 0x7777_0001);
        assert_eq!(v_stale, 0, "stale descriptor 20 KiB past bound set 0 must not be pulled in");
    }

    #[test]
    fn pm4_cp_set_amble_tracks_sticky_context_bos() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        let _id_amble = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 4096, 0, true);
        let id_sticky = create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x10_0000, 0x10_0000, 512 << 10, 0, true);
        let amble_iova = va + 0x2_0000;
        let sticky_iova = va + 0x10_0000;

        // Amble IB references the large > 256 KiB sticky BO via VFD_VERTEX_BUFFER[0].BASE (0xa010).
        let amble_words = [pkt4(0xa010, 2), sticky_iova as u32, (sticky_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x2_0000, amble_words.len() * 4), &amble_words);

        // Submit 1 emits CP_SET_AMBLE pointing to amble IB.
        le::put_u32(h.guest_slice_mut(0x10_0000, 4), 0, 0x5555_1111);
        let ib1_s1 = [pkt7(CP_SET_AMBLE, 3), amble_iova as u32, (amble_iova >> 32) as u32, amble_words.len() as u32];
        write_words(h.guest_slice_mut(0x1_0000, ib1_s1.len() * 4), &ib1_s1);

        let seen = Arc::new(AtomicU32::new(0));
        let seen_c = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            seen_c.store(le::u32(&allocs[&id_sticky].data, 0), Ordering::SeqCst);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_s1.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        assert_eq!(seen.load(Ordering::SeqCst), 0x5555_1111);

        // Submit 2 is a minimal NOP without re-emitting CP_SET_AMBLE, yet updates sticky BO in guest RAM.
        le::put_u32(h.guest_slice_mut(0x10_0000, 4), 0, 0x5555_2222);
        let ib1_s2 = [pkt4(0xab04, 1), 1 << 8];
        write_words(h.guest_slice_mut(0x1_0000, ib1_s2.len() * 4), &ib1_s2);
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_s2.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(seen.load(Ordering::SeqCst), 0x5555_2222, "sticky amble BO must remain synced across submits");
    }

    #[test]
    fn pm4_large_set1_heap_scans_past_16kib_and_respects_rw_uav() {
        let dev = MockKgsl::with_gpu_id(730);
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // 2 MiB set 1 HeapSet BO, plus 512 KiB own-task BO at offset 1 MiB + 64 and 4 KiB imported_host BO at 1.5 MiB.
        let _id_heap = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x10_0000, 0x10_0000, 2 << 20, 0, true);
        let id_own_tex = create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x32_0000, 0x32_0000, 512 << 10, 0, true);
        let id_imp_tex = create_test_bo(
            &mut h,
            1,
            &mut seq,
            14,
            4,
            va + 0x3b_0000,
            0x3b_0000,
            4096,
            gpu3d::BLOB_FLAG_MAPPABLE,
            false,
        );

        le::put_u32(h.guest_slice_mut(0x32_0000, 4), 0, 0x9999_0001);
        le::put_u32(h.guest_slice_mut(0x3b_0000, 4), 0, 0x9999_0002);

        let heap_iova = va + 0x10_0000;
        let own_iova = va + 0x32_0000;
        let imp_iova = va + 0x3b_0000;
        let heap_slice = h.guest_slice_mut(0x10_0000, 2 << 20);
        // Slot at 1 MiB + 64 (dw[4..=5] at bytes +16..+24) -> own_tex (well past 16 KiB!).
        le::put_u32(heap_slice, (1 << 20) + 64 + 16, own_iova as u32);
        le::put_u32(heap_slice, (1 << 20) + 64 + 20, (own_iova >> 32) as u32);
        // Slot at 1.5 MiB -> imp_tex.
        le::put_u32(heap_slice, (1536 << 10) + 16, imp_iova as u32);
        le::put_u32(heap_slice, (1536 << 10) + 20, (imp_iova >> 32) as u32);

        // Phase 1: SP_GFX_BINDLESS_BASE[1] (0xab0c) with SP_PS_CONFIG (0xab04) UAV=0 -> upload both, skip download!
        let ib1_ro = [pkt4(0xab04, 1), 1 << 8, pkt4(0xab0c, 2), heap_iova as u32, (heap_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x1_0000, ib1_ro.len() * 4), &ib1_ro);
        let seen = Arc::new(Mutex::new((0u32, 0u32)));
        let seen_c = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            *seen_c.lock().unwrap() = (le::u32(&allocs[&id_own_tex].data, 0), le::u32(&allocs[&id_imp_tex].data, 0));
            le::put_u32(&mut allocs.get_mut(&id_own_tex).unwrap().data, 0, 0xbaad_0001);
            le::put_u32(&mut allocs.get_mut(&id_imp_tex).unwrap().data, 0, 0xbaad_0002);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_ro.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        assert_eq!(h.gpu.telemetry.pm4_fallbacks.load(Ordering::Relaxed), 0);
        assert_eq!(*seen.lock().unwrap(), (0x9999_0001, 0x9999_0002));
        assert_eq!(
            le::u32(h.guest_slice(0x32_0000, 4), 0),
            0xbaad_0001,
            "own-task set1 BO must still download unconditionally when UAV=0"
        );
        assert_eq!(le::u32(h.guest_slice(0x3b_0000, 4), 0), 0x9999_0002, "UAV=0 set1 imp_tex must not download");

        // Phase 2: SP_PS_CONFIG (0xab04) with BINDLESS_UAV=1 -> both must download!
        let ib1_rw =
            [pkt4(0xab04, 1), (1 << 8) | (1 << 2), pkt4(0xab0c, 2), heap_iova as u32, (heap_iova >> 32) as u32];
        write_words(h.guest_slice_mut(0x1_0000, ib1_rw.len() * 4), &ib1_rw);
        dev.set_on_submit(move |_, allocs| {
            le::put_u32(&mut allocs.get_mut(&id_own_tex).unwrap().data, 0, 0x600d_0001);
            le::put_u32(&mut allocs.get_mut(&id_imp_tex).unwrap().data, 0, 0x600d_0002);
        });
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_rw.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(le::u32(h.guest_slice(0x32_0000, 4), 0), 0x600d_0001, "BINDLESS_UAV=1 set1 own_tex must download");
        assert_eq!(le::u32(h.guest_slice(0x3b_0000, 4), 0), 0x600d_0002, "BINDLESS_UAV=1 set1 imp_tex must download");
    }

    #[test]
    fn top_level_renews_pwr_constraint_after_interval() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        let sh = h.open_ctx_named(1, 10, b"xnu:backboardd");
        let q = h.submitqueue_new(1, sh, 1);
        let va = h.get_param(1, sh, 2, MSM_PARAM_VA_START);
        h.gem_new(1, 3, va, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x1_0000, 4096)],
            )
            .expect("cmd bo");

        // Enter Top on submit 1 and remain Top (Action::None) across submit 2.
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.gov_us = 50_000;
            ctrl.pol.down_frames = 32;
            ctrl.pol.down_need = 32;
        }
        h.gem_submit(1, 4, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
            assert!(ctrl.top_boost_held);
        }
        let initial_on =
            dev.inner.lock().unwrap().pwr_constraints.iter().filter(|&&(cid, on)| cid == q && on).count();
        assert_eq!(initial_on, 1, "first Top transition must assert PWR_CONSTRAINT once");

        // Advance past PWR_RENEW_INTERVAL_NS (40 ms) so submit 2 renews PWR_CONSTRAINT while still at Level::Top.
        std::thread::sleep(std::time::Duration::from_millis(45));
        h.gem_submit(1, 5, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();

        let renewed_on =
            dev.inner.lock().unwrap().pwr_constraints.iter().filter(|&&(cid, on)| cid == q && on).count();
        assert_eq!(renewed_on, 2, "sustained Top submit after 40 ms must renew PWR_CONSTRAINT");
    }

    #[test]
    fn scanout_render_target_skips_redundant_upload_when_sole_writer() {
        let dev = MockKgsl::with_gpu_id(730);
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // Non-narrowable 8 KiB render target aliasing guest scanout resource 200.
        let id_rt = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 8192, 0, true);
        h.gpu
            .create_blob(
                0,
                200,
                gpu3d::BLOB_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                0,
                8192,
                &[Entry::new(TEST_RAM_PHYS + 0x2_0000, 8192)],
            )
            .expect("scanout BLOB_GUEST");
        h.gpu.note_scanout(200);
        assert!(h.gpu.st().ctx[&1].objects[&12].is_scanout_target);

        le::put_u32(h.guest_slice_mut(0x2_0000, 4), 0, 0x1111_0001);
        le::put_u32(h.guest_slice_mut(0x1_0000, 4), 0, 0);
        let seen = Arc::new(AtomicU32::new(0));
        let seen_c = seen.clone();
        dev.set_on_submit(move |_, allocs| {
            seen_c.store(le::u32(&allocs[&id_rt].data, 0), Ordering::SeqCst);
        });

        // Submit 1: uploaded_once is false -> must upload cmd_bo (4096) + scanout RT (8192).
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        assert_eq!(seen.load(Ordering::SeqCst), 0x1111_0001);
        let scan1 = h.gpu.telemetry.up_own_scan_bytes.load(Ordering::Relaxed);

        // Submit 2: sole writer with uploaded_once == true -> scanout RT (`imported_host == false`) skipped (`0` own scan bytes).
        le::put_u32(h.guest_slice_mut(0x2_0000, 4), 0, 0x2222_0002);
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        let scan2 = h.gpu.telemetry.up_own_scan_bytes.load(Ordering::Relaxed);
        assert_eq!(scan2 - scan1, 0, "sole-writer scanout RT must skip pre-submit upload scan");
        assert_eq!(seen.load(Ordering::SeqCst), 0x1111_0001, "SVM kept existing contents when skipped");

        // Second context attaches res 12 -> no longer sole writer -> submit 3 resumes uploading guest changes.
        let _s2 = h.open_ctx(2, 20);
        h.gpu.attach(2, 12, true).expect("ctx 2 attach shared");
        seq += 1;
        h.gem_submit(1, seq, q, 3, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 3).expect("fence 3");
        h.gpu.waiter.flush_all();
        let scan3 = h.gpu.telemetry.up_own_scan_bytes.load(Ordering::Relaxed);
        assert_eq!(scan3 - scan2, 8192, "shared scanout RT must resume uploading");
        assert_eq!(seen.load(Ordering::SeqCst), 0x2222_0002);
    }

    #[test]
    fn download_whole_page_fast_path_copies_gpu_writes_and_preserves_untouched_pages() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = MockKgsl::with_gate(Some(gate.clone()));
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        let id_bo = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 8192, 0, true);
        {
            let p0 = h.guest_slice_mut(0x2_0000, 4096);
            le::put_u32(p0, 0, 0x1111_2222);
            le::put_u32(p0, 4088, 0x3333_4444);
            let p1 = h.guest_slice_mut(0x2_1000, 4096);
            le::put_u32(p1, 0, 0x5555_6666);
        }

        // GPU writes only page 0 (near end and start); page 1 in SVM keeps matching uploaded hash.
        dev.set_on_submit(move |_, allocs| {
            let d = &mut allocs.get_mut(&id_bo).unwrap().data;
            le::put_u32(d, 0, 0xaaaa_5555);
            le::put_u32(d, 4088, 0xbbbb_6666);
        });
        dev.gate_ctxt.store(q, Ordering::SeqCst);
        le::put_u32(h.guest_slice_mut(0x1_0000, 4), 0, 0);
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");

        // While Waiter is blocked on gate before downloading: guest CPU modifies page 1 in guest RAM.
        le::put_u32(h.guest_slice_mut(0x2_1000, 4), 0, 0x7777_8888);

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        h.gpu.waiter.flush_all();

        assert_eq!(le::u32(h.guest_slice(0x2_0000, 4096), 0), 0xaaaa_5555);
        assert_eq!(le::u32(h.guest_slice(0x2_0000, 4096), 4088), 0xbbbb_6666);
        assert_eq!(
            le::u32(h.guest_slice(0x2_1000, 4096), 0),
            0x7777_8888,
            "untouched page 1 must preserve guest CPU write instead of being overwritten by SVM"
        );
    }

    #[test]
    fn hint_front_arms_anim_hold_top_when_enabled() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        // With gpu-anim-hold-ms=0 (default), transitioning an app context to Class::Front must NOT promote to Top.
        let sh1 = h.open_ctx_named(1, 10, b"xnu:MobileSafari");
        let _q1 = h.submitqueue_new(1, sh1, 1);
        h.gpu.hint(1, [policy::HINT_VALID | policy::ROLE_FOREGROUND, policy::QOS_USER_INTERACTIVE, 0]);
        assert_eq!(h.gpu.st().ctx[&1].cls, policy::Class::Front);
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Governor);
            assert!(!ctrl.pol.in_anim_hold(xh_core::time::monotonic_ns()));
        }

        // Enable 1500 ms gpu-anim-hold-ms, verify unfenced [0, ..] preserves Class::Default without arming hold,
        // then valid Class::Front transition arms anim_hold and promotes Policy to Level::Top.
        lock(&h.gpu.pol).pol.anim_hold_ns = 1_500_000_000;
        let sh2 = h.open_ctx_named(2, 20, b"xnu:Photos");
        let q2 = h.submitqueue_new(2, sh2, 1);
        h.gpu.hint(2, [0, policy::QOS_USER_INTERACTIVE, 0]);
        assert_eq!(h.gpu.st().ctx[&2].cls, policy::Class::Default);
        assert_eq!(lock(&h.gpu.pol).pol.level, policy::Level::Governor);

        h.gpu.hint(2, [policy::HINT_VALID | policy::ROLE_FOREGROUND, policy::QOS_USER_INTERACTIVE, 0]);
        assert_eq!(h.gpu.st().ctx[&2].cls, policy::Class::Front);
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert!(ctrl.pol.in_anim_hold(xh_core::time::monotonic_ns()));
        }
        let constraints = dev.inner.lock().unwrap().pwr_constraints.clone();
        assert!(constraints.contains(&(q2, true)), "missing Top boost constraint on {constraints:?}");
        let l3 = dev.inner.lock().unwrap().l3_constraints.clone();
        assert!(l3.contains(&(q2, true)), "missing Top L3 constraint on {l3:?}");
    }

    #[test]
    fn l3_and_pwr_constraints_and_gpu_floor_follow_policy_lifecycle() {
        // 3-tier GpuFloor sysfs writes 0 / mid_idx / orig_idx and skips redundant writes.
        let floor_path = std::env::temp_dir().join(format!("oneios-gpu-floor-{}.txt", std::process::id()));
        let floor_str = floor_path.to_str().unwrap();
        let mut sysfs = GpuFloorSysfs { orig_idx: 6, mid_idx: 3, mid_mhz: 629, floor: GpuFloor::Orig };
        assert!(!apply_gpu_floor(&mut sysfs, floor_str, GpuFloor::Orig));
        assert!(apply_gpu_floor(&mut sysfs, floor_str, GpuFloor::Mid));
        assert_eq!(std::fs::read_to_string(&floor_path).unwrap(), "3\n");
        assert!(!apply_gpu_floor(&mut sysfs, floor_str, GpuFloor::Mid));
        assert!(apply_gpu_floor(&mut sysfs, floor_str, GpuFloor::Top));
        assert_eq!(std::fs::read_to_string(&floor_path).unwrap(), "0\n");
        assert!(apply_gpu_floor(&mut sysfs, floor_str, GpuFloor::Orig));
        assert_eq!(std::fs::read_to_string(&floor_path).unwrap(), "6\n");
        let _ = std::fs::remove_file(&floor_path);

        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let sh1 = h.open_ctx_named(1, 10, b"xnu:backboardd");
        let q1 = h.submitqueue_new(1, sh1, 1);
        let va1 = h.get_param(1, sh1, 2, MSM_PARAM_VA_START);
        h.gem_new(1, 3, va1, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x1_0000, 4096)],
            )
            .expect("cmd1");

        let sh2 = h.open_ctx_named(2, 20, b"xnu:SpringBoard");
        let q2 = h.submitqueue_new(2, sh2, 1);
        let va2 = h.get_param(2, sh2, 2, MSM_PARAM_VA_START);
        h.gem_new(2, 3, va2, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                2,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x2_0000, 4096)],
            )
            .expect("cmd2");

        let sh3 = h.open_ctx_named(3, 30, b"xnu:photoanalysisd");
        let q3 = h.submitqueue_new(3, sh3, 1);
        let va3 = h.get_param(3, sh3, 2, MSM_PARAM_VA_START);
        h.gem_new(3, 3, va3, 4096, MSM_BO_CACHED_COHERENT, 3);
        h.gpu
            .create_blob(
                3,
                31,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                3,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x3_0000, 4096)],
            )
            .expect("cmd3");

        // Enable 3-tier Mid ladder and set top_us/gov_us/mid_us so first submit escalates straight to Top.
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.configure_mid(25);
            ctrl.pol.top_us = 20_000;
            ctrl.pol.gov_us = 50_000;
            ctrl.pol.mid_us = 50_000;
            ctrl.pol.down_frames = 32;
            ctrl.pol.down_need = 32;
        }
        // Submit on q1 -> enters Top: sets BOTH PWR_CONSTRAINT and L3_PWR_CONSTRAINT.
        h.gem_submit(1, 4, q1, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q1, true)]);
            assert_eq!(inner.l3_constraints, vec![(q1, true)]);
        }
        assert_eq!(lock(&h.gpu.pol).last_render_ctxt, Some(q1));

        // Background submit must NOT overwrite last_render_ctxt or touch L3/PWR constraints.
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        h.gem_submit(3, 4, q3, 1, &[(MSM_SUBMIT_BO_READ, 31)], &[(0, 0, 16)]);
        h.gpu.submit_fence(3, 1, 1).expect("fence bg");
        h.gpu.waiter.flush_all();
        {
            let inner = dev.inner.lock().unwrap();
            assert!(inner.pwr_constraints.is_empty());
            assert!(inner.l3_constraints.is_empty());
        }
        assert_eq!(lock(&h.gpu.pol).last_render_ctxt, Some(q1));

        // Transition Top -> Mid: clears PWR_CONSTRAINT (q1, false), keeps/renews L3_PWR_CONSTRAINT (q1, true).
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.level = policy::Level::Mid;
            ctrl.pol.told = policy::Level::Mid;
        }
        apply_policy_action(dev.as_ref(), &h.gpu.pol, Action::Mid, None);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q1, false)]);
            assert_eq!(inner.l3_constraints, vec![(q1, true)]);
        }

        // Submit on q2 while at Level::Mid: switches L3_PWR_CONSTRAINT from q1 to q2 without arming PWR_CONSTRAINT.
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        h.gem_submit(2, 4, q2, 1, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);
        h.gpu.submit_fence(2, 1, 1).expect("fence 2");
        h.gpu.waiter.flush_all();
        {
            let inner = dev.inner.lock().unwrap();
            assert!(inner.pwr_constraints.is_empty(), "Mid must not set PWR_CONSTRAINT: {:?}", inner.pwr_constraints);
            assert_eq!(inner.l3_constraints, vec![(q1, false), (q2, true)]);
        }

        // Transition to Top on q2 then Governor -> Governor clears BOTH PWR_CONSTRAINT and L3_PWR_CONSTRAINT.
        apply_policy_action(dev.as_ref(), &h.gpu.pol, Action::Top, Some(q2));
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        apply_policy_action(dev.as_ref(), &h.gpu.pol, Action::Governor, None);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q2, false)]);
            assert_eq!(inner.l3_constraints, vec![(q2, false)]);
        }

        // Re-arm Top on q1, then quiesce_pol -> clears BOTH constraints and resets boost state.
        apply_policy_action(dev.as_ref(), &h.gpu.pol, Action::Top, Some(q1));
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        quiesce_pol(dev.as_ref(), &h.gpu.pol);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q1, false)]);
            assert_eq!(inner.l3_constraints, vec![(q1, false)]);
        }
        {
            let ctrl = lock(&h.gpu.pol);
            assert!(!ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, 0);
            assert_eq!(ctrl.pol.level, policy::Level::Governor);
        }

        // Re-arm Top on q2, verify clear_ctxt_constraint ignores unrelated q1 and clears both + last_render_ctxt for q2.
        lock(&h.gpu.pol).last_render_ctxt = Some(q2);
        apply_policy_action(dev.as_ref(), &h.gpu.pol, Action::Top, Some(q2));
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        clear_ctxt_constraint(dev.as_ref(), &h.gpu.pol, q1);
        {
            let inner = dev.inner.lock().unwrap();
            assert!(inner.pwr_constraints.is_empty());
            assert!(inner.l3_constraints.is_empty());
        }
        assert_eq!(lock(&h.gpu.pol).last_render_ctxt, Some(q2));
        clear_ctxt_constraint(dev.as_ref(), &h.gpu.pol, q2);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q2, false)]);
            assert_eq!(inner.l3_constraints, vec![(q2, false)]);
        }
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.constrained_ctxt, None);
            assert_eq!(ctrl.l3_ctxt, None);
            assert_eq!(ctrl.last_render_ctxt, None);
        }
    }

    #[test]
    fn touch_and_front_hint_rearm_top_and_watchdog_respects_anim_hold() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());

        let sh_bb = h.open_ctx_named(1, 10, b"xnu:backboardd");
        let q_bb = h.submitqueue_new(1, sh_bb, 1);
        let va_bb = h.get_param(1, sh_bb, 2, MSM_PARAM_VA_START);
        h.gem_new(1, 3, va_bb, 4096, MSM_BO_CACHED_COHERENT, 1);
        h.gpu
            .create_blob(
                1,
                11,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                1,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x1_0000, 4096)],
            )
            .expect("bb cmd bo");

        let sh_app = h.open_ctx_named(2, 20, b"xnu:MobileSafari");
        let q_app = h.submitqueue_new(2, sh_app, 1);
        let va_app = h.get_param(2, sh_app, 2, MSM_PARAM_VA_START);
        h.gem_new(2, 3, va_app, 4096, MSM_BO_CACHED_COHERENT, 2);
        h.gpu
            .create_blob(
                2,
                21,
                gpu3d::BLOB_HOST3D_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                2,
                4096,
                &[Entry::new(TEST_RAM_PHYS + 0x2_0000, 4096)],
            )
            .expect("app cmd bo");

        // Drive Policy into Level::Top on backboardd queue q_bb.
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.gov_us = 50_000;
            ctrl.pol.down_frames = 32;
            ctrl.pol.down_need = 32;
        }
        h.gem_submit(1, 4, q_bb, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 16)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();

        let t0 = xh_core::time::monotonic_ns();
        {
            let mut ctrl = lock(&h.gpu.pol);
            ctrl.pol.anim_hold_ns = 1_500_000_000;
            ctrl.pol.anim_hold_until_ns = t0 + 1_500_000_000;
            ctrl.last_active_ns = t0;
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert!(ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
            assert_eq!(ctrl.last_render_ctxt, Some(q_bb));
        }

        // Watchdog at t0 + 400 ms (> TOP_IDLE_RELEASE_NS 300 ms, < anim_hold_until_ns 1500 ms) MUST keep Top held!
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        let (acted, dl) = watchdog_step(dev.as_ref(), &h.gpu.pol, t0 + 400_000_000);
        assert!(!acted, "watchdog must NOT release Top while anim_hold_until_ns is active");
        assert_eq!(dl, Some(t0 + 1_500_000_000));
        {
            let ctrl = lock(&h.gpu.pol);
            assert!(ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
        }
        {
            let inner = dev.inner.lock().unwrap();
            assert!(inner.pwr_constraints.is_empty());
            assert!(inner.l3_constraints.is_empty());
        }

        // Watchdog at anim_hold_until_ns releases Top floor, uclamp, and BOTH PWR_CONSTRAINT and L3_PWR_CONSTRAINT.
        let (acted, dl) = watchdog_step(dev.as_ref(), &h.gpu.pol, t0 + 1_500_000_000);
        assert!(acted, "watchdog must release Top once anim_hold_until_ns expires");
        assert_eq!(dl, None);
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert!(!ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, 0);
            assert_eq!(ctrl.constrained_ctxt, None);
            assert_eq!(ctrl.l3_ctxt, None);
        }
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q_bb, false)]);
            assert_eq!(inner.l3_constraints, vec![(q_bb, false)]);
        }

        // Touch activity while pol.level == Level::Top && !top_boost_held immediately re-arms Top + both constraints on last_render_ctxt.
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        let t_touch = t0 + 2_000_000_000;
        lock(&h.gpu.pol).pol.anim_hold_ns = 0;
        trigger_interactive_boost(dev.as_ref(), &h.gpu.pol, BoostSource::Touch, None, t_touch, true);
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert!(ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
            assert_eq!(ctrl.last_active_ns, t_touch);
            assert_eq!(ctrl.constrained_ctxt, Some(q_bb));
            assert_eq!(ctrl.l3_ctxt, Some(q_bb));
        }
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q_bb, true)]);
            assert_eq!(inner.l3_constraints, vec![(q_bb, true)]);
        }

        // Release Top again after TOP_IDLE_RELEASE_NS, then verify hint(Class::Front) re-arms Top on q_app even when anim_hold_ns == 0.
        let (acted, _) = watchdog_step(dev.as_ref(), &h.gpu.pol, t_touch + TOP_IDLE_RELEASE_NS);
        assert!(acted);
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        h.gpu.hint(2, [policy::HINT_VALID | policy::ROLE_FOREGROUND, policy::QOS_USER_INTERACTIVE, 0]);
        assert_eq!(h.gpu.st().ctx[&2].cls, policy::Class::Front);
        {
            let ctrl = lock(&h.gpu.pol);
            assert_eq!(ctrl.pol.level, policy::Level::Top);
            assert!(ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
            assert_eq!(ctrl.constrained_ctxt, Some(q_app));
            assert_eq!(ctrl.l3_ctxt, Some(q_app));
        }
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q_app, true)]);
            assert_eq!(inner.l3_constraints, vec![(q_app, true)]);
        }

        // Release Top once more, push last_render_ns outside follow_us so ccmd_gem_submit hits Action::None rearm_top.
        let t_rel2 = lock(&h.gpu.pol).last_active_ns.max(xh_core::time::monotonic_ns()) + TOP_IDLE_RELEASE_NS;
        let (acted, _) = watchdog_step(dev.as_ref(), &h.gpu.pol, t_rel2);
        assert!(acted);
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.pwr_constraints.clear();
            inner.l3_constraints.clear();
        }
        lock(&h.gpu.pol).pol.last_render_ns = 0;
        h.gem_submit(2, 4, q_app, 1, &[(MSM_SUBMIT_BO_READ, 21)], &[(0, 0, 16)]);
        h.gpu.submit_fence(2, 1, 1).expect("fence app");
        h.gpu.waiter.flush_all();
        {
            let ctrl = lock(&h.gpu.pol);
            assert!(ctrl.top_boost_held);
            assert_eq!(ctrl.vcpu_uclamp, pcore_fit_uclamp());
            assert_eq!(ctrl.constrained_ctxt, Some(q_app));
            assert_eq!(ctrl.l3_ctxt, Some(q_app));
            assert_eq!(ctrl.last_render_ctxt, Some(q_app));
        }
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.pwr_constraints, vec![(q_app, true)]);
            assert_eq!(inner.l3_constraints, vec![(q_app, true)]);
        }
    }

    #[test]
    fn pcore_fit_uclamp_fits_big_cluster_without_prime_misfit() {
        assert_eq!(compute_pcore_fit_uclamp(&[277, 277, 277, 277, 832, 832, 832, 1024]), 624);
        assert_eq!(compute_pcore_fit_uclamp(&[512, 512, 512, 512, 1024, 1024, 1024, 1024]), 704);
        assert_eq!(compute_pcore_fit_uclamp(&[]), 624);
    }

    #[test]
    fn scanout_write_gen_increments_only_when_scanout_bo_submitted() {
        let dev = MockKgsl::with_gpu_id(730);
        let mut h = Harness::new(dev.clone());
        assert!(h.gpu.concurrent_submit());
        assert_eq!(h.gpu.scanout_write_gen(), Some(0));

        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // Non-scanout mappable BO: submit + retire must NOT increment scanout_write_gen.
        let id_offscreen = create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 8192, 0, true);
        assert!(!h.gpu.st().ctx[&1].objects[&12].is_scanout_target);
        dev.set_on_submit(move |_, allocs| {
            if let Some(a) = allocs.get_mut(&id_offscreen) {
                le::put_u32(&mut a.data, 0, 0x1111_0001);
            }
        });
        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        assert_eq!(h.gpu.scanout_write_gen(), Some(0));

        // Create and bind a scanout BO via note_scanout: submit + retire MUST increment scanout_write_gen.
        let id_scanout = create_test_bo(&mut h, 1, &mut seq, 13, 3, va + 0x3_0000, 0x3_0000, 8192, 0, true);
        h.gpu
            .create_blob(
                0,
                200,
                gpu3d::BLOB_GUEST,
                gpu3d::BLOB_FLAG_MAPPABLE,
                0,
                8192,
                &[Entry::new(TEST_RAM_PHYS + 0x3_0000, 8192)],
            )
            .expect("scanout BLOB_GUEST");
        h.gpu.note_scanout(200);
        assert!(h.gpu.st().ctx[&1].objects[&13].is_scanout_target);

        dev.set_on_submit(move |_, allocs| {
            if let Some(a) = allocs.get_mut(&id_scanout) {
                le::put_u32(&mut a.data, 0, 0x2222_0002);
            }
        });
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, 4)]);
        h.gpu.submit_fence(1, 1, 2).expect("fence 2");
        h.gpu.waiter.flush_all();
        assert_eq!(h.gpu.scanout_write_gen(), Some(1));
    }

    fn make_test_svm(dev: &Arc<MockKgsl>, iova: u64, size: u64) -> Arc<SvmMapping> {
        let alloc = dev.alloc_svm(size, 0).expect("alloc_svm");
        let ptr = dev.mmap_svm(alloc.id, iova, alloc.mmapsize).expect("mmap_svm");
        Arc::new(SvmMapping {
            id: alloc.id,
            iova,
            ptr: ptr as usize,
            mmapsize: alloc.mmapsize,
            size,
            use_writeback: true,
            use_iocoherent: false,
            dev: dev.clone(),
            live: Arc::new(AtomicU64::new(alloc.mmapsize)),
            hashes: (0..size.div_ceil(PAGE_SIZE)).map(|_| AtomicU64::new(0)).collect(),
        })
    }

    #[test]
    fn overlapping_active_bo_is_evicted_before_first_mmap_without_retry() {
        let dev = MockKgsl::new();
        let mut h = Harness::new(dev.clone());
        let (_sh, va, q) = ctx_with_cmd_bo(&mut h);
        let mut seq = 10u32;

        // Create amble BO (12) and overlapping target BO (20) at `reused_va`.
        let reused_va = va + 0x4_0000;
        let _id_amble =
            create_test_bo(&mut h, 1, &mut seq, 12, 2, va + 0x2_0000, 0x2_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, true);
        let _id_old =
            create_test_bo(&mut h, 1, &mut seq, 20, 3, reused_va, 0x4_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, true);

        // Amble IB references BO 20 through a writable register pair (0xa090) so both sticky_amble sets include 20.
        let amble_words = [pkt4(0xa090, 2), reused_va as u32, (reused_va >> 32) as u32];
        write_words(h.guest_slice_mut(0x2_0000, amble_words.len() * 4), &amble_words);
        let amble_iova = va + 0x2_0000;
        let ib1_words = [pkt7(CP_SET_AMBLE, 3), amble_iova as u32, (amble_iova >> 32) as u32, amble_words.len() as u32];
        write_words(h.guest_slice_mut(0x1_0000, ib1_words.len() * 4), &ib1_words);

        seq += 1;
        h.gem_submit(1, seq, q, 1, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_words.len() * 4) as u32)]);
        h.gpu.submit_fence(1, 1, 1).expect("fence 1");
        h.gpu.waiter.flush_all();
        {
            let st = h.gpu.st();
            let c = &st.ctx[&1];
            assert!(c.sticky_amble_bos.contains(&20));
            assert!(c.sticky_amble_written.contains(&20));
            assert!(!c.has_busy_work());
        }

        // Case 1 (idle overlap): must evict BO 20 eagerly, clear sticky amble sets, skip flush, and succeed on first mmap.
        {
            let mut inner = dev.inner.lock().unwrap();
            inner.mmap_calls.clear();
            inner.waited_ctxts.clear();
        }
        seq += 1;
        let _id_mid =
            create_test_bo(&mut h, 1, &mut seq, 21, 4, reused_va, 0x5_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, true);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.mmap_calls.len(), 1, "idle overlap must succeed on first mmap_svm without EEXIST retry");
            assert_eq!(inner.mmap_calls[0].3, 0);
            assert!(inner.waited_ctxts.is_empty(), "idle overlap must not flush context");
        }
        assert_eq!(h.gpu.telemetry.evicted_active.load(Ordering::Relaxed), 1);
        {
            let st = h.gpu.st();
            let c = &st.ctx[&1];
            assert!(c.objects[&20].svm.is_none());
            assert_eq!(c.objects[&20].iova, 0);
            assert!(!c.sticky_amble_bos.contains(&20));
            assert!(!c.sticky_amble_written.contains(&20));
            assert!(c.objects[&21].svm.is_some());
        }

        // Case 2 (busy overlap): leave a submit parked on context 1, then reuse `reused_va` for BO 22.
        // `clear_overlapping_va` must flush `ctx 1`, evict BO 21, and succeed on the very first `mmap_svm`.
        let ib1_nop = [pkt4(0xab04, 1), 1 << 8];
        write_words(h.guest_slice_mut(0x1_0000, ib1_nop.len() * 4), &ib1_nop);
        seq += 1;
        h.gem_submit(1, seq, q, 2, &[(MSM_SUBMIT_BO_READ, 11)], &[(0, 0, (ib1_nop.len() * 4) as u32)]);
        assert!(h.gpu.st().ctx[&1].has_busy_work());

        {
            let mut inner = dev.inner.lock().unwrap();
            inner.mmap_calls.clear();
            inner.waited_ctxts.clear();
        }
        seq += 1;
        let _id_new =
            create_test_bo(&mut h, 1, &mut seq, 22, 5, reused_va, 0x6_0000, 4096, gpu3d::BLOB_FLAG_MAPPABLE, true);
        {
            let inner = dev.inner.lock().unwrap();
            assert_eq!(inner.mmap_calls.len(), 1, "busy overlap must flush+evict before first mmap_svm");
            assert_eq!(inner.mmap_calls[0].3, 0);
            assert_eq!(inner.waited_ctxts, vec![q], "busy overlap must flush context before evicting active BO");
        }
        assert_eq!(h.gpu.telemetry.evicted_active.load(Ordering::Relaxed), 2);
        {
            let st = h.gpu.st();
            let c = &st.ctx[&1];
            assert!(c.objects[&21].svm.is_none());
            assert!(c.objects[&22].svm.is_some());
        }

        // Verify `log_evicted_active` logs at n <= 5 and n % 200 == 0 only.
        static EVICTED_LOG_COUNT: AtomicUsize = AtomicUsize::new(0);
        fn count_evicted_log(lvl: u8, msg: &str) {
            if lvl == 1 && msg.contains("superseded active BO") {
                EVICTED_LOG_COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }
        EVICTED_LOG_COUNT.store(0, Ordering::SeqCst);
        let mut ram = vec![0u8; TEST_RAM_SIZE as usize].into_boxed_slice();
        // SAFETY: `TEST_POOL_OFF + TEST_POOL_SIZE <= TEST_RAM_SIZE`.
        let pool_host = unsafe { ram.as_mut_ptr().add(TEST_POOL_OFF as usize) };
        let log_gpu = open_with_dev(
            MockKgsl::new(),
            TEST_RAM_PHYS,
            TEST_RAM_SIZE,
            pool_host,
            TEST_RAM_PHYS + TEST_POOL_OFF,
            TEST_POOL_SIZE,
            count_evicted_log,
        )
        .expect("open_with_dev");
        for _ in 0..201 {
            log_gpu.log_evicted_active(1, 1, reused_va, 4096);
        }
        assert_eq!(log_gpu.telemetry.evicted_active.load(Ordering::Relaxed), 201);
        assert_eq!(EVICTED_LOG_COUNT.load(Ordering::SeqCst), 6, "expected logs for n = 1..=5 and n = 200");
    }

    #[test]
    fn pm4_walk_handles_contiguous_and_split_guest_entries_outside_state_lock() {
        let dev = MockKgsl::new();
        let mut ram_buf = vec![0u8; TEST_RAM_SIZE as usize].into_boxed_slice();

        let ib1_va = TEST_VA_START + 0x1_0000;
        let ib2_va = TEST_VA_START + 0x2_0000;
        let heap_va = TEST_VA_START + 0x10_0000;
        let target_va = TEST_VA_START + 0x20_0000;
        let unref_va = TEST_VA_START + 0x30_0000;

        // 8 KiB IB1 split across two non-contiguous guest RAM pages (0x1_0000 and 0x3_0000).
        let ib1_entries: Arc<[Entry]> =
            Arc::from([Entry::new(TEST_RAM_PHYS + 0x1_0000, 4096), Entry::new(TEST_RAM_PHYS + 0x3_0000, 4096)]);
        let ib2_entries: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + 0x2_0000, 4096)]);
        let heap_entries: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + 0x10_0000, 128 << 10)]);
        let target_entries: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + 0x20_0000, 4096)]);
        let unref_entries: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + 0x30_0000, 4096)]);

        let ib1_svm = make_test_svm(&dev, ib1_va, 8192);
        let ib2_svm = make_test_svm(&dev, ib2_va, 4096);
        let heap_svm = make_test_svm(&dev, heap_va, 128 << 10);
        let target_svm = make_test_svm(&dev, target_va, 4096);
        let unref_svm = make_test_svm(&dev, unref_va, 4096);

        // Populate guest RAM for IB2 (contiguous entry) and IB1 (CP_INDIRECT_BUFFER straddling the 4 KiB entry boundary).
        let ib2_words = [
            pkt4(0xab04, 1),
            1 << 8, // SP_PS_CONFIG UAV=0
            pkt4(0xab0c, 2),
            heap_va as u32,
            (heap_va >> 32) as u32, // SP_GFX_BINDLESS_BASE[1] -> 128 KiB set-1 heap
            pkt4(0xa010, 2),
            (TEST_VA_START - 0x4000) as u32,
            ((TEST_VA_START - 0x4000) >> 32) as u32, // out-of-range low VA rejected by find_bo_bounded
        ];
        write_words(&mut ram_buf[0x2_0000..0x2_0000 + ib2_words.len() * 4], &ib2_words);

        // Place CP_INDIRECT_BUFFER starting at byte offset 4088 inside IB1 (first 2 dwords in seg0, next 2 in seg1).
        let ib1_off = 4088usize;
        let ib1_cmd = [pkt7(CP_INDIRECT_BUFFER, 3), ib2_va as u32, (ib2_va >> 32) as u32, ib2_words.len() as u32];
        le::put_u32(&mut ram_buf[0x1_0000..0x1_1000], 4088, ib1_cmd[0]);
        le::put_u32(&mut ram_buf[0x1_0000..0x1_1000], 4092, ib1_cmd[1]);
        le::put_u32(&mut ram_buf[0x3_0000..0x3_1000], 0, ib1_cmd[2]);
        le::put_u32(&mut ram_buf[0x3_0000..0x3_1000], 4, ib1_cmd[3]);

        // Place a bindless slot past 64 KiB (at 68 KiB) referencing `target_va`, plus a high out-of-range VA.
        let slot_off = 0x10_0000 + (68 << 10);
        le::put_u32(&mut ram_buf, slot_off + 16, target_va as u32);
        le::put_u32(&mut ram_buf, slot_off + 20, (target_va >> 32) as u32);
        let oob_high = unref_va + 0x10_0000;
        le::put_u32(&mut ram_buf, slot_off + 28, oob_high as u32);
        le::put_u32(&mut ram_buf, slot_off + 32, (oob_high >> 32) as u32);

        // Write sentinel bytes to `ib2_svm` and check `read_bo_span_bytes` Cow::Borrowed vs Cow::Owned paths directly.
        // SAFETY: `ib2_svm` holds a live 4096-byte `MockAlloc` buffer and `0x2_0000 + 16 <= TEST_RAM_SIZE`.
        unsafe {
            std::ptr::copy_nonoverlapping(ram_buf[0x2_0000..0x2_0000 + 16].as_ptr(), ib2_svm.ptr as *mut u8, 16);
        }
        let ram = GuestRam { host: ram_buf.as_mut_ptr() as usize, phys: TEST_RAM_PHYS, size: TEST_RAM_SIZE };

        let bo_split = BoSpan {
            start: ib1_va,
            end: ib1_va + 8192,
            res_id: 1,
            imported_host: false,
            prefer_guest: true,
            entries: Some(ib1_entries),
            svm: ib1_svm.clone(),
        };
        let bo_contig_guest = BoSpan {
            start: ib2_va,
            end: ib2_va + 4096,
            res_id: 2,
            imported_host: true,
            prefer_guest: true,
            entries: Some(ib2_entries.clone()),
            svm: ib2_svm.clone(),
        };
        let bo_contig_svm = BoSpan {
            start: ib2_va,
            end: ib2_va + 4096,
            res_id: 2,
            imported_host: true,
            prefer_guest: false,
            entries: Some(ib2_entries),
            svm: ib2_svm.clone(),
        };

        let borrowed_guest = read_bo_span_bytes(&bo_contig_guest, ram, 0, 16).expect("borrowed guest");
        assert!(matches!(borrowed_guest, Cow::Borrowed(_)));
        // SAFETY: `0x2_0000 < TEST_RAM_SIZE` within `ram_buf`.
        let expected_guest_ptr = unsafe { (ram.host as *const u8).add(0x2_0000) };
        assert_eq!(borrowed_guest.as_ptr(), expected_guest_ptr);

        let borrowed_svm = read_bo_span_bytes(&bo_contig_svm, ram, 0, 16).expect("borrowed svm");
        assert!(matches!(borrowed_svm, Cow::Borrowed(_)));
        assert_eq!(borrowed_svm.as_ptr(), ib2_svm.ptr as *const u8);

        let owned_split = read_bo_span_bytes(&bo_split, ram, ib1_off as u64, 16).expect("owned split");
        assert!(matches!(owned_split, Cow::Owned(_)));
        assert_eq!(le::u32(&owned_split, 0), ib1_cmd[0]);
        assert_eq!(le::u32(&owned_split, 12), ib1_cmd[3]);

        // Run unlocked PM4 walk with all 5 BoSpans (including large bindless heap and unreferenced BO).
        let bos = vec![
            bo_split,
            bo_contig_guest,
            BoSpan {
                start: heap_va,
                end: heap_va + (128 << 10),
                res_id: 3,
                imported_host: true,
                prefer_guest: true,
                entries: Some(heap_entries),
                svm: heap_svm,
            },
            BoSpan {
                start: target_va,
                end: target_va + 4096,
                res_id: 4,
                imported_host: true,
                prefer_guest: true,
                entries: Some(target_entries),
                svm: target_svm,
            },
            BoSpan {
                start: unref_va,
                end: unref_va + 4096,
                res_id: 5,
                imported_host: true,
                prefer_guest: true,
                entries: Some(unref_entries),
                svm: unref_svm,
            },
        ];
        assert_eq!(find_bo_bounded(&bos, ib1_va, unref_va + 4096, ib1_va - 4), None);
        assert_eq!(find_bo_bounded(&bos, ib1_va, unref_va + 4096, unref_va + 4096), None);
        assert_eq!(find_bo_bounded(&bos, ib1_va, unref_va + 4096, target_va + 128), Some(3));

        let kcmd = [CmdIb {
            id: ib1_svm.id,
            gpuaddr: ib1_va + ib1_off as u64,
            size: (ib1_cmd.len() * 4) as u64,
            offset: ib1_off as u64,
            flags: KGSL_CMDLIST_IB,
        }];
        let refs = collect_pm4_referenced_bos_from_spans(bos, ram, &kcmd, true, false)
            .expect("unlocked PM4 walk must succeed across split and contiguous entries");
        assert!(refs.referenced.contains(&1));
        assert!(refs.referenced.contains(&2));
        assert!(refs.referenced.contains(&3));
        assert!(refs.referenced.contains(&4), "large bindless slot at 68 KiB must find target BO 4");
        assert!(!refs.referenced.contains(&5), "unreferenced BO 5 must be narrowed out");
        assert!(!refs.written.contains(&4), "UAV=0 bindless target must remain read-only");
    }

    #[test]
    fn sync_pool_lpt_orders_large_chunks_first_and_preserves_data() {
        let dev = MockKgsl::new();
        let mut ram_buf = vec![0u8; TEST_RAM_SIZE as usize].into_boxed_slice();
        let ram_ptr = ram_buf.as_mut_ptr();
        let ram = GuestRam { host: ram_ptr as usize, phys: TEST_RAM_PHYS, size: TEST_RAM_SIZE };
        let pool = SyncPool::new().expect("SyncPool::new");

        let off_4k = 0x1_0000u64;
        let off_1m = 0x2_0000u64;
        let off_300k = 0x14_0000u64;
        let off_128k = 0x1a_0000u64;

        let svm_4k = make_test_svm(&dev, TEST_VA_START + off_4k, 4096);
        let svm_1m = make_test_svm(&dev, TEST_VA_START + off_1m, 1 << 20);
        let svm_300k = make_test_svm(&dev, TEST_VA_START + off_300k, 300 << 10);
        let svm_128k = make_test_svm(&dev, TEST_VA_START + off_128k, 128 << 10);

        let e_4k: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + off_4k, 4096)]);
        let e_1m: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + off_1m, 1 << 20)]);
        let e_300k: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + off_300k, 300 << 10)]);
        let e_128k: Arc<[Entry]> = Arc::from([Entry::new(TEST_RAM_PHYS + off_128k, 128 << 10)]);

        // Verify LPT ordering places 256 KiB chunks first and smallest chunks (128 KiB, 44 KiB, 4 KiB) last.
        let ordered = collect_lpt_chunks(
            [
                (svm_4k.as_ref(), &e_4k[..]),
                (svm_1m.as_ref(), &e_1m[..]),
                (svm_300k.as_ref(), &e_300k[..]),
                (svm_128k.as_ref(), &e_128k[..]),
            ]
            .into_iter(),
            10,
        );
        let lens: Vec<u64> = ordered.iter().map(|c| c.slice.len).collect();
        assert_eq!(
            lens,
            vec![CHUNK_BYTES, CHUNK_BYTES, CHUNK_BYTES, CHUNK_BYTES, CHUNK_BYTES, 128 << 10, 44 << 10, 4096]
        );

        // Populate guest markers in 4 KiB, 300 KiB, and all four 256 KiB chunks of 1 MiB BO.
        // SAFETY: `ram_ptr` owns `TEST_RAM_SIZE` bytes for the duration of this test; no worker access is active yet.
        let guest = unsafe { std::slice::from_raw_parts_mut(ram_ptr, TEST_RAM_SIZE as usize) };
        le::put_u32(guest, off_4k as usize + 64, 0x1111_0001);
        le::put_u32(guest, off_300k as usize + (260 << 10), 0x2222_0002);
        for c in 0..4usize {
            le::put_u32(guest, off_1m as usize + c * (256 << 10) + 128, 0x3333_0000 | c as u32);
        }

        let up_stats = pool.upload(
            vec![
                UploadBo { svm: svm_4k.clone(), entries: e_4k.clone(), force_full: false },
                UploadBo { svm: svm_1m.clone(), entries: e_1m.clone(), force_full: false },
                UploadBo { svm: svm_300k.clone(), entries: e_300k.clone(), force_full: false },
            ],
            ram,
        );
        let expected_scan = 4096 + (1 << 20) + (300 << 10);
        assert_eq!(up_stats.scan_bytes, expected_scan);
        assert!(up_stats.copied_bytes > 0);

        // SAFETY: each `SvmMapping` keeps its `MockAlloc` alive for its declared byte length and pool upload has returned.
        unsafe {
            let s_4k = std::slice::from_raw_parts_mut(svm_4k.ptr as *mut u8, 4096);
            assert_eq!(le::u32(s_4k, 64), 0x1111_0001);
            le::put_u32(s_4k, 128, 0xaaaa_0001);

            let s_300k = std::slice::from_raw_parts_mut(svm_300k.ptr as *mut u8, 300 << 10);
            assert_eq!(le::u32(s_300k, 260 << 10), 0x2222_0002);
            le::put_u32(s_300k, 264 << 10, 0xbbbb_0002);

            let s_1m = std::slice::from_raw_parts_mut(svm_1m.ptr as *mut u8, 1 << 20);
            for c in 0..4usize {
                assert_eq!(le::u32(s_1m, c * (256 << 10) + 128), 0x3333_0000 | c as u32);
                le::put_u32(s_1m, c * (256 << 10) + 256, 0xcccc_0000 | c as u32);
            }
        }

        // Fast path when all BO lives remain valid: `gone_bos == 0`, all writes downloaded accurately.
        let life_4k = BoLife::new();
        let life_1m = BoLife::new();
        let life_300k = BoLife::new();
        let dl_stats = pool.download(
            vec![
                DownloadBo { svm: svm_4k.clone(), entries: e_4k.clone(), life: life_4k.clone(), is_scanout: false },
                DownloadBo { svm: svm_1m.clone(), entries: e_1m.clone(), life: life_1m.clone(), is_scanout: false },
                DownloadBo { svm: svm_300k, entries: e_300k, life: life_300k, is_scanout: false },
            ],
            ram,
        );
        assert_eq!(dl_stats.gone_bos, 0);
        assert_eq!(dl_stats.gone_bytes, 0);
        assert_eq!(dl_stats.scan_bytes, expected_scan);
        // SAFETY: `pool.download` has completed and joined all worker batches before reading guest RAM.
        let guest_ro = unsafe { std::slice::from_raw_parts(ram_ptr, TEST_RAM_SIZE as usize) };
        assert_eq!(le::u32(guest_ro, off_4k as usize + 128), 0xaaaa_0001);
        assert_eq!(le::u32(guest_ro, off_300k as usize + (264 << 10)), 0xbbbb_0002);
        for c in 0..4usize {
            assert_eq!(le::u32(guest_ro, off_1m as usize + c * (256 << 10) + 256), 0xcccc_0000 | c as u32);
        }

        // Slow path fallback when one BO drops ownership (`life_4k.end()`): skips dropped BO, downloads live BO.
        life_4k.end();
        // SAFETY: `SvmMapping` buffers remain exclusively owned here between pool calls.
        unsafe {
            let s_4k = std::slice::from_raw_parts_mut(svm_4k.ptr as *mut u8, 4096);
            le::put_u32(s_4k, 128, 0xdead_9999);
            let s_1m = std::slice::from_raw_parts_mut(svm_1m.ptr as *mut u8, 1 << 20);
            le::put_u32(s_1m, 512, 0xdddd_4444);
        }
        let dl_partial = pool.download(
            vec![
                DownloadBo { svm: svm_4k, entries: e_4k, life: life_4k, is_scanout: false },
                DownloadBo { svm: svm_1m, entries: e_1m, life: life_1m, is_scanout: false },
            ],
            ram,
        );
        assert_eq!(dl_partial.gone_bos, 1);
        assert_eq!(dl_partial.gone_bytes, 4096);
        // SAFETY: `pool.download` has completed before reading guest RAM.
        let guest_ro = unsafe { std::slice::from_raw_parts(ram_ptr, TEST_RAM_SIZE as usize) };
        assert_eq!(le::u32(guest_ro, off_4k as usize + 128), 0xaaaa_0001);
        assert_eq!(le::u32(guest_ro, off_1m as usize + 512), 0xdddd_4444);
        drop(ram_buf);
    }

    #[test]
    fn boost_notification_before_wait_invalidates_the_idle_snapshot() {
        let dev = MockKgsl::new();
        let pol = Mutex::new(PolicyCtrl::new_deadline());
        {
            let mut ctrl = lock(&pol);
            ctrl.use_sysfs = true;
            ctrl.pol.configure_mid(25);
        }
        let watch = MidWatch::new();

        let t0 = 1_000_000_000u64;
        let observed = watch.generation();
        let (acted, deadline_ns) = watchdog_step(dev.as_ref(), &pol, t0);
        assert!(!acted);
        assert_eq!(deadline_ns, None);

        let t_boost = t0 + 1_000_000;
        let ops_mid = {
            let mut ctrl = lock(&pol);
            let action = ctrl.pol.touch_activity(t_boost);
            assert_eq!(action, Action::Mid);
            plan_policy_action(&mut ctrl, action, Some(7), t_boost)
        };
        assert_eq!(ops_mid.floor, Some(GpuFloor::Mid));
        assert!(ops_mid.wake_watch);
        watch.notify();

        assert!(!watch.wait_if_current(observed, None));
        assert!(!watch.wait_if_current(observed, Some(std::time::Duration::from_secs(60))));

        let observed_mid = watch.generation();
        let (acted, mid_dl) = watchdog_step(dev.as_ref(), &pol, t_boost + 1_000_000);
        assert!(!acted);
        assert_eq!(mid_dl, Some(t_boost + policy::TOUCH_HOLD_NS));

        let t_top = t_boost + 1_000_000;
        let ops_top = {
            let mut ctrl = lock(&pol);
            plan_policy_action(&mut ctrl, Action::Top, Some(7), t_top)
        };
        assert_eq!(ops_top.floor, Some(GpuFloor::Top));
        assert!(ops_top.wake_watch);
        watch.notify();

        assert!(!watch.wait_if_current(observed_mid, Some(std::time::Duration::from_secs(60))));

        let current = watch.generation();
        assert!(watch.wait_if_current(current, Some(std::time::Duration::from_millis(1))));
    }

    #[test]
    #[ignore]
    fn bench_sync_guest_to_svm() {
        use std::hint::black_box;
        use std::time::Instant;

        const SIZE: u64 = 4 << 20; // 4 MiB = 1,024 pages
        const ITERS: usize = 100;

        let mut guest = vec![0u8; SIZE as usize];
        for (i, b) in guest.iter_mut().enumerate() {
            *b = ((i as u32).wrapping_mul(2654435761) >> 24) as u8;
        }

        let dev = MockKgsl::new();
        let alloc = dev.alloc_svm(SIZE, 0).expect("alloc_svm");
        let svm_ptr = dev.mmap_svm(alloc.id, TEST_VA_START, alloc.mmapsize).expect("mmap_svm");
        let live = Arc::new(AtomicU64::new(alloc.mmapsize));
        let svm = SvmMapping {
            id: alloc.id,
            iova: TEST_VA_START,
            ptr: svm_ptr as usize,
            mmapsize: alloc.mmapsize,
            size: SIZE,
            use_writeback: false,
            use_iocoherent: false,
            dev: dev.clone(),
            live,
            hashes: (0..(SIZE / PAGE_SIZE)).map(|_| AtomicU64::new(0)).collect(),
        };
        let ram = GuestRam { host: guest.as_ptr() as usize, phys: TEST_RAM_PHYS, size: SIZE };
        let entries = [Entry::new(TEST_RAM_PHYS, SIZE as u32)];
        let slice = SyncSlice { svm_off: 0, len: SIZE, entry_idx: 0, entry_pos: 0 };

        // Warmup
        for _ in 0..5 {
            let res = sync_guest_to_svm_range(black_box(&entries), ram, black_box(&svm), true, slice);
            black_box(res);
        }

        let t0 = Instant::now();
        let mut copied_total = 0u64;
        let mut scanned_total = 0u64;
        for _ in 0..ITERS {
            let (c, s) = sync_guest_to_svm_range(black_box(&entries), ram, black_box(&svm), true, slice);
            copied_total += c;
            scanned_total += s;
        }
        let elapsed = t0.elapsed();
        black_box((copied_total, scanned_total));
        assert_eq!(copied_total, ITERS as u64 * SIZE);
        assert_eq!(scanned_total, ITERS as u64 * SIZE);

        let ms = elapsed.as_secs_f64() * 1e3;
        let total_gb = (ITERS as f64 * SIZE as f64) / 1e9;
        let gb_s = total_gb / elapsed.as_secs_f64();
        let ms_per_iter = ms / ITERS as f64;
        println!(
            "BENCH bench_sync_guest_to_svm: {ITERS} x 4 MiB ({:.1} MiB) in {ms:.2} ms \
             ({gb_s:.2} GB/s, {ms_per_iter:.2} ms/iter)",
            (ITERS as u64 * SIZE) as f64 / (1024.0 * 1024.0)
        );
    }
}
