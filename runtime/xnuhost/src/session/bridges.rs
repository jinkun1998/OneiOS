// SPDX-License-Identifier: MIT
//! main.c's host bridges (runtime/bridges): CPU placement and cpufreq, haptics, Bluetooth, brightness, the battery,
//! thermal steps, the network (the phone's Wi-Fi, a tap, the stand-in radio), sound, the camera, the video encoder.
//! Each one whose Linux side is missing says so and is left out; nothing else changes.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use onebridges::audio::{AudioBackend, AudioHelper, NullAudio};
use onebridges::battery::{self, Battery};
use onebridges::brightness::{self, Bright};
use onebridges::bt::{hci, hci_hidl, hci_sim};
use onebridges::cpu::{self as bcpu, CpuPlan, Cpufreq, Topology};
use onebridges::devices::{self, bridge_dev, virtio_net, virtio_snd, BridgeConfig};
use onebridges::haptics::{self, Haptic};
use onebridges::hw::{Backend, Bridge};
use onebridges::net::{Net, NetConfig};
use onebridges::sensors::{Hub, Kind as SensorKind, LightFn, Listeners, Motion, MotionFn, PressureFn, ProximityFn};
use onebridges::thermal::{self, Thermal};
use onecamera::link::Camera;
use onecamera::proto::{OC_ROLE_FRONT, OC_ROLE_TELE5, OC_ROLE_WIDE};
use oneencoder::backend::Backend as EncoderBackend;
use oneencoder::decoder::{DecodeBackend, PoolMem, StubDecodeBackend};
use xh_core::{loge, logi};
use xnuloader::machine::{self as xm, Cluster, DeviceKind, Mac, Machine};

use super::board::{add_boot_arg, Slots};
use super::BootFailed;
use crate::config::{self as cfg, Bluetooth, CameraVm, Config, CpuPin, Encoder, Haptics, Wifi};
use crate::{cpu, task};

/// The media pool carved out of the RAM for the video encoder (0: none).
#[derive(Clone, Copy)]
pub struct MediaPool {
    pub pa: u64,
    pub bytes: u64,
}

// ---- CPU placement (the hooks cpu.rs calls: plain fns, so the plan is the process's) -----------------------------

/// The CPU plan as made: the thermal steps narrow `plan` within `base`.
struct Placement {
    plan: CpuPlan,
    base: CpuPlan,
    host: Option<Topology>,
    /// cpu-pin: a vCPU and the iOS thread it runs on one core of its mask
    pin: bool,
    /// cpu-task-pin: the iOS thread stays on its vCPU's one core instead of its kind's mask.
    task_pin: bool,
    /// Host CPUs in clusters with active Qualcomm `core_ctl` isolation (use cluster mask instead of single-core pin).
    core_ctl_mask: u64,
    cpufreq: Option<Arc<Cpufreq>>,
}

static PLACEMENT: OnceLock<Placement> = OnceLock::new();
static CORE_CTL_SAVED: Mutex<Vec<(std::path::PathBuf, String)>> = Mutex::new(Vec::new());
static WALT_SAVED: Mutex<Vec<(std::path::PathBuf, String)>> = Mutex::new(Vec::new());
static SWAPPINESS_SAVED: Mutex<Option<(std::path::PathBuf, String)>> = Mutex::new(None);

fn write_sysfs_value(path: &std::path::Path, value: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    file.write_all(value.as_bytes())
}

/// Raises Qualcomm `core_ctl/min_cpus` to `max_cpus` for each isolated policy cluster under `sys_root`, saving the
/// original trimmed `min_cpus` values in `CORE_CTL_SAVED` so `restore_core_ctl` puts them back on exit.
fn unisolate_core_ctl_under(sys_root: &str, host: &Topology) -> Vec<String> {
    let mut policies: Vec<u32> = host
        .cpu
        .iter()
        .filter(|c| c.present && c.core_ctl_isolated)
        .map(|c| c.policy)
        .collect();
    policies.sort_unstable();
    policies.dedup();

    let mut changes = Vec::new();
    for p in policies {
        let ctl = std::path::Path::new(sys_root).join(format!("devices/system/cpu/cpu{p}/core_ctl"));
        let min_path = ctl.join("min_cpus");
        let Some(enable) = xh_core::fs::read_line(ctl.join("enable")) else { continue };
        if enable.trim() != "1" {
            continue;
        }
        let Some(orig_raw) = xh_core::fs::read_line(&min_path) else { continue };
        let Some(max_raw) = xh_core::fs::read_line(ctl.join("max_cpus")) else { continue };
        let orig_min = orig_raw.trim().to_owned();
        let Ok(min_c) = orig_min.parse::<u32>() else { continue };
        let Ok(max_c) = max_raw.trim().parse::<u32>() else { continue };
        if min_c >= max_c {
            continue;
        }
        match write_sysfs_value(&min_path, &format!("{max_c}\n")) {
            Ok(()) => {
                {
                    let mut saved = CORE_CTL_SAVED.lock().unwrap_or_else(|e| e.into_inner());
                    if !saved.iter().any(|(path, _)| path == &min_path) {
                        saved.push((min_path.clone(), orig_min));
                    }
                }
                let after = xh_core::fs::read_line(&min_path)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| max_c.to_string());
                changes.push(format!("cpu{p} min_cpus {min_c}->{after}"));
            }
            Err(e) => {
                loge!(
                    "cpu: core_ctl cpu{p} min_cpus ({} -> {}): {} (continuing without unisolating)",
                    min_c,
                    max_c,
                    xh_core::sys::error_text(&e)
                );
            }
        }
    }
    changes
}

fn restore_sysfs_saved(
    lock: &Mutex<Vec<(std::path::PathBuf, String)>>,
    label_prefix: &str,
    format_item: impl Fn(&std::path::Path, &str) -> String,
) {
    let saved = {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *g)
    };
    if saved.is_empty() {
        return;
    }
    let mut restored = Vec::new();
    for (path, orig) in saved {
        match write_sysfs_value(&path, &format!("{orig}\n")) {
            Ok(()) => restored.push(format_item(&path, &orig)),
            Err(e) => {
                loge!("{label_prefix} restore {} -> {}: {}", path.display(), orig, xh_core::sys::error_text(&e));
            }
        }
    }
    if !restored.is_empty() {
        logi!("{label_prefix} restored: {}", restored.join(", "));
    }
}

/// Restores any `core_ctl/min_cpus` entries modified at startup by `unisolate_core_ctl_under`.
pub(crate) fn restore_core_ctl() {
    restore_sysfs_saved(&CORE_CTL_SAVED, "cpu: core_ctl", |path, orig| {
        let cpu = path
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("cpu");
        format!("{cpu} min_cpus->{orig}")
    });
}

/// Sets `up_rate_limit_us=0` and `down_rate_limit_us=20000` on each present cpufreq policy under `sys_root` whose
/// `scaling_governor` is `"walt"`, saving original values in `WALT_SAVED` so `restore_walt_tunables` puts them back
/// on exit.
fn tune_walt_under(sys_root: &str, host: &Topology) -> Vec<String> {
    const TARGETS: [(&str, &str, &str); 2] = [("up_rate_limit_us", "0", "up"), ("down_rate_limit_us", "20000", "down")];
    let mut policies: Vec<u32> = host.cpu.iter().filter(|c| c.present).map(|c| c.policy).collect();
    policies.sort_unstable();
    policies.dedup();

    let mut changes = Vec::new();
    for p in policies {
        let policy_dir = std::path::Path::new(sys_root).join(format!("devices/system/cpu/cpufreq/policy{p}"));
        let Some(gov) = xh_core::fs::read_line(policy_dir.join("scaling_governor")) else { continue };
        if gov.trim() != "walt" {
            continue;
        }
        let walt_dir = policy_dir.join("walt");
        let mut policy_changes = Vec::new();
        for (file, target, short) in TARGETS {
            let path = walt_dir.join(file);
            let Some(orig_raw) = xh_core::fs::read_line(&path) else { continue };
            let orig = orig_raw.trim().to_owned();
            if orig == target {
                continue;
            }
            match write_sysfs_value(&path, &format!("{target}\n")) {
                Ok(()) => {
                    {
                        let mut saved = WALT_SAVED.lock().unwrap_or_else(|e| e.into_inner());
                        if !saved.iter().any(|(saved_path, _)| saved_path == &path) {
                            saved.push((path.clone(), orig.clone()));
                        }
                    }
                    let after = xh_core::fs::read_line(&path)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| target.to_string());
                    policy_changes.push(format!("{short} {orig}->{after}"));
                }
                Err(e) => {
                    loge!(
                        "cpu: walt policy{p} {file} ({orig} -> {target}): {} (continuing without tuning)",
                        xh_core::sys::error_text(&e)
                    );
                }
            }
        }
        if !policy_changes.is_empty() {
            changes.push(format!("policy{p} {}", policy_changes.join(", ")));
        }
    }
    changes
}

/// Restores any WALT rate-limit tunables modified at startup by `tune_walt_under`.
pub(crate) fn restore_walt_tunables() {
    restore_sysfs_saved(&WALT_SAVED, "cpu: walt", |path, orig| {
        let policy = path
            .parent()
            .and_then(|d| d.parent())
            .and_then(|d| d.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("policy");
        let short = match path.file_name().and_then(|s| s.to_str()) {
            Some("up_rate_limit_us") => "up",
            Some("down_rate_limit_us") => "down",
            Some(other) => other,
            None => "tunable",
        };
        format!("{policy} {short}->{orig}")
    });
}

/// Reads `vm.swappiness` from `path`; if readable and different from `target`, writes `"{target}\n"` via
/// `write_sysfs_value`, saves the original value in `SWAPPINESS_SAVED` for `restore_swappiness`, and returns
/// `Some("<orig> -> <after>")`. Returns `None` when missing, unreadable, already equal to `target` (so the OneOS
/// switch keeps ownership when it already set it), or on write error.
fn apply_swappiness_at(path: &std::path::Path, target: u32) -> Option<String> {
    let orig_raw = xh_core::fs::read_line(path)?;
    let orig_trimmed = orig_raw.trim().to_owned();
    let orig: u32 = orig_trimmed.parse().ok()?;
    if orig == target {
        return None;
    }
    match write_sysfs_value(path, &format!("{target}\n")) {
        Ok(()) => {
            {
                let mut saved = SWAPPINESS_SAVED.lock().unwrap_or_else(|e| e.into_inner());
                if saved.is_none() {
                    *saved = Some((path.to_path_buf(), orig_trimmed.clone()));
                }
            }
            let after = xh_core::fs::read_line(path)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| target.to_string());
            Some(format!("{orig_trimmed} -> {after}"))
        }
        Err(e) => {
            loge!(
                "memory: vm.swappiness {} ({} -> {}): {} (continuing without changing swappiness)",
                path.display(),
                orig_trimmed,
                target,
                xh_core::sys::error_text(&e)
            );
            None
        }
    }
}

/// Applies `takeover-swappiness=target` to `/proc/sys/vm/swappiness` early in startup if not already equal to
/// `target`, saving the previous value so `restore_swappiness` puts it back on exit.
pub(crate) fn apply_swappiness(target: u32) {
    if let Some(msg) = apply_swappiness_at(std::path::Path::new("/proc/sys/vm/swappiness"), target) {
        logi!("memory: vm.swappiness {msg} (takeover-swappiness={target}; restored on exit)");
    }
}

/// Restores `/proc/sys/vm/swappiness` if modified at startup by `apply_swappiness`.
pub(crate) fn restore_swappiness() {
    let saved = {
        let mut g = SWAPPINESS_SAVED.lock().unwrap_or_else(|e| e.into_inner());
        g.take()
    };
    let Some((path, orig)) = saved else { return };
    match write_sysfs_value(&path, &format!("{orig}\n")) {
        Ok(()) => logi!("memory: vm.swappiness restored -> {orig}"),
        Err(e) => {
            loge!("memory: vm.swappiness restore {} -> {}: {}", path.display(), orig, xh_core::sys::error_text(&e));
        }
    }
}

/// Restores all host sysfs/procfs tunables modified during the session (`core_ctl`, `walt`, `vm.swappiness`).
pub(crate) fn restore_host_tunables() {
    restore_core_ctl();
    restore_walt_tunables();
    restore_swappiness();
}

/// cpu-pin (default on): vCPU `vcpu`'s one host CPU, the rank-th CPU of its plan's mask among the vCPUs of its kind (so
/// the vCPUs of a kind take different CPUs while there are enough). The iOS thread a vCPU runs goes on the same CPU:
/// the hand-off between them is then a switch on one core, not a wake-up of another (docs/booter.md 2.6a: 3 us for a
/// system call there and back against 30 us across cores). Otherwise, and whenever a thermal step leaves fewer CPUs
/// than vCPUs of the kind (pin_mask) or Qualcomm `core_ctl` isolates idle cores in that cluster, the plan's whole mask.
fn place_mask(p: &Placement, vcpu: usize) -> u64 {
    let mask = p.plan.v[vcpu].affinity(); // the thermal step may narrow it
    if !p.pin || mask == 0 || (p.core_ctl_mask & mask) != 0 {
        return mask;
    }
    p.plan.pin_mask(&p.base, vcpu)
}

fn current_place_mask(vcpu: usize) -> u64 {
    PLACEMENT.get().filter(|p| vcpu < p.plan.nvcpu()).map_or(0, |p| place_mask(p, vcpu))
}

/// cpu-task-pin=0: the iOS task thread may use any core of its vCPU's kind while the vCPU itself stays pinned.
fn task_place_mask(p: &Placement, vcpu: usize) -> u64 {
    if p.task_pin {
        return place_mask(p, vcpu);
    }
    p.plan.v.get(vcpu).map(|v| v.affinity()).filter(|mask| *mask != 0).unwrap_or_else(|| place_mask(p, vcpu))
}

fn current_task_place_mask(vcpu: usize) -> u64 {
    PLACEMENT.get().filter(|p| vcpu < p.plan.nvcpu()).map_or(0, |p| task_place_mask(p, vcpu))
}

fn place(tid: i32, vcpu: usize) {
    let Some(p) = PLACEMENT.get().filter(|p| vcpu < p.plan.nvcpu()) else { return };
    let mask = place_mask(p, vcpu);
    if let Err(e) = bcpu::set_affinity(tid, mask) {
        if tid == 0 {
            loge!("cpu: vCPU {} on host CPUs {:#x}: {}", vcpu, mask, xh_core::sys::error_text(&e));
        }
    }
    // A vCPU thread starting while a thermal-cap-uclamp-max ceiling already stands inherits the ceiling at once.
    if tid == 0 {
        let hi = cpu::THERMAL_UCLAMP_MAX.load(Acquire);
        if hi < 1024 {
            let (flags, lo, max) = vcpu_ceiling_setattr(hi, 0);
            let _ = task::sched_setattr_uclamp(0, flags, lo, max);
        }
    }
}

fn task_place(tid: i32, vcpu: usize) {
    let Some(p) = PLACEMENT.get().filter(|p| vcpu < p.plan.nvcpu()) else { return };
    let mask = task_place_mask(p, vcpu);
    if let Err(e) = bcpu::set_affinity(tid, mask) {
        if tid == 0 {
            loge!("cpu: iOS task on host CPUs {:#x}: {}", mask, xh_core::sys::error_text(&e));
        }
    }
}

/// Refreshes vCPU affinities on clusters with Qualcomm `core_ctl` isolation when the kernel wakes up isolated
/// cores after startup (e.g. Fold4 SM8475 waking CPUs 5 and 7 after initial `0xf0 -> 0x50` intersection at idle).
pub(crate) fn core_ctl_tick() {
    use std::sync::atomic::AtomicU64;
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    static LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
    static REFRESHES_SINCE_LOG: AtomicU64 = AtomicU64::new(0);
    let Some(p) = PLACEMENT.get().filter(|p| p.core_ctl_mask != 0) else { return };
    let now_ms = xh_core::time::monotonic_ns() / 1_000_000;
    let prev = LAST_MS.load(Relaxed);
    if now_ms.saturating_sub(prev) < 1000 {
        return;
    }
    LAST_MS.store(now_ms, Relaxed);
    let mut widened = false;
    let mut changes = Vec::new();
    for i in 0..p.plan.nvcpu() {
        let want = place_mask(p, i);
        if (want & p.core_ctl_mask) == 0 {
            continue;
        }
        let tid = vcpu_tid(i);
        if tid <= 0 {
            continue;
        }
        let Ok(got) = bcpu::get_affinity(tid) else { continue };
        if got != want {
            let _ = bcpu::set_affinity(tid, want);
            let after = bcpu::get_affinity(tid).unwrap_or(got);
            if (after & !got) != 0 {
                widened = true;
                changes.push(format!("cpu{i}:{got:#x}->{after:#x}"));
            }
        }
    }
    if widened {
        task::PLACE_EPOCH.fetch_add(1, AcqRel);
        let n = REFRESHES_SINCE_LOG.fetch_add(1, Relaxed) + 1;
        let last_log = LAST_LOG_MS.load(Relaxed);
        if last_log == 0 {
            LAST_LOG_MS.store(now_ms, Relaxed);
            REFRESHES_SINCE_LOG.store(0, Relaxed);
            logi!("cpu: core_ctl refreshed vCPU affinities: {}", changes.join(", "));
        } else if now_ms.saturating_sub(last_log) >= 60_000 {
            LAST_LOG_MS.store(now_ms, Relaxed);
            REFRESHES_SINCE_LOG.store(0, Relaxed);
            logi!("cpu: core_ctl: 60 s: +{} affinity refreshes (last: {})", n, changes.join(", "));
        }
    }
}

fn vcpu_tid(vcpu: usize) -> i32 {
    if vcpu < cpu::ncpu() {
        cpu::vcpu(vcpu).tid.load(Relaxed)
    } else {
        0
    }
}

/// `sched_setattr(2)` flags: keep policy & nice, set `uclamp.max` alone (safe when lifting to 1024).
const SCHED_FLAG_UCLAMP_MAX: u64 = 0x18 | 0x40;
/// `sched_setattr(2)` flags: keep policy & nice, set `uclamp.min` and `uclamp.max` atomically (required when lowering
/// `uclamp.max` so Linux never rejects the call with `EINVAL` when the thread's existing `uclamp.min` exceeds `hi`).
const SCHED_FLAG_UCLAMP_BOTH: u64 = 0x18 | 0x20 | 0x40;

/// Clamps a vCPU's requested `uclamp.min` so `cpu::quantize_uclamp` (which rounds non-zero values up to 64-unit
/// buckets) never exceeds the active thermal ceiling `hi`.
const fn clamp_for_own_uclamp(lo: u32, hi: u32) -> u32 {
    let hi = if hi > 1024 { 1024 } else { hi };
    if cpu::quantize_uclamp(lo) <= hi {
        lo
    } else {
        hi & !63
    }
}

/// `sched_setattr(2)` `(flags, uclamp.min, uclamp.max)` for applying thermal ceiling `hi` to a vCPU carrying `cur_lo`:
/// - Lowering (`hi < 1024`): sets both `UTIL_CLAMP_MIN` and `UTIL_CLAMP_MAX` atomically with `lo <= hi` (and
///   `quantize_uclamp(lo) <= hi`). Setting `UTIL_CLAMP_MAX` alone returns `EINVAL` whenever the vCPU's current
///   `uclamp.min > hi` (boot11 on S24 Ultra: 7 of 8 vCPU threads rejected `uclamp.max 448` at `sleeping` 50.2 C).
/// - Lifting (`hi >= 1024`): sets `UTIL_CLAMP_MAX = 1024` alone so concurrent `own_uclamp` updates are untouched.
const fn vcpu_ceiling_setattr(hi: u32, cur_lo: u32) -> (u64, u32, u32) {
    if hi < 1024 {
        (SCHED_FLAG_UCLAMP_BOTH, clamp_for_own_uclamp(cur_lo, hi), hi)
    } else {
        (SCHED_FLAG_UCLAMP_MAX, 0, 1024)
    }
}

/// The guest's request for a vCPU as a clamp (cpu.rs set_uclamp): what its CLPC stand-in asks for it (DroidVMCpufreq's
/// SET_PERF, Cpufreq::requested_util). thread_run gives the iOS thread it releases cpu::release_floor of it, which adds
/// the thread's class and the GPU path's animation clamp.
fn vcpu_uclamp(vcpu: usize) -> u32 {
    let Some(p) = PLACEMENT.get() else { return 0 };
    match p.cpufreq.as_ref().filter(|_| vcpu < p.plan.nvcpu()) {
        Some(f) => {
            let raw = f.requested_util(vcpu).min(1024);
            clamp_for_own_uclamp(raw, cpu::THERMAL_UCLAMP_MAX.load(Acquire))
        }
        None => 0,
    }
}

/// The guest changed its request for `vcpu` (DroidVMCpufreq writes its own window, on that vCPU's thread): the vCPU's
/// own clamp follows at once, for the kernel's work up to the next release (which sets the released thread's floor).
/// Before 2026-11-23 the device set the vCPU thread's clamp itself, and drm2kgsl's boost overwrote it (and back).
fn cpufreq_apply(vcpu: usize, util: u32) {
    if let Some(v) = cpu::current().filter(|v| v.index() == vcpu) {
        let clamped = clamp_for_own_uclamp(util, cpu::THERMAL_UCLAMP_MAX.load(Acquire));
        cpu::own_uclamp_active(v, clamped, cpu::counter());
    }
}

/// thermal-cap-uclamp-max (0: off, the default): the thermal step's uclamp.max ceiling in place of fewer cores
/// ([`set_thermal_ceiling`]; `cpu::THERMAL_UCLAMP_MAX` says why).
static THERMAL_CEILING: AtomicU32 = AtomicU32::new(0);

/// Sets thermal-cap-uclamp-max's ceiling (1..=1023; 0 off) before the thermal bridge opens: the config key's value, or
/// else `ONEIOS_THERMAL_CAP_UCLAMP_MAX` from xnuhost's environment.
pub fn set_thermal_ceiling(ceiling: u32) {
    THERMAL_CEILING.store(if ceiling < 1024 { ceiling } else { 0 }, Relaxed);
}

/// The thermal bridge's step (cap_for): the vCPUs and the iOS threads they run keep to fewer, slower cores while the
/// phone is hot; with thermal-cap-uclamp-max, all their cores at a uclamp.max instead. Affinities of xnuhost's own threads and its tasks' only: they end with the session, nothing outside
/// the process is written, so a SIGKILL leaves nothing to restore.
fn thermal_step(state: &thermal::State) {
    let Some(p) = PLACEMENT.get() else { return };
    let Some(host) = &p.host else { return };
    if let Some(hi) = cpu::thermal_ceiling(state.cap, THERMAL_CEILING.load(Relaxed)) {
        // thermal-cap-uclamp-max (opt-in): every vCPU keeps its cores (the plan is not narrowed, no thread is moved);
        // the step sets uclamp.max (and lowers uclamp.min <= hi atomically so Linux never rejects with EINVAL) on
        // every vCPU thread now and on each iOS thread at its next release (cpu::THERMAL_UCLAMP_MAX, task.rs
        // thread_run). Ordering: publish a lowered ceiling before clamping threads; lift threads before clearing.
        let n = p.plan.nvcpu().min(cpu::ncpu());
        let (mut set, mut active) = (0usize, 0usize);
        if hi < 1024 {
            cpu::THERMAL_UCLAMP_MAX.store(hi, Release);
            for i in 0..n {
                let v = cpu::vcpu(i);
                // Keep cpu-ui-hold-ms idle clamp within the ceiling too.
                let ui_cap = clamp_for_own_uclamp(v.ui_clamp.load(Relaxed), hi);
                v.ui_clamp.fetch_min(ui_cap, Relaxed);
                let tid = v.tid.load(Acquire);
                if tid > 0 {
                    active += 1;
                    // Never boost an idle vCPU thread when applying a thermal ceiling; store `lo` (not `fetch_min`)
                    // on success so `v.own_uclamp` always reflects the kernel's actual `uclamp.min`.
                    let cur_lo = if v.idle.load(Acquire) != 0 { 0 } else { v.own_uclamp.load(Relaxed) };
                    let (flags, lo, max) = vcpu_ceiling_setattr(hi, cur_lo);
                    if task::sched_setattr_uclamp(tid, flags, lo, max) == 0 {
                        v.own_uclamp.store(lo, Relaxed);
                        set += 1;
                    }
                }
            }
        } else {
            for i in 0..n {
                let tid = cpu::vcpu(i).tid.load(Acquire);
                if tid > 0 {
                    active += 1;
                    let (flags, lo, max) = vcpu_ceiling_setattr(1024, 0);
                    if task::sched_setattr_uclamp(tid, flags, lo, max) == 0 {
                        set += 1;
                    }
                }
            }
            cpu::THERMAL_UCLAMP_MAX.store(1024, Release);
        }
        let of_active = if set != active { format!(" (of {active})") } else { String::new() };
        logi!(
            "thermal: step {} ({}): every vCPU keeps its host CPUs; uclamp.max {} on {}{} vCPU threads and on the iOS \
             threads at their next release (thermal-cap-uclamp-max)",
            state.cap,
            thermal::level_name(state.level),
            hi,
            set,
            of_active
        );
        return;
    }
    p.plan.cap(&p.base, host, state.cap);
    task::PLACE_EPOCH.fetch_add(1, AcqRel);
    for i in 0..p.plan.nvcpu() {
        let tid = vcpu_tid(i);
        if tid > 0 {
            place(tid, i);
        }
    }
    let last = p.plan.v.last().map_or(0, |v| v.affinity());
    logi!(
        "thermal: step {} ({}): P vCPUs on host CPUs {:#x}{}",
        state.cap,
        thermal::level_name(state.level),
        last,
        if state.cap != 0 { "" } else { " (all of their kind)" }
    );
}

/// The host's cores as read at start (named files only, runtime/bridges/cpu), what each vCPU is described as to iOS,
/// and the cpuset xnuhost runs in: a cpuset of fewer CPUs (Android's background or system-background) would keep the
/// vCPUs off the X4 and the A720s whatever cpu-pin asks, so its CPUs are said here (host-overhead, 2026-11-15).
fn core_name(implementer: u32, part: u32) -> &'static str {
    match (implementer, part) {
        (0x51, 0x001 | 0x002) => "Qualcomm Oryon",
        (0x51, 0x800 | 0x802 | 0x804) => "Kryo Gold",
        (0x51, 0x801 | 0x803 | 0x805) => "Kryo Silver",
        (_, 0xd80) => "Cortex-A520",
        (_, 0xd81) => "Cortex-A720",
        (_, 0xd82) => "Cortex-X4",
        (_, 0xd46) => "Cortex-A510",
        (_, 0xd4d) => "Cortex-A715",
        (_, 0xd47) => "Cortex-A710",
        (_, 0xd4e) => "Cortex-X3",
        (_, 0) => "unknown",
        _ => "an Arm core",
    }
}

fn log_cpu_layout(host: &Topology, plan: &CpuPlan) {
    for (c, h) in host.cpu.iter().enumerate().filter(|(_, h)| h.present) {
        let capped = h.scaling_max_khz != 0 && h.scaling_max_khz < h.max_khz;
        logi!(
            "cpu: host CPU {}: {} (part {:#x}), {}, frequency domain of CPU {}, capacity {}, {}-{} kHz{}{}{}",
            c,
            core_name(h.implementer, h.part),
            h.part,
            h.kind.letter(),
            h.policy,
            h.capacity,
            h.min_khz,
            h.max_khz,
            if h.boost_khz != 0 { " (top as a boost frequency)" } else { "" },
            if capped { "; capped now: scaling_max_freq " } else { "" },
            if capped { h.scaling_max_khz.to_string() } else { String::new() }
        );
    }
    for (i, v) in plan.v.iter().enumerate() {
        logi!(
            "cpu: vCPU {} ({}) is described to iOS as host CPU {}: {}-{} kHz, {} table entries, capacity {}",
            i,
            v.kind.letter(),
            v.host_cpu,
            v.min_khz,
            v.max_khz,
            v.freq_khz.len(),
            v.capacity
        );
    }
    let boost = xh_core::fs::read_line("/sys/devices/system/cpu/cpufreq/boost").unwrap_or_default();
    let cpuset = xh_core::fs::read_line("/proc/self/cpuset").unwrap_or_default();
    let allowed = xh_core::fs::key_line("/proc/self/status", "Cpus_allowed_list:").unwrap_or_default();
    logi!(
        "cpu: xnuhost's cpuset {}, CPUs allowed {}; cpufreq boost {}",
        if cpuset.is_empty() { "(none)" } else { &cpuset },
        if allowed.is_empty() { "?" } else { &allowed },
        if boost.is_empty() { "(no switch)" } else { &boost }
    );
    log_governors(host);
}

/// Each frequency domain's governor and the tunables that set how fast it climbs and falls (2026-11-23): with One UI's
/// power HAL gone the governor alone picks the clocks, and nothing said what it runs with. Read only, named files only:
/// `policyN/scaling_governor`, then `policyN/<governor>/<name>` for the names below that exist (WALT's and schedutil's),
/// and WALT's `sched_boost`. Nothing is written.
fn log_governors(host: &Topology) {
    const TUNABLES: [&str; 10] = [
        "rate_limit_us",
        "up_rate_limit_us",
        "down_rate_limit_us",
        "hispeed_load",
        "hispeed_freq",
        "target_loads",
        "pl",
        "boost",
        "rtg_boost_freq",
        "adaptive_high_freq",
    ];
    let mut seen = 0u64;
    for h in host.cpu.iter().filter(|h| h.present) {
        let n = h.policy;
        if n >= 64 || seen >> n & 1 != 0 {
            continue;
        }
        seen |= 1 << n;
        let dir = format!("/sys/devices/system/cpu/cpufreq/policy{n}");
        let gov = xh_core::fs::read_line(format!("{dir}/scaling_governor")).unwrap_or_default();
        let mut line = format!("cpu: policy{n}: governor {}", if gov.is_empty() { "?" } else { &gov });
        let name_ok = !gov.is_empty() && gov.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        let mut first = true;
        for t in TUNABLES.iter().filter(|_| name_ok) {
            if let Some(v) = xh_core::fs::read_line(format!("{dir}/{gov}/{t}")) {
                line += &format!("{}{t} {}", if first { "; " } else { ", " }, v.trim());
                first = false;
            }
        }
        logi!("{line}");
    }
    if let Some(v) = xh_core::fs::read_line("/proc/sys/walt/sched_boost") {
        logi!("cpu: WALT sched_boost {}", v.trim());
    }
}

/// The CPU plan: E vCPUs first, then P, each placed on its kind of host core; the cpufreq device; the uclamp hook.
fn plan_cpus(config: &Config, machine: &mut Machine) -> bool {
    let n = config.ncpu as usize;
    // cpu-fast-first=1 / ONEIOS_CPU_FAST_FIRST=1 (a host row's environment, the S25 Ultra's): the P vCPUs XNU fills
    // first on the fastest cores (bridges/cpu/topology.rs CpuPlan::make_ordered).
    let fast_first =
        config.cpu_fast_first.unwrap_or_else(|| std::env::var("ONEIOS_CPU_FAST_FIRST").is_ok_and(|v| v == "1"));
    // ONEIOS_CPU_ALL_P=1 (the S25 Ultra's row): no host core lent as E (CpuPlan::make_with): every vCPU is P.
    let lend_e = !std::env::var("ONEIOS_CPU_ALL_P").is_ok_and(|v| v == "1");
    let Some((mut host, mut plan)) =
        Topology::read("/sys").and_then(|h| CpuPlan::make_with(&h, n, false, fast_first, lend_e).map(|p| (h, p)))
    else {
        logi!("cpu: no host topology under /sys: vCPUs are not placed");
        return false;
    };
    if config.cpu_core_ctl_unisolate && host.core_ctl_mask() != 0 {
        let changes = unisolate_core_ctl_under("/sys", &host);
        if !changes.is_empty() {
            logi!("cpu: core_ctl unisolated: {} (restored on exit)", changes.join(", "));
        }
        if let Some((h, p)) =
            Topology::read("/sys").and_then(|h| CpuPlan::make_with(&h, n, false, fast_first, lend_e).map(|p| (h, p)))
        {
            host = h;
            plan = p;
        }
    }
    if config.cpu_walt_tune {
        let changes = tune_walt_under("/sys", &host);
        if !changes.is_empty() {
            logi!("cpu: walt tuned: {} (restored on exit)", changes.join("; "));
        }
    }
    for (i, v) in plan.v.iter().enumerate().take(n) {
        machine.cpu_cluster[i] = if v.kind.letter() == 'E' { Cluster::E } else { Cluster::P };
        cpu::vcpu(i).kind.store(v.kind.letter() as u8, Relaxed);
        // E vCPUs first, then P
    }
    // uclamp-rule=all (docs/switches.md): the device sets the vCPU thread's clamp itself, as before 03d85ac
    let cpufreq = Arc::new(if cpu::UCLAMP_ALL.load(Relaxed) {
        Cpufreq::new(&plan, Some(Box::new(vcpu_tid)))
    } else {
        Cpufreq::with_apply(&plan, Box::new(cpufreq_apply))
    });
    let size = n as u64 * bcpu::CPUFREQ_WINDOW;
    let cpufreq = match xh_core::mmio::bus().add(xm::BOARD_CPUFREQ, size, "cpufreq", cpufreq.clone()) {
        Ok(()) => {
            machine.cpufreq_base = xm::BOARD_CPUFREQ;
            machine.cpufreq_size = size;
            Some(cpufreq)
        }
        Err(_) => None,
    };
    let pin = config.cpu_pin != CpuPin::Off;
    // cpu-pin-core-ctl=1 / ONEIOS_CPU_PIN_CORE_CTL=1 (a host row's environment, the S25 Ultra's): one core a vCPU even
    // where core_ctl may isolate idle cores. On the SM-S938B the pins held in every session before the cluster masks
    // (0.1.53-s25u.25/.27: `cpu2` always on host CPU 6); with the masks (0.1.54-s25u.1) the vCPUs and their iOS threads
    // ran on different cores, the host's irq time went from 12-25 % to 98 %, and backboardd's system calls took 3-8
    // times as long.
    let pin_core_ctl =
        config.cpu_pin_core_ctl.unwrap_or_else(|| std::env::var("ONEIOS_CPU_PIN_CORE_CTL").is_ok_and(|v| v == "1"));
    let host_core_ctl = host.core_ctl_mask();
    let core_ctl_mask = if pin_core_ctl { 0 } else { host_core_ctl };
    let placement = Placement {
        base: plan.clone(),
        plan,
        host: Some(host),
        pin,
        task_pin: config.cpu_task_pin,
        core_ctl_mask,
        cpufreq,
    };
    let p = PLACEMENT.get_or_init(|| placement);
    cpu::set_place(Some(place));
    cpu::set_place_mask(Some(current_place_mask));
    cpu::set_task_place(Some(task_place));
    cpu::set_task_place_mask(Some(current_task_place_mask));
    cpu::set_uclamp(Some(vcpu_uclamp));
    let host = p.host.as_ref().expect("the host's topology");
    logi!(
        "cpu: {} E + {} P vCPUs on the host's {} E + {} P cores{}",
        p.plan.n_e,
        p.plan.n_p,
        host.n_e,
        host.n_p,
        if pin && p.task_pin && fast_first {
            concat!(
                "; each vCPU and the iOS thread it runs on one core (cpu-pin=1), ",
                "the P vCPUs on the fastest cores first (ONEIOS_CPU_FAST_FIRST=1)"
            )
        } else if pin && p.task_pin {
            "; each vCPU and the iOS thread it runs on one core (cpu-pin=1)"
        } else if pin {
            "; each vCPU on one core, its iOS threads on that kind's mask (cpu-task-pin=0)"
        } else {
            " (cpu-pin=0: a vCPU on any core of its kind)"
        }
    );
    if pin && core_ctl_mask != 0 {
        logi!(
            "cpu: Qualcomm core_ctl isolation active on host CPUs {:#x}: using cluster mask instead of single-core pins there",
            core_ctl_mask
        );
    } else if pin && pin_core_ctl && host_core_ctl != 0 {
        logi!(
            "cpu: keeping 1:1 core pins despite Qualcomm core_ctl on host CPUs {:#x} (ONEIOS_CPU_PIN_CORE_CTL=1)",
            host_core_ctl
        );
    }
    if pin {
        for i in 0..n {
            logi!("cpu{}: host CPU mask {:#x}", i, place_mask(p, i));
        }
    }
    log_cpu_layout(host, &p.plan);
    true
}

/// A bench run (cpu-pin=2): vCPU i and the iOS thread it runs on host CPU i, as cpu-pin does on the phone.
fn pin_by_index(config: &Config) {
    let mut plan = CpuPlan::default();
    for i in 0..config.ncpu as usize {
        let v = bcpu::Vcpu::default();
        v.affinity.store(1 << (i % 64), Relaxed);
        plan.v.push(v);
    }
    // the masks are single CPUs already: no pinning within them
    let placement = Placement {
        base: plan.clone(),
        plan,
        host: None,
        pin: false,
        task_pin: config.cpu_task_pin,
        core_ctl_mask: 0,
        cpufreq: None,
    };
    let _ = PLACEMENT.set(placement);
    cpu::set_place(Some(place));
    cpu::set_place_mask(Some(current_place_mask));
    cpu::set_task_place(Some(task_place));
    cpu::set_task_place_mask(Some(current_task_place_mask));
    logi!("cpu: cpu-pin=2: vCPU i and the iOS thread it runs on host CPU i");
}

// ---- the bridges --------------------------------------------------------------------------------------------------

/// What the session keeps of the bridges, to close them at the stop.
#[derive(Default)]
pub struct Bridges {
    pub audio: Option<Arc<AudioHelper>>,
    pub haptic: Option<Arc<Haptic>>,
    pub camera: Option<Arc<Camera>>,
    pub brightness: Option<Arc<Bright>>,
    pub battery: Option<Arc<Battery>>,
    pub thermal: Option<Arc<Thermal>>,
    pub(super) keystore: Option<super::keystore::Keystore>,
    /// the sensor hub's streams (closed first at the stop)
    pub sensors: Option<Arc<Hub>>,
    /// a tap and oneios-net.sh's NAT are up (undone at the stop)
    pub net_up: bool,
    /// wlan0 is the guest's en0 (runtime/bridges/wifi)
    pub wifi_up: bool,
    /// opt-in AIDL IRadio* v2 client when wifi=cell runs with ONEIOS_CELL_IRADIO=1 (detached at stop)
    pub cell: Option<onecell::client::RadioClient>,
    runtime: String,
    /// the haptics line's counters at its last line, and when
    haptic_shown: Mutex<Option<(u64, onebridges::haptics::HapticStats)>>,
}

/// The brightness bridge, for the input thread's power key.
static BRIGHT: OnceLock<Arc<Bright>> = OnceLock::new();

/// A power-key press from the evdev reader: the touch IC woken (iOS turns its display on or off next).
fn power_key_pressed() {
    if let Some(b) = BRIGHT.get() {
        b.key();
    }
}

/// bluetooth=sim: the guest's /bluetooth node as with the phone's controller (H4, transport 1), with a made-up address
/// that the stand-in controller reports too.
fn bt_sim_on(m: &mut Machine) {
    m.bt_transport = 1;
    m.bt_speed = 3_000_000;
    m.bt_mac = m.mac(Mac::Bluetooth);
    hci_sim::set_address(m.bt_mac);
    logi!("bluetooth: on: a stand-in controller (bluetooth=sim), address {}; no radio, no HAL", mac_text(&m.bt_mac));
}

fn mac_text(a: &[u8; 6]) -> String {
    a.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// sh <runtime>/bin/oneios-net.sh VERB: the tap's address, forwarding and NAT (up), undone (down).
fn net_script(runtime: &str, verb: &str) -> bool {
    if runtime.is_empty() {
        return false;
    }
    let script = format!("{runtime}/bin/oneios-net.sh");
    let output = std::process::Command::new("sh").arg(&script).arg(verb).output();
    let code = output.as_ref().map_or(-1, |o| o.status.into_raw_status_code());
    if let Ok(o) = output.as_ref() {
        // Its lines into this log as before, and the uplink's gateway for the bridge's DNS relay (`gateway: A.B.C.D`
        // or `gateway: none`, at each `up`, also one a `follow` runs).
        for line in String::from_utf8_lossy(&o.stdout).lines().chain(String::from_utf8_lossy(&o.stderr).lines()) {
            logi!("{line}");
            if let Some(gateway) = line.strip_prefix("oneios-net: gateway: ") {
                onebridges::net::set_dns_gateway(net_gateway(gateway));
            }
        }
    }
    if code != 0 {
        loge!("network: `oneios-net.sh {}` ended with status {}: the guest has no route out", verb, code);
    }
    code == 0
}

/// The phone's interfaces with an IPv4 address, as `ip -4 -o addr show` gives them (`N: NAME    inet A/P ...`).
fn host_ipv4() -> Vec<(String, String)> {
    let Ok(out) = std::process::Command::new("ip").args(["-4", "-o", "addr", "show"]).output() else {
        return Vec::new();
    };
    parse_ipv4(&String::from_utf8_lossy(&out.stdout))
}

fn parse_ipv4(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let name = w.nth(1)?.trim_end_matches(':');
            (w.next()? == "inet").then(|| (name.to_owned(), w.next().unwrap_or("").to_owned()))
        })
        .filter(|(n, _)| n != "lo")
        .collect()
}

/// The mobile data interface to use instead of the Wi-Fi chip: None while wlan0 has an address (One UI was on Wi-Fi at
/// the switch, which iOS then joins itself). The modem's own (rmnet*, ccmni*) before 464XLAT's IPv4 side (v4-*).
fn mobile_instead_of_wifi(ipv4: &[(String, String)]) -> Option<String> {
    if ipv4.iter().any(|(n, _)| n.starts_with("wlan")) {
        return None;
    }
    let mobile =
        |prefixes: &[&str]| ipv4.iter().map(|(n, _)| n).find(|n| prefixes.iter().any(|p| n.starts_with(p))).cloned();
    mobile(&["rmnet", "ccmni"]).or_else(|| mobile(&["v4-rmnet", "v4-ccmni"]))
}

/// Builds the lasting `cell:` startup line for `wifi=cell` from `getprop` and `ip -4 route get 1.1.1.1`
/// (both work when zygote/system_server is stopped in a session).
#[cfg(test)]
fn cell_startup_line(getprop: &str, route_get: &str) -> String {
    onecell::Snapshot::parse_session(getprop, route_get).summary()
}

/// Logs the phone's cellular / uplink summary at `wifi=cell` startup (never invokes `dumpsys`, since zygote
/// is stopped in a session) and gives the 0-based slot whose SIM is READY (else has a card), from `gsm.sim.state`.
fn log_cell_startup() -> Option<usize> {
    let getprop = std::process::Command::new("getprop")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let route = std::process::Command::new("ip")
        .args(["-4", "route", "get", "1.1.1.1"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let snap = onecell::Snapshot::parse_session(&getprop, &route);
    logi!("{}", snap.summary());
    snap.data_slot()
}

/// A `key=0|1` of xnuhost.conf when given, else the environment variable NAME (`1`: on), else off.
fn env_or_conf(conf: Option<bool>, name: &str) -> bool {
    conf.unwrap_or_else(|| std::env::var(name).is_ok_and(|v| v == "1"))
}

/// `oneios-net.sh`'s gateway text as an address: `A.B.C.D`, or None (`none`, anything else).
fn net_gateway(text: &str) -> Option<[u8; 4]> {
    let ip: std::net::Ipv4Addr = text.trim().parse().ok()?;
    Some(ip.octets()).filter(|o| *o != [0; 4])
}

/// The tap is the guest's: `oneios-net.sh follow` once a minute from the tap's receive thread, on a thread of its own
/// (the script takes some milliseconds), so the guest's route follows the phone's default network: Wi-Fi gone ->
/// mobile data, or back, or a first uplink when there was none at `up` (2026-11-30: `up` bound the route to the
/// network of the switch, wlan0 in every S25 Ultra session, for the whole session). True: the tap's routing is ours
/// to undo at the stop (`down` is idempotent, also after an `up` that found no uplink).
fn net_follow(runtime: &str) -> bool {
    if runtime.is_empty() {
        return false;
    }
    let runtime = runtime.to_owned();
    onebridges::net::on_minute(Box::new(move || {
        let runtime = runtime.clone();
        let _ = std::thread::Builder::new().name("net-follow".into()).spawn(move || net_script(&runtime, "follow"));
    }));
    true
}

trait RawStatus {
    fn into_raw_status_code(self) -> i32;
}
impl RawStatus for std::process::ExitStatus {
    /// system(3)'s status: the wait status as it is.
    fn into_raw_status_code(self) -> i32 {
        use std::os::unix::process::ExitStatusExt;
        self.into_raw()
    }
}

/// An executable in the runtime's bin/.
fn runtime_bin(runtime: &str, name: &str) -> Option<String> {
    if runtime.is_empty() {
        return None;
    }
    let path = format!("{runtime}/bin/{name}");
    let c = std::ffi::CString::new(path.as_str()).ok()?;
    // SAFETY: access with a NUL-terminated path.
    (unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0).then_some(path)
}

/// The speaker's output latency for the guest (DroidVMAudio.cpp as staged publishes the boot argument
/// oneios-audio-latency=FRAMES as the device's "output latency"): what the helper measures on its stream before the
/// guest boots (the guest's speaker hands each period on as it starts, so nothing is added for the guest), unless the
/// boot arguments already say it. ONEIOS_AUDIO_PROBE=0: no probe, the kernel's default.
fn audio_latency_arg(config: &mut Config, audio: &dyn AudioBackend) {
    const KEY: &str = "oneios-audio-latency=";
    if let Some(at) = config.boot_args.find(KEY) {
        let rest = &config.boot_args[at + KEY.len()..];
        let frames = xh_core::parse::leading_u64(rest, 10).map_or(0, |(v, _)| v as u32);
        audio.told(frames);
        logi!(
            "audio: output latency {} frames ({} ms): the boot arguments' oneios-audio-latency, not measured",
            frames,
            frames / 48
        );
        return;
    }
    if std::env::var("ONEIOS_AUDIO_PROBE").is_ok_and(|v| v == "0") {
        logi!("audio: ONEIOS_AUDIO_PROBE=0: the kernel's default output latency");
        return;
    }
    // 3 s: on a dead MMAP stream the helper gives up as soon as its writer has counted 600 ms of timeouts (about a
    // second), and its fallback opens a mixer track without waiting on that track (the probe's 1.5 s are only spent on
    // a stream that reads but gives no timestamp). The old 2 s left too little room for the fallback's open.
    let frames = match audio.probe_latency(3000) {
        Ok(f) if f > 0 => f,
        Ok(_) => {
            logi!(
                "audio: speaker latency not measured ({}): the kernel's default output latency",
                xh_core::sys::strerror(libc::EIO)
            );
            return;
        }
        Err(e) => {
            logi!(
                "audio: speaker latency not measured ({}): the kernel's default output latency",
                xh_core::sys::strerror(e)
            );
            return;
        }
    };
    if add_boot_arg(&mut config.boot_args, &format!("{KEY}{frames}")).is_err() {
        loge!(
            "audio: no room in the boot arguments for oneios-audio-latency={}: the kernel's default output latency",
            frames
        );
        return;
    }
    audio.told(frames);
    logi!(
        "audio: speaker latency {} frames ({} ms) measured by the helper: oneios-audio-latency={}",
        frames,
        frames / 48,
        frames
    );
}

/// The guest codec archive (kernel/patches/oneios-hosted/codec) publishes iOS's paravirtualized VideoToolbox driver
/// with this boot argument (DroidVMVTParavirt.cpp); droidvm-media (default on) brings up the transport.
fn encoder_boot_argument(config: &mut Config) {
    if !config.boot_args.contains("droidvm-vt-paravirt=") {
        let _ = add_boot_arg(&mut config.boot_args, "droidvm-vt-paravirt=1");
    }
}

/// The encoder device over a backend, in the media pool, decoding with what `decoder` makes over the pool's host
/// mapping (2026-11-24: the helper's MediaCodec in a session, the stand-in on a PC boot; none: an encoder only).
fn encoder_device(
    slots: &mut Slots,
    machine: &mut Machine,
    pool: MediaPool,
    backend: Arc<dyn EncoderBackend>,
    decoder: impl FnOnce(PoolMem) -> Option<Arc<dyn DecodeBackend>>,
) -> bool {
    let host = crate::mem::ram(pool.pa, pool.bytes).map_or(std::ptr::null_mut(), |p| p.as_ptr());
    // SAFETY: the media pool is guest RAM mapped for the process's life (mem::map), pool.bytes long at `host`.
    let decoder = unsafe { PoolMem::new(host, pool.bytes) }.and_then(decoder);
    let (base, spi) = slots.next();
    // SAFETY: as above.
    let dev = unsafe { oneencoder::media_device::create(base, spi, Some(backend), decoder, host, pool.pa, pool.bytes) };
    if dev.is_none() {
        return false;
    }
    machine.media_pool_base = pool.pa;
    machine.media_pool_size = pool.bytes;
    slots.add(DeviceKind::Media);
    true
}

/// Minimum host interval between motion frames sent to the guest, honouring `sensors-hz` (`5..=200`, default `50` ->
/// `20_000_000 ns == motion::MIN_INTERVAL_NS`). On hosts where the sensor hub ignores the requested ODR (Samsung SSC
/// streams at ~237 Hz on SM-S928B), this ensures lowering `sensors-hz` actually caps virtio-input motion wakeups.
const fn motion_interval_ns(sensors_hz: u32) -> u64 {
    let hz = if sensors_hz < 5 {
        5
    } else if sensors_hz > 200 {
        200
    } else {
        sensors_hz
    };
    1_000_000_000 / (hz as u64)
}

/// A bridge device with its config; adds its slot.
fn bridge_device(slots: &mut Slots, config: BridgeConfig) -> bool {
    let (base, spi) = slots.next();
    let ok = bridge_dev::create(base, spi, config).is_some();
    if ok {
        slots.add(DeviceKind::Bridge);
    }
    ok
}

fn resolve_oslog_path_from(
    env_val: Option<&str>,
    session_dir: &str,
    logs_dir_exists: bool,
) -> Option<std::path::PathBuf> {
    if let Some(raw) = env_val {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("off") {
            return None;
        }
        return Some(std::path::PathBuf::from(trimmed));
    }
    if !session_dir.is_empty() {
        return Some(std::path::PathBuf::from(session_dir).join("ioslog.log"));
    }
    if logs_dir_exists {
        return Some(std::path::PathBuf::from("logs/ioslog.log"));
    }
    None
}

fn open_oslog_sink(session_dir: &str) -> Option<Arc<bridge_dev::OsLogSink>> {
    let env_val = std::env::var("ONEIOS_OSLOG_FILE").ok();
    let path = resolve_oslog_path_from(env_val.as_deref(), session_dir, std::path::Path::new("logs").is_dir())?;
    match bridge_dev::OsLogSink::open(&path, bridge_dev::OSLOG_MAX_BYTES) {
        Ok(sink) => {
            logi!("oslog: streaming live iOS os_log to {}", path.display());
            Some(Arc::new(sink))
        }
        Err(e) => {
            loge!("oslog: {}: {}: live iOS os_log stream disabled", path.display(), xh_core::sys::error_text(&e));
            None
        }
    }
}

/// The phone's Wi-Fi or a tap or the stand-in radio as the guest's en0.
fn net_device(slots: &mut Slots, net: &NetConfig, open: onebridges::net::NetOpen) -> bool {
    let (base, spi) = slots.next();
    let ok = virtio_net::create(base, spi, net, Some(open)).is_some();
    if ok {
        slots.add(DeviceKind::Net);
    }
    ok
}

impl Bridges {
    /// main.c's bridge part of boot(): every bridge the config asks for, its device in the next slot.
    pub fn start(
        &mut self,
        config: &mut Config,
        machine: &mut Machine,
        slots: &mut Slots,
        pool: MediaPool,
        pen_ic: bool,
        sensors: Option<(Arc<Hub>, Option<crate::virtio_input::InputDev>)>,
    ) -> Result<(), BootFailed> {
        self.runtime.clone_from(&config.runtime);
        // haptic-min-intensity=N (0..1000, default 0): pass to the haptics bridge before opening it (both session and
        // sim paths), without overriding an explicit ONEIOS_HAPTIC_MIN_INTENSITY in the environment.
        if config.haptic_min_intensity != 0
            && std::env::var("ONEIOS_HAPTIC_MIN_INTENSITY").ok().filter(|v| !v.is_empty()).is_none()
        {
            std::env::set_var("ONEIOS_HAPTIC_MIN_INTENSITY", config.haptic_min_intensity.to_string());
        }
        let planned = config.bridges && plan_cpus(config, machine);
        if !planned && config.cpu_pin == CpuPin::Always {
            pin_by_index(config);
        }
        let encoder_sim = config.encoder == Encoder::Sim;
        if config.bridges {
            self.start_session_bridges(config, machine, slots, pool, pen_ic, encoder_sim, sensors)?;
        }
        // The video encoder with no phone: encoder=sim, or encoder=auto with the bridges off (a PC boot: no MediaCodec
        // there, and the Android helper cannot run). The stand-in encoder runs inside xnuhost behind the same device
        // and answers each frame with a real HEVC or H.264 stream that carries the frame's own pixels uncompressed
        // (I_PCM): iOS's paravirtualized encoder, CMPhoto's HEIC writer and whoever reads the file back all run as on
        // the phone. Never in a session on the phone (the bridges on) unless encoder=sim asks for it.
        if pool.bytes != 0 && (encoder_sim || !config.bridges) {
            let stub: Arc<dyn EncoderBackend> = Arc::new(oneencoder::backend_stub::StubBackend);
            let standin = |pool| Some(Arc::new(StubDecodeBackend::new(pool)) as Arc<dyn DecodeBackend>);
            if !slots.full() && encoder_device(slots, machine, pool, stub, standin) {
                encoder_boot_argument(config);
                logi!(
                    "encoder: the stand-in encoder ({}): no MediaCodec; every frame is coded as it is (I_PCM), no compression",
                    if encoder_sim { "encoder=sim" } else { "encoder=auto with the bridges off: no phone" }
                );
            } else {
                logi!("encoder: off: no device for the stand-in encoder");
            }
        }
        // wifi=sim: a made-up radio (runtime/bridges/wifi's sim) for a boot with no phone, with the bridges on or off:
        // the guest's Wi-Fi driver and wifid get two networks to scan and join; no frame goes anywhere.
        if config.wifi == Wifi::Sim && !slots.full() {
            let net = NetConfig { guest_mac: machine.mac(Mac::Wifi), ..NetConfig::default() };
            if let Some(open) = onebridges::wifi::sim::prepare(net.guest_mac) {
                net_device(slots, &net, open);
            }
        }
        // bluetooth=sim and/or haptics=sim with the bridges off (a PC boot): a bridge device that serves only the
        // stand-ins.
        let (bt_sim, haptic_sim) = (config.bluetooth == Bluetooth::Sim, config.haptics == Haptics::Sim);
        if !config.bridges && (bt_sim || haptic_sim) && !slots.full() {
            if haptic_sim {
                self.haptic = Haptic::open_sim().map(Arc::new);
            }
            let factory: Option<devices::HciFactory> =
                bt_sim.then(|| Box::new(hci_sim::open_sim) as devices::HciFactory);
            let oslog = open_oslog_sink(&config.session);
            let bridge =
                BridgeConfig { haptic: self.haptic.clone(), hci_factory: factory, oslog, ..BridgeConfig::default() };
            if bridge_device(slots, bridge) {
                if bt_sim {
                    bt_sim_on(machine);
                }
            } else {
                logi!(
                    "{}: off: no bridge device for the stand-in's messages",
                    if bt_sim { "bluetooth" } else { "haptics" }
                );
            }
        }
        Ok(())
    }

    // (one call, from start_bridges above: the parts it starts are its arguments)
    #[allow(clippy::too_many_arguments)]
    fn start_session_bridges(
        &mut self,
        config: &mut Config,
        machine: &mut Machine,
        slots: &mut Slots,
        pool: MediaPool,
        pen_ic: bool,
        encoder_sim: bool,
        sensors: Option<(Arc<Hub>, Option<crate::virtio_input::InputDev>)>,
    ) -> Result<(), BootFailed> {
        // Bluetooth: the phone's controller through its HAL (hidl), or none (virtual). auto: hidl when the HAL is
        // registered; the HAL itself is opened only when bluetoothd connects.
        let sim = config.bluetooth == Bluetooth::Sim;
        let mut hidl = config.bluetooth == Bluetooth::Hidl;
        let mut hal = 0;
        if config.bluetooth == Bluetooth::Auto {
            hal = hci_hidl::probe();
            hidl = hal > 0;
        }
        // Haptics: the phone's force-feedback device (auto), none (off), or the stand-in actuator (sim).
        // haptics-native-impacts (config.rs checked treble, no fallback, and put oneios_native_impacts=1 in the boot
        // arguments): the bridge asks the HAL for its presets and offers OB_HAPTIC_IMPACT only when TICK, CLICK and
        // HEAVY_CLICK are there.
        haptics::set_native_impacts(config.haptics_native_impacts);
        if config.haptics_native_impacts == Some(true) {
            logi!("haptics: native impacts asked for (haptics-native-impacts=1: the vibrator HAL's presets, guest oneios_native_impacts=1)");
        }
        self.haptic = match config.haptics {
            Haptics::Sim => Haptic::open_sim(),
            Haptics::Off => None,
            Haptics::Auto => Haptic::open(None),
        }
        .map(Arc::new);
        if config.haptics == Haptics::Off {
            logi!("haptics: off (haptics=off): iOS gets no actuator");
        }
        let mut bright = brightness::Options::from_env();
        if !config.touch_sleep {
            bright.no_touch_off = true; // touch-sleep=0 (ONEIOS_TSP_OFF=0)
        }
        if config.brightness_hold_off
            && std::env::var("ONEIOS_BRIGHTNESS_HOLD_OFF").ok().filter(|v| !v.is_empty()).is_none()
        {
            bright.hold_off = true; // brightness-hold-off=1 (ONEIOS_BRIGHTNESS_HOLD_OFF=1)
        }
        if pen_ic {
            bright.pen_ic = true; // the host's pen given to the guest (ONEIOS_PEN_IC=1)
        }
        // On the Galaxy Z Fold4, panel0-backlight is the inner folding display (1812x2176) and panel1-backlight is
        // the cover display (904x2316). Keep both at iOS's level so a live hinge move never leaves one panel dim.
        if config.host.as_ref().is_some_and(|h| h.0.name == "galaxy-zfold4") {
            if bright.panel_name.is_none() {
                bright.panel_name = Some("panel0-backlight".into());
                bright.mirror_panel_name = Some("panel1-backlight".into());
            } else if bright.panel_name.as_deref() == Some("panel1-backlight") {
                bright.mirror_panel_name = Some("panel0-backlight".into());
            }
        }
        // The light: the sensor hub's front sensor when it has one (sensors=auto|ssc); with sensors=ssc and none, no light
        // at all (the rear one gives 0 lux on the S24); else the rear evdev sensor as before. If oneios-als-spu=0 is set
        // (e.g. Fold4's under-display TCS3407 which reads 0 lux when folded), disable ALS completely for manual brightness.
        let als_off = config.boot_args.split_ascii_whitespace().any(|w| w == "oneios-als-spu=0");
        let hub_light = !als_off && sensors.as_ref().is_some_and(|(h, _)| h.has(SensorKind::Light));
        if als_off {
            bright.no_als = true;
            logi!("brightness: light sensor off: oneios-als-spu=0 (manual brightness only)");
        } else if hub_light {
            let n = sensors.as_ref().map_or(0, |(h, _)| h.found().lights);
            bright.als_external =
                Some(format!("the sensor hub's ambient_light (SSC, on change; {n} light sensor(s) there)"));
        } else if config.sensors == cfg::Sensors::Ssc {
            bright.no_als = true;
            logi!("brightness: no light sensor: sensors=ssc and the sensor hub has no ambient_light (the rear sensor is not used)");
        }
        self.brightness = Bright::open(&bright).map(Arc::new);

        if let Some(br) = &self.brightness {
            let _ = BRIGHT.set(br.clone());
            crate::input::set_power_key(Some(power_key_pressed)); // the touch IC is woken at each press
        }
        self.battery = Battery::open(&battery::Options::from_env()).map(Arc::new);
        let mut topts = thermal::Options::from_env();
        if !config.thermal_cap {
            topts.cap_off = true;
        }
        if config.thermal_cap_dwell_ms != 0 {
            topts.cap_dwell_ms = config.thermal_cap_dwell_ms;
        }
        let ceiling = config.thermal_cap_uclamp_max.unwrap_or_else(|| {
            std::env::var("ONEIOS_THERMAL_CAP_UCLAMP_MAX").ok().map_or(0, |text| cpu::parse_thermal_ceiling(&text))
        });
        set_thermal_ceiling(ceiling);
        if ceiling != 0 && !topts.cap_off {
            logi!(
                "thermal: the step keeps every core and sets uclamp.max {} on the vCPUs and the iOS threads instead \
                 (thermal-cap-uclamp-max)",
                ceiling
            );
        }
        self.thermal = Thermal::open(&topts).map(Arc::new);
        if let Some(t) = &self.thermal {
            t.on_cap(Some(Arc::new(thermal_step)));
        }
        let factory: Option<devices::HciFactory> = if hidl {
            Some(Box::new(hci_hidl::open_hidl))
        } else if sim {
            Some(Box::new(hci_sim::open_sim))
        } else {
            None
        };
        let oslog = open_oslog_sink(&config.session);
        let bridge = BridgeConfig {
            haptic: self.haptic.clone(),
            hci_factory: factory,
            bt_address_path: None,
            brightness: self.brightness.clone(),
            battery: self.battery.clone(),
            thermal: self.thermal.clone(),
            keystore: self.keystore.as_ref().map(super::keystore::Keystore::endpoint),
            oslog,
        };
        let have_bridge = bridge_device(slots, bridge);
        // The hub's streams: motion frames to the guest's motion device (rate-limited to `sensors-hz`, default 50 Hz,
        // so a 236 Hz sensor hub does not flood the shared virtio-input IRQ/worker and lowering `sensors-hz` takes
        // effect even when the hub ignores the requested ODR), light readings to the brightness bridge.
        if let Some((hub, motion_dev)) = sensors {
            let interval_ns = motion_interval_ns(config.sensors_hz);
            let motion: Option<MotionFn> = motion_dev.map(|dev| {
                let limiter = crate::motion::RateLimiter::new(interval_ns);
                Arc::new(move |m: &Motion| limiter.send(&dev, m)) as MotionFn
            });
            let light: Option<LightFn> = self
                .brightness
                .clone()
                .filter(|_| hub_light)
                .map(|b| Arc::new(move |mlx: u32| b.als_feed(mlx)) as LightFn);
            let enabled = |flag| have_bridge && config.boot_args.split_ascii_whitespace().any(|arg| arg == flag);
            let pressure: Option<PressureFn> = if enabled("oneios-baro=1") {
                Some(Arc::new(|pa| {
                    bridge_dev::send_sensor(onebridges::proto::OB_BRIGHT_PRESSURE, pa, 0);
                }))
            } else {
                None
            };
            let proximity: Option<ProximityFn> = if enabled("oneios-prox=1") {
                Some(Arc::new(|near, raw| {
                    bridge_dev::send_sensor(onebridges::proto::OB_BRIGHT_PROXIMITY, u32::from(near), raw);
                }))
            } else {
                None
            };
            if have_bridge {
                if let Some(closed) = crate::input::lid_closed() {
                    bridge_dev::send_sensor(
                        onebridges::proto::OB_BRIGHT_HINGE,
                        if closed { 0 } else { 180_000 },
                        u32::from(closed),
                    );
                }
            }
            if hub.start_with(Listeners { motion, light, pressure, proximity }) {
                logi!(
                    "sensors: streaming: {} (paused while iOS's display is off)",
                    hub.found().sensors.iter().map(|(k, ..)| k.name()).collect::<Vec<_>>().join(", ")
                );
                self.sensors = Some(hub);
            }
        }
        if self.keystore.is_some() && !have_bridge {
            loge!("keystore-tee: cannot attach the opted-in bridge device");
            return Err(BootFailed);
        }
        if sim && have_bridge {
            bt_sim_on(machine);
        } else if sim {
            logi!("bluetooth: off: no bridge device for the stand-in controller's packets");
        } else if hidl && have_bridge {
            // The phone's controller, H4 over the bridge. bluetoothd's encodings (24A446, read from the binary): 1 H4,
            // 2 H4DS, 3 H4BC, 10 virtual. Plain H4 is the one UniXNU carries to this bluetoothd over the same Skywalk
            // UART pipe (drivers/bluetooth/oneios_bt_sk.c); the boot argument bt-transport-override=N tries another.
            machine.bt_transport = 1;
            machine.bt_speed = 3_000_000;
            let address = hci::bt_address("/mnt/vendor/efs/bluetooth/bt_addr");
            machine.bt_mac = address.unwrap_or_else(|| machine.mac(Mac::Bluetooth));
            logi!(
                "bluetooth: on: the phone's controller through its HAL{}, address {}{}; the HAL is opened when bluetoothd connects",
                match hal {
                    11 => " 1.1",
                    10 => " 1.0",
                    hci_hidl::PROBE_AIDL => " (AIDL)",
                    _ => "",
                },
                mac_text(&machine.bt_mac),
                if address.is_some() { "" } else { " (made up: /mnt/vendor/efs/bluetooth/bt_addr not read)" }
            );
        } else if hidl {
            logi!("bluetooth: off: no bridge device for the controller's packets");
        } else {
            logi!(
                "bluetooth: off ({}): iOS gets no controller{}",
                config.bluetooth,
                if config.bluetooth == Bluetooth::Virtual {
                    "; bluetooth=hidl in xnuhost.conf (or --bluetooth hidl) for the phone's"
                } else {
                    ""
                }
            );
        }

        // The network: the phone's Wi-Fi. wlan0 is iOS's for the session (docs/hardware.md section 3): en0 has wlan0's
        // address, frames go between them as they are, scans and joins go to the vendor's Wi-Fi stack; no NAT.
        // wifi=tap: the old route (a tap and oneios-net.sh's NAT), for a bench.
        let mut net = NetConfig { guest_mac: machine.mac(Mac::Wifi), ..NetConfig::default() }; // en0 (the tap's)

        // What the phone had at the switch (a lasting line), and with ONEIOS_WIFI_CELL_IF_NO_WIFI=1 (the S25 Ultra row)
        // wifi=auto becomes wifi=cell over mobile data when One UI had no Wi-Fi connection but mobile data had an address.
        let ipv4 = host_ipv4();
        logi!(
            "net: the phone's IPv4 interfaces at the start: {}",
            if ipv4.is_empty() {
                "none".to_owned()
            } else {
                ipv4.iter().map(|(n, a)| format!("{n} {a}")).collect::<Vec<_>>().join(", ")
            }
        );
        let mut wifi = config.wifi;
        // wifi-cell-if-no-wifi=1 in xnuhost.conf (`phone conf set`), else ONEIOS_WIFI_CELL_IF_NO_WIFI=1 (a host row's).
        // Without either, the S24 Ultra's wifi=auto always gave iOS the Wi-Fi chip, so a switch made on mobile data
        // alone left iOS with no network and no line saying why (docs/cellular.md 4).
        if wifi == Wifi::Auto {
            if let Some(mobile) = mobile_instead_of_wifi(&ipv4) {
                if env_or_conf(config.wifi_cell_if_no_wifi, "ONEIOS_WIFI_CELL_IF_NO_WIFI") {
                    logi!(
                        "wifi: One UI had no Wi-Fi connection and mobile data on {mobile}: iOS gets the made-up network \
                         over it (wifi=cell; wifi-cell-if-no-wifi=1); with Wi-Fi connected before the switch, the Wi-Fi chip"
                    );
                    std::env::set_var("ONEIOS_NET_UPLINK", &mobile); // oneios-net.sh routes the tap there
                    wifi = Wifi::Cell;
                } else {
                    logi!(
                        "wifi: One UI had no Wi-Fi connection but mobile data on {mobile}: iOS gets the Wi-Fi chip and no \
                         data until it joins a network; wifi-cell-if-no-wifi=1 (phone conf set) gives it the mobile data"
                    );
                }
            }
        }
        match wifi {
            Wifi::Tap => {
                net.dns_relay = true; // the guest's DNS through xnuhost's own socket (onebridges::net DnsRelay)
                if net_device(slots, &net, Net::tap_opener()) {
                    net_script(&config.runtime, "up"); // address, forwarding and NAT; undone at stop
                    self.net_up = net_follow(&config.runtime);
                }
            }
            Wifi::Cell => {
                // The phone's uplink as a made-up, already-joined network with no 802.11 (wifi::cell): iOS's
                // configd leases an address from the bridge and its frames go to the tap and oneios-net.sh's NAT,
                // so data works over mobile data when there is no Wi-Fi.
                let data_slot = log_cell_startup();
                if env_or_conf(config.cell_iradio, "ONEIOS_CELL_IRADIO") {
                    // The slot whose SIM is READY at the switch (gsm.sim.state; on this dual-SIM phone the active
                    // line, an eSIM often, can be slot 2, and slot 1 was hard-wired), ONEIOS_CELL_SLOT=1|2 over it.
                    let slot = match std::env::var("ONEIOS_CELL_SLOT").ok().as_deref() {
                        Some("2") => onecell::iradio::RadioSlot::Slot2,
                        Some("1") => onecell::iradio::RadioSlot::Slot1,
                        _ if data_slot == Some(1) => onecell::iradio::RadioSlot::Slot2,
                        _ => onecell::iradio::RadioSlot::Slot1,
                    };
                    match onecell::client::RadioClient::open(None, slot) {
                        Ok(client) => {
                            let st = client.refresh_all(Duration::from_millis(1500));
                            logi!("{}", st.summary_line());
                            self.cell = Some(client);
                        }
                        Err(e) => logi!("cell: iradio slot{}: {e}", slot.number()),
                    }
                }
                net.dns_relay = true;
                let open = onebridges::wifi::cell::prepare(net.guest_mac);
                if net_device(slots, &net, open) {
                    net_script(&config.runtime, "up");
                    self.net_up = net_follow(&config.runtime);
                }
            }
            Wifi::Auto => {
                let session = Some(config.session.as_str()).filter(|s| !s.is_empty());
                let wifi_iface = if onebridges::hw::select(Bridge::Wifi, Backend::Unset) == Backend::Treble {
                    let found = onebridges::hw::treble::discover_wifi_iface("").unwrap_or_else(|| "wlan0".to_owned());
                    if found != "wlan0" {
                        logi!("wifi: treble: discovered primary STA interface {found}");
                    }
                    found
                } else {
                    "wlan0".to_owned()
                };
                if let Some((open, mac)) = onebridges::wifi::wlan::prepare(&wifi_iface, session) {
                    net.guest_mac = mac; // the Wi-Fi's is wlan0's
                    if net_device(slots, &net, open) {
                        self.wifi_up = true;
                        // iOS 27's wifip2pd rejects AirDrop/AWDL XPC clients with "virtual machine does not support
                        // Wi-Fi" when kern.hv_vmm_present is 1 (observed live on SM-S928B v0.1.47, 2026-11-28), and
                        // airplayd requires the same to bring up Bonjour/AWDL AirPlay discovery (Batch 12, 2026-12-03).
                        for (daemon, why) in [
                            ("wifip2pd", "AirDrop/AWDL XPC stays enabled"),
                            ("airplayd", "AirPlay discovery stays enabled"),
                        ] {
                            match cfg::boot_args_hide_vmm_add(&mut config.boot_args, cfg::BOOT_ARGS_SIZE, daemon) {
                                Ok(added) => logi!(
                                    "wifi: {daemon} is not told of the VM (owner-hide-vmm{}): {why}",
                                    if added { " gets it" } else { " has it" }
                                ),
                                Err(_) => loge!(
                                    "wifi: no room in the boot arguments for owner-hide-vmm={daemon}: {daemon} refuses features in a VM"
                                ),
                            }
                        }
                    } else {
                        onebridges::wifi::wlan::close();
                    }
                }
            }
            Wifi::Off => logi!("wifi: off (wifi=off): iOS gets no network device"),
            Wifi::Sim => {}
        }

        // Sound: the helper's stream (bin/oneios-audio), else silence.
        let audio: Arc<dyn AudioBackend> =
            match runtime_path(&config.runtime, "oneios-audio").and_then(|p| AudioHelper::spawn(&p)) {
                Some(h) => {
                    let h = Arc::new(h);
                    self.audio = Some(Arc::clone(&h));
                    h
                }
                None => Arc::new(NullAudio),
            };
        let (base, spi) = slots.next();
        if virtio_snd::create(base, spi, audio.clone()).is_some() {
            slots.add(DeviceKind::Snd);
            audio_latency_arg(config, audio.as_ref());
        }

        // The camera: a helper process (Android's camera libraries are shared libraries) that opens a camera only when
        // the guest asks. ONEIOS_CAMERA=0 leaves it out; ONEIOS_CAMERA_BACKEND picks its back end (auto).
        let camera_off = std::env::var("ONEIOS_CAMERA").is_ok_and(|v| v == "0");
        if !slots.full() && !camera_off {
            if let Some(helper) = runtime_bin(&config.runtime, "oneios-camera") {
                onebridges::hw::select(Bridge::Camera, Backend::Unset);
                let backend = std::env::var("ONEIOS_CAMERA_BACKEND").ok();
                self.camera = Camera::helper(&helper, backend.as_deref()).map(Arc::new);
                if let Some(cam) = &self.camera {
                    let (base, spi) = slots.next();
                    if onecamera::virtio_camera::create(base, spi, Some(cam.clone())).is_some() {
                        slots.add(DeviceKind::Camera);
                    }
                }
            }
        }

        // The video encoder (encoder=auto): the "droidvm,virtio-media" device over Android's MediaCodec, for iOS's
        // paravirtualized VideoToolbox encoder (HEIC still images, then video). Off by default until a phone session
        // proves it; both samsung and treble use MediaCodec, so one backend serves both. Its V4L2 buffers live in the
        // media pool carved above. (encoder=sim: the stand-in, in start.)
        if pool.bytes != 0 && !encoder_sim {
            match runtime_bin(&config.runtime, "oneios-encoder").filter(|_| !slots.full()) {
                Some(helper) => {
                    onebridges::hw::select(Bridge::Encoder, Backend::Unset);
                    let helper = oneencoder::backend_helper::HelperBackend::new(&helper);
                    // the decoder's pictures go straight into the pool: the helper maps it from the RAM's memfd
                    let m = crate::mem::state();
                    if m.fd >= 0 && !m.is_chunked() && pool.pa >= m.fd_phys {
                        helper.set_pool(m.fd, pool.pa - m.fd_phys, pool.bytes);
                    }
                    let decoder = Some(helper.clone() as Arc<dyn DecodeBackend>);
                    let backend: Arc<dyn EncoderBackend> = helper;
                    if encoder_device(slots, machine, pool, backend, |_| decoder) {
                        encoder_boot_argument(config);
                    }
                }
                None => logi!(
                    "encoder: off: {}",
                    if slots.full() {
                        "no device slot left"
                    } else {
                        "no bin/oneios-encoder in the runtime (the MediaCodec helper)"
                    }
                ),
            }
        }
        Ok(())
    }

    /// The cameras iOS is told about (the loader's /arm-io/isp and /product/camera): the roles the helper lists.
    /// MobileGestalt answers still-camera and the facing ones once and keeps them in its cache, so they must be in the
    /// tree from the first boot: the list is waited for here, asleep (the phone, 2026-11-22: it came 170 ms after the
    /// helper's start, 115 ms after the tree had been placed), at most 3 s. No list, or no camera in it: no nodes.
    pub fn describe_cameras(&self, config: &mut Config, machine: &mut Machine) {
        let Some(camera) = &self.camera else { return };
        let list = camera.list(onecamera::proto::OC_MAX_CAMERAS as usize, Duration::from_millis(3000));
        for c in &list {
            if c.role == OC_ROLE_FRONT {
                machine.cameras |= xm::CAMERA_FRONT;
            } else if (OC_ROLE_WIDE..=OC_ROLE_TELE5).contains(&c.role) {
                machine.cameras |= xm::CAMERA_REAR;
            }
        }
        let rear = machine.cameras & xm::CAMERA_REAR != 0;
        let front = machine.cameras & xm::CAMERA_FRONT != 0;
        logi!(
            "camera: iOS is told of {}{}{} ({} cameras from the helper)",
            if rear { "a rear camera" } else { "" },
            if rear && front { " and " } else { "" },
            if front {
                "a front camera"
            } else if machine.cameras != 0 {
                ""
            } else {
                "no camera"
            },
            list.len()
        );
        if machine.cameras != 0 {
            Self::camera_identity(config, machine);
        }
    }

    /// With the cameras (main.c, 2026-11-23): 24A446's CMCapture in a VM (FigCaptureIsRunningInVirtualization:
    /// kern.hv_vmm_present) takes the "external camera replaces built-in" path: -[BWFigCaptureDevice
    /// initWithFigCaptureDevice:deviceID:] drops every Back, BackTelephoto and BackSuperWide stream, so no back source
    /// opens and the Camera app stays black (the phone, 2026-11-23: "unable to find a stream with port type PortTypeBack",
    /// err -12780). The kernel's per-process owner-hide-vmm tells only cameracaptured (every caller of the check is in
    /// it) that it is not in one; bluetoothd and the others keep the VM.
    fn camera_identity(config: &mut Config, machine: &mut Machine) {
        let hide = config.camera_vm == CameraVm::Hide;
        let added = if hide {
            cfg::boot_args_hide_vmm_add(&mut config.boot_args, cfg::BOOT_ARGS_SIZE, "cameracaptured")
        } else {
            Ok(false)
        };
        match added {
            Err(_) => loge!(
                "camera: no room in the boot arguments for owner-hide-vmm=cameracaptured: CMCapture drops the back cameras in a VM"
            ),
            Ok(added) if hide => logi!(
                "camera: cameracaptured is not told of the VM (owner-hide-vmm{}): CMCapture keeps the back cameras only outside one",
                if added { " gets it" } else { " has it" }
            ),
            Ok(_) => logi!("camera: camera-vm=show: cameracaptured sees the VM, and CMCapture drops the back cameras"),
        }
        // /product unique-model (camera-model=): MobileGestalt's HWModelDescriptionForCamera, which both CMCapture's
        // folder and AVGestalt's table go by. The default is in no AVGestalt table (VirtualAudio starts; the kernel,
        // hosted 0088, shows CMCapture.framework/<name less AP> as a link to V54); V54AP stops all audio
        // (docs/hardware.md 7).
        machine.unique_model = Some(config.camera_model.clone());
        let v54 = config.camera_model == "V54AP";
        logi!(
            "camera: unique-model {} (camera-model=): CMCapture's tables {}, AVGestalt {}",
            config.camera_model,
            if v54 { "in V54" } else { "through the kernel's link to V54" },
            if v54 {
                "answers V54's (its webcam subport stops VirtualAudio)"
            } else {
                "has no entry (VirtualAudio builds no webcam subport)"
            }
        );
    }

    /// Every 60 s: the haptics' counters when they moved (docs/booter.md "Health lines"). Before, they were one line at
    /// the stop only, so a session that ended by a kill or a panic said nothing of what iOS asked of the motor.
    pub fn haptic_tick(&self) {
        let Some(h) = &self.haptic else { return };
        let now = super::mono_s();
        let mut shown = self.haptic_shown.lock().unwrap_or_else(|e| e.into_inner());
        let Some((last, was)) = shown.as_ref() else {
            *shown = Some((now, haptics::HapticStats::default()));
            return;
        };
        if now - last < 60 {
            return;
        }
        let s = h.stats();
        if s != *was {
            logi!(
                "haptics: {} s: +{} requests (+{} vibrate, +{} stop, +{} impacts), +{} played, +{} failed",
                now - last,
                (s.vib + s.stop + s.impacts).wrapping_sub(was.vib + was.stop + was.impacts),
                s.vib.wrapping_sub(was.vib),
                s.stop.wrapping_sub(was.stop),
                s.impacts.wrapping_sub(was.impacts),
                s.played.wrapping_sub(was.played),
                s.failed.wrapping_sub(was.failed)
            );
        }
        *shown = Some((now, s));
    }

    /// The stop: each bridge closed, the phone's state as it was.
    pub fn close(&mut self) {
        self.keystore.take();
        // The bridge device holds Arcs of the bridges for the process's life and the exit runs no destructor: what
        // main.c's br_*_close did is done here, explicitly.
        if let Some(s) = self.sensors.take() {
            s.close(); // every stream stopped on the hub, its sockets closed
        }
        if let Some(h) = self.haptic.take() {
            h.shutdown(); // the counters' line, then the motor stopped
        }
        if let Some(c) = self.camera.take() {
            c.close(); // the helper closes the camera and exits
        }
        if let Some(a) = self.audio.take() {
            let _ = a.stop(true);
            let _ = a.stop(false);
            let pid = a.pid();
            if pid > 0 {
                // SAFETY: our audio helper child process (spawned by AudioHelper::spawn).
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
        if let Some(b) = self.brightness.take() {
            b.shutdown(); // One UI's backlight level again, the touch and pen ICs awake, the light sensor as it was
        }
        self.battery = None; // read only: the worker stops
        self.thermal = None; // read only; the step was affinities/clamps of our own threads
        cpu::THERMAL_UCLAMP_MAX.store(1024, Release);
        if self.wifi_up {
            onebridges::wifi::wlan::close(); // the network left, the supplicant and wlan0 as One UI left them
        }
        if let Some(cell) = self.cell.take() {
            cell.close(); // detach IRadio* callbacks cleanly before One UI's com.android.phone restarts
        }
        if self.net_up {
            net_script(&self.runtime, "down");
        }
    }
}

/// `<runtime>/bin/<name>` (existence is the helper's to say).
fn runtime_path(runtime: &str, name: &str) -> Option<String> {
    (!runtime.is_empty()).then(|| format!("{runtime}/bin/{name}"))
}

/// Whether a bridge's request for the guest to shut down could be sent (the return's graceful path).
pub fn request_shutdown() -> bool {
    devices::request_shutdown()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn core_ctl_unisolate_and_restore_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xnuhost-bridges-core-ctl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for i in 0..8 {
            let cpu = dir.join(format!("devices/system/cpu/cpu{i}"));
            fs::create_dir_all(cpu.join("cpufreq")).unwrap();
            fs::write(
                cpu.join("cpu_capacity"),
                if i < 4 {
                    "340\n"
                } else if i < 7 {
                    "780\n"
                } else {
                    "1024\n"
                },
            )
            .unwrap();
            fs::write(
                cpu.join("cpufreq/cpuinfo_max_freq"),
                if i < 4 {
                    "1804800\n"
                } else if i < 7 {
                    "2419200\n"
                } else {
                    "3187200\n"
                },
            )
            .unwrap();
            fs::write(
                cpu.join("cpufreq/related_cpus"),
                if i < 4 {
                    "0 1 2 3\n"
                } else if i < 7 {
                    "4 5 6\n"
                } else {
                    "7\n"
                },
            )
            .unwrap();
        }
        let ctl4 = dir.join("devices/system/cpu/cpu4/core_ctl");
        let ctl7 = dir.join("devices/system/cpu/cpu7/core_ctl");
        fs::create_dir_all(&ctl4).unwrap();
        fs::create_dir_all(&ctl7).unwrap();
        fs::write(ctl4.join("enable"), "1\n").unwrap();
        fs::write(ctl4.join("min_cpus"), "2\n").unwrap();
        fs::write(ctl4.join("max_cpus"), "3\n").unwrap();
        fs::write(ctl7.join("enable"), "1\n").unwrap();
        fs::write(ctl7.join("min_cpus"), "0\n").unwrap();
        fs::write(ctl7.join("max_cpus"), "1\n").unwrap();

        let root = dir.to_string_lossy().into_owned();
        let host = Topology::read(&root).unwrap();
        assert_eq!(host.core_ctl_mask(), 0xf0);

        // Drain any leftover entries before asserting roundtrip behavior.
        restore_core_ctl();

        let changes = unisolate_core_ctl_under(&root, &host);
        assert_eq!(changes, vec!["cpu4 min_cpus 2->3", "cpu7 min_cpus 0->1"]);
        assert_eq!(fs::read_to_string(ctl4.join("min_cpus")).unwrap().trim(), "3");
        assert_eq!(fs::read_to_string(ctl7.join("min_cpus")).unwrap().trim(), "1");

        let refreshed = Topology::read(&root).unwrap();
        assert_eq!(refreshed.core_ctl_mask(), 0);
        let plan = CpuPlan::make(&refreshed, 8, false).unwrap();
        for i in 4..8 {
            assert_eq!(plan.pin_mask(&plan, i), 1u64 << i);
        }

        restore_core_ctl();
        assert_eq!(fs::read_to_string(ctl4.join("min_cpus")).unwrap().trim(), "2");
        assert_eq!(fs::read_to_string(ctl7.join("min_cpus")).unwrap().trim(), "0");
        assert_eq!(Topology::read(&root).unwrap().core_ctl_mask(), 0xf0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn walt_tune_and_restore_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xnuhost-bridges-walt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for i in 0..8 {
            let cpu = dir.join(format!("devices/system/cpu/cpu{i}"));
            fs::create_dir_all(cpu.join("cpufreq")).unwrap();
            fs::write(
                cpu.join("cpu_capacity"),
                if i < 4 {
                    "277\n"
                } else if i < 7 {
                    "832\n"
                } else {
                    "1024\n"
                },
            )
            .unwrap();
            fs::write(
                cpu.join("cpufreq/cpuinfo_max_freq"),
                if i < 4 {
                    "2016000\n"
                } else if i < 7 {
                    "2745600\n"
                } else {
                    "3187200\n"
                },
            )
            .unwrap();
            fs::write(
                cpu.join("cpufreq/related_cpus"),
                if i < 4 {
                    "0 1 2 3\n"
                } else if i < 7 {
                    "4 5 6\n"
                } else {
                    "7\n"
                },
            )
            .unwrap();
        }
        let pol0 = dir.join("devices/system/cpu/cpufreq/policy0");
        let pol4 = dir.join("devices/system/cpu/cpufreq/policy4");
        let pol7 = dir.join("devices/system/cpu/cpufreq/policy7");
        for p in [&pol0, &pol4, &pol7] {
            fs::create_dir_all(p.join("walt")).unwrap();
        }
        fs::write(pol0.join("scaling_governor"), "walt\n").unwrap();
        fs::write(pol0.join("walt/up_rate_limit_us"), "0\n").unwrap();
        fs::write(pol0.join("walt/down_rate_limit_us"), "0\n").unwrap();

        fs::write(pol4.join("scaling_governor"), "walt\n").unwrap();
        fs::write(pol4.join("walt/up_rate_limit_us"), "15000\n").unwrap();
        fs::write(pol4.join("walt/down_rate_limit_us"), "0\n").unwrap();

        // Non-walt governor must be skipped untouched.
        fs::write(pol7.join("scaling_governor"), "schedutil\n").unwrap();
        fs::write(pol7.join("walt/up_rate_limit_us"), "5000\n").unwrap();
        fs::write(pol7.join("walt/down_rate_limit_us"), "5000\n").unwrap();

        let root = dir.to_string_lossy().into_owned();
        let host = Topology::read(&root).unwrap();

        restore_walt_tunables();

        let changes = tune_walt_under(&root, &host);
        assert_eq!(changes, vec!["policy0 down 0->20000", "policy4 up 15000->0, down 0->20000"]);
        assert_eq!(fs::read_to_string(pol0.join("walt/up_rate_limit_us")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(pol0.join("walt/down_rate_limit_us")).unwrap().trim(), "20000");
        assert_eq!(fs::read_to_string(pol4.join("walt/up_rate_limit_us")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(pol4.join("walt/down_rate_limit_us")).unwrap().trim(), "20000");
        assert_eq!(fs::read_to_string(pol7.join("walt/up_rate_limit_us")).unwrap().trim(), "5000");
        assert_eq!(fs::read_to_string(pol7.join("walt/down_rate_limit_us")).unwrap().trim(), "5000");

        // Idempotent when already tuned.
        assert!(tune_walt_under(&root, &host).is_empty());

        restore_walt_tunables();
        assert_eq!(fs::read_to_string(pol0.join("walt/up_rate_limit_us")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(pol0.join("walt/down_rate_limit_us")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(pol4.join("walt/up_rate_limit_us")).unwrap().trim(), "15000");
        assert_eq!(fs::read_to_string(pol4.join("walt/down_rate_limit_us")).unwrap().trim(), "0");
        assert_eq!(fs::read_to_string(pol7.join("walt/up_rate_limit_us")).unwrap().trim(), "5000");
        assert_eq!(fs::read_to_string(pol7.join("walt/down_rate_limit_us")).unwrap().trim(), "5000");

        // Second restore is a no-op.
        restore_walt_tunables();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn swappiness_apply_and_restore_roundtrip() {
        let dir = std::env::temp_dir().join(format!("xnuhost-bridges-swappiness-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("swappiness");

        restore_swappiness();

        // Missing file is a clean no-op.
        assert_eq!(apply_swappiness_at(&path, 10), None);
        assert!(SWAPPINESS_SAVED.lock().unwrap().is_none());

        // Already equal to target -> no-op so OneOS switch keeps ownership.
        fs::write(&path, "10\n").unwrap();
        assert_eq!(apply_swappiness_at(&path, 10), None);
        assert!(SWAPPINESS_SAVED.lock().unwrap().is_none());
        restore_swappiness();
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "10");

        // Differs from target -> applies and saves original, then restores on exit.
        fs::write(&path, "130\n").unwrap();
        assert_eq!(apply_swappiness_at(&path, 10).as_deref(), Some("130 -> 10"));
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "10");
        assert!(SWAPPINESS_SAVED.lock().unwrap().is_some());

        // Applying again when already at target is a no-op and preserves the saved original.
        assert_eq!(apply_swappiness_at(&path, 10), None);

        restore_swappiness();
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "130");
        assert!(SWAPPINESS_SAVED.lock().unwrap().is_none());

        // Second restore is a no-op.
        restore_swappiness();
        assert_eq!(fs::read_to_string(&path).unwrap().trim(), "130");

        // Unparseable content is a clean no-op.
        fs::write(&path, "bad\n").unwrap();
        assert_eq!(apply_swappiness_at(&path, 10), None);
        assert!(SWAPPINESS_SAVED.lock().unwrap().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thermal_ceiling_uclamp_helpers() {
        // Uncapped (1024): requested floors pass through unchanged.
        assert_eq!(clamp_for_own_uclamp(0, 1024), 0);
        assert_eq!(clamp_for_own_uclamp(897, 1024), 897);
        assert_eq!(clamp_for_own_uclamp(1024, 1024), 1024);

        // 64-aligned ceiling (448, S24 Ultra A/B value): floors > 448 clamp to 448; <= 448 pass through.
        assert_eq!(clamp_for_own_uclamp(1024, 448), 448);
        assert_eq!(clamp_for_own_uclamp(897, 448), 448);
        assert_eq!(clamp_for_own_uclamp(448, 448), 448);
        assert_eq!(clamp_for_own_uclamp(384, 448), 384);
        assert_eq!(clamp_for_own_uclamp(0, 448), 0);

        // Non-64-aligned ceiling (500, 50): quantized result must NEVER round up past `hi`.
        for hi in [1, 50, 63, 64, 448, 450, 500, 1023, 1024] {
            for lo in [0, 1, 32, 64, 384, 448, 450, 512, 768, 897, 1024] {
                let c = clamp_for_own_uclamp(lo, hi);
                assert!(c <= hi, "clamped {c} > hi {hi} for lo {lo}");
                assert!(
                    cpu::quantize_uclamp(c) <= hi,
                    "quantize_uclamp({c}) = {} > hi {hi} for lo {lo}",
                    cpu::quantize_uclamp(c)
                );
            }
        }

        // Lowering ceiling: must pass UTIL_CLAMP_MIN | UTIL_CLAMP_MAX atomically with lo <= hi.
        assert_eq!(vcpu_ceiling_setattr(448, 1024), (SCHED_FLAG_UCLAMP_BOTH, 448, 448));
        assert_eq!(vcpu_ceiling_setattr(448, 897), (SCHED_FLAG_UCLAMP_BOTH, 448, 448));
        assert_eq!(vcpu_ceiling_setattr(448, 384), (SCHED_FLAG_UCLAMP_BOTH, 384, 448));
        assert_eq!(vcpu_ceiling_setattr(448, 0), (SCHED_FLAG_UCLAMP_BOTH, 0, 448));
        assert_eq!(vcpu_ceiling_setattr(500, 768), (SCHED_FLAG_UCLAMP_BOTH, 448, 500));

        // Lifting ceiling: UTIL_CLAMP_MAX alone (cannot EINVAL, preserves concurrent own_uclamp).
        assert_eq!(vcpu_ceiling_setattr(1024, 448), (SCHED_FLAG_UCLAMP_MAX, 0, 1024));
        assert_eq!(vcpu_ceiling_setattr(1024, 0), (SCHED_FLAG_UCLAMP_MAX, 0, 1024));
    }

    #[test]
    fn motion_rate_limiter_honors_sensors_hz() {
        assert_eq!(motion_interval_ns(50), crate::motion::MIN_INTERVAL_NS);
        assert_eq!(motion_interval_ns(25), 40_000_000);
        assert_eq!(motion_interval_ns(20), 50_000_000);
        assert_eq!(motion_interval_ns(10), 100_000_000);
        assert_eq!(motion_interval_ns(0), 200_000_000); // clamped to 5 Hz
        assert_eq!(motion_interval_ns(500), 5_000_000); // clamped to 200 Hz
    }

    #[test]
    fn task_pin_keeps_the_vcpu_pin_and_widens_only_the_task() {
        let vcpu = bcpu::Vcpu::default();
        vcpu.affinity.store(0x70, std::sync::atomic::Ordering::Relaxed);
        let plan = CpuPlan { v: vec![vcpu], n_p: 1, n_e: 0 };
        let mut placement = Placement {
            base: plan.clone(),
            plan,
            host: None,
            pin: true,
            task_pin: false,
            core_ctl_mask: 0,
            cpufreq: None,
        };
        assert_eq!(place_mask(&placement, 0), 0x10);
        assert_eq!(task_place_mask(&placement, 0), 0x70);
        placement.task_pin = true;
        assert_eq!(task_place_mask(&placement, 0), 0x10);
    }

    #[test]
    fn oslog_path_resolution() {
        assert_eq!(
            resolve_oslog_path_from(Some("/tmp/custom.log"), "/data/local/tmp/oneios/session", true),
            Some(PathBuf::from("/tmp/custom.log"))
        );
        assert_eq!(resolve_oslog_path_from(Some(""), "/data/local/tmp/oneios/session", true), None);
        assert_eq!(resolve_oslog_path_from(Some("0"), "/data/local/tmp/oneios/session", true), None);
        assert_eq!(resolve_oslog_path_from(Some("off"), "/data/local/tmp/oneios/session", true), None);
        assert_eq!(resolve_oslog_path_from(Some("OFF"), "/data/local/tmp/oneios/session", true), None);
        assert_eq!(
            resolve_oslog_path_from(None, "/data/local/tmp/oneios/session", true),
            Some(PathBuf::from("/data/local/tmp/oneios/session/ioslog.log"))
        );
        assert_eq!(resolve_oslog_path_from(None, "", true), Some(PathBuf::from("logs/ioslog.log")));
        assert_eq!(resolve_oslog_path_from(None, "", false), None);
    }
}

#[cfg(test)]
mod uplink_tests {
    use super::{cell_startup_line, mobile_instead_of_wifi, parse_ipv4};

    #[test]
    fn cell_startup_line_summarises_mobile_data_and_nosim() {
        let gp = "[gsm.sim.state]: [READY,ABSENT]\n[gsm.network.type]: [NR,Unknown]\n\
                  [persist.radio.multisim.config]: [dsds]\n[ril.data.intfprefix]: [rmnet_data]\n\
                  [gsm.version.baseband]: [S928BXXS6EZJ1,S928BXXS6EZJ1]\n";
        let route = "1.1.1.1 dev rmnet_data2 table rmnet_data2 src 10.120.7.33 uid 0\n";
        let line = cell_startup_line(gp, route);
        assert!(line.starts_with("cell: SIM1 ready, NR; SIM2 absent (dsds);"), "{line}");
        assert!(line.contains("wifi=cell: over mobile data (rmnet_data2, SIM1 NR)"), "{line}");
        assert!(line.contains("baseband S928BXXS6EZJ1"), "{line}");

        let nosim = "[gsm.sim.state]: [ABSENT,ABSENT]\n[persist.radio.multisim.config]: [dsds]\n";
        let none = cell_startup_line(nosim, "RTNETLINK answers: Network is unreachable\n");
        assert!(none.contains("wifi=cell: no uplink: no SIM"), "{none}");
    }

    // The IRadio client's slot: the READY SIM's (an eSIM active in slot 2 was asked on slot 1 before).
    #[test]
    fn iradio_slot_is_the_ready_sims() {
        let slot = |gp: &str| onecell::Snapshot::parse_session(gp, "").data_slot();
        assert_eq!(slot("[gsm.sim.state]: [ABSENT,READY]\n"), Some(1));
        assert_eq!(slot("[gsm.sim.state]: [READY,READY]\n"), Some(0));
        assert_eq!(slot("[gsm.sim.state]: [PIN_REQUIRED,ABSENT]\n"), Some(0));
        assert_eq!(slot("[gsm.sim.state]: [ABSENT,ABSENT]\n"), None);
    }

    // xnuhost.conf's key wins over the host row's environment, both ways.
    #[test]
    fn conf_key_over_env() {
        let name = "ONEIOS_TEST_ENV_OR_CONF";
        std::env::set_var(name, "1");
        assert!(super::env_or_conf(None, name));
        assert!(!super::env_or_conf(Some(false), name));
        std::env::remove_var(name);
        assert!(!super::env_or_conf(None, name));
        assert!(super::env_or_conf(Some(true), name));
    }

    // `ip -4 -o addr show` as toybox prints it on the phone; Wi-Fi connected at the switch keeps the Wi-Fi chip.
    #[test]
    fn mobile_only_when_no_wifi() {
        let text = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever preferred_lft forever\n\
                    25: rmnet_data2    inet 10.120.7.33/30 scope global rmnet_data2\\       valid_lft forever\n\
                    44: wlan0    inet 192.168.1.216/24 brd 192.168.1.255 scope global wlan0\\       valid_lft forever\n";
        let all = parse_ipv4(text);
        assert_eq!(
            all,
            [
                ("rmnet_data2".to_owned(), "10.120.7.33/30".to_owned()),
                ("wlan0".to_owned(), "192.168.1.216/24".to_owned())
            ]
        );
        assert_eq!(mobile_instead_of_wifi(&all), None);
        let mobile = parse_ipv4(&text.lines().take(2).collect::<Vec<_>>().join("\n"));
        assert_eq!(mobile_instead_of_wifi(&mobile).as_deref(), Some("rmnet_data2"));
        // An IPv6-only carrier: 464XLAT's IPv4 side.
        let clat = parse_ipv4("30: v4-rmnet_data1    inet 192.0.0.4/32 scope global v4-rmnet_data1\n");
        assert_eq!(mobile_instead_of_wifi(&clat).as_deref(), Some("v4-rmnet_data1"));
        assert_eq!(mobile_instead_of_wifi(&[]), None);
    }
}
