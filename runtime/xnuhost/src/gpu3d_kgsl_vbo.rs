// SPDX-License-Identifier: MIT
//! Pure-Rust zero-copy virtio-gpu 3D (`msm` native context) renderer over KGSL VBOs
//! (`KGSL_MEMFLAGS_VBO` + `IOCTL_KGSL_GPUMEM_BIND_RANGES`).
//!
//! Designed for stock Qualcomm Android kernels (such as SM8475 / Galaxy Z Fold4 on Linux 5.10) that support
//! `KGSL_MEMFLAGS_VBO` and `BIND_RANGES` with non-zero `child_offset` even when `/dev/udmabuf` is absent:
//! - Guest RAM is imported directly into KGSL ONCE as a child gpuobj — either via `/dev/dma_heap/system`
//!   (`KGSL_USER_MEM_TYPE_DMABUF`, Route 2A) or lazily via 256 MiB closed-view `/proc/self/fd/<ram_fd>` VMAs
//!   (`KGSL_USER_MEM_TYPE_ADDR`, Route 1) — requiring zero extra KGSL copy RAM and zero per-frame CPU page-diff scans.
//! - Each GPU context gets its own VBO (`CtxVbo`, `slice_size` bytes from `compute_slice_geometry(total_vbo_budget)`)
//!   after `Arena::new()` probes [`VBO_LADDER`] and verifies child import IOMMU VA headroom beside the probe VBO.
//!   Each VBO is allocated without `KGSL_MEMFLAGS_VBO_NO_MAP_ZERO` so unbound reads hit KGSL's safe zero page.
//! - `GEM_SET_IOVA` and `BLOB_HOST3D_GUEST` bind guest RAM `Entry` segments into the context's VBO with `BIND_RANGES`
//!   in batches of [`MAX_BIND_BATCH`] / [`BG_BIND_BATCH`] (stepping down to [`FALLBACK_BIND_BATCH`] on `EINVAL`/`ENOMEM` or
//!   rolling back earlier batches on error) and enqueue single-op wildcard `UNBIND` (`child_id = 0`) via
//!   `Arc<VboMapping>` onto a per-context queue drained asynchronously in [`UNBIND_SLICE_BYTES`] (4 MiB) slices by
//!   [`unbind_worker`] at CFS `nice = +10` (or drained synchronously only for overlapping VA on rebind,
//!   and skipped during `ctx_destroy` before `CtxVbo::drop` frees the VBO). [`SmmuBindGate`] serializes `BIND_RANGES`
//!   batches and unbind slices so `Class::Render`/`Class::Front` urgent binds preempt background binds and unbinds
//!   between batches/slices. `CmdIb` sets `id = c.ctx_vbo.vbo_id`, `gpuaddr = bo.iova + submit_offset`, `offset = 0`.
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use xh_core::bytes::le;
use xh_core::thread::lock;

use crate::gpu3d::{self, Entry, Errno, Gpu3d, LogFn, POOL_GUARD, Pool, Retire};
use crate::gpu3d_kgsl::policy::{self, Action, Class, Frame};
use crate::gpu3d_kgsl_svm::fences::{self, WaitJob, Waiter};
use crate::gpu3d_kgsl_svm::uapi::*;
use crate::gpu3d_kgsl_svm::{
    BoostSource, CCMD_NAMES, CCMD_REQ_SIZE, ConstraintOps, HDR, IOC_OUT, MAX_IOCTL_PAYLOAD, MAX_PRIORITIES,
    MAX_QUERY_LEN, MSM_PREP_NOSYNC, PAGE_SIZE, PENDING_MAX, PWR_RENEW_INTERVAL_NS, PolicyCtrl, Rsp,
    align_up_page, apply_policy_action, assign_ctxt, boost_svm_thread_uclamp, clear_ctxt_constraint, coalesce_entries,
    compute_slice_geometry, init_kgsl_policy, iova_in_range, now_us, plan_policy_action, quiesce, ranges_overlap,
    select_cache_mode, trigger_interactive_boost, validate_entries, write_guest_entries,
};

/// Process-wide VBO reservation ladder (`drm2kgsl` sizes) before verifying child import headroom.
pub const VBO_LADDER: [u64; 5] = [192 << 30, 128 << 30, 64 << 30, 16 << 30, 4 << 30];
/// Default closed-view slice size (256 MiB) for Route 1 `KGSL_USER_MEM_TYPE_ADDR` imports of `ram_fd`.
pub const USERADDR_SLICE_BYTES: u64 = 256 << 20;
/// Maximum `BIND_RANGES` batch size for urgent (`Class::Render` / `Class::Front`) binds.
const MAX_BIND_BATCH: usize = 512;
/// Smaller `BIND_RANGES` batch size for background contexts so urgent binds preempt within fewer pages.
const BG_BIND_BATCH: usize = 128;
/// Safe fallback `BIND_RANGES` batch size if a kernel rejects a larger batch with `EINVAL`/`ENOMEM` (and for unbinds).
const FALLBACK_BIND_BATCH: usize = 128;
/// Maximum time a background bind batch yields to an active `Class::Render` frame so forward progress stays bounded.
const BG_BIND_RENDER_YIELD_MS: u64 = 50;

/// Returns the `BIND_RANGES` batch size for `urgent` (`Class::Render`/`Class::Front`) vs background binds.
const fn bind_batch_size(urgent: bool) -> usize {
    if urgent {
        MAX_BIND_BATCH
    } else {
        BG_BIND_BATCH
    }
}
/// Returns `(urgent, yield_to_render)` SMMU gate policy for `cls`:
/// - `Render` / `Front`: urgent preempting batches (`512`), never yield.
/// - `Default`: visible app / UI contexts (`128` batch), yield to urgent waiters but never sleep on `render_in_flight`.
/// - `Background`: daemon contexts (`128` batch), yield to both urgent waiters and active render frames.
const fn bind_class_policy(cls: Class) -> (bool, bool) {
    match cls {
        Class::Render | Class::Front => (true, false),
        Class::Default => (false, false),
        Class::Background => (false, true),
    }
}
/// Background wildcard unbind slice size (4 MiB, matching `oneios-bb-block-mib=4`).
const UNBIND_SLICE_BYTES: u64 = 4 << 20;
/// Queued background unbind range count at which `unbind_worker` stops yielding to prevent unbounded backlog.
const BG_UNBIND_HIGH_WATER: usize = 512;
/// Quiet window (ns) after the last touch frame during which background SMMU unbinds defer below [`BG_UNBIND_HIGH_WATER`].
const BG_UNBIND_TOUCH_QUIET_NS: u64 = 2_000_000_000;
/// Time-to-live for a parked probe VBO awaiting the same process's real `VkDevice` context.
const PARKED_VBO_TTL_US: u64 = 15_000_000;

/// Remaining nanoseconds before background SMMU unbinds resume after a recent touch, or `None` when quiet/disabled.
const fn unbind_touch_wait_ns(now_ns: u64, last_touch_ns: u64, quiet_ns: u64) -> Option<u64> {
    if quiet_ns == 0 || last_touch_ns == 0 || now_ns < last_touch_ns {
        return None;
    }
    let elapsed = now_ns - last_touch_ns;
    if elapsed < quiet_ns {
        Some(quiet_ns - elapsed)
    } else {
        None
    }
}

/// Backing strategy for zero-copy child imports into the process-wide VBO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArenaBacking {
    /// Whole-RAM `/dev/dma_heap/system` dma-buf fd imported once via `KGSL_USER_MEM_TYPE_DMABUF`.
    DmaHeap { ram_fd: RawFd, total_size: u64 },
    /// Contiguous fixed-size `/dev/dma_heap/system` chunk fds `[ram_fd_base .. ram_fd_base + chunk_count)`
    /// imported lazily via `KGSL_USER_MEM_TYPE_DMABUF`.
    DmaHeapSlices { ram_fd_base: RawFd, chunk_size: u64, chunk_count: usize, total_size: u64 },
    /// Lazy 256 MiB closed-view slices over `/proc/self/fd/<ram_fd>` imported via `KGSL_USER_MEM_TYPE_ADDR`.
    /// Note: a negative `ram_fd` (`< 0`) is permitted only for host unit tests (`synthetic` useraddrs, no `mmap`).
    UserAddrSlices { ram_fd: RawFd, total_size: u64, slice_bytes: u64 },
}

macro_rules! err {
    ($self:expr, $($arg:tt)*) => {{
        let k = $self.errors.fetch_add(1, Ordering::Relaxed);
        if k < 64 || k % 1000 == 0 {
            ($self.log)(0, &format!($($arg)*));
        }
    }};
}

// ---- Child & VBO Arena management ------------------------------------------------------------------------------------
struct UserSlice {
    ptr: usize,
    len: usize,
    real_mmap: bool,
    child_id: u32,
}

enum ArenaChild {
    DmaHeap {
        child_id: u32,
    },
    DmaHeapSlices {
        ram_fd_base: RawFd,
        chunk_size: u64,
        total_size: u64,
        child_flags: u64,
        slices: Box<[AtomicU32]>,
        import_lock: Mutex<()>,
    },
    UserAddr {
        ram_fd: RawFd,
        total_size: u64,
        slice_bytes: u64,
        child_flags: u64,
        slices: Mutex<Vec<Option<UserSlice>>>,
    },
}

fn entries_overlap(a: &[Entry], b: &[Entry]) -> bool {
    a.iter().any(|ae| b.iter().any(|be| ranges_overlap(ae.addr, u64::from(ae.length), be.addr, u64::from(be.length))))
}

#[derive(Default)]
struct VboTelemetry {
    bind_ops: AtomicU64,
    bind_calls: AtomicU64,
    unbind_ops: AtomicU64,
    bg_unbind_ops: AtomicU64,
    bind_us: AtomicU64,
    unbind_us: AtomicU64,
    bg_unbind_us: AtomicU64,
    unbacked_total: AtomicU64,
    refused_total: AtomicU64,
}

fn unbind_wildcard_range(
    dev: &dyn KgslVboDev,
    vbo_id: u32,
    target_offset: u64,
    length: u64,
    ops_counter: &AtomicU64,
    us_counter: &AtomicU64,
) {
    let op = [BindRange {
        child_offset: 0,
        target_offset,
        length,
        child_id: 0,
        op: KGSL_GPUMEM_RANGE_OP_UNBIND,
    }];
    let t0 = now_us();
    run_unbind_batches(dev, vbo_id, &op);
    ops_counter.fetch_add(1, Ordering::Relaxed);
    us_counter.fetch_add(now_us().saturating_sub(t0), Ordering::Relaxed);
}

#[derive(Default)]
struct CtxUnbindState {
    pending: VecDeque<(u64, u64)>,
    in_flight: Option<(u64, u64)>,
    destroyed: bool,
}

/// Per-context KGSL VBO allocation freed in one `free_gpuobj` ioctl once the context and any mappings drop.
struct CtxVbo {
    dev: Arc<dyn KgslVboDev>,
    vbo_id: u32,
    vbo_base: u64,
    vbo_size: u64,
    unbind_queue: Arc<UnbindQueue>,
    unbind: Mutex<CtxUnbindState>,
    unbind_cv: Condvar,
    active_binds: AtomicU32,
}

impl CtxVbo {
    fn new(dev: Arc<dyn KgslVboDev>, vbo_id: u32, vbo_base: u64, vbo_size: u64, unbind_queue: Arc<UnbindQueue>) -> Self {
        Self {
            dev,
            vbo_id,
            vbo_base,
            vbo_size,
            unbind_queue,
            unbind: Mutex::new(CtxUnbindState::default()),
            unbind_cv: Condvar::new(),
            active_binds: AtomicU32::new(0),
        }
    }

    fn enqueue_pending_unbind(&self, target_offset: u64, alloc_size: u64) -> bool {
        if alloc_size == 0 {
            return false;
        }
        let mut st = lock(&self.unbind);
        if st.destroyed {
            return false;
        }
        st.pending.push_back((target_offset, alloc_size));
        self.unbind_queue.add_queued_ranges(1);
        true
    }

    fn mark_destroyed(&self) {
        let mut st = lock(&self.unbind);
        let cleared = st.pending.len();
        st.destroyed = true;
        st.pending.clear();
        self.unbind_queue.sub_queued_ranges(cleared);
        self.unbind_cv.notify_all();
    }

    /// Drains any queued/in-flight unbinds overlapping `[target_offset, target_offset + alloc_size)`.
    ///
    /// Lock order: acquires `self.unbind` only to wait on `self.unbind_cv` and extract overlapping ranges, then
    /// drops `self.unbind` BEFORE calling `smmu_gate.enter(urgent, yield_to_render)` / `unbind_wildcard_range`,
    /// keeping `smmu_gate` strictly a leaf with zero cycle against `self.unbind`.
    fn drain_overlapping_unbinds(
        &self,
        target_offset: u64,
        alloc_size: u64,
        telemetry: &VboTelemetry,
        urgent: bool,
        yield_to_render: bool,
    ) {
        let overlapping: Vec<(u64, u64)> = {
            let mut st = lock(&self.unbind);
            while st.in_flight.is_some_and(|(o, l)| ranges_overlap(o, l, target_offset, alloc_size)) {
                st = self.unbind_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let mut extracted = Vec::new();
            let mut i = 0;
            while i < st.pending.len() {
                let (o, l) = st.pending[i];
                if ranges_overlap(o, l, target_offset, alloc_size) {
                    st.pending.remove(i);
                    extracted.push((o, l));
                } else {
                    i += 1;
                }
            }
            self.unbind_queue.sub_queued_ranges(extracted.len());
            extracted
        };
        for (o, l) in overlapping {
            let _smmu = self.unbind_queue.smmu_gate.enter(urgent, yield_to_render);
            unbind_wildcard_range(self.dev.as_ref(), self.vbo_id, o, l, &telemetry.unbind_ops, &telemetry.unbind_us);
        }
    }
}

impl Drop for CtxVbo {
    fn drop(&mut self) {
        let st = self.unbind.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
        let remaining = st.pending.len();
        st.pending.clear();
        self.unbind_queue.sub_queued_ranges(remaining);
        if self.vbo_id != 0 {
            self.dev.free_gpuobj(self.vbo_id);
        }
    }
}

#[derive(Default)]
struct SmmuBindState {
    busy: bool,
    urgent_waiters: usize,
    render_in_flight: usize,
    #[cfg(test)]
    bg_waiters: usize,
}

/// Serializes `IOCTL_KGSL_GPUMEM_BIND_RANGES` batches/slices across threads so `Class::Default` yields to urgent
/// `Class::Render`/`Class::Front` waiters, while `Class::Background` and unbinds also yield when a render frame is in
/// flight.
#[derive(Default)]
struct SmmuBindGate {
    state: Mutex<SmmuBindState>,
    cv: Condvar,
    #[cfg(test)]
    waiter_cv: Condvar,
}

struct SmmuBindLease<'a> {
    gate: &'a SmmuBindGate,
}

impl Drop for SmmuBindLease<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.gate.state);
        st.busy = false;
        self.gate.cv.notify_all();
    }
}

struct UrgentWaiterGuard<'a> {
    gate: &'a SmmuBindGate,
    armed: bool,
}

impl UrgentWaiterGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UrgentWaiterGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut st = lock(&self.gate.state);
            st.urgent_waiters = st.urgent_waiters.saturating_sub(1);
            self.gate.cv.notify_all();
            #[cfg(test)]
            self.gate.waiter_cv.notify_all();
        }
    }
}

impl SmmuBindGate {
    fn begin_render(&self) {
        lock(&self.state).render_in_flight += 1;
    }

    fn end_render(&self) {
        let mut st = lock(&self.state);
        st.render_in_flight = st.render_in_flight.saturating_sub(1);
        if st.render_in_flight == 0 {
            self.cv.notify_all();
        }
    }

    fn enter(&self, urgent: bool, yield_to_render: bool) -> SmmuBindLease<'_> {
        // Declare `waiter_guard` before `st` so unwinding drops `st` first and `UrgentWaiterGuard::drop` never re-locks
        // while `st` is still held.
        let mut waiter_guard = UrgentWaiterGuard { gate: self, armed: false };
        let mut st = lock(&self.state);
        if urgent {
            if st.busy {
                st.urgent_waiters += 1;
                waiter_guard.armed = true;
                #[cfg(test)]
                self.waiter_cv.notify_all();
                while st.busy {
                    st = self.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                st.urgent_waiters = st.urgent_waiters.saturating_sub(1);
                waiter_guard.disarm();
                #[cfg(test)]
                self.waiter_cv.notify_all();
            }
        } else if st.busy || st.urgent_waiters > 0 || (yield_to_render && st.render_in_flight > 0) {
            #[cfg(test)]
            {
                st.bg_waiters += 1;
                self.waiter_cv.notify_all();
            }
            let mut render_deadline: Option<std::time::Instant> = None;
            loop {
                if st.busy || st.urgent_waiters > 0 {
                    st = self.cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
                } else if yield_to_render && st.render_in_flight > 0 {
                    let deadline = *render_deadline.get_or_insert_with(|| {
                        std::time::Instant::now() + std::time::Duration::from_millis(BG_BIND_RENDER_YIELD_MS)
                    });
                    let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()).filter(|d| !d.is_zero())
                    else {
                        break;
                    };
                    (st, _) = self.cv.wait_timeout(st, rem).unwrap_or_else(std::sync::PoisonError::into_inner);
                } else {
                    break;
                }
            }
            #[cfg(test)]
            {
                st.bg_waiters = st.bg_waiters.saturating_sub(1);
                self.waiter_cv.notify_all();
            }
        }
        st.busy = true;
        SmmuBindLease { gate: self }
    }

    #[cfg(test)]
    fn wait_waiters(&self, urgent: usize, bg: usize) {
        let mut st = lock(&self.state);
        while st.urgent_waiters < urgent || st.bg_waiters < bg {
            st = self.waiter_cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

#[derive(Default)]
struct UnbindQueueState {
    ready: VecDeque<Arc<CtxVbo>>,
    working: usize,
    stop: bool,
}

struct UnbindQueue {
    state: Mutex<UnbindQueueState>,
    cv: Condvar,
    idle_cv: Condvar,
    stop_flag: AtomicBool,
    global_active_binds: AtomicU32,
    render_in_flight: AtomicU32,
    queued_ranges: AtomicUsize,
    smmu_gate: SmmuBindGate,
    touch_quiet_ns: u64,
    last_touch_fn: fn() -> u64,
}

impl Default for UnbindQueue {
    fn default() -> Self {
        Self::new(0, || 0)
    }
}

impl UnbindQueue {
    fn new(touch_quiet_ns: u64, last_touch_fn: fn() -> u64) -> Self {
        Self {
            state: Mutex::default(),
            cv: Condvar::new(),
            idle_cv: Condvar::new(),
            stop_flag: AtomicBool::new(false),
            global_active_binds: AtomicU32::new(0),
            render_in_flight: AtomicU32::new(0),
            queued_ranges: AtomicUsize::new(0),
            smmu_gate: SmmuBindGate::default(),
            touch_quiet_ns,
            last_touch_fn,
        }
    }

    fn touch_defer_ns(&self) -> Option<u64> {
        if self.queued_ranges.load(Ordering::Acquire) >= BG_UNBIND_HIGH_WATER {
            return None;
        }
        unbind_touch_wait_ns(xh_core::time::monotonic_ns(), (self.last_touch_fn)(), self.touch_quiet_ns)
    }

    fn should_yield(&self) -> bool {
        let foreground_active = self.global_active_binds.load(Ordering::Acquire) > 0
            || self.render_in_flight.load(Ordering::Acquire) > 0;
        foreground_active && self.queued_ranges.load(Ordering::Acquire) < BG_UNBIND_HIGH_WATER
    }

    fn notify_worker(&self) {
        let _q = lock(&self.state);
        self.cv.notify_all();
    }

    fn add_queued_ranges(&self, count: usize) {
        if count > 0 {
            self.queued_ranges.fetch_add(count, Ordering::AcqRel);
        }
    }

    fn sub_queued_ranges(&self, count: usize) {
        if count > 0 {
            self.queued_ranges.fetch_sub(count, Ordering::AcqRel);
        }
    }
}

struct Arena {
    dev: Arc<dyn KgslVboDev>,
    total_vbo_budget: u64,
    child_writeback: bool,
    child_iocoherent: bool,
    child: ArenaChild,
    live_bytes: AtomicU64,
    live_bos: AtomicU64,
    telemetry: Arc<VboTelemetry>,
    unbind_queue: Arc<UnbindQueue>,
    unbind_thread: Mutex<Option<JoinHandle<()>>>,
}

fn child_flag_candidates(use_writeback: bool, use_iocoherent: bool) -> Vec<(u64, bool, bool)> {
    let wb = u64::from(KGSL_CACHEMODE_WRITEBACK);
    let ioc = KGSL_MEMFLAGS_IOCOHERENT;
    match (use_writeback, use_iocoherent) {
        (true, true) => vec![(wb | ioc, true, true), (ioc, false, true), (wb, true, false), (0, false, false)],
        (false, true) => vec![(ioc, false, true), (0, false, false)],
        (true, false) => vec![(wb, true, false), (0, false, false)],
        (false, false) => vec![(0, false, false)],
    }
}

fn import_dmabuf_with_candidates(
    dev: &dyn KgslVboDev,
    fd: RawFd,
    candidates: &[(u64, bool, bool)],
) -> Result<(u32, u64, bool, bool), Errno> {
    let mut imp_err = Errno(libc::EINVAL);
    for &(flags, wb, ioc) in candidates {
        match dev.import_dmabuf(fd, flags) {
            Ok(id) => return Ok((id, flags, wb, ioc)),
            Err(e) => imp_err = e,
        }
    }
    Err(imp_err)
}

fn map_user_slice(ram_fd: RawFd, slice_idx: usize, slice_bytes: u64, total_size: u64) -> Result<(usize, usize, bool), Errno> {
    let offset = (slice_idx as u64).checked_mul(slice_bytes).ok_or(Errno(libc::EINVAL))?;
    if offset >= total_size {
        return Err(Errno(libc::EINVAL));
    }
    let len_u64 = slice_bytes.min(total_size - offset);
    let len = usize::try_from(len_u64).map_err(|_| Errno(libc::EINVAL))?;
    if ram_fd < 0 {
        let synth = (slice_idx + 1)
            .checked_mul(slice_bytes as usize)
            .ok_or(Errno(libc::EINVAL))?;
        return Ok((synth, len, false));
    }
    let off_i64 = i64::try_from(offset).map_err(|_| Errno(libc::EINVAL))?;
    let ptr = mmap_closed_memfd_slice(ram_fd, off_i64, len)?;
    Ok((ptr as usize, len, true))
}

fn unmap_user_slice(ptr: usize, len: usize, real_mmap: bool) {
    if real_mmap && ptr != 0 && len > 0 {
        // SAFETY: `ptr` and `len` came directly from `mmap_closed_memfd_slice`.
        unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
    }
}

fn run_bind_batches(
    dev: &dyn KgslVboDev,
    smmu_gate: &SmmuBindGate,
    vbo_id: u32,
    ops: &[BindRange],
    urgent: bool,
    yield_to_render: bool,
) -> Result<u64, Errno> {
    if ops.is_empty() {
        return Ok(0);
    }
    let mut batch_size = bind_batch_size(urgent);
    let mut bound = 0usize;
    let mut calls = 0u64;
    while bound < ops.len() {
        let end = (bound + batch_size).min(ops.len());
        let chunk = &ops[bound..end];
        let res = {
            let _smmu = smmu_gate.enter(urgent, yield_to_render);
            dev.bind_ranges(vbo_id, chunk)
        };
        calls += 1;
        match res {
            Ok(()) => bound = end,
            Err(Errno(e)) if (e == libc::EINVAL || e == libc::ENOMEM) && chunk.len() > FALLBACK_BIND_BATCH => {
                batch_size = FALLBACK_BIND_BATCH;
            }
            Err(e) => {
                if bound > 0 {
                    let rollback: Vec<BindRange> = ops[..bound]
                        .iter()
                        .map(|r| BindRange {
                            child_offset: 0,
                            target_offset: r.target_offset,
                            length: r.length,
                            child_id: r.child_id,
                            op: KGSL_GPUMEM_RANGE_OP_UNBIND,
                        })
                        .collect();
                    for rchunk in rollback.chunks(batch_size.min(FALLBACK_BIND_BATCH)) {
                        let _smmu = smmu_gate.enter(urgent, yield_to_render);
                        let _ = dev.bind_ranges(vbo_id, rchunk);
                    }
                }
                return Err(e);
            }
        }
    }
    Ok(calls)
}

fn run_unbind_batches(dev: &dyn KgslVboDev, vbo_id: u32, ops: &[BindRange]) {
    if ops.is_empty() {
        return;
    }
    for chunk in ops.chunks(FALLBACK_BIND_BATCH) {
        let _ = dev.bind_ranges(vbo_id, chunk);
    }
}

fn sync_child_ranges(dev: &dyn KgslDev, ranges: &[(u32, u64, u64)], op: u32) {
    if ranges.is_empty() {
        return;
    }
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable_by_key(|&(id, off, _)| (id, off));
    let mut cur: Option<(u32, u64, u64)> = None;
    for (id, off, len) in sorted {
        if len == 0 {
            continue;
        }
        let Some(end) = off.checked_add(len) else { continue };
        match cur {
            Some((cid, c_off, c_end)) if cid == id && off <= c_end.saturating_add(64 << 10) => {
                cur = Some((cid, c_off, c_end.max(end)));
            }
            Some((cid, c_off, c_end)) => {
                let _ = dev.sync_cache(cid, c_off, c_end - c_off, op);
                cur = Some((id, off, end));
            }
            None => cur = Some((id, off, end)),
        }
    }
    if let Some((cid, c_off, c_end)) = cur {
        let _ = dev.sync_cache(cid, c_off, c_end - c_off, op);
    }
}

impl Arena {
    fn new(
        dev: Arc<dyn KgslVboDev>,
        probe: &ProbeInfo,
        backing: ArenaBacking,
        telemetry: Arc<VboTelemetry>,
        touch_quiet_ns: u64,
        last_touch_fn: fn() -> u64,
    ) -> Result<Self, String> {
        let (use_wb, use_ioc) = select_cache_mode(probe.use_writeback, probe.use_iocoherent);
        let candidates = child_flag_candidates(use_wb, use_ioc);

        match backing {
            ArenaBacking::DmaHeap { ram_fd, total_size } => {
                if ram_fd < 0 || total_size < PAGE_SIZE {
                    return Err(format!("invalid dma-heap backing (fd={ram_fd}, size={total_size})"));
                }
            }
            ArenaBacking::DmaHeapSlices { ram_fd_base, chunk_size, chunk_count, total_size } => {
                if ram_fd_base < 0
                    || chunk_size < PAGE_SIZE
                    || !chunk_size.is_power_of_two()
                    || chunk_count < 1
                    || total_size < PAGE_SIZE
                {
                    return Err(format!(
                        "invalid chunked dma-heap backing (fd_base={ram_fd_base}, chunk_size={chunk_size}, chunks={chunk_count}, size={total_size})"
                    ));
                }
            }
            ArenaBacking::UserAddrSlices { total_size, slice_bytes, .. } => {
                if slice_bytes == 0 || (slice_bytes & (PAGE_SIZE - 1)) != 0 || total_size < PAGE_SIZE {
                    return Err(format!("invalid useraddr slice backing (size={total_size}, slice={slice_bytes})"));
                }
            }
        }

        enum ProbeErr {
            Next(String),
            Fatal(String),
        }

        let mut last_err = String::from("no VBO size succeeded");
        for &vbo_size in &VBO_LADDER {
            let (probe_vbo_id, _probe_vbo_base) = match dev.alloc_vbo(vbo_size, 0) {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("alloc_vbo({} GiB): {e}", vbo_size >> 30);
                    continue;
                }
            };

            let res = match backing {
                ArenaBacking::DmaHeap { ram_fd, .. } => {
                    match import_dmabuf_with_candidates(dev.as_ref(), ram_fd, &candidates) {
                        Ok((child_id, _, wb, ioc)) => Ok((wb, ioc, ArenaChild::DmaHeap { child_id })),
                        Err(imp_err) => Err(ProbeErr::Next(format!(
                            "import_dmabuf beside {} GiB VBO: {imp_err}",
                            vbo_size >> 30
                        ))),
                    }
                }
                ArenaBacking::DmaHeapSlices { ram_fd_base, chunk_size, chunk_count, total_size } => {
                    match import_dmabuf_with_candidates(dev.as_ref(), ram_fd_base, &candidates) {
                        Ok((child0_id, child_flags, wb, ioc)) => {
                            let slices: Box<[AtomicU32]> =
                                (0..chunk_count).map(|i| AtomicU32::new(if i == 0 { child0_id } else { 0 })).collect();
                            Ok((
                                wb,
                                ioc,
                                ArenaChild::DmaHeapSlices {
                                    ram_fd_base,
                                    chunk_size,
                                    total_size,
                                    child_flags,
                                    slices,
                                    import_lock: Mutex::new(()),
                                },
                            ))
                        }
                        Err(imp_err) => Err(ProbeErr::Next(format!(
                            "import_dmabuf slice 0 beside {} GiB VBO: {imp_err}",
                            vbo_size >> 30
                        ))),
                    }
                }
                ArenaBacking::UserAddrSlices { ram_fd, total_size, slice_bytes } => {
                    match map_user_slice(ram_fd, 0, slice_bytes, total_size) {
                        Err(e) => Err(ProbeErr::Fatal(format!("mmap slice 0 for USER_MEM_TYPE_ADDR: {e}"))),
                        Ok((ptr, len, real_mmap)) => {
                            let mut imported = None;
                            let mut imp_err = Errno(libc::EINVAL);
                            for &(flags, wb, ioc) in &candidates {
                                match dev.import_useraddr(ptr as u64, flags) {
                                    Ok(id) => {
                                        imported = Some((id, flags, wb, ioc));
                                        break;
                                    }
                                    Err(e) => imp_err = e,
                                }
                            }
                            match imported {
                                Some((child_id, child_flags, wb, ioc)) => {
                                    let num_slices = total_size.div_ceil(slice_bytes) as usize;
                                    let mut vec = Vec::with_capacity(num_slices);
                                    vec.resize_with(num_slices, || None);
                                    vec[0] = Some(UserSlice { ptr, len, real_mmap, child_id });
                                    Ok((
                                        wb,
                                        ioc,
                                        ArenaChild::UserAddr {
                                            ram_fd,
                                            total_size,
                                            slice_bytes,
                                            child_flags,
                                            slices: Mutex::new(vec),
                                        },
                                    ))
                                }
                                None => {
                                    unmap_user_slice(ptr, len, real_mmap);
                                    Err(ProbeErr::Next(format!(
                                        "import_useraddr slice 0 beside {} GiB VBO: {imp_err}",
                                        vbo_size >> 30
                                    )))
                                }
                            }
                        }
                    }
                }
            };
            dev.free_gpuobj(probe_vbo_id);
            match res {
                Ok((child_writeback, child_iocoherent, child)) => {
                    let unbind_queue = Arc::new(UnbindQueue::new(touch_quiet_ns, last_touch_fn));
                    let q_worker = Arc::clone(&unbind_queue);
                    let t_worker = Arc::clone(&telemetry);
                    let handle = std::thread::Builder::new()
                        .name("kgsl-vbo-unbind".into())
                        .spawn(move || unbind_worker(q_worker, t_worker))
                        .map_err(|e| format!("spawn kgsl-vbo-unbind thread: {e}"))?;
                    return Ok(Self {
                        dev,
                        total_vbo_budget: vbo_size,
                        child_writeback,
                        child_iocoherent,
                        child,
                        live_bytes: AtomicU64::new(0),
                        live_bos: AtomicU64::new(0),
                        telemetry,
                        unbind_queue,
                        unbind_thread: Mutex::new(Some(handle)),
                    });
                }
                Err(ProbeErr::Next(msg)) => last_err = msg,
                Err(ProbeErr::Fatal(msg)) => return Err(msg),
            }
        }
        Err(last_err)
    }

    fn enqueue_unbind(&self, ctx_vbo: Arc<CtxVbo>) {
        let mut q = lock(&self.unbind_queue.state);
        if !q.stop && !q.ready.iter().any(|v| Arc::ptr_eq(v, &ctx_vbo)) {
            q.ready.push_back(ctx_vbo);
        }
        self.unbind_queue.cv.notify_all();
    }

    fn notify_unbind_worker(&self) {
        self.unbind_queue.notify_worker();
    }

    fn cancel_ctx_unbinds(&self, vbo_id: u32) {
        let mut dropped = Vec::new();
        {
            let mut q = lock(&self.unbind_queue.state);
            let mut i = 0;
            while i < q.ready.len() {
                if q.ready[i].vbo_id == vbo_id {
                    if let Some(v) = q.ready.remove(i) {
                        dropped.push(v);
                    }
                } else {
                    i += 1;
                }
            }
            if q.ready.is_empty() && q.working == 0 {
                self.unbind_queue.idle_cv.notify_all();
            }
        }
        for v in &dropped {
            v.mark_destroyed();
        }
        drop(dropped);
    }

    #[cfg(test)]
    fn flush_pending_unbinds(&self) {
        let mut q = lock(&self.unbind_queue.state);
        while !q.ready.is_empty() || q.working > 0 {
            q = self.unbind_queue.idle_cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn backing_desc(&self) -> String {
        match &self.child {
            ArenaChild::DmaHeap { child_id } => format!("dma-heap (1 child id={child_id})"),
            ArenaChild::DmaHeapSlices { chunk_size, slices, .. } => {
                let active = slices.iter().filter(|s| s.load(Ordering::Relaxed) != 0).count();
                let total = slices.len();
                format!("dma-heap ({active}/{total} x {} MiB slices)", chunk_size >> 20)
            }
            ArenaChild::UserAddr { slice_bytes, slices, .. } => {
                let table = lock(slices);
                let active = table.iter().filter(|s| s.is_some()).count();
                let total = table.len();
                format!("useraddr ({active}/{total} x {} MiB slices)", slice_bytes >> 20)
            }
        }
    }

    fn ensure_dmabuf_slice(&self, slice_idx: usize) -> Result<u32, Errno> {
        let ArenaChild::DmaHeapSlices { ram_fd_base, child_flags, slices, import_lock, .. } = &self.child else {
            return Err(Errno(libc::EINVAL));
        };
        let slot = slices.get(slice_idx).ok_or(Errno(libc::EINVAL))?;
        let id = slot.load(Ordering::Acquire);
        if id != 0 {
            return Ok(id);
        }
        let _guard = lock(import_lock);
        let id = slot.load(Ordering::Acquire);
        if id != 0 {
            return Ok(id);
        }
        let slice_off = i32::try_from(slice_idx).map_err(|_| Errno(libc::EINVAL))?;
        let slice_fd = ram_fd_base.checked_add(slice_off).ok_or(Errno(libc::EINVAL))?;
        let child_id = self.dev.import_dmabuf(slice_fd, *child_flags)?;
        slot.store(child_id, Ordering::Release);
        Ok(child_id)
    }

    fn ensure_user_slice(&self, slice_idx: usize) -> Result<u32, Errno> {
        let ArenaChild::UserAddr { ram_fd, total_size, slice_bytes, child_flags, slices } = &self.child else {
            return Err(Errno(libc::EINVAL));
        };
        let mut table = lock(slices);
        let slot = table.get_mut(slice_idx).ok_or(Errno(libc::EINVAL))?;
        if let Some(existing) = slot {
            return Ok(existing.child_id);
        }
        let (ptr, len, real_mmap) = map_user_slice(*ram_fd, slice_idx, *slice_bytes, *total_size)?;
        let child_id = match self.dev.import_useraddr(ptr as u64, *child_flags) {
            Ok(id) => id,
            Err(e) => {
                unmap_user_slice(ptr, len, real_mmap);
                return Err(e);
            }
        };
        *slot = Some(UserSlice { ptr, len, real_mmap, child_id });
        Ok(child_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_sliced_binds(
        &self,
        total_size: u64,
        slice_bytes: u64,
        vbo_target_base: u64,
        mut ram_off: u64,
        bo_off: &mut u64,
        mut rem: u64,
        need_sync: bool,
        bind_ops: &mut Vec<BindRange>,
        sync_ranges: &mut Vec<(u32, u64, u64)>,
        ensure_slice: impl Fn(usize) -> Result<u32, Errno>,
    ) -> Result<(), Errno> {
        while rem > 0 {
            let slice_idx = usize::try_from(ram_off / slice_bytes).map_err(|_| Errno(libc::EINVAL))?;
            let slice_start = (slice_idx as u64) * slice_bytes;
            let in_slice = ram_off - slice_start;
            let slice_len = slice_bytes.min(total_size.saturating_sub(slice_start));
            if in_slice >= slice_len {
                return Err(Errno(libc::EINVAL));
            }
            let take = rem.min(slice_len - in_slice);
            let child_id = ensure_slice(slice_idx)?;
            bind_ops.push(BindRange {
                child_offset: in_slice,
                target_offset: vbo_target_base + *bo_off,
                length: take,
                child_id,
                op: KGSL_GPUMEM_RANGE_OP_BIND,
            });
            if need_sync {
                sync_ranges.push((child_id, in_slice, take));
            }
            ram_off += take;
            *bo_off += take;
            rem -= take;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_bo(
        self: &Arc<Self>,
        ctx_vbo: &Arc<CtxVbo>,
        entries: &[Entry],
        ram_phys: u64,
        ram_size: u64,
        iova: u64,
        alloc_size: u64,
        urgent: bool,
        yield_to_render: bool,
    ) -> Result<Arc<VboMapping>, Errno> {
        let vbo_target_base = iova.checked_sub(ctx_vbo.vbo_base).ok_or(Errno(libc::EINVAL))?;
        if alloc_size == 0 || alloc_size > ctx_vbo.vbo_size || vbo_target_base > ctx_vbo.vbo_size - alloc_size {
            return Err(Errno(libc::EINVAL));
        }

        let mut bind_ops = Vec::with_capacity(entries.len());
        let mut sync_ranges = Vec::new();
        let need_sync = self.child_writeback && !self.child_iocoherent;
        let mut bo_off = 0u64;

        for &e in entries {
            if bo_off >= alloc_size {
                break;
            }
            let e_len = u64::from(e.length).min(alloc_size - bo_off);
            if e.addr < ram_phys || e.addr - ram_phys > ram_size || e_len > ram_size - (e.addr - ram_phys) {
                return Err(Errno(libc::EINVAL));
            }
            let ram_off = e.addr - ram_phys;
            let rem = e_len;
            match &self.child {
                ArenaChild::DmaHeap { child_id } => {
                    bind_ops.push(BindRange {
                        child_offset: ram_off,
                        target_offset: vbo_target_base + bo_off,
                        length: rem,
                        child_id: *child_id,
                        op: KGSL_GPUMEM_RANGE_OP_BIND,
                    });
                    if need_sync {
                        sync_ranges.push((*child_id, ram_off, rem));
                    }
                    bo_off += rem;
                }
                ArenaChild::DmaHeapSlices { chunk_size, total_size, .. } => {
                    self.push_sliced_binds(
                        *total_size,
                        *chunk_size,
                        vbo_target_base,
                        ram_off,
                        &mut bo_off,
                        rem,
                        need_sync,
                        &mut bind_ops,
                        &mut sync_ranges,
                        |idx| self.ensure_dmabuf_slice(idx),
                    )?;
                }
                ArenaChild::UserAddr { total_size, slice_bytes, .. } => {
                    self.push_sliced_binds(
                        *total_size,
                        *slice_bytes,
                        vbo_target_base,
                        ram_off,
                        &mut bo_off,
                        rem,
                        need_sync,
                        &mut bind_ops,
                        &mut sync_ranges,
                        |idx| self.ensure_user_slice(idx),
                    )?;
                }
            }
        }
        if bo_off < alloc_size {
            return Err(Errno(libc::EINVAL));
        }

        let _bind_guard = BindGuard::enter(self, ctx_vbo);
        ctx_vbo.drain_overlapping_unbinds(vbo_target_base, alloc_size, &self.telemetry, urgent, yield_to_render);

        let t0 = now_us();
        let calls = run_bind_batches(
            self.dev.as_ref(),
            &self.unbind_queue.smmu_gate,
            ctx_vbo.vbo_id,
            &bind_ops,
            urgent,
            yield_to_render,
        )?;
        self.telemetry.bind_ops.fetch_add(bind_ops.len() as u64, Ordering::Relaxed);
        self.telemetry.bind_calls.fetch_add(calls, Ordering::Relaxed);
        self.telemetry.bind_us.fetch_add(now_us().saturating_sub(t0), Ordering::Relaxed);

        self.live_bytes.fetch_add(alloc_size, Ordering::Relaxed);
        self.live_bos.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(VboMapping {
            ctx_vbo: Arc::clone(ctx_vbo),
            arena: Arc::clone(self),
            iova,
            target_offset: vbo_target_base,
            alloc_size,
            sync_ranges,
            skip_unbind: AtomicBool::new(false),
        }))
    }
}

struct BindGuard<'a> {
    arena: &'a Arena,
    ctx_vbo: &'a CtxVbo,
}

impl<'a> BindGuard<'a> {
    fn enter(arena: &'a Arena, ctx_vbo: &'a CtxVbo) -> Self {
        ctx_vbo.active_binds.fetch_add(1, Ordering::AcqRel);
        arena.unbind_queue.global_active_binds.fetch_add(1, Ordering::AcqRel);
        Self { arena, ctx_vbo }
    }
}

impl Drop for BindGuard<'_> {
    fn drop(&mut self) {
        let ctx_prev = self.ctx_vbo.active_binds.fetch_sub(1, Ordering::AcqRel);
        let global_prev = self.arena.unbind_queue.global_active_binds.fetch_sub(1, Ordering::AcqRel);
        if ctx_prev == 1 || global_prev == 1 {
            self.arena.notify_unbind_worker();
        }
    }
}

/// Tracks active `Class::Render` GPU submits so background unbinds yield while render frames are in flight.
struct RenderFlightGuard {
    queue: Arc<UnbindQueue>,
}

impl RenderFlightGuard {
    fn enter(queue: &Arc<UnbindQueue>) -> Self {
        queue.smmu_gate.begin_render();
        queue.render_in_flight.fetch_add(1, Ordering::AcqRel);
        Self { queue: Arc::clone(queue) }
    }
}

impl Drop for RenderFlightGuard {
    fn drop(&mut self) {
        self.queue.smmu_gate.end_render();
        if self.queue.render_in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.queue.notify_worker();
        }
    }
}

fn unbind_worker(queue: Arc<UnbindQueue>, telemetry: Arc<VboTelemetry>) {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        // Background SMMU wildcard unbinds must stay below vCPUs and render threads under CFS (never realtime).
        // SAFETY: `PRIO_PROCESS` with `who = 0` targets only the calling thread (`unbind_worker`).
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    }
    loop {
        let ctx_vbo = {
            let mut q = lock(&queue.state);
            loop {
                if q.stop {
                    return;
                }
                if !queue.should_yield() {
                    if !q.ready.is_empty() {
                        if let Some(wait_ns) = queue.touch_defer_ns() {
                            let wait = std::time::Duration::from_nanos(wait_ns);
                            (q, _) = queue.cv.wait_timeout(q, wait).unwrap_or_else(std::sync::PoisonError::into_inner);
                            continue;
                        }
                    }
                    if let Some(idx) = q.ready.iter().position(|v| v.active_binds.load(Ordering::Acquire) == 0) {
                        let v = q.ready.remove(idx).expect("checked index");
                        q.working += 1;
                        break v;
                    }
                }
                q = queue.cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };

        let mut requeue = false;
        while !queue.stop_flag.load(Ordering::Acquire) {
            let next_slice = {
                let mut st = lock(&ctx_vbo.unbind);
                if st.destroyed {
                    let cleared = st.pending.len();
                    st.pending.clear();
                    queue.sub_queued_ranges(cleared);
                    st.in_flight = None;
                    ctx_vbo.unbind_cv.notify_all();
                    None
                } else if ctx_vbo.active_binds.load(Ordering::Acquire) > 0
                    || queue.should_yield()
                    || queue.touch_defer_ns().is_some()
                {
                    requeue = !st.pending.is_empty();
                    None
                } else if let Some(front) = st.pending.front_mut() {
                    let take = front.1.min(UNBIND_SLICE_BYTES);
                    let slice = (front.0, take);
                    if front.1 <= UNBIND_SLICE_BYTES {
                        st.pending.pop_front();
                        queue.sub_queued_ranges(1);
                    } else {
                        front.0 += UNBIND_SLICE_BYTES;
                        front.1 -= UNBIND_SLICE_BYTES;
                    }
                    st.in_flight = Some(slice);
                    Some(slice)
                } else {
                    None
                }
            };
            let Some((off, len)) = next_slice else { break };
            // Lock order: `ctx_vbo.unbind` and `queue.state` are already dropped before entering `smmu_gate`.
            {
                let _smmu = queue.smmu_gate.enter(false, true);
                unbind_wildcard_range(
                    ctx_vbo.dev.as_ref(),
                    ctx_vbo.vbo_id,
                    off,
                    len,
                    &telemetry.bg_unbind_ops,
                    &telemetry.bg_unbind_us,
                );
            }
            let mut st = lock(&ctx_vbo.unbind);
            st.in_flight = None;
            ctx_vbo.unbind_cv.notify_all();
        }

        if queue.stop_flag.load(Ordering::Acquire) {
            ctx_vbo.mark_destroyed();
        }

        let dropped = {
            let mut q = lock(&queue.state);
            if requeue && !q.stop && !q.ready.iter().any(|v| Arc::ptr_eq(v, &ctx_vbo)) {
                q.ready.push_back(ctx_vbo);
                q.working -= 1;
                None
            } else {
                Some(ctx_vbo)
            }
        };
        if let Some(vbo) = dropped {
            drop(vbo);
            let mut q = lock(&queue.state);
            q.working -= 1;
            if q.ready.is_empty() && q.working == 0 {
                queue.idle_cv.notify_all();
            }
        }
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        self.unbind_queue.stop_flag.store(true, Ordering::Release);
        let drained = {
            let mut q = lock(&self.unbind_queue.state);
            q.stop = true;
            self.unbind_queue.cv.notify_all();
            std::mem::take(&mut q.ready)
        };
        for v in &drained {
            v.mark_destroyed();
        }
        drop(drained);
        if let Some(handle) = lock(&self.unbind_thread).take() {
            let _ = handle.join();
        }

        // Every `CtxVbo` and `VboMapping` has already dropped, so all VBO references are gone before child frees/munmap.
        match &mut self.child {
            ArenaChild::DmaHeap { child_id } => {
                if *child_id != 0 {
                    self.dev.free_gpuobj(*child_id);
                }
            }
            ArenaChild::DmaHeapSlices { slices, .. } => {
                for slot in slices.iter() {
                    let cid = slot.swap(0, Ordering::AcqRel);
                    if cid != 0 {
                        self.dev.free_gpuobj(cid);
                    }
                }
            }
            ArenaChild::UserAddr { slices, .. } => {
                let mut table = lock(slices);
                for slot in table.iter_mut() {
                    if let Some(s) = slot.take() {
                        if s.child_id != 0 {
                            self.dev.free_gpuobj(s.child_id);
                        }
                        unmap_user_slice(s.ptr, s.len, s.real_mmap);
                    }
                }
            }
        }
    }
}

/// Owned range bindings inside a per-context VBO for one context BO.
///
/// Kept alive by `Arc<VboMapping>` inside both `CtxBo` and in-flight [`PendingSubmit`] closures so KGSL never unbinds
/// VA ranges while the GPU is executing against them.
struct VboMapping {
    ctx_vbo: Arc<CtxVbo>,
    arena: Arc<Arena>,
    iova: u64,
    target_offset: u64,
    alloc_size: u64,
    sync_ranges: Vec<(u32, u64, u64)>,
    skip_unbind: AtomicBool,
}

impl Drop for VboMapping {
    fn drop(&mut self) {
        if !self.skip_unbind.load(Ordering::Acquire)
            && self.alloc_size > 0
            && self.ctx_vbo.enqueue_pending_unbind(self.target_offset, self.alloc_size)
        {
            self.arena.enqueue_unbind(Arc::clone(&self.ctx_vbo));
        }
        self.arena.live_bytes.fetch_sub(self.alloc_size, Ordering::Relaxed);
        self.arena.live_bos.fetch_sub(1, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_retired_submit(
    dev: &dyn KgslDev,
    arena: &Arena,
    pol: &Arc<Mutex<PolicyCtrl>>,
    scanout_write_gen: &AtomicU64,
    keep_alive: &[Arc<VboMapping>],
    submit_start_us: u64,
    is_render: bool,
    touches_scanout: bool,
    frame: &Frame,
) {
    if !arena.child_iocoherent && arena.child_writeback {
        let all_ranges: Vec<(u32, u64, u64)> =
            keep_alive.iter().flat_map(|m| m.sync_ranges.iter().copied()).collect();
        sync_child_ranges(dev, &all_ranges, KGSL_GPUMEM_CACHE_FROM_GPU | KGSL_GPUMEM_CACHE_RANGE);
    }
    if touches_scanout {
        scanout_write_gen.fetch_add(1, Ordering::Release);
    }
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

// ---- Per-resource and per-context state ------------------------------------------------------------------------------
enum ResKind {
    Shmem { off: u64, size: u64 },
    Guest { entries: Arc<[Entry]>, mappable: bool },
}

struct Resource {
    kind: ResKind,
    size: u64,
}

#[derive(Clone, Copy)]
struct PendingGem {
    iova: u64,
    size: u64,
    alloc_size: u64,
    #[allow(dead_code)]
    flags: u32,
}

struct CtxBo {
    size: u64,
    alloc_size: u64,
    iova: u64,
    #[allow(dead_code)]
    mappable: bool,
    is_scanout_target: bool,
    vbo: Option<Arc<VboMapping>>,
    failed_iova: u64,
}

struct PendingSubmit {
    drawctxt_id: u32,
    kgsl_ts: u32,
    submit_start_us: u64,
    is_render: bool,
    touches_scanout: bool,
    frame: Frame,
    keep_alive: Vec<Arc<VboMapping>>,
    render_guard: Option<RenderFlightGuard>,
}

struct Context {
    name: String,
    cls: Class,
    hint: [u8; 3],
    va_slice_idx: usize,
    va_slice_base: u64,
    va_slice_size: u64,
    ctx_vbo: Arc<CtxVbo>,
    shmem: Option<(u32, u64, u64)>,
    pending_gems: HashMap<u32, PendingGem>,
    objects: HashMap<u32, CtxBo>,
    queues: HashMap<u32, u32>,
    retired_ts: HashMap<u32, u32>,
    pending_ring: HashMap<u32, PendingSubmit>,
    in_flight: u32,
    draining_retired: bool,
    retired_mappings: Vec<Arc<VboMapping>>,
    report_resets: bool,
    unbacked: Vec<(u64, u64)>,
    refused: u64,
    ever_used_bo: bool,
}

impl Context {
    fn new(name: String, cls: Class, va_slice_idx: usize, ctx_vbo: Arc<CtxVbo>) -> Self {
        let va_slice_base = ctx_vbo.vbo_base;
        let va_slice_size = ctx_vbo.vbo_size;
        Self {
            name,
            cls,
            hint: [0; 3],
            va_slice_idx,
            va_slice_base,
            va_slice_size,
            ctx_vbo,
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
            ever_used_bo: false,
        }
    }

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

    fn mark_skip_unbind(&self) {
        self.ctx_vbo.mark_destroyed();
        for bo in self.objects.values() {
            if let Some(m) = bo.vbo.as_ref() {
                m.skip_unbind.store(true, Ordering::Release);
            }
        }
        for m in &self.retired_mappings {
            m.skip_unbind.store(true, Ordering::Release);
        }
    }
}

struct ParkedVbo {
    name: String,
    slice_idx: usize,
    ctx_vbo: Arc<CtxVbo>,
    parked_at_us: u64,
}

struct State {
    ctx: HashMap<u32, Context>,
    res: HashMap<u32, Resource>,
    pool: Pool,
    used_slices: u32,
    since: u64,
    retired_said: u64,
    submits_period: u64,
    context_lines: u64,
    priority_on: bool,
    background: Option<String>,
    front: Option<String>,
    scanout_blobs: HashSet<u32>,
    quarantine: Vec<Arc<VboMapping>>,
    quarantine_bytes: u64,
    parked_vbos: VecDeque<ParkedVbo>,
}

impl State {
    fn reap_expired_parked_vbos(&mut self, now: u64) -> Vec<Arc<CtxVbo>> {
        let mut expired = Vec::new();
        let mut i = 0;
        while i < self.parked_vbos.len() {
            if now.saturating_sub(self.parked_vbos[i].parked_at_us) >= PARKED_VBO_TTL_US {
                if let Some(p) = self.parked_vbos.remove(i) {
                    self.used_slices &= !(1u32 << p.slice_idx);
                    expired.push(p.ctx_vbo);
                }
            } else {
                i += 1;
            }
        }
        expired
    }

    fn insert_context(
        &mut self,
        log: LogFn,
        ctx_id: u32,
        name: String,
        slice_idx: usize,
        ctx_vbo: Arc<CtxVbo>,
        reused: bool,
    ) {
        let vbo_id = ctx_vbo.vbo_id;
        let va_slice_base = ctx_vbo.vbo_base;
        let va_slice_size = ctx_vbo.vbo_size;
        let cls = policy::class_of(
            name.as_bytes(),
            0,
            0,
            false,
            self.background.as_deref(),
            self.front.as_deref(),
        );
        self.context_lines += 1;
        let k = self.context_lines;
        if k <= 400 || k % 100 == 0 {
            let suffix = if reused { " (reused)" } else { "" };
            log(
                1,
                &format!(
                    "gpu: context {ctx_id} {name}: kgsl-vbo id={vbo_id} [0x{va_slice_base:x}, +{} MiB){suffix}",
                    va_slice_size >> 20
                ),
            );
        }
        self.ctx.insert(ctx_id, Context::new(name, cls, slice_idx, ctx_vbo));
    }

    fn is_scanout_match(&self, res_id: u32, entries: &[Entry]) -> bool {
        if self.scanout_blobs.contains(&res_id) {
            return true;
        }
        self.scanout_blobs.iter().any(|&sid| {
            let Some(sr) = self.res.get(&sid) else {
                return false;
            };
            match &sr.kind {
                ResKind::Guest { entries: s_entries, .. } => entries_overlap(entries, s_entries),
                ResKind::Shmem { .. } => false,
            }
        })
    }

    fn quarantine(&mut self, maps: impl IntoIterator<Item = Arc<VboMapping>>) -> (usize, u64) {
        for m in maps {
            self.quarantine_bytes += m.alloc_size;
            self.quarantine.push(m);
        }
        (self.quarantine.len(), self.quarantine_bytes >> 20)
    }
}

// ---- KgslVbo renderer ------------------------------------------------------------------------------------------------
/// Pure-Rust zero-copy virtio-gpu 3D (`msm` native context) renderer backed by `KGSL_MEMFLAGS_VBO` + `BIND_RANGES`.
pub struct KgslVbo {
    dev: Arc<dyn KgslVboDev>,
    arena: Arc<Arena>,
    probe: ProbeInfo,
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
    retire: Mutex<Option<Retire>>,
    pol: Arc<Mutex<PolicyCtrl>>,
    scanout_write_gen: Arc<AtomicU64>,
}

impl KgslVbo {
    fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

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
        // SAFETY: aligned 32-bit word inside `drm-host-pool` shared with guest.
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
            err!(self, "gpu: kgsl-vbo: response at {off} of {len} bytes outside shmem ({room} bytes)");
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

    fn finish_parked_submits(&self, parked: Vec<(u32, PendingSubmit)>) {
        if parked.is_empty() {
            return;
        }
        for (ctx_id, p) in parked {
            if let Err(e) = fences::wait_retired(self.dev.as_ref(), p.drawctxt_id, p.kgsl_ts) {
                let (n, mib) = {
                    let mut st = self.st();
                    let older = st.ctx.get_mut(&ctx_id).map(|c| std::mem::take(&mut c.retired_mappings));
                    st.quarantine(p.keep_alive.into_iter().chain(older.into_iter().flatten()))
                };
                err!(
                    self,
                    "gpu: kgsl-vbo: context {ctx_id}: timestamp {} of draw context {} not retired ({e}); {n} buffers ({mib} MiB) stay bound",
                    p.kgsl_ts,
                    p.drawctxt_id
                );
                continue;
            }
            finish_retired_submit(
                self.dev.as_ref(),
                &self.arena,
                &self.pol,
                &self.scanout_write_gen,
                &p.keep_alive,
                p.submit_start_us,
                p.is_render,
                p.touches_scanout,
                &p.frame,
            );
            let mut st = self.st();
            if let Some(c) = st.ctx.get_mut(&ctx_id) {
                c.note_retired(p.drawctxt_id, p.kgsl_ts);
            }
        }
    }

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
        let dropped: Vec<Arc<VboMapping>> = {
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

    /// Ensures no retired (or superseded active) VBO binding in `ctx_id` overlaps `[iova, iova + len)`.
    /// Must be called WITHOUT holding `self.st`.
    fn clear_overlapping_va(&self, ctx_id: u32, skip_res: Option<u32>, iova: u64, len: u64) {
        let (overlaps_retired, overlaps_busy_active, drop_now) = {
            let mut st = self.st();
            let Some(c) = st.ctx.get_mut(&ctx_id) else { return };
            let busy = c.has_busy_work() || c.draining_retired;
            let mut drop_now = Vec::new();
            if !busy {
                drop_now.append(&mut c.retired_mappings);
            }
            let overlaps_retired =
                c.draining_retired || c.retired_mappings.iter().any(|m| ranges_overlap(m.iova, m.alloc_size, iova, len));
            let overlaps_active = c.objects.iter().any(|(&rid, b)| {
                Some(rid) != skip_res && b.vbo.as_ref().is_some_and(|m| ranges_overlap(m.iova, m.alloc_size, iova, len))
            });
            if !busy && overlaps_active {
                for (&rid, bo) in &mut c.objects {
                    if Some(rid) != skip_res
                        && bo.vbo.as_ref().is_some_and(|m| ranges_overlap(m.iova, m.alloc_size, iova, len))
                    {
                        if let Some(m) = bo.vbo.take() {
                            bo.iova = 0;
                            drop_now.push(m);
                        }
                    }
                }
            }
            (overlaps_retired, busy && overlaps_active, drop_now)
        };
        drop(drop_now);

        if overlaps_retired || overlaps_busy_active {
            self.flush_ctx(ctx_id);
        }

        let evicted: Vec<Arc<VboMapping>> = {
            let mut st = self.st();
            let Some(c) = st.ctx.get_mut(&ctx_id) else { return };
            let mut out = std::mem::take(&mut c.retired_mappings);
            for (&rid, bo) in &mut c.objects {
                if Some(rid) != skip_res
                    && bo.vbo.as_ref().is_some_and(|m| ranges_overlap(m.iova, m.alloc_size, iova, len))
                {
                    if let Some(m) = bo.vbo.take() {
                        bo.iova = 0;
                        out.push(m);
                    }
                }
            }
            out
        };
        drop(evicted);
    }

    fn note_unbacked(&self, ctx_id: u32, iova: u64, len: u64, what: &str, e: Errno) {
        self.arena.telemetry.unbacked_total.fetch_add(1, Ordering::Relaxed);
        let mut st = self.st();
        let Some(c) = st.ctx.get_mut(&ctx_id) else { return };
        if iova != 0 && !c.unbacked.contains(&(iova, len)) {
            c.unbacked.push((iova, len));
        }
        self.bump_async_error(c);
        err!(
            self,
            "gpu: kgsl-vbo: context {ctx_id} ({}): {what} at 0x{iova:x} + {} KiB could not bind ({e}); submits refused until dropped",
            c.name,
            len >> 10
        );
    }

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
            _ => 0,
        }
    }

    fn retire_now(&self, ctx_id: u32, ring: u32, fence: u64) {
        if let Some(ref cb) = *lock(&self.retire) {
            cb(ctx_id, ring, fence);
        }
    }

    // ---- MSM CCMD handlers -------------------------------------------------------------------------------------------
    fn ccmd_ioctl_simple(&self, ctx_id: u32, req: &[u8], len: usize) -> Result<Option<Rsp>, Errno> {
        let ioctl_cmd = le::u32(req, 16);
        let payload_len = ((ioctl_cmd >> 16) & 0x3fff) as usize;
        let req_len = 20usize.checked_add(payload_len).ok_or(Errno(libc::EINVAL))?;
        if len != req_len || payload_len > MAX_IOCTL_PAYLOAD {
            err!(self, "gpu: kgsl-vbo: context {ctx_id}: invalid IOCTL_SIMPLE len {len} != {req_len}");
            return Err(Errno(libc::EINVAL));
        }
        let has_out = (ioctl_cmd & IOC_OUT) != 0;
        let rsp_len = 8 + if has_out { payload_len } else { 0 };
        let mut payload = vec![0u8; payload_len];
        payload.copy_from_slice(&req[20..20 + payload_len]);

        match (ioctl_cmd & 0xff).checked_sub(DRM_COMMAND_BASE) {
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
                        c.queues.insert(drawctxt_id, MAX_PRIORITIES);
                        le::put_u32(&mut payload, 8, drawctxt_id);
                        rsp.set_ret(0);
                    }
                    Err(e) => {
                        err!(self, "gpu: kgsl-vbo: context {ctx_id}: DRAWCTXT_CREATE failed: {e}");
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
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: unsupported IOCTL_SIMPLE 0x{ioctl_cmd:08x}");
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
            err!(self, "gpu: kgsl-vbo: context {ctx_id}: invalid GEM_NEW blob_id={blob_id}");
            self.bump_async_error(c);
            return Err(Errno(libc::EINVAL));
        }
        c.pending_gems.insert(blob_id, PendingGem { iova, size, alloc_size, flags: flags & !MSM_BO_GUEST_ALLOC });
        c.ever_used_bo = true;
        Ok(None)
    }

    fn ccmd_gem_set_iova(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let iova = le::u64(req, 16);
        let res_id = le::u32(req, 24);

        enum Plan {
            Done,
            Unmap(Option<Arc<VboMapping>>),
            OutOfSlice(u64),
            Bind {
                alloc_size: u64,
                entries: Arc<[Entry]>,
                old: Option<Arc<VboMapping>>,
                ctx_vbo: Arc<CtxVbo>,
                urgent: bool,
                yield_to_render: bool,
            },
        }

        let plan = {
            let mut st = self.st();
            let entries = match st.res.get(&res_id).map(|r| &r.kind) {
                Some(ResKind::Guest { entries, .. }) => Some(entries.clone()),
                _ => None,
            };
            let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let busy = c.has_busy_work();
            let in_slice = c.objects.get(&res_id).is_some_and(|b| iova != 0 && c.iova_in_slice(iova, b.alloc_size));
            let ctx_vbo = Arc::clone(&c.ctx_vbo);
            let (urgent, yield_to_render) = bind_class_policy(c.cls);
            let Some(bo) = c.objects.get_mut(&res_id) else {
                return Ok(None);
            };
            if bo.failed_iova != 0 && bo.failed_iova != iova {
                let failed = std::mem::take(&mut bo.failed_iova);
                c.unbacked.retain(|&(a, _)| a != failed);
            }
            if iova == 0 {
                bo.iova = 0;
                let old = bo.vbo.take();
                if busy {
                    if let Some(m) = old {
                        c.retired_mappings.push(m);
                    }
                    Plan::Unmap(None)
                } else {
                    Plan::Unmap(old)
                }
            } else if !in_slice {
                let alloc_size = bo.alloc_size;
                self.bump_async_error(c);
                Plan::OutOfSlice(alloc_size)
            } else if bo.vbo.is_some() && bo.iova == iova {
                Plan::Done
            } else {
                let Some(entries) = entries else { return Err(Errno(libc::EINVAL)) };
                let old = bo.vbo.take();
                bo.iova = 0;
                Plan::Bind { alloc_size: bo.alloc_size, entries, old, ctx_vbo, urgent, yield_to_render }
            }
        };

        match plan {
            Plan::Done => Ok(None),
            Plan::Unmap(old) => {
                drop(old);
                Ok(None)
            }
            Plan::OutOfSlice(alloc_size) => {
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: GEM_SET_IOVA res_id={res_id} 0x{iova:x}+0x{alloc_size:x} outside slice");
                Err(Errno(libc::EINVAL))
            }
            Plan::Bind { alloc_size, entries, old, ctx_vbo, urgent, yield_to_render } => {
                if let Some(m) = old {
                    let mut st = self.st();
                    let busy = st.ctx.get(&ctx_id).is_some_and(|c| c.has_busy_work());
                    if busy {
                        if let Some(c) = st.ctx.get_mut(&ctx_id) {
                            c.retired_mappings.push(m);
                        }
                    } else {
                        drop(st);
                        drop(m);
                    }
                }
                self.clear_overlapping_va(ctx_id, Some(res_id), iova, alloc_size);
                match self.arena.bind_bo(
                    &ctx_vbo,
                    &entries,
                    self.ram_phys,
                    self.ram_size,
                    iova,
                    alloc_size,
                    urgent,
                    yield_to_render,
                ) {
                    Ok(vbo_map) => {
                        let mut st = self.st();
                        if let Some(bo) = st.ctx.get_mut(&ctx_id).and_then(|c| c.objects.get_mut(&res_id)) {
                            bo.iova = iova;
                            bo.vbo = Some(vbo_map);
                            bo.failed_iova = 0;
                        }
                        Ok(None)
                    }
                    Err(e) => {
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
        let name_len = (le::u32(req, 20) as usize).min(len.saturating_sub(24)).min(128);
        let name = &req[24..24 + name_len];
        let mut st = self.st();
        if let Some(bo) = st.ctx.get_mut(&ctx_id).and_then(|c| c.objects.get_mut(&res_id)) {
            if name == b"map" {
                bo.mappable = true;
            }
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
        let (entries, is_scanout) = {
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
            (entries, bo.is_scanout_target)
        };
        if let Some(entries) = entries {
            write_guest_entries(&entries, self.ram_host, self.ram_phys, self.ram_size, off, &req[32..32 + upload_len]);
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
            err!(self, "gpu: kgsl-vbo: context {ctx_id}: GEM_SUBMIT out of bounds");
            return Err(Errno(libc::ENOSPC));
        }
        if nr_cmds == 0 {
            return Ok(None);
        }

        let bos_off = 36;
        let cmds_off = 36 + bos_bytes;
        let ring_idx_check = {
            let mut st = self.st();
            let State { ctx, .. } = &mut *st;
            let c = ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let Some(&ring_idx) = c.queues.get(&queue_id) else {
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: unknown submitqueue {queue_id}");
                return Err(Errno(libc::EINVAL));
            };
            c.pending_ring.contains_key(&ring_idx)
        };
        if ring_idx_check {
            self.flush_ctx(ctx_id);
        }

        let (ring_idx, kcmds, keep_alive, cls, touches_scanout, deadline_us, report_resets) = {
            let mut st = self.st();
            let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let Some(&ring_idx) = c.queues.get(&queue_id) else {
                return Err(Errno(libc::EINVAL));
            };
            if let Some((a, l)) = c.unbacked.first().copied() {
                c.refused += 1;
                let n = c.refused;
                self.bump_async_error(c);
                self.bump_global_faults(c);
                self.arena.telemetry.refused_total.fetch_add(1, Ordering::Relaxed);
                let name = c.name.clone();
                drop(st);
                if n == 1 || n % 100 == 0 {
                    err!(self, "gpu: kgsl-vbo: context {ctx_id} ({name}): submit {n} refused (unbacked 0x{a:x}+{} KiB)", l >> 10);
                }
                return Ok(None);
            }

            let mut kcmds = Vec::with_capacity(nr_cmds);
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
                    return Err(Errno(libc::EINVAL));
                }
                let res_id = le::u32(req, bos_off + submit_idx * 16 + 4);
                let bo = c.objects.get(&res_id).ok_or(Errno(libc::EINVAL))?;
                if bo.vbo.is_none() || u64::from(submit_offset) > bo.alloc_size || u64::from(cmd_size) > bo.alloc_size - u64::from(submit_offset) {
                    return Err(Errno(libc::EINVAL));
                }
                kcmds.push(CmdIb {
                    id: c.ctx_vbo.vbo_id,
                    gpuaddr: bo.iova + u64::from(submit_offset),
                    size: u64::from(cmd_size),
                    offset: 0,
                    flags: KGSL_CMDLIST_IB,
                });
            }
            if kcmds.is_empty() {
                return Ok(None);
            }
            c.ever_used_bo = true;

            let keep_alive: Vec<Arc<VboMapping>> = c.objects.values().filter_map(|bo| bo.vbo.clone()).collect();
            let cls = c.cls;
            let is_render = cls == Class::Render;
            let mut touches_scanout = is_render && c.objects.values().any(|b| b.is_scanout_target && b.vbo.is_some());
            if !touches_scanout {
                for i in 0..nr_bos {
                    let off = bos_off + i * 16;
                    let flags = le::u32(req, off);
                    let res_id = le::u32(req, off + 4);
                    if c.objects
                        .get(&res_id)
                        .is_some_and(|b| b.is_scanout_target && (flags & MSM_SUBMIT_BO_WRITE) != 0)
                    {
                        touches_scanout = true;
                        break;
                    }
                }
            }
            let deadline_us = u32::from(c.hint[2]) * policy::HINT_DEADLINE_US;
            let report_resets = c.report_resets;
            (ring_idx, kcmds, keep_alive, cls, touches_scanout, deadline_us, report_resets)
        };

        if !self.arena.child_iocoherent && self.arena.child_writeback {
            let syncs: Vec<(u32, u64, u64)> = keep_alive.iter().flat_map(|m| m.sync_ranges.iter().copied()).collect();
            sync_child_ranges(self.dev.as_ref(), &syncs, KGSL_GPUMEM_CACHE_TO_GPU | KGSL_GPUMEM_CACHE_RANGE);
        }

        let is_render = cls == Class::Render;
        let submit_start_us = now_us();
        let now_ns = xh_core::time::monotonic_ns();
        let display_on = !crate::gpu3d_kgsl::OFF_LEVEL.load(Ordering::Relaxed)
            || (onebridges::brightness::display_on() && !crate::display::is_headless());
        let (frame, ops) = {
            let mut ctrl = lock(&self.pol);
            if !display_on {
                let (_action, frame) = ctrl.pol.frame_start(cls, now_ns, deadline_us);
                (frame, ConstraintOps::default())
            } else {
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
            }
        };
        ops.apply(self.dev.as_ref());

        let render_guard = is_render.then(|| RenderFlightGuard::enter(&self.arena.unbind_queue));
        let kgsl_ts = fence.wrapping_add(1);
        if let Err(e) = self.dev.gpu_command(queue_id, kgsl_ts, &kcmds) {
            drop(render_guard);
            err!(self, "gpu: kgsl-vbo: context {ctx_id}: GPU_COMMAND failed: {e}");
            if report_resets {
                let stat = self.dev.reset_stat(queue_id).unwrap_or(KGSL_CTX_STAT_NO_ERROR);
                if stat != KGSL_CTX_STAT_NO_ERROR {
                    let st = self.st();
                    if let Some(c) = st.ctx.get(&ctx_id) {
                        self.bump_global_faults(c);
                    }
                }
            }
            let st = self.st();
            if let Some(c) = st.ctx.get(&ctx_id) {
                self.bump_async_error(c);
            }
            return Ok(None);
        }
        if is_render {
            crate::frame_path::render_submit(submit_start_us);
        }

        let mut st = self.st();
        st.submits_period += 1;
        let Some(c) = st.ctx.get_mut(&ctx_id) else {
            drop(st);
            return Err(Errno(libc::EINVAL));
        };
        c.pending_ring.insert(
            ring_idx,
            PendingSubmit {
                drawctxt_id: queue_id,
                kgsl_ts,
                submit_start_us,
                is_render,
                touches_scanout,
                frame,
                keep_alive,
                render_guard,
            },
        );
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
            st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?.ts_retired(queue_id, kgsl_ts)
        };
        let ret = if already_retired {
            0
        } else {
            match self.dev.wait_timestamp(queue_id, kgsl_ts, 0) {
                Ok(()) => {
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
        st.retired_said = retired;
        st.since = now;
        let unbacked = self.arena.telemetry.unbacked_total.load(Ordering::Relaxed);
        let refused = self.arena.telemetry.refused_total.load(Ordering::Relaxed);
        let not_ret = figs.not_retired.load(Ordering::Relaxed);
        let q_mib = st.quarantine_bytes >> 20;
        let expired_parked = st.reap_expired_parked_vbos(now);
        drop(st);
        drop(expired_parked);

        let bind_ops = self.arena.telemetry.bind_ops.swap(0, Ordering::Relaxed);
        let bind_calls = self.arena.telemetry.bind_calls.swap(0, Ordering::Relaxed);
        let unbind_ops = self.arena.telemetry.unbind_ops.swap(0, Ordering::Relaxed);
        let bg_unbind_ops = self.arena.telemetry.bg_unbind_ops.swap(0, Ordering::Relaxed);
        let bind_us = self.arena.telemetry.bind_us.swap(0, Ordering::Relaxed);
        let unbind_us = self.arena.telemetry.unbind_us.swap(0, Ordering::Relaxed);
        let bg_unbind_us = self.arena.telemetry.bg_unbind_us.swap(0, Ordering::Relaxed);
        let avg_us = sum_us.checked_div(fences_n).unwrap_or(0);
        let gpu_avg_us = gpu_us.checked_div(fences_n).unwrap_or(0);
        let live_mib = self.arena.live_bytes.load(Ordering::Relaxed) >> 20;
        let live_bos = self.arena.live_bos.load(Ordering::Relaxed);
        let backing = self.arena.backing_desc();
        (self.log)(
            1,
            &format!(
                "gpu: kgsl-vbo {secs}s: {submits} submits, {fences_n} fences (avg {avg_us} us, gpu {gpu_avg_us} us, max {max_us} us); bind {bind_ops} ({bind_calls} calls, {bind_us} us), unbind {unbind_ops} ({unbind_us} us) + bg {bg_unbind_ops} ({bg_unbind_us} us); {live_bos} BOs ({live_mib} MiB) over {backing}; unbacked {unbacked}, refused {refused}, not retired {not_ret} ({q_mib} MiB kept)"
            ),
        );
    }
}

impl Gpu3d for KgslVbo {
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
        let name = String::from_utf8_lossy(name).into_owned();
        let now = now_us();
        let (slice_idx, expired_vbos) = {
            let mut st = self.st();
            if st.ctx.contains_key(&ctx_id) {
                return Err(Errno(libc::EEXIST));
            }
            let mut expired_vbos = st.reap_expired_parked_vbos(now);
            if let Some(pos) = st.parked_vbos.iter().position(|p| p.name == name) {
                let parked = st.parked_vbos.remove(pos).expect("checked index");
                // Reused slice keeps its `used_slices` bit set.
                st.insert_context(self.log, ctx_id, name, parked.slice_idx, parked.ctx_vbo, true);
                drop(st);
                drop(expired_vbos);
                return Ok(());
            }
            let idx = if let Some(idx) = (0..self.nslices).find(|&i| (st.used_slices & (1u32 << i)) == 0) {
                st.used_slices |= 1u32 << idx;
                idx
            } else if let Some(evicted) = st.parked_vbos.pop_front() {
                // Keep the evicted slice's `used_slices` bit set for this context, freeing its VBO below.
                expired_vbos.push(evicted.ctx_vbo);
                evicted.slice_idx
            } else {
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: out of VA slices ({} active)", self.nslices);
                drop(st);
                drop(expired_vbos);
                return Err(Errno(libc::ENOMEM));
            };
            (idx, expired_vbos)
        };
        // Drop expired/evicted VBOs BEFORE allocating the replacement so KGSL frees their VA ranges first.
        drop(expired_vbos);

        let (vbo_id, vbo_base) = match self.dev.alloc_vbo(self.slice_size, 0) {
            Ok(v) => v,
            Err(e) => {
                self.st().used_slices &= !(1u32 << slice_idx);
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: alloc_vbo({} MiB) failed: {e}", self.slice_size >> 20);
                return Err(e);
            }
        };
        let ctx_vbo = Arc::new(CtxVbo::new(
            self.dev.clone(),
            vbo_id,
            vbo_base,
            self.slice_size,
            Arc::clone(&self.arena.unbind_queue),
        ));

        let mut st = self.st();
        if st.ctx.contains_key(&ctx_id) {
            st.used_slices &= !(1u32 << slice_idx);
            drop(st);
            drop(ctx_vbo);
            return Err(Errno(libc::EEXIST));
        }
        st.insert_context(self.log, ctx_id, name, slice_idx, ctx_vbo, false);
        Ok(())
    }

    fn ctx_destroy(&self, ctx_id: u32) {
        self.flush_ctx(ctx_id);
        let (gone, queues, slice_idx) = {
            let mut st = self.st();
            let Some(mut c) = st.ctx.remove(&ctx_id) else { return };
            let slice_idx = c.va_slice_idx;
            let queues: Vec<u32> = c.queues.keys().copied().collect();
            c.queues.clear();
            (c, queues, slice_idx)
        };
        for drawctxt_id in queues {
            clear_ctxt_constraint(self.dev.as_ref(), &self.pol, drawctxt_id);
            self.dev.drawctxt_destroy(drawctxt_id);
        }
        let can_park = !gone.ever_used_bo
            && gone.objects.is_empty()
            && gone.retired_mappings.is_empty()
            && gone.pending_gems.is_empty()
            && !gone.name.is_empty()
            && Arc::strong_count(&gone.ctx_vbo) == 1;
        if can_park {
            // Never call `mark_skip_unbind()`: a real context reusing this VBO needs unbinds enabled.
            let parked_at_us = now_us();
            let Context { name, ctx_vbo, .. } = gone;
            let expired = {
                let mut st = self.st();
                let expired = st.reap_expired_parked_vbos(parked_at_us);
                st.parked_vbos.push_back(ParkedVbo { name, slice_idx, ctx_vbo, parked_at_us });
                expired
            };
            drop(expired);
            return;
        }
        gone.mark_skip_unbind();
        self.arena.cancel_ctx_unbinds(gone.ctx_vbo.vbo_id);
        drop(gone);
        self.st().used_slices &= !(1u32 << slice_idx);
    }

    fn hint(&self, ctx_id: u32, hint: [u8; 3]) {
        let (entered_front, front_queue) = {
            let mut st = self.st();
            let State { ctx, background, front, .. } = &mut *st;
            let Some(c) = ctx.get_mut(&ctx_id) else { return };
            if (c.hint[0] & policy::HINT_VALID) != 0 && (hint[0] & policy::HINT_VALID) == 0 {
                return;
            }
            let prev_cls = c.cls;
            if c.hint[0] != hint[0] || c.hint[1] != hint[1] {
                c.cls = policy::class_of(c.name.as_bytes(), hint[0], hint[1], false, background.as_deref(), front.as_deref());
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
            if len > size - at || len < HDR || len % 4 != 0 || rsp_off % 4 != 0 {
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: invalid ccmd len {len}");
                return Err(Errno(libc::EINVAL));
            }
            let Some(&need) = CCMD_REQ_SIZE.get(cmd as usize).filter(|&&n| n != 0) else {
                err!(self, "gpu: kgsl-vbo: context {ctx_id}: unknown ccmd {cmd}");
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
                    (self.log)(2, &format!("gpu: kgsl-vbo: context {ctx_id}: {} failed: {e}", CCMD_NAMES[cmd as usize]));
                    return Err(e);
                }
            }
            at += len;
        }
        if at != size {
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
                let dev = self.dev.clone();
                let pol = self.pol.clone();
                let arena = self.arena.clone();
                let scanout_write_gen = self.scanout_write_gen.clone();
                let log = self.log;
                let PendingSubmit {
                    drawctxt_id,
                    kgsl_ts,
                    submit_start_us,
                    is_render,
                    touches_scanout,
                    frame,
                    keep_alive,
                    render_guard,
                } = pending;

                let on_done = Box::new(move |retired: bool| {
                    if !retired {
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
                                "gpu: kgsl-vbo: context {ctx_id}: timestamp {kgsl_ts} of draw context {drawctxt_id} not retired; {n} buffers ({mib} MiB) stay bound"
                            ),
                        );
                        drop(render_guard);
                        return;
                    }
                    finish_retired_submit(
                        dev.as_ref(),
                        &arena,
                        &pol,
                        &scanout_write_gen,
                        &keep_alive,
                        submit_start_us,
                        is_render,
                        touches_scanout,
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
                    drop(render_guard);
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
                    return Err(Errno(libc::EINVAL));
                }
                let Some(off) = pool.alloc(size) else { return Err(Errno(libc::ENOMEM)) };
                self.pool_zero(off, size as usize);
                let mut hdr = [0u8; SHMEM_HDR_SIZE];
                le::put_u32(&mut hdr, SHMEM_RSP_MEM_OFFSET, SHMEM_HDR_SIZE as u32);
                self.pool_write(off, &hdr);
                c.shmem = Some((res, off, size));
                res_map.insert(res, Resource { kind: ResKind::Shmem { off, size }, size });
                Ok(())
            }
            gpu3d::BLOB_HOST3D_GUEST => {
                if blob_id == 0 || blob_id > u32::MAX as u64 {
                    return Err(Errno(libc::EINVAL));
                }
                let total_entry_bytes = validate_entries(self.ram_phys, self.ram_size, entries)?;
                let alloc_size = align_up_page(size).ok_or(Errno(libc::EINVAL))?;
                if total_entry_bytes < alloc_size {
                    return Err(Errno(libc::EINVAL));
                }
                let (gem, ctx_vbo, (urgent, yield_to_render)) = {
                    let mut st = self.st();
                    if st.res.contains_key(&res) {
                        return Err(Errno(libc::EINVAL));
                    }
                    let c = st.ctx.get_mut(&ctx_id).ok_or(Errno(libc::EINVAL))?;
                    let Some(g) = c.pending_gems.get(&(blob_id as u32)).copied() else {
                        return Err(Errno(libc::ENOENT));
                    };
                    if g.alloc_size != alloc_size {
                        return Err(Errno(libc::EINVAL));
                    }
                    if g.iova != 0 && !c.iova_in_slice(g.iova, alloc_size) {
                        self.bump_async_error(c);
                        return Err(Errno(libc::EINVAL));
                    }
                    c.pending_gems.remove(&(blob_id as u32));
                    c.ever_used_bo = true;
                    (g, Arc::clone(&c.ctx_vbo), bind_class_policy(c.cls))
                };

                let mappable = (flags & gpu3d::BLOB_FLAG_MAPPABLE) != 0;
                let entries_arc = coalesce_entries(entries);
                let mut vbo = None;
                let mut failed_iova = 0u64;
                if gem.iova != 0 {
                    self.clear_overlapping_va(ctx_id, None, gem.iova, alloc_size);
                    match self.arena.bind_bo(
                        &ctx_vbo,
                        &entries_arc,
                        self.ram_phys,
                        self.ram_size,
                        gem.iova,
                        alloc_size,
                        urgent,
                        yield_to_render,
                    ) {
                        Ok(m) => vbo = Some(m),
                        Err(e) => {
                            failed_iova = gem.iova;
                            self.note_unbacked(ctx_id, gem.iova, alloc_size, &format!("blob {res}"), e);
                        }
                    }
                }

                let mut st = self.st();
                if st.res.contains_key(&res) {
                    drop(st);
                    drop(vbo);
                    return Err(Errno(libc::EINVAL));
                }
                let is_scanout_target = !st.scanout_blobs.is_empty() && st.is_scanout_match(res, &entries_arc);
                st.res.insert(res, Resource { kind: ResKind::Guest { entries: entries_arc, mappable }, size: alloc_size });
                if let Some(c) = st.ctx.get_mut(&ctx_id) {
                    if failed_iova != 0 && !c.unbacked.contains(&(failed_iova, alloc_size)) {
                        c.unbacked.push((failed_iova, alloc_size));
                    }
                    c.objects.insert(
                        res,
                        CtxBo {
                            size: gem.size,
                            alloc_size,
                            iova: if vbo.is_some() { gem.iova } else { 0 },
                            mappable,
                            is_scanout_target,
                            vbo,
                            failed_iova,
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
                st.res.insert(
                    res,
                    Resource {
                        kind: ResKind::Guest { entries: coalesce_entries(entries), mappable: true },
                        size: alloc_size,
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
        let drop_vbo = {
            let mut st = self.st();
            let State { ctx, res: res_map, scanout_blobs, .. } = &mut *st;
            let (Some(c), Some(r)) = (ctx.get_mut(&ctx_id), res_map.get(&res)) else {
                return Err(Errno(libc::EINVAL));
            };
            let ResKind::Guest { mappable, ref entries, .. } = r.kind else {
                return Ok(());
            };
            if !on {
                let mut drop_vbo = None;
                if let Some(bo) = c.objects.remove(&res) {
                    if bo.failed_iova != 0 {
                        c.unbacked.retain(|&(a, _)| a != bo.failed_iova);
                    }
                    if let Some(m) = bo.vbo {
                        if c.has_busy_work() {
                            c.retired_mappings.push(m);
                        } else {
                            drop_vbo = Some(m);
                        }
                    }
                }
                drop_vbo
            } else {
                if c.objects.contains_key(&res) {
                    return Ok(());
                }
                let alloc_size = align_up_page(r.size).ok_or(Errno(libc::EINVAL))?;
                let is_scanout_target = scanout_blobs.contains(&res)
                    || scanout_blobs.iter().any(|&sid| {
                        res_map.get(&sid).is_some_and(|sr| {
                            matches!(&sr.kind, ResKind::Guest { entries: se, .. } if entries_overlap(entries, se))
                        })
                    });
                c.objects.insert(
                    res,
                    CtxBo { size: r.size, alloc_size, iova: 0, mappable, is_scanout_target, vbo: None, failed_iova: 0 },
                );
                c.ever_used_bo = true;
                None
            }
        };
        drop(drop_vbo);
        Ok(())
    }

    fn unref(&self, res: u32) {
        let drop_vbos = {
            let mut st = self.st();
            let Some(r) = st.res.remove(&res) else { return };
            st.scanout_blobs.remove(&res);
            let mut drop_vbos = Vec::new();
            for c in st.ctx.values_mut() {
                if let Some(bo) = c.objects.remove(&res) {
                    if bo.failed_iova != 0 {
                        c.unbacked.retain(|&(a, _)| a != bo.failed_iova);
                    }
                    if let Some(m) = bo.vbo {
                        if c.has_busy_work() {
                            c.retired_mappings.push(m);
                        } else {
                            drop_vbos.push(m);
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
            drop_vbos
        };
        drop(drop_vbos);
    }

    fn set_retire(&self, retire: Retire) {
        *lock(&self.retire) = Some(retire.clone());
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
        let Some(s_entries) = st.res.get(&scanout_res).and_then(|r| match &r.kind {
            ResKind::Guest { entries, .. } => Some(entries.clone()),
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
                if rid == scanout_res
                    || res.get(&rid).is_some_and(|r| match &r.kind {
                        ResKind::Guest { entries, .. } => entries_overlap(entries, &s_entries),
                        ResKind::Shmem { .. } => false,
                    })
                {
                    bo.is_scanout_target = true;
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

impl Drop for KgslVbo {
    fn drop(&mut self) {
        self.flush_everything();
        if lock(&self.pol).use_sysfs {
            quiesce();
        }
        let (ctxs, queues, parked, quarantine): (Vec<Context>, Vec<u32>, VecDeque<ParkedVbo>, Vec<Arc<VboMapping>>) = {
            let mut st = self.st();
            let mut ctxs = Vec::new();
            let mut queues = Vec::new();
            for (_, mut c) in st.ctx.drain() {
                queues.extend(c.queues.keys().copied());
                c.queues.clear();
                ctxs.push(c);
            }
            let parked = std::mem::take(&mut st.parked_vbos);
            let quarantine = std::mem::take(&mut st.quarantine);
            (ctxs, queues, parked, quarantine)
        };
        for c in &ctxs {
            c.mark_skip_unbind();
            self.arena.cancel_ctx_unbinds(c.ctx_vbo.vbo_id);
        }
        for q in queues {
            clear_ctxt_constraint(self.dev.as_ref(), &self.pol, q);
            self.dev.drawctxt_destroy(q);
        }
        drop(parked);
        drop(ctxs);
        drop(quarantine);
    }
}

fn input_last_touch_ns() -> u64 {
    u64::try_from(crate::input::last_touch_ns()).unwrap_or(0)
}

/// Opens `/dev/kgsl-3d0` and creates a boxed [`KgslVbo`] renderer implementing [`Gpu3d`] with explicit backing mode.
#[allow(clippy::too_many_arguments)]
pub fn open_with_mode(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    is_dma_heap: bool,
    dma_chunk_size: u64,
    dma_chunk_count: u32,
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    if ram_fd < 0 {
        return Err("kgsl-vbo requires a valid RAM file descriptor".to_owned());
    }
    let dev = Arc::new(RealKgsl::open()?);
    let backing = if is_dma_heap && dma_chunk_size != 0 && dma_chunk_count > 1 {
        ArenaBacking::DmaHeapSlices {
            ram_fd_base: ram_fd,
            chunk_size: dma_chunk_size,
            chunk_count: dma_chunk_count as usize,
            total_size: ram_size,
        }
    } else if is_dma_heap {
        ArenaBacking::DmaHeap { ram_fd, total_size: ram_size }
    } else {
        ArenaBacking::UserAddrSlices { ram_fd, total_size: ram_size, slice_bytes: USERADDR_SLICE_BYTES }
    };
    let renderer = open_with_dev_touch_policy(
        dev,
        backing,
        ram_phys,
        ram_size,
        pool_host,
        pool_pa,
        pool_size,
        log,
        BG_UNBIND_TOUCH_QUIET_NS,
        input_last_touch_ns,
    )?;
    let (priority_on, background, front) =
        init_kgsl_policy(renderer.dev.clone().as_kgsl_dev(), &renderer.pol, "kgsl-vbo", log);
    {
        let mut st = renderer.st();
        st.priority_on = priority_on;
        st.background = background;
        st.front = front;
    }
    Ok(Box::new(renderer))
}

/// Opens `/dev/kgsl-3d0` and creates a boxed [`KgslVbo`] renderer defaulting to `UserAddrSlices` over `ram_fd`.
#[allow(clippy::too_many_arguments)]
pub fn open(
    ram_fd: RawFd,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    open_with_mode(ram_fd, ram_phys, ram_size, pool_host, pool_pa, pool_size, false, 0, 1, log)
}

/// Creates a [`KgslVbo`] renderer over an arbitrary [`KgslVboDev`] (used directly by unit tests).
#[allow(clippy::too_many_arguments)]
pub fn open_with_dev(
    dev: Arc<dyn KgslVboDev>,
    backing: ArenaBacking,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
) -> Result<KgslVbo, String> {
    open_with_dev_touch_policy(dev, backing, ram_phys, ram_size, pool_host, pool_pa, pool_size, log, 0, || 0)
}

#[allow(clippy::too_many_arguments)]
fn open_with_dev_touch_policy(
    dev: Arc<dyn KgslVboDev>,
    backing: ArenaBacking,
    ram_phys: u64,
    ram_size: u64,
    pool_host: *mut u8,
    pool_pa: u64,
    pool_size: u64,
    log: LogFn,
    touch_quiet_ns: u64,
    last_touch_fn: fn() -> u64,
) -> Result<KgslVbo, String> {
    if pool_host.is_null() || pool_size <= POOL_GUARD {
        return Err("the pool must be mapped and larger than 2 MiB".into());
    }
    if pool_pa < ram_phys || pool_size > ram_size || pool_pa - ram_phys > ram_size - pool_size {
        return Err("the pool must lie within guest RAM".into());
    }
    let pool_offset = usize::try_from(pool_pa - ram_phys).map_err(|_| "pool offset overflows usize".to_owned())?;
    let ram_host =
        (pool_host as usize).checked_sub(pool_offset).ok_or_else(|| "pool_host below guest RAM base".to_owned())?;

    let probe = dev.probe_vbo_hw()?;
    let telemetry = Arc::new(VboTelemetry::default());
    let arena = Arc::new(Arena::new(dev.clone(), &probe, backing, telemetry, touch_quiet_ns, last_touch_fn)?);
    let (nslices, slice_size) = compute_slice_geometry(arena.total_vbo_budget)?;
    let capset = probe.encode_capset(MAX_PRIORITIES);
    let waiter = Waiter::new(dev.clone().as_kgsl_dev())?;

    let cache_mode = if arena.child_iocoherent {
        "iocoherent"
    } else if arena.child_writeback {
        "writeback+sync"
    } else {
        "writecombine"
    };
    let vbo_gib = arena.total_vbo_budget as f64 / ((1u64 << 30) as f64);
    log(
        1,
        &format!(
            "gpu: kgsl-vbo on {KGSL_DEVICE_NODE}: chip 0x{:x} (gpu id {}), max {vbo_gib:.2} GiB ({nslices} x {} MiB per-ctx VBOs), {}, cache {cache_mode}; pool {} MiB",
            probe.chip_id,
            probe.gpu_id,
            slice_size >> 20,
            arena.backing_desc(),
            pool_size >> 20,
        ),
    );

    Ok(KgslVbo {
        dev,
        arena,
        probe,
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
            since: 0,
            retired_said: 0,
            submits_period: 0,
            context_lines: 0,
            priority_on: false,
            background: None,
            front: None,
            scanout_blobs: HashSet::new(),
            quarantine: Vec::new(),
            quarantine_bytes: 0,
            parked_vbos: VecDeque::new(),
        })),
        waiter,
        retire: Mutex::new(None),
        pol: Arc::new(Mutex::new(PolicyCtrl::new_deadline())),
        scanout_write_gen: Arc::new(AtomicU64::new(0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum DevOp {
        FreeGpuobj(u32),
        SyncCache(u32, u64, u64, u32),
        Bind(u32, BindRange),
    }

    struct SyncGate {
        entered: Mutex<bool>,
        entered_cv: Condvar,
        released: Mutex<bool>,
        released_cv: Condvar,
    }

    impl SyncGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: Mutex::new(false),
                entered_cv: Condvar::new(),
                released: Mutex::new(false),
                released_cv: Condvar::new(),
            })
        }

        fn pause(&self) {
            {
                let mut e = self.entered.lock().unwrap();
                *e = true;
                self.entered_cv.notify_all();
            }
            let mut rel = self.released.lock().unwrap();
            while !*rel {
                rel = self.released_cv.wait(rel).unwrap();
            }
        }

        fn wait_entered(&self) {
            let mut e = self.entered.lock().unwrap();
            while !*e {
                e = self.entered_cv.wait(e).unwrap();
            }
        }

        fn release(&self) {
            let mut rel = self.released.lock().unwrap();
            *rel = true;
            self.released_cv.notify_all();
        }
    }

    struct UnbindGate {
        vbo_id: u32,
        target_offset: u64,
        op: u32,
        gate: Arc<SyncGate>,
    }

    impl UnbindGate {
        fn new(vbo_id: u32, target_offset: u64) -> Arc<Self> {
            Arc::new(Self { vbo_id, target_offset, op: KGSL_GPUMEM_RANGE_OP_UNBIND, gate: SyncGate::new() })
        }

        fn new_bind(vbo_id: u32, target_offset: u64) -> Arc<Self> {
            Arc::new(Self { vbo_id, target_offset, op: KGSL_GPUMEM_RANGE_OP_BIND, gate: SyncGate::new() })
        }

        fn matches(&self, vbo_id: u32, r: &BindRange) -> bool {
            r.op == self.op && vbo_id == self.vbo_id && r.target_offset == self.target_offset
        }

        fn pause(&self) {
            self.gate.pause();
        }

        fn wait_entered(&self) {
            self.gate.wait_entered();
        }

        fn release(&self) {
            self.gate.release();
        }
    }

    struct FakeVboKgsl {
        state: Mutex<FakeVboState>,
    }

    struct FakeVboState {
        next_id: u32,
        next_ctxt: u32,
        next_vbo_base: u64,
        vbo_reject_above: u64,
        use_writeback: bool,
        use_iocoherent: bool,
        fail_bind_after_n_batches: Option<usize>,
        max_bind_batch: Option<usize>,
        fail_gpu_command: bool,
        bind_batches_seen: usize,
        bind_call_sizes: Vec<(u32, usize)>,
        in_flight_bind_calls: usize,
        max_concurrent_bind_calls: usize,
        unbind_gate: Option<Arc<UnbindGate>>,
        bind_gate: Option<Arc<UnbindGate>>,
        wait_gate: Option<Arc<SyncGate>>,
        vbo_ids: HashSet<u32>,
        vbo_sizes: HashMap<u32, u64>,
        child_ids: HashSet<u32>,
        imported_dmabufs: Vec<(RawFd, u32)>,
        imported_useraddrs: Vec<u64>,
        active_bindings: BTreeMap<(u32, u64), BindRange>,
        ops: Vec<DevOp>,
        cmds: Vec<(u32, u32, Vec<CmdIb>)>,
        retired: HashMap<u32, u32>,
    }

    impl FakeVboKgsl {
        fn new(use_writeback: bool, use_iocoherent: bool) -> Self {
            Self {
                state: Mutex::new(FakeVboState {
                    next_id: 10,
                    next_ctxt: 1,
                    next_vbo_base: 0x10_0000_0000,
                    vbo_reject_above: u64::MAX,
                    use_writeback,
                    use_iocoherent,
                    fail_bind_after_n_batches: None,
                    max_bind_batch: None,
                    fail_gpu_command: false,
                    bind_batches_seen: 0,
                    bind_call_sizes: Vec::new(),
                    in_flight_bind_calls: 0,
                    max_concurrent_bind_calls: 0,
                    unbind_gate: None,
                    bind_gate: None,
                    wait_gate: None,
                    vbo_ids: HashSet::new(),
                    vbo_sizes: HashMap::new(),
                    child_ids: HashSet::new(),
                    imported_dmabufs: Vec::new(),
                    imported_useraddrs: Vec::new(),
                    active_bindings: BTreeMap::new(),
                    ops: Vec::new(),
                    cmds: Vec::new(),
                    retired: HashMap::new(),
                }),
            }
        }
    }

    impl KgslDev for FakeVboKgsl {
        fn probe(&self) -> Result<ProbeInfo, String> {
            self.probe_vbo_hw()
        }
        fn alloc_svm(&self, _size: u64, _flags: u32) -> Result<AllocResult, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn mmap_svm(&self, _id: u32, _iova: u64, _mmapsize: u64) -> Result<*mut u8, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn munmap_svm(&self, _ptr: *mut u8, _mmapsize: u64) {}
        fn gpuobj_gpuaddr(&self, _id: u32) -> Result<u64, Errno> {
            Err(Errno(libc::EINVAL))
        }
        fn free_id(&self, id: u32) {
            self.free_gpuobj(id);
        }
        fn sync_cache(&self, id: u32, offset: u64, length: u64, op: u32) -> Result<(), Errno> {
            self.state.lock().unwrap().ops.push(DevOp::SyncCache(id, offset, length, op));
            Ok(())
        }
        fn drawctxt_create(&self, _flags: u32) -> Result<u32, Errno> {
            let mut st = self.state.lock().unwrap();
            let id = st.next_ctxt;
            st.next_ctxt += 1;
            Ok(id)
        }
        fn drawctxt_destroy(&self, _drawctxt_id: u32) {}
        fn set_l3_constraint(&self, _drawctxt_id: u32, _on: bool) -> Result<(), Errno> {
            Ok(())
        }
        fn gpu_command(&self, drawctxt_id: u32, timestamp: u32, cmds: &[CmdIb]) -> Result<(), Errno> {
            let mut st = self.state.lock().unwrap();
            if st.fail_gpu_command {
                return Err(Errno(libc::EIO));
            }
            st.cmds.push((drawctxt_id, timestamp, cmds.to_vec()));
            st.retired.insert(drawctxt_id, timestamp);
            Ok(())
        }
        fn wait_timestamp(&self, drawctxt_id: u32, timestamp: u32, _timeout_ms: u32) -> Result<(), Errno> {
            let gate = self.state.lock().unwrap().wait_gate.clone();
            if let Some(g) = gate {
                g.pause();
            }
            let st = self.state.lock().unwrap();
            let cur = st.retired.get(&drawctxt_id).copied().unwrap_or(0);
            if (cur.wrapping_sub(timestamp) as i32) >= 0 {
                Ok(())
            } else {
                Err(Errno(libc::ETIMEDOUT))
            }
        }
        fn reset_stat(&self, _drawctxt_id: u32) -> Result<u32, Errno> {
            Ok(KGSL_CTX_STAT_NO_ERROR)
        }
    }

    impl KgslVboDev for FakeVboKgsl {
        fn as_kgsl_dev(self: Arc<Self>) -> Arc<dyn KgslDev> {
            self
        }
        fn probe_vbo_hw(&self) -> Result<ProbeInfo, String> {
            let st = self.state.lock().unwrap();
            Ok(ProbeInfo {
                chip_id: 0x0703_0002,
                raw_chip_id: 0x0703_0002,
                gpu_id: 730,
                gmem_size: 2 << 20,
                gmem_base: 0x0c00_0000,
                highest_bank_bit: 15,
                uche_trap_base: 0x1_0000_0000,
                va_start: 0,
                va_size: 0,
                use_writeback: st.use_writeback,
                use_iocoherent: st.use_iocoherent,
            })
        }
        fn alloc_vbo(&self, size: u64, _flags: u64) -> Result<(u32, u64), Errno> {
            let mut st = self.state.lock().unwrap();
            let base = st.next_vbo_base;
            st.next_vbo_base = base.checked_add(size).ok_or(Errno(libc::ENOMEM))?;
            st.next_id += 1;
            let id = st.next_id;
            st.vbo_ids.insert(id);
            st.vbo_sizes.insert(id, size);
            Ok((id, base))
        }
        fn free_gpuobj(&self, id: u32) {
            let mut st = self.state.lock().unwrap();
            st.vbo_ids.remove(&id);
            st.vbo_sizes.remove(&id);
            st.child_ids.remove(&id);
            st.active_bindings.retain(|&(vid, _), _| vid != id);
            st.ops.push(DevOp::FreeGpuobj(id));
        }
        fn import_dmabuf(&self, fd: RawFd, _flags: u64) -> Result<u32, Errno> {
            let mut st = self.state.lock().unwrap();
            if st.vbo_sizes.values().any(|&sz| sz > st.vbo_reject_above) {
                return Err(Errno(libc::ENOMEM));
            }
            st.next_id += 1;
            let id = st.next_id;
            st.child_ids.insert(id);
            st.imported_dmabufs.push((fd, id));
            Ok(id)
        }
        fn import_useraddr(&self, virtaddr: u64, _flags: u64) -> Result<u32, Errno> {
            let mut st = self.state.lock().unwrap();
            if st.vbo_sizes.values().any(|&sz| sz > st.vbo_reject_above) {
                return Err(Errno(libc::ENOMEM));
            }
            st.next_id += 1;
            let id = st.next_id;
            st.child_ids.insert(id);
            st.imported_useraddrs.push(virtaddr);
            Ok(id)
        }
        fn bind_ranges(&self, vbo_id: u32, ranges: &[BindRange]) -> Result<(), Errno> {
            struct InFlightGuard<'a>(&'a Mutex<FakeVboState>);
            impl Drop for InFlightGuard<'_> {
                fn drop(&mut self) {
                    let mut st = self.0.lock().unwrap();
                    st.in_flight_bind_calls = st.in_flight_bind_calls.saturating_sub(1);
                }
            }
            let gate = {
                let mut st = self.state.lock().unwrap();
                st.in_flight_bind_calls += 1;
                st.max_concurrent_bind_calls = st.max_concurrent_bind_calls.max(st.in_flight_bind_calls);
                st.unbind_gate
                    .clone()
                    .filter(|g| ranges.iter().any(|r| g.matches(vbo_id, r)))
                    .or_else(|| st.bind_gate.clone().filter(|g| ranges.iter().any(|r| g.matches(vbo_id, r))))
            };
            let _in_flight = InFlightGuard(&self.state);
            if let Some(g) = gate {
                g.pause();
            }
            let mut st = self.state.lock().unwrap();
            if !st.vbo_ids.contains(&vbo_id) {
                return Err(Errno(libc::EINVAL));
            }
            let batch_idx = st.bind_batches_seen;
            st.bind_batches_seen += 1;
            st.bind_call_sizes.push((vbo_id, ranges.len()));
            if st.max_bind_batch.is_some_and(|max| ranges.len() > max) {
                return Err(Errno(libc::EINVAL));
            }
            if let Some(fail_at) = st.fail_bind_after_n_batches {
                if batch_idx == fail_at && ranges.first().is_some_and(|r| r.op == KGSL_GPUMEM_RANGE_OP_BIND) {
                    return Err(Errno(libc::ENOMEM));
                }
            }
            for &r in ranges {
                st.ops.push(DevOp::Bind(vbo_id, r));
                match r.op {
                    KGSL_GPUMEM_RANGE_OP_BIND => {
                        st.active_bindings.insert((vbo_id, r.target_offset), r);
                    }
                    KGSL_GPUMEM_RANGE_OP_UNBIND => {
                        st.active_bindings.retain(|&(vid, _), b| {
                            if vid != vbo_id {
                                return true;
                            }
                            let overlaps = ranges_overlap(b.target_offset, b.length, r.target_offset, r.length);
                            let child_matches = r.child_id == 0 || b.child_id == r.child_id;
                            !(overlaps && child_matches)
                        });
                    }
                    _ => return Err(Errno(libc::EINVAL)),
                }
            }
            Ok(())
        }
    }

    struct TestRam {
        buf: Vec<u8>,
        phys: u64,
        pool_off: u64,
        pool_size: u64,
    }

    impl TestRam {
        fn new(mib: usize) -> Self {
            let total = (mib + 4) << 20;
            let mut buf = vec![0u8; total];
            let base = buf.as_mut_ptr() as u64;
            let aligned_off = (4096 - (base & 4095)) & 4095;
            let phys = base + aligned_off;
            let pool_off = (mib as u64) << 20;
            Self { buf, phys, pool_off, pool_size: 4 << 20 }
        }
        fn pool_ptr(&mut self) -> *mut u8 {
            ((self.phys - (self.buf.as_ptr() as u64)) as usize + self.pool_off as usize + self.buf.as_mut_ptr() as usize)
                as *mut u8
        }
        fn total_bytes(&self) -> u64 {
            self.pool_off + self.pool_size
        }
    }

    fn noop_log(_: u8, _: &str) {}

    fn mk_ccmd(cmd: u32, seqno: u32, rsp_off: u32, body: &[u8]) -> Vec<u8> {
        let len = (16 + body.len()) as u32;
        let mut out = vec![0u8; len as usize];
        le::put_u32(&mut out, 0, cmd);
        le::put_u32(&mut out, 4, len);
        le::put_u32(&mut out, 8, seqno);
        le::put_u32(&mut out, 12, rsp_off);
        out[16..].copy_from_slice(body);
        out
    }

    fn setup_shmem_named(r: &KgslVbo, ctx_id: u32, shmem_res: u32, name: &[u8]) -> u32 {
        r.ctx_create(ctx_id, gpu3d::CAPSET_DRM, name).unwrap();
        r.create_blob(ctx_id, shmem_res, gpu3d::BLOB_HOST3D, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[])
            .unwrap();
        let (off, _) = r.map_blob(shmem_res).unwrap();
        // Pre-populate first response buffer size = 1024 inside shmem[SHMEM_HDR_SIZE..].
        r.pool_write(off + SHMEM_HDR_SIZE as u64, &1024u32.to_le_bytes());
        let mut sq_new = vec![0u8; 4 + 12];
        le::put_u32(&mut sq_new, 0, (DRM_COMMAND_BASE + DRM_MSM_SUBMITQUEUE_NEW) | (IOC_OUT) | (12 << 16));
        let cmd = mk_ccmd(MSM_CCMD_IOCTL_SIMPLE, 1, 0, &sq_new);
        r.submit(ctx_id, &cmd).unwrap();
        r.pool_read32(off + SHMEM_HDR_SIZE as u64 + 16)
    }

    fn setup_shmem(r: &KgslVbo, ctx_id: u32, shmem_res: u32, ram_phys: u64) -> u64 {
        let _ = ram_phys;
        u64::from(setup_shmem_named(r, ctx_id, shmem_res, b"render"))
    }

    fn ctx_vbo_of(r: &KgslVbo, ctx_id: u32) -> Arc<CtxVbo> {
        Arc::clone(&r.st().ctx[&ctx_id].ctx_vbo)
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_guest_blob(
        r: &KgslVbo,
        ctx_id: u32,
        seqno: u32,
        res_id: u32,
        blob_id: u32,
        iova: u64,
        size: u64,
        entries: &[Entry],
    ) {
        let mut gem = vec![0u8; 24];
        le::put_u64(&mut gem, 0, iova);
        le::put_u64(&mut gem, 8, size);
        le::put_u32(&mut gem, 20, blob_id);
        r.submit(ctx_id, &mk_ccmd(MSM_CCMD_GEM_NEW, seqno, 0, &gem)).unwrap();
        r.create_blob(ctx_id, res_id, gpu3d::BLOB_HOST3D_GUEST, 0, u64::from(blob_id), size, entries).unwrap();
    }

    fn submit_bos(r: &KgslVbo, ctx_id: u32, seqno: u32, queue_id: u32, fence: u32, bos: &[(u32, u32)], cmd_size: u32) {
        let mut sub = vec![0u8; 20 + bos.len() * 16 + 32];
        le::put_u32(&mut sub, 4, queue_id);
        le::put_u32(&mut sub, 8, bos.len() as u32);
        le::put_u32(&mut sub, 12, 1);
        le::put_u32(&mut sub, 16, fence);
        for (i, &(flags, res_id)) in bos.iter().enumerate() {
            let off = 20 + i * 16;
            le::put_u32(&mut sub, off, flags);
            le::put_u32(&mut sub, off + 4, res_id);
        }
        let cmd_off = 20 + bos.len() * 16;
        le::put_u32(&mut sub, cmd_off, MSM_SUBMIT_CMD_BUF);
        le::put_u32(&mut sub, cmd_off + 12, cmd_size);
        r.submit(ctx_id, &mk_ccmd(MSM_CCMD_GEM_SUBMIT, seqno, 0, &sub)).unwrap();
    }

    #[test]
    fn vbo_ladder_falls_back_when_headroom_missing() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        dev.state.lock().unwrap().vbo_reject_above = 64 << 30;
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        // VBO_LADDER tries 192 GiB -> rejected at child import, freed, and lands on 64 GiB (skipping 128 too).
        // The winning 64 GiB probe VBO is also freed immediately after child import succeeds.
        assert_eq!(r.arena.total_vbo_budget, 64 << 30);
        let st = dev.state.lock().unwrap();
        assert!(st.vbo_ids.is_empty(), "probe VBOs must be freed after Arena::new");
        assert!(st.ops.contains(&DevOp::FreeGpuobj(11)));
        assert!(st.ops.contains(&DevOp::FreeGpuobj(12)));
        assert!(st.ops.contains(&DevOp::FreeGpuobj(13)));
    }

    #[test]
    fn bind_ranges_splits_batches_and_rolls_back_on_error() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        // Fail on the 2nd batch (index 1, after first BG_BIND_BATCH (512) entries succeeded).
        dev.state.lock().unwrap().fail_bind_after_n_batches = Some(1);
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        r.ctx_create(1, gpu3d::CAPSET_DRM, b"test").unwrap();
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let mut entries = Vec::with_capacity(600);
        for i in 0..600u64 {
            entries.push(Entry { addr: ram.phys + i * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 });
        }
        let err = r.arena.bind_bo(
            &ctx_vbo,
            &entries,
            ram.phys,
            ram.total_bytes(),
            ctx_vbo.vbo_base,
            600 * PAGE_SIZE,
            false,
            false,
        );
        assert!(err.is_err());
        let st = dev.state.lock().unwrap();
        assert!(st.active_bindings.is_empty(), "all first-batch bindings must be rolled back");
    }

    #[test]
    fn useraddr_slices_splits_cross_boundary_entry_and_maps_lazily() {
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        // Synthetic 16 MiB RAM with 4 MiB slice size (cross-slice entry spans 3 MiB..5 MiB).
        let mut ram = TestRam::new(16);
        let slice_bytes = 4 << 20;
        let backing = ArenaBacking::UserAddrSlices { ram_fd: -1, total_size: ram.total_bytes(), slice_bytes };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        // Only slice 0 should be eagerly imported at open time.
        assert_eq!(dev.state.lock().unwrap().imported_useraddrs.len(), 1);
        r.ctx_create(1, gpu3d::CAPSET_DRM, b"test").unwrap();
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let vbo_id = ctx_vbo.vbo_id;
        let entries = [Entry { addr: ram.phys + (3 << 20), length: 2 << 20, pad: 0 }];
        let m = r.arena.bind_bo(
            &ctx_vbo,
            &entries,
            ram.phys,
            ram.total_bytes(),
            ctx_vbo.vbo_base,
            2 << 20,
            false,
            false,
        );
        let m = m.unwrap();
        assert_eq!(dev.state.lock().unwrap().imported_useraddrs.len(), 2);
        {
            let st = dev.state.lock().unwrap();
            assert_eq!(st.active_bindings.len(), 2);
            assert_eq!(st.active_bindings[&(vbo_id, 0)].length, 1 << 20);
            assert_eq!(st.active_bindings[&(vbo_id, 1 << 20)].length, 1 << 20);
        }
        let ops_before_drop = dev.state.lock().unwrap().ops.len();
        drop(m);
        r.arena.flush_pending_unbinds();
        let st = dev.state.lock().unwrap();
        assert!(st.active_bindings.is_empty());
        assert_eq!(r.arena.telemetry.unbind_ops.load(Ordering::Relaxed), 0);
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Relaxed), 1);
        assert_eq!(
            &st.ops[ops_before_drop..],
            &[DevOp::Bind(
                vbo_id,
                BindRange {
                    child_offset: 0,
                    target_offset: 0,
                    length: 2 << 20,
                    child_id: 0,
                    op: KGSL_GPUMEM_RANGE_OP_UNBIND,
                }
            )]
        );
    }

    #[test]
    fn dma_heap_slices_splits_cross_boundary_entry_and_imports_lazily() {
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        // 16 MiB guest + 4 MiB pool = 20 MiB total across 5 x 4 MiB dma-heap slices (fds 100..105).
        let mut ram = TestRam::new(16);
        let chunk_size = 4 << 20;
        let chunk_count = 5;
        let backing = ArenaBacking::DmaHeapSlices {
            ram_fd_base: 100,
            chunk_size,
            chunk_count,
            total_size: ram.total_bytes(),
        };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        // Only chunk 0 (fd 100) should be eagerly imported at open time.
        let child0_id = {
            let st = dev.state.lock().unwrap();
            assert_eq!(st.imported_dmabufs.len(), 1);
            assert_eq!(st.imported_dmabufs[0].0, 100);
            st.imported_dmabufs[0].1
        };
        assert_eq!(r.arena.backing_desc(), "dma-heap (1/5 x 4 MiB slices)");

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"test").unwrap();
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let vbo_id = ctx_vbo.vbo_id;

        // Cross-chunk entry spanning 3 MiB..5 MiB splits across chunk 0 and chunk 1 (chunks 2..4 stay unimported).
        let entries = [Entry { addr: ram.phys + (3 << 20), length: 2 << 20, pad: 0 }];
        let m = r.arena.bind_bo(
            &ctx_vbo,
            &entries,
            ram.phys,
            ram.total_bytes(),
            ctx_vbo.vbo_base,
            2 << 20,
            false,
            false,
        );
        let m = m.unwrap();
        let child1_id = {
            let st = dev.state.lock().unwrap();
            assert_eq!(st.imported_dmabufs.len(), 2);
            assert_eq!(st.imported_dmabufs[1].0, 101);
            st.imported_dmabufs[1].1
        };
        assert_eq!(r.arena.backing_desc(), "dma-heap (2/5 x 4 MiB slices)");
        {
            let st = dev.state.lock().unwrap();
            let b0 = st.active_bindings.get(&(vbo_id, 0)).unwrap();
            assert_eq!(b0.child_id, child0_id);
            assert_eq!(b0.child_offset, 3 << 20);
            assert_eq!(b0.length, 1 << 20);
            let b1 = st.active_bindings.get(&(vbo_id, 1 << 20)).unwrap();
            assert_eq!(b1.child_id, child1_id);
            assert_eq!(b1.child_offset, 0);
            assert_eq!(b1.length, 1 << 20);
        }

        // Subsequent bind inside already-imported chunk 1 reuses the cached child without re-importing.
        let entries_cached = [Entry { addr: ram.phys + (5 << 20), length: 1 << 20, pad: 0 }];
        let m2 = r
            .arena
            .bind_bo(
                &ctx_vbo,
                &entries_cached,
                ram.phys,
                ram.total_bytes(),
                ctx_vbo.vbo_base + (4 << 20),
                1 << 20,
                false,
                false,
            )
            .unwrap();
        assert_eq!(dev.state.lock().unwrap().imported_dmabufs.len(), 2);

        drop(m);
        drop(m2);
        drop(ctx_vbo);
        r.arena.flush_pending_unbinds();
        assert!(dev.state.lock().unwrap().active_bindings.is_empty());

        drop(r);

        let st = dev.state.lock().unwrap();
        assert!(st.vbo_ids.is_empty());
        assert!(st.child_ids.is_empty());
        let vbo_free_pos = st.ops.iter().position(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo_id)).unwrap();
        let tail = &st.ops[vbo_free_pos + 1..];
        assert!(tail.contains(&DevOp::FreeGpuobj(child0_id)));
        assert!(tail.contains(&DevOp::FreeGpuobj(child1_id)));
    }

    #[test]
    fn deferred_unbind_and_overlap_flush_on_rebind() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        let retired = Arc::new(Mutex::new(Vec::new()));
        let ret_cb = retired.clone();
        r.set_retire(Arc::new(move |c, ring, f| ret_cb.lock().unwrap().push((c, ring, f))));

        let queue_id = setup_shmem(&r, 1, 100, ram.phys) as u32;
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let vbo_id = ctx_vbo.vbo_id;
        let iova = ctx_vbo.vbo_base + 0x1000;
        drop(ctx_vbo);
        let entries1 = [Entry { addr: ram.phys, length: 4096, pad: 0 }];
        bind_guest_blob(&r, 1, 2, 200, 1, iova, 4096, &entries1);

        // Submit work referencing res 200 (now in flight after submit_fence).
        submit_bos(&r, 1, 3, queue_id, 1, &[(MSM_SUBMIT_BO_READ, 200)], 64);
        r.submit_fence(1, 1, 10).unwrap();

        // Unmap res 200 while busy, then rebind overlapping VA for res 201.
        let mut unmap = vec![0u8; 16];
        le::put_u32(&mut unmap, 8, 200);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 4, 0, &unmap)).unwrap();
        r.create_blob(1, 201, gpu3d::BLOB_GUEST, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[Entry {
            addr: ram.phys + 4096,
            length: 4096,
            pad: 0,
        }])
        .unwrap();
        r.attach(1, 201, true).unwrap();
        let mut map2 = vec![0u8; 16];
        le::put_u64(&mut map2, 0, iova);
        le::put_u32(&mut map2, 8, 201);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 5, 0, &map2)).unwrap();

        let st = dev.state.lock().unwrap();
        let bound = st.active_bindings.get(&(vbo_id, 0x1000)).expect("new BO must remain bound at 0x1000");
        assert_eq!(bound.child_offset, 4096);
    }

    #[test]
    fn submit_uses_vbo_id_zero_offset_and_retires_fence() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        let retired = Arc::new((Mutex::new(Vec::new()), std::sync::Condvar::new()));
        let ret_cb = retired.clone();
        r.set_retire(Arc::new(move |c, ring, f| {
            ret_cb.0.lock().unwrap().push((c, ring, f));
            ret_cb.1.notify_all();
        }));
        assert!(r.concurrent_submit());
        assert_eq!(r.scanout_write_gen(), Some(0));

        let queue_id = setup_shmem(&r, 1, 100, ram.phys) as u32;
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let vbo_id = ctx_vbo.vbo_id;
        let iova = ctx_vbo.vbo_base + 0x2000;
        drop(ctx_vbo);
        bind_guest_blob(&r, 1, 2, 300, 7, iova, 4096, &[Entry {
            addr: ram.phys + 8192,
            length: 4096,
            pad: 0,
        }]);

        let mut sub = vec![0u8; 20 + 16 + 32];
        le::put_u32(&mut sub, 4, queue_id);
        le::put_u32(&mut sub, 8, 1);
        le::put_u32(&mut sub, 12, 1);
        le::put_u32(&mut sub, 16, 4);
        le::put_u32(&mut sub, 20 + 4, 300);
        le::put_u32(&mut sub, 36, MSM_SUBMIT_CMD_BUF);
        le::put_u32(&mut sub, 36 + 8, 128);
        le::put_u32(&mut sub, 36 + 12, 64);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_SUBMIT, 3, 0, &sub)).unwrap();
        r.submit_fence(1, 1, 42).unwrap();

        let (g, cv) = &*retired;
        let mut guard = g.lock().unwrap();
        while guard.is_empty() {
            guard = cv.wait(guard).unwrap();
        }
        assert_eq!(&*guard, &[(1, 1, 42)]);
        let cmds = &dev.state.lock().unwrap().cmds;
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].2[0].id, vbo_id);
        assert_eq!(cmds[0].2[0].gpuaddr, iova + 128);
        assert_eq!(cmds[0].2[0].offset, 0);
        assert_eq!(cmds[0].2[0].size, 64);
    }

    #[test]
    fn non_iocoherent_fallback_syncs_cache_and_drop_order_safe() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, false));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        assert!(!r.arena.child_iocoherent);
        assert!(r.arena.child_writeback);

        let queue_id = setup_shmem(&r, 1, 100, ram.phys) as u32;
        let ctx_vbo = ctx_vbo_of(&r, 1);
        let vbo_id = ctx_vbo.vbo_id;
        let iova = ctx_vbo.vbo_base + 0x4000;
        drop(ctx_vbo);
        bind_guest_blob(&r, 1, 2, 400, 9, iova, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);

        submit_bos(&r, 1, 3, queue_id, 1, &[(MSM_SUBMIT_BO_READ, 400)], 32);
        r.submit_fence(1, 1, 99).unwrap();

        drop(r);

        let ops = &dev.state.lock().unwrap().ops;
        assert!(ops.iter().any(|op| matches!(op, DevOp::SyncCache(_, _, 4096, o) if (*o & KGSL_GPUMEM_CACHE_TO_GPU) != 0)));
        assert!(ops.iter().any(|op| matches!(op, DevOp::SyncCache(_, _, 4096, o) if (*o & KGSL_GPUMEM_CACHE_FROM_GPU) != 0)));
        let vbo_free_pos = ops.iter().position(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo_id)).unwrap();
        assert!(ops[vbo_free_pos + 1..].iter().any(|op| matches!(op, DevOp::FreeGpuobj(_))));
    }

    #[test]
    fn per_ctx_vbo_and_ctx_destroy_skips_unbind_and_frees_vbo_once() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        let _q1 = setup_shmem_named(&r, 1, 100, b"ctx1");
        let _q2 = setup_shmem_named(&r, 2, 101, b"ctx2");
        let (vbo1_id, b1, sz1) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base, v.vbo_size)
        };
        let (vbo2_id, b2, sz2) = {
            let v = ctx_vbo_of(&r, 2);
            (v.vbo_id, v.vbo_base, v.vbo_size)
        };
        assert_ne!(vbo1_id, vbo2_id);
        assert!(!ranges_overlap(b1, sz1, b2, sz2));

        bind_guest_blob(&r, 1, 2, 200, 1, b1 + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        bind_guest_blob(&r, 1, 3, 201, 2, b1 + 0x4000, 8192, &[Entry { addr: ram.phys + 4096, length: 8192, pad: 0 }]);
        bind_guest_blob(&r, 2, 2, 202, 1, b2 + 0x1000, 4096, &[Entry { addr: ram.phys + 16384, length: 4096, pad: 0 }]);
        assert_eq!(r.arena.live_bos.load(Ordering::Relaxed), 3);

        let ops_before = dev.state.lock().unwrap().ops.len();
        r.ctx_destroy(1);

        assert_eq!(r.arena.telemetry.unbind_ops.load(Ordering::Relaxed), 0);
        assert_eq!(r.arena.live_bos.load(Ordering::Relaxed), 1);
        {
            let st = dev.state.lock().unwrap();
            let tail = &st.ops[ops_before..];
            assert!(!tail.iter().any(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo1_id && br.op == KGSL_GPUMEM_RANGE_OP_UNBIND)));
            assert_eq!(tail.iter().filter(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo1_id)).count(), 1);
            assert!(!st.vbo_ids.contains(&vbo1_id));
            assert!(st.vbo_ids.contains(&vbo2_id));
            assert!(!st.active_bindings.keys().any(|&(vid, _)| vid == vbo1_id));
            assert!(st.active_bindings.contains_key(&(vbo2_id, 0x1000)));
        }

        // Destroyed context's slice slot is released and reusable.
        r.ctx_create(3, gpu3d::CAPSET_DRM, b"ctx3").unwrap();
        assert_eq!(r.st().ctx[&3].va_slice_idx, 0);
    }

    #[test]
    fn drop_multi_segment_bo_emits_single_wildcard_unbind() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"multi").unwrap();
        let (vbo_id, vbo_base) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        let entries = [
            Entry { addr: ram.phys, length: PAGE_SIZE as u32, pad: 0 },
            Entry { addr: ram.phys + 2 * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 },
            Entry { addr: ram.phys + 4 * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 },
            Entry { addr: ram.phys + 6 * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 },
        ];
        bind_guest_blob(&r, 1, 1, 200, 1, vbo_base + 0x8000, 4 * PAGE_SIZE, &entries);
        assert_eq!(r.arena.telemetry.bind_ops.load(Ordering::Relaxed), 4);
        assert_eq!(r.arena.telemetry.bind_calls.load(Ordering::Relaxed), 1);
        assert_eq!(dev.state.lock().unwrap().active_bindings.len(), 4);

        let ops_before = dev.state.lock().unwrap().ops.len();
        r.unref(200);
        r.arena.flush_pending_unbinds();

        let st = dev.state.lock().unwrap();
        assert!(st.active_bindings.is_empty());
        assert_eq!(r.arena.telemetry.unbind_ops.load(Ordering::Relaxed), 0);
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Relaxed), 1);
        assert_eq!(
            &st.ops[ops_before..],
            &[DevOp::Bind(
                vbo_id,
                BindRange {
                    child_offset: 0,
                    target_offset: 0x8000,
                    length: 4 * PAGE_SIZE,
                    child_id: 0,
                    op: KGSL_GPUMEM_RANGE_OP_UNBIND,
                }
            )]
        );
    }

    #[test]
    fn note_scanout_and_scanout_write_gen_tracks_uploads_and_render_submits() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();
        assert_eq!(r.scanout_write_gen(), Some(0));

        let q_render = setup_shmem_named(&r, 1, 100, b"backboardd");
        let q_other = setup_shmem_named(&r, 2, 101, b"other");
        let b1 = ctx_vbo_of(&r, 1).vbo_base;
        let b2 = ctx_vbo_of(&r, 2).vbo_base;

        bind_guest_blob(&r, 1, 2, 200, 1, b1 + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        bind_guest_blob(&r, 1, 3, 201, 2, b1 + 0x2000, 4096, &[Entry {
            addr: ram.phys + 0x1_0000,
            length: 4096,
            pad: 0,
        }]);
        r.create_blob(2, 202, gpu3d::BLOB_GUEST, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[Entry {
            addr: ram.phys + 0x1_0000,
            length: 4096,
            pad: 0,
        }])
        .unwrap();
        r.attach(2, 202, true).unwrap();
        let mut map202 = vec![0u8; 16];
        le::put_u64(&mut map202, 0, b2 + 0x1000);
        le::put_u32(&mut map202, 8, 202);
        r.submit(2, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 2, 0, &map202)).unwrap();
        bind_guest_blob(&r, 2, 3, 203, 1, b2 + 0x2000, 4096, &[Entry {
            addr: ram.phys + 0x2_0000,
            length: 4096,
            pad: 0,
        }]);

        // Non-scanout submit does not increment scanout_write_gen.
        submit_bos(&r, 1, 4, q_render, 1, &[(MSM_SUBMIT_BO_WRITE, 200)], 64);
        r.submit_fence(1, 1, 1).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(0));

        // note_scanout marks both res 201 and overlapping guest BO 202, plus future overlapping creates/attaches.
        r.note_scanout(201);
        {
            let st = r.st();
            assert!(!st.ctx[&1].objects[&200].is_scanout_target);
            assert!(st.ctx[&1].objects[&201].is_scanout_target);
            assert!(st.ctx[&2].objects[&202].is_scanout_target);
        }
        r.create_blob(1, 204, gpu3d::BLOB_GUEST, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[Entry {
            addr: ram.phys + 0x1_0000,
            length: 4096,
            pad: 0,
        }])
        .unwrap();
        r.attach(1, 204, true).unwrap();
        assert!(r.st().ctx[&1].objects[&204].is_scanout_target);

        // GEM_UPLOAD into scanout BO increments immediately; upload into non-scanout BO does not.
        let mut up_scan = vec![0u8; 16 + 16];
        le::put_u32(&mut up_scan, 0, 201);
        le::put_u32(&mut up_scan, 12, 16);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_UPLOAD, 5, 0, &up_scan)).unwrap();
        assert_eq!(r.scanout_write_gen(), Some(1));
        let mut up_other = vec![0u8; 16 + 16];
        le::put_u32(&mut up_other, 0, 200);
        le::put_u32(&mut up_other, 12, 16);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_UPLOAD, 6, 0, &up_other)).unwrap();
        assert_eq!(r.scanout_write_gen(), Some(1));

        // Class::Render submit referencing scanout BO increments on fence retirement even without BO_WRITE.
        submit_bos(&r, 1, 7, q_render, 2, &[(MSM_SUBMIT_BO_READ, 200), (MSM_SUBMIT_BO_READ, 201)], 64);
        assert_eq!(r.scanout_write_gen(), Some(1));
        r.submit_fence(1, 1, 2).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(2));

        // Non-render context read-only submit does not increment, while explicit BO_WRITE does on retirement.
        submit_bos(&r, 2, 4, q_other, 1, &[(MSM_SUBMIT_BO_READ, 203), (MSM_SUBMIT_BO_READ, 202)], 64);
        r.submit_fence(2, 1, 1).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(2));

        submit_bos(&r, 2, 5, q_other, 2, &[(MSM_SUBMIT_BO_READ, 203), (MSM_SUBMIT_BO_WRITE, 202)], 64);
        r.submit_fence(2, 1, 2).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(3));

        // Parked submit retired via flush_ctx also increments scanout_write_gen.
        submit_bos(&r, 1, 8, q_render, 3, &[(MSM_SUBMIT_BO_READ, 200), (MSM_SUBMIT_BO_READ, 201)], 64);
        r.flush_ctx(1);
        assert_eq!(r.scanout_write_gen(), Some(4));

        // Softpin Class::Render submit omitting scanout BO from bos[] still increments when a bound scanout BO exists.
        submit_bos(&r, 1, 9, q_render, 4, &[(MSM_SUBMIT_BO_READ, 200)], 64);
        assert_eq!(r.scanout_write_gen(), Some(4));
        r.submit_fence(1, 1, 4).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(5));

        // Detaching bound scanout BO 201 (leaving only unbound 204 with vbo: None) stops softpin increments.
        r.attach(1, 201, false).unwrap();
        submit_bos(&r, 1, 10, q_render, 5, &[(MSM_SUBMIT_BO_READ, 200)], 64);
        r.submit_fence(1, 1, 5).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(5));

        // Detaching 204 as well leaves no scanout target in ctx 1; render submit of cmdbuf BO 200 stays at 5.
        r.attach(1, 204, false).unwrap();
        submit_bos(&r, 1, 11, q_render, 6, &[(MSM_SUBMIT_BO_READ, 200)], 64);
        r.submit_fence(1, 1, 6).unwrap();
        r.waiter.flush_all();
        assert_eq!(r.scanout_write_gen(), Some(5));
    }

    #[test]
    fn async_unbind_does_not_block_unref_and_drains_only_overlapping_va_on_rebind() {
        let mut ram = TestRam::new(40);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = Arc::new(
            open_with_dev(
                dev.clone(),
                backing,
                ram.phys,
                ram.total_bytes(),
                pool_ptr,
                ram.phys + ram.pool_off,
                ram.pool_size,
                noop_log,
            )
            .unwrap(),
        );

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"async").unwrap();
        let (vbo_id, vbo_base) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        bind_guest_blob(&r, 1, 1, 200, 1, vbo_base + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        bind_guest_blob(&r, 1, 2, 203, 2, vbo_base + 0x2_0000, 4096, &[Entry {
            addr: ram.phys + 0x2000,
            length: 4096,
            pad: 0,
        }]);

        // Hold unbind_worker inside UNBIND for 0x1000 while caller unrefs and spawns non-overlapping and overlap-drain binds.
        let gate = UnbindGate::new(vbo_id, 0x1000);
        dev.state.lock().unwrap().unbind_gate = Some(Arc::clone(&gate));

        r.unref(200);
        gate.wait_entered();

        // Unref 203 (0x2_0000) behind paused 0x1000, then spawn non-overlapping (0x8000) and overlap-draining
        // (0x2_0000) binds: neither blocks on `ctx_vbo.unbind` for in-flight 0x1000, and 0x2_0000 is extracted from
        // `pending` before serializing behind `0x1000`'s active `smmu_gate` lease.
        r.unref(203);
        let r_non_overlap = Arc::clone(&r);
        let phys_non_overlap = ram.phys + 0x1000;
        let t_non_overlap = std::thread::spawn(move || {
            bind_guest_blob(
                &r_non_overlap,
                1,
                3,
                201,
                3,
                vbo_base + 0x8000,
                4096,
                &[Entry { addr: phys_non_overlap, length: 4096, pad: 0 }],
            );
        });
        let r_drain = Arc::clone(&r);
        let phys_drain = ram.phys + 0x3000;
        let t_drain = std::thread::spawn(move || {
            bind_guest_blob(
                &r_drain,
                1,
                4,
                205,
                4,
                vbo_base + 0x2_0000,
                4096,
                &[Entry { addr: phys_drain, length: 4096, pad: 0 }],
            );
        });
        r.arena.unbind_queue.smmu_gate.wait_waiters(0, 2);
        {
            let ctx_vbo = ctx_vbo_of(&r, 1);
            assert!(ctx_vbo.unbind.lock().unwrap().pending.is_empty());
        }

        // Overlapping rebind on 0x1000 waits until in-flight 0x1000 unbind completes, then binds cleanly after it.
        let r_bg = Arc::clone(&r);
        let phys_overlap = ram.phys + 0x4000;
        let t = std::thread::spawn(move || {
            bind_guest_blob(
                &r_bg,
                1,
                5,
                202,
                5,
                vbo_base + 0x1000,
                4096,
                &[Entry { addr: phys_overlap, length: 4096, pad: 0 }],
            );
        });
        gate.release();
        t_non_overlap.join().unwrap();
        t_drain.join().unwrap();
        t.join().unwrap();
        r.arena.flush_pending_unbinds();
        assert!(dev.state.lock().unwrap().active_bindings.contains_key(&(vbo_id, 0x8000)));
        assert_eq!(r.arena.telemetry.unbind_ops.load(Ordering::Relaxed), 1);
        assert_eq!(dev.state.lock().unwrap().active_bindings[&(vbo_id, 0x2_0000)].child_offset, 0x3000);

        // Multi-slice background unbind chunks an 8 MiB mapping into UNBIND_SLICE_BYTES (4 MiB) slices.
        dev.state.lock().unwrap().unbind_gate = None;
        let multi_size = 2 * UNBIND_SLICE_BYTES;
        bind_guest_blob(
            &r,
            1,
            6,
            206,
            6,
            vbo_base + 0x10_0000,
            multi_size,
            &[Entry { addr: ram.phys + (4 << 20), length: multi_size as u32, pad: 0 }],
        );
        let ops_before_multi = dev.state.lock().unwrap().ops.len();
        r.unref(206);
        r.arena.flush_pending_unbinds();

        let st = dev.state.lock().unwrap();
        assert_eq!(st.active_bindings[&(vbo_id, 0x1000)].child_offset, 0x4000);
        let slice_unbinds: Vec<BindRange> = st.ops[ops_before_multi..]
            .iter()
            .filter_map(|op| match op {
                DevOp::Bind(v, br) if *v == vbo_id && br.op == KGSL_GPUMEM_RANGE_OP_UNBIND => Some(*br),
                _ => None,
            })
            .collect();
        assert_eq!(slice_unbinds.len(), 2);
        assert_eq!(slice_unbinds[0].target_offset, 0x10_0000);
        assert_eq!(slice_unbinds[0].length, UNBIND_SLICE_BYTES);
        assert_eq!(slice_unbinds[1].target_offset, 0x10_0000 + UNBIND_SLICE_BYTES);
        assert_eq!(slice_unbinds[1].length, UNBIND_SLICE_BYTES);
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn ctx_destroy_cancels_queued_async_unbinds() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"cancel").unwrap();
        let (vbo_id, vbo_base) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        bind_guest_blob(&r, 1, 1, 200, 1, vbo_base + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        bind_guest_blob(&r, 1, 2, 201, 2, vbo_base + 0x1_0000, 4096, &[Entry {
            addr: ram.phys + 4096,
            length: 4096,
            pad: 0,
        }]);
        bind_guest_blob(&r, 1, 3, 202, 3, vbo_base + 0x2_0000, 4096, &[Entry {
            addr: ram.phys + 8192,
            length: 4096,
            pad: 0,
        }]);

        let gate = UnbindGate::new(vbo_id, 0x1000);
        dev.state.lock().unwrap().unbind_gate = Some(Arc::clone(&gate));

        r.unref(200);
        gate.wait_entered();

        r.unref(201);
        r.unref(202);
        r.ctx_destroy(1);
        assert!(!dev.state.lock().unwrap().ops.iter().any(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo_id)));

        gate.release();
        r.arena.flush_pending_unbinds();

        let st = dev.state.lock().unwrap();
        assert!(!st.vbo_ids.contains(&vbo_id));
        assert_eq!(st.ops.iter().filter(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo_id)).count(), 1);
        assert!(!st.ops.iter().any(|op| matches!(
            op,
            DevOp::Bind(v, br) if *v == vbo_id && br.op == KGSL_GPUMEM_RANGE_OP_UNBIND && br.target_offset != 0x1000
        )));
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn bg_unbind_yields_during_global_bind_and_render_in_flight_until_idle() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        let q_render = setup_shmem_named(&r, 1, 100, b"backboardd");
        let _q_app = setup_shmem_named(&r, 2, 101, b"app2");
        let ctx_vbo_1 = ctx_vbo_of(&r, 1);
        let ctx_vbo_2 = ctx_vbo_of(&r, 2);
        let b1 = ctx_vbo_1.vbo_base;
        let (vbo2_id, b2) = (ctx_vbo_2.vbo_id, ctx_vbo_2.vbo_base);

        let total_blobs = BG_UNBIND_HIGH_WATER as u32 + 1;
        bind_guest_blob(&r, 1, 2, 150, 1, b1 + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        for i in 0..total_blobs {
            bind_guest_blob(
                &r,
                2,
                2 + i,
                200 + i,
                1 + i,
                b2 + (u64::from(i) + 1) * 0x1000,
                4096,
                &[Entry { addr: ram.phys + 4096, length: 4096, pad: 0 }],
            );
        }

        // (a) Global active bind on ctx 1 makes should_yield() true for ctx 2 unbinds below BG_UNBIND_HIGH_WATER.
        let gate = UnbindGate::new(vbo2_id, 0x1000);
        dev.state.lock().unwrap().unbind_gate = Some(Arc::clone(&gate));
        let bind_guard = BindGuard::enter(&r.arena, &ctx_vbo_1);
        assert_eq!(r.arena.unbind_queue.global_active_binds.load(Ordering::Acquire), 1);

        r.unref(200);
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), 1);
        assert!(r.arena.unbind_queue.should_yield());
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Acquire), 0);

        let high_water_trigger = 200 + BG_UNBIND_HIGH_WATER as u32 - 1;
        for id in 201..high_water_trigger {
            r.unref(id);
        }
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), BG_UNBIND_HIGH_WATER - 1);
        assert!(r.arena.unbind_queue.should_yield());
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Acquire), 0);

        // (c) Crossing BG_UNBIND_HIGH_WATER wakes unbind_worker immediately even while BindGuard is held.
        r.unref(high_water_trigger);
        gate.wait_entered();
        r.unref(high_water_trigger + 1);
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), BG_UNBIND_HIGH_WATER);
        assert!(!r.arena.unbind_queue.should_yield());

        dev.state.lock().unwrap().unbind_gate = None;
        gate.release();

        // (d) Dropping BindGuard wakes unbind_worker to drain remaining ranges without any timer bump.
        drop(bind_guard);
        r.arena.flush_pending_unbinds();
        assert_eq!(r.arena.unbind_queue.global_active_binds.load(Ordering::Acquire), 0);
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), 0);
        assert!(!r.arena.unbind_queue.should_yield());
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Acquire), u64::from(total_blobs));

        // (b) + (c) + (d) Active Class::Render submit holds render_in_flight > 0 until fence retirement drops RenderFlightGuard.
        let wait_gate = SyncGate::new();
        dev.state.lock().unwrap().wait_gate = Some(Arc::clone(&wait_gate));
        submit_bos(&r, 1, 3, q_render, 1, &[(MSM_SUBMIT_BO_READ, 150)], 64);
        assert_eq!(r.arena.unbind_queue.render_in_flight.load(Ordering::Acquire), 1);
        assert!(r.arena.unbind_queue.should_yield());

        r.submit_fence(1, 1, 1).unwrap();
        wait_gate.wait_entered();

        let extra_seq = total_blobs + 10;
        let extra_res = 200 + total_blobs;
        let extra_blob = total_blobs + 10;
        let extra_iova = b2 + (u64::from(total_blobs) + 16) * 0x1000;
        bind_guest_blob(
            &r,
            2,
            extra_seq,
            extra_res,
            extra_blob,
            extra_iova,
            4096,
            &[Entry { addr: ram.phys + 8192, length: 4096, pad: 0 }],
        );
        r.unref(extra_res);
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), 1);
        assert!(r.arena.unbind_queue.should_yield());
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Acquire), u64::from(total_blobs));

        // Verify should_yield() threshold directly under render_in_flight > 0 as well.
        let standalone = UnbindQueue::default();
        standalone.render_in_flight.store(1, Ordering::Release);
        standalone.queued_ranges.store(BG_UNBIND_HIGH_WATER - 1, Ordering::Release);
        assert!(standalone.should_yield());
        standalone.queued_ranges.store(BG_UNBIND_HIGH_WATER, Ordering::Release);
        assert!(!standalone.should_yield());

        dev.state.lock().unwrap().wait_gate = None;
        wait_gate.release();
        r.arena.flush_pending_unbinds();
        r.waiter.flush_all();
        assert_eq!(r.arena.unbind_queue.render_in_flight.load(Ordering::Acquire), 0);
        assert_eq!(r.arena.unbind_queue.queued_ranges.load(Ordering::Acquire), 0);
        assert!(!r.arena.unbind_queue.should_yield());
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Acquire), u64::from(total_blobs) + 1);

        // Failed Class::Render gpu_command must not leak render_in_flight.
        dev.state.lock().unwrap().fail_gpu_command = true;
        submit_bos(&r, 1, 4, q_render, 2, &[(MSM_SUBMIT_BO_READ, 150)], 64);
        assert_eq!(r.arena.unbind_queue.render_in_flight.load(Ordering::Acquire), 0);
        dev.state.lock().unwrap().fail_gpu_command = false;
    }

    #[test]
    fn smmu_bind_gate_serializes_batches_and_prioritizes_urgent_over_background() {
        // 1. Direct SmmuBindGate check: urgent waiter jumps ahead of queued background waiter, and guard drop
        // recovers `urgent_waiters` cleanly on unwind.
        let gate = Arc::new(SmmuBindGate::default());
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let lease0 = gate.enter(false, true);

        let g_bg = Arc::clone(&gate);
        let o_bg = Arc::clone(&order);
        let t_bg = std::thread::spawn(move || {
            let _l = g_bg.enter(false, true);
            o_bg.lock().unwrap().push("bg");
        });
        gate.wait_waiters(0, 1);

        let g_urgent = Arc::clone(&gate);
        let o_urgent = Arc::clone(&order);
        let t_urgent = std::thread::spawn(move || {
            let _l = g_urgent.enter(true, false);
            o_urgent.lock().unwrap().push("urgent");
        });
        gate.wait_waiters(1, 1);

        drop(lease0);
        t_urgent.join().unwrap();
        t_bg.join().unwrap();
        assert_eq!(&*order.lock().unwrap(), &["urgent", "bg"]);

        {
            let mut st = lock(&gate.state);
            st.urgent_waiters = 1;
        }
        {
            let _unwind_guard = UrgentWaiterGuard { gate: &gate, armed: true };
        }
        assert_eq!(lock(&gate.state).urgent_waiters, 0);
        drop(gate.enter(false, false));

        // 2. End-to-end KgslVbo check: multi-batch background bind yields between BG_BIND_BATCH chunks to
        // Class::Render (`BLOB_HOST3D_GUEST`) and Class::Front (`GEM_SET_IOVA`) with zero concurrent bind_ranges calls.
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = Arc::new(
            open_with_dev(
                dev.clone(),
                backing,
                ram.phys,
                ram.total_bytes(),
                pool_ptr,
                ram.phys + ram.pool_off,
                ram.pool_size,
                noop_log,
            )
            .unwrap(),
        );

        let _q_bg = setup_shmem_named(&r, 1, 100, b"photoanalysisd");
        let _q_render = setup_shmem_named(&r, 2, 101, b"backboardd");
        let _q_def = setup_shmem_named(&r, 3, 102, b"app3");
        let _q_front = setup_shmem_named(&r, 4, 103, b"SpringBoard");
        let (vbo1_id, b1) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        let (vbo2_id, b2) = {
            let v = ctx_vbo_of(&r, 2);
            (v.vbo_id, v.vbo_base)
        };
        let (vbo3_id, b3) = {
            let v = ctx_vbo_of(&r, 3);
            (v.vbo_id, v.vbo_base)
        };
        let (vbo4_id, b4) = {
            let v = ctx_vbo_of(&r, 4);
            (v.vbo_id, v.vbo_base)
        };

        let entries1: Vec<Entry> = (0..600u64)
            .map(|i| Entry { addr: ram.phys + (i * 2) * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 })
            .collect();
        let bind_gate1 = UnbindGate::new_bind(vbo1_id, 0);
        dev.state.lock().unwrap().bind_gate = Some(Arc::clone(&bind_gate1));

        let r1 = Arc::clone(&r);
        let e1 = entries1.clone();
        let t_c1 = std::thread::spawn(move || {
            bind_guest_blob(&r1, 1, 2, 201, 1, b1, 600 * PAGE_SIZE, &e1);
        });
        bind_gate1.wait_entered();

        let r3 = Arc::clone(&r);
        let p3 = ram.phys + (1500 * 2) * PAGE_SIZE;
        let t_c3 = std::thread::spawn(move || {
            bind_guest_blob(&r3, 3, 2, 203, 1, b3 + 0x1000, 4096, &[Entry { addr: p3, length: 4096, pad: 0 }]);
        });
        r.arena.unbind_queue.smmu_gate.wait_waiters(0, 1);

        let r2 = Arc::clone(&r);
        let p2 = ram.phys + (1600 * 2) * PAGE_SIZE;
        let t_c2 = std::thread::spawn(move || {
            bind_guest_blob(&r2, 2, 2, 202, 1, b2 + 0x1000, 4096, &[Entry { addr: p2, length: 4096, pad: 0 }]);
        });
        r.arena.unbind_queue.smmu_gate.wait_waiters(1, 1);

        dev.state.lock().unwrap().bind_gate = None;
        bind_gate1.release();
        t_c1.join().unwrap();
        t_c2.join().unwrap();
        t_c3.join().unwrap();

        let ops_phase2 = {
            let st = dev.state.lock().unwrap();
            assert_eq!(st.max_concurrent_bind_calls, 1);
            let pos_c1_b0 = st
                .ops
                .iter()
                .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo1_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND && br.target_offset == 0))
                .unwrap();
            let pos_c1_b1 = st
                .ops
                .iter()
                .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo1_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND && br.target_offset == (BG_BIND_BATCH as u64) * PAGE_SIZE))
                .unwrap();
            let pos_c2 = st
                .ops
                .iter()
                .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo2_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND))
                .unwrap();
            let pos_c3 = st
                .ops
                .iter()
                .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo3_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND))
                .unwrap();
            assert!(pos_c1_b0 < pos_c2 && pos_c2 < pos_c1_b1, "Render must preempt background between batches");
            assert!(pos_c2 < pos_c3, "Render must preempt queued background bind");
            st.ops.len()
        };

        // Phase 2: Class::Front (`SpringBoard`) via GEM_SET_IOVA preempts background 600-range GEM_SET_IOVA.
        r.create_blob(1, 205, gpu3d::BLOB_GUEST, gpu3d::BLOB_FLAG_MAPPABLE, 0, 600 * PAGE_SIZE, &entries1).unwrap();
        r.attach(1, 205, true).unwrap();
        r.create_blob(
            4,
            204,
            gpu3d::BLOB_GUEST,
            gpu3d::BLOB_FLAG_MAPPABLE,
            0,
            4096,
            &[Entry { addr: ram.phys + (1700 * 2) * PAGE_SIZE, length: 4096, pad: 0 }],
        )
        .unwrap();
        r.attach(4, 204, true).unwrap();
        r.create_blob(
            3,
            206,
            gpu3d::BLOB_GUEST,
            gpu3d::BLOB_FLAG_MAPPABLE,
            0,
            4096,
            &[Entry { addr: ram.phys + (1800 * 2) * PAGE_SIZE, length: 4096, pad: 0 }],
        )
        .unwrap();
        r.attach(3, 206, true).unwrap();

        let bind_gate2 = UnbindGate::new_bind(vbo1_id, 0x100_0000);
        dev.state.lock().unwrap().bind_gate = Some(Arc::clone(&bind_gate2));

        let r1_set = Arc::clone(&r);
        let t_c1_set = std::thread::spawn(move || {
            let mut map = vec![0u8; 16];
            le::put_u64(&mut map, 0, b1 + 0x100_0000);
            le::put_u32(&mut map, 8, 205);
            r1_set.submit(1, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 3, 0, &map)).unwrap();
        });
        bind_gate2.wait_entered();

        let r3_set = Arc::clone(&r);
        let t_c3_set = std::thread::spawn(move || {
            let mut map = vec![0u8; 16];
            le::put_u64(&mut map, 0, b3 + 0x2000);
            le::put_u32(&mut map, 8, 206);
            r3_set.submit(3, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 3, 0, &map)).unwrap();
        });
        r.arena.unbind_queue.smmu_gate.wait_waiters(0, 1);

        let r4_set = Arc::clone(&r);
        let t_c4_set = std::thread::spawn(move || {
            let mut map = vec![0u8; 16];
            le::put_u64(&mut map, 0, b4 + 0x2000);
            le::put_u32(&mut map, 8, 204);
            r4_set.submit(4, &mk_ccmd(MSM_CCMD_GEM_SET_IOVA, 2, 0, &map)).unwrap();
        });
        r.arena.unbind_queue.smmu_gate.wait_waiters(1, 1);

        dev.state.lock().unwrap().bind_gate = None;
        bind_gate2.release();
        t_c1_set.join().unwrap();
        t_c4_set.join().unwrap();
        t_c3_set.join().unwrap();

        let st = dev.state.lock().unwrap();
        assert_eq!(st.max_concurrent_bind_calls, 1);
        let tail = &st.ops[ops_phase2..];
        let pos_c1_b0 = tail
            .iter()
            .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo1_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND && br.target_offset == 0x100_0000))
            .unwrap();
        let pos_c1_b1 = tail
            .iter()
            .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo1_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND && br.target_offset == 0x100_0000 + (BG_BIND_BATCH as u64) * PAGE_SIZE))
            .unwrap();
        let pos_c4 = tail
            .iter()
            .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo4_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND))
            .unwrap();
        let pos_c3 = tail
            .iter()
            .position(|op| matches!(op, DevOp::Bind(v, br) if *v == vbo3_id && br.op == KGSL_GPUMEM_RANGE_OP_BIND))
            .unwrap();
        assert!(pos_c1_b0 < pos_c4 && pos_c4 < pos_c1_b1, "Front must preempt background between batches");
        assert!(pos_c4 < pos_c3, "Front must preempt queued background bind");
    }

    #[test]
    fn urgent_and_background_bind_batch_sizes() {
        assert_eq!(bind_batch_size(true), 512);
        assert_eq!(bind_batch_size(false), 128);

        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"backboardd").unwrap();
        r.ctx_create(2, gpu3d::CAPSET_DRM, b"photoanalysisd").unwrap();
        let (vbo_urgent, b_urgent) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        let (vbo_bg, b_bg) = {
            let v = ctx_vbo_of(&r, 2);
            (v.vbo_id, v.vbo_base)
        };

        let entries: Vec<Entry> = (0..200u64)
            .map(|i| Entry { addr: ram.phys + (i * 2) * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 })
            .collect();

        bind_guest_blob(&r, 1, 1, 201, 1, b_urgent, 200 * PAGE_SIZE, &entries);
        assert_eq!(r.arena.telemetry.bind_calls.load(Ordering::Relaxed), 1);

        bind_guest_blob(&r, 2, 1, 202, 1, b_bg, 200 * PAGE_SIZE, &entries);
        assert_eq!(r.arena.telemetry.bind_calls.load(Ordering::Relaxed), 3);

        let st = dev.state.lock().unwrap();
        let urgent_calls: Vec<usize> =
            st.bind_call_sizes.iter().filter(|&&(vid, _)| vid == vbo_urgent).map(|&(_, len)| len).collect();
        let bg_calls: Vec<usize> =
            st.bind_call_sizes.iter().filter(|&&(vid, _)| vid == vbo_bg).map(|&(_, len)| len).collect();
        assert_eq!(urgent_calls, vec![200]);
        assert_eq!(bg_calls, vec![128, 72]);
    }

    #[test]
    fn bind_ranges_falls_back_to_128_on_oversized_batch_einval() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        dev.state.lock().unwrap().max_bind_batch = Some(128);
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        r.ctx_create(1, gpu3d::CAPSET_DRM, b"backboardd").unwrap();
        let (vbo_urgent, b_urgent) = {
            let v = ctx_vbo_of(&r, 1);
            (v.vbo_id, v.vbo_base)
        };
        let entries: Vec<Entry> = (0..300u64)
            .map(|i| Entry { addr: ram.phys + (i * 2) * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 })
            .collect();

        bind_guest_blob(&r, 1, 1, 201, 1, b_urgent, 300 * PAGE_SIZE, &entries);
        assert_eq!(r.arena.telemetry.bind_calls.load(Ordering::Relaxed), 4);
        assert_eq!(r.arena.telemetry.unbind_ops.load(Ordering::Relaxed), 0);

        let st = dev.state.lock().unwrap();
        let urgent_calls: Vec<usize> =
            st.bind_call_sizes.iter().filter(|&&(vid, _)| vid == vbo_urgent).map(|&(_, len)| len).collect();
        assert_eq!(urgent_calls, vec![300, 128, 128, 44]);
        assert_eq!(st.active_bindings.len(), 300);
        assert!(!st.ops.iter().any(|op| matches!(op, DevOp::Bind(_, br) if br.op == KGSL_GPUMEM_RANGE_OP_UNBIND)));
    }

    #[test]
    fn bg_bind_yields_to_render_in_flight_while_urgent_proceeds() {
        assert_eq!(bind_class_policy(Class::Render), (true, false));
        assert_eq!(bind_class_policy(Class::Front), (true, false));
        assert_eq!(bind_class_policy(Class::Default), (false, false));
        assert_eq!(bind_class_policy(Class::Background), (false, true));

        let queue = Arc::new(UnbindQueue::default());
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let guard = RenderFlightGuard::enter(&queue);

        let (bg_urgent, bg_yield) = bind_class_policy(Class::Background);
        let (def_urgent, def_yield) = bind_class_policy(Class::Default);
        let (ren_urgent, ren_yield) = bind_class_policy(Class::Render);

        let q_bg = Arc::clone(&queue);
        let o_bg = Arc::clone(&order);
        let t_bg = std::thread::spawn(move || {
            let _l = q_bg.smmu_gate.enter(bg_urgent, bg_yield);
            o_bg.lock().unwrap().push("bg");
        });
        queue.smmu_gate.wait_waiters(0, 1);

        // `Default` and `Render` must proceed immediately while a render frame is in flight and `Background` yields.
        {
            let _l = queue.smmu_gate.enter(def_urgent, def_yield);
            order.lock().unwrap().push("default");
        }
        {
            let _l = queue.smmu_gate.enter(ren_urgent, ren_yield);
            order.lock().unwrap().push("urgent");
        }
        assert_eq!(&*order.lock().unwrap(), &["default", "urgent"]);

        drop(guard);
        t_bg.join().unwrap();
        assert_eq!(&*order.lock().unwrap(), &["default", "urgent", "bg"]);

        // `Default` still serializes behind an active lease and yields to queued `urgent_waiters`.
        let order2 = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let lease0 = queue.smmu_gate.enter(def_urgent, def_yield);

        let q_def = Arc::clone(&queue);
        let o_def = Arc::clone(&order2);
        let t_def = std::thread::spawn(move || {
            let _l = q_def.smmu_gate.enter(def_urgent, def_yield);
            o_def.lock().unwrap().push("default");
        });
        queue.smmu_gate.wait_waiters(0, 1);

        let q_urg = Arc::clone(&queue);
        let o_urg = Arc::clone(&order2);
        let t_urg = std::thread::spawn(move || {
            let _l = q_urg.smmu_gate.enter(ren_urgent, ren_yield);
            o_urg.lock().unwrap().push("urgent");
        });
        queue.smmu_gate.wait_waiters(1, 1);

        drop(lease0);
        t_urg.join().unwrap();
        t_def.join().unwrap();
        assert_eq!(&*order2.lock().unwrap(), &["urgent", "default"]);
    }

    #[test]
    fn bg_unbind_defers_during_touch_quiet_window_and_drains_after() {
        assert_eq!(unbind_touch_wait_ns(1_000, 900, 0), None);
        assert_eq!(unbind_touch_wait_ns(1_000, 0, 500), None);
        assert_eq!(unbind_touch_wait_ns(800, 900, 500), None);
        assert_eq!(unbind_touch_wait_ns(900, 900, 500), Some(500));
        assert_eq!(unbind_touch_wait_ns(1_150, 900, 500), Some(250));
        assert_eq!(unbind_touch_wait_ns(1_400, 900, 500), None);
        assert_eq!(unbind_touch_wait_ns(2_000, 900, 500), None);

        static FAKE_TOUCH_NS: AtomicU64 = AtomicU64::new(0);
        static TOUCH_STATE: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());
        fn fake_touch_ns() -> u64 {
            {
                let (mu, cv) = &TOUCH_STATE;
                let mut calls = mu.lock().unwrap();
                *calls += 1;
                cv.notify_all();
            }
            FAKE_TOUCH_NS.load(Ordering::Acquire)
        }
        fn wait_touch_calls(target: usize) {
            let (mu, cv) = &TOUCH_STATE;
            let mut calls = mu.lock().unwrap();
            while *calls < target {
                calls = cv.wait(calls).unwrap();
            }
        }

        let quiet_ns = 300_000_000u64;
        let queue = Arc::new(UnbindQueue::new(quiet_ns, fake_touch_ns));
        let telemetry = Arc::new(VboTelemetry::default());
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let (vbo_id, vbo_base) = dev.alloc_vbo(16 << 20, 0).unwrap();
        let ctx_vbo = Arc::new(CtxVbo::new(dev.clone(), vbo_id, vbo_base, 16 << 20, Arc::clone(&queue)));

        let worker = std::thread::spawn({
            let q = Arc::clone(&queue);
            let t = Arc::clone(&telemetry);
            move || unbind_worker(q, t)
        });

        // 1. Recent touch defers background unbind in `unbind_worker` without draining any range.
        FAKE_TOUCH_NS.store(xh_core::time::monotonic_ns(), Ordering::Release);
        assert!(ctx_vbo.enqueue_pending_unbind(0x1000, 4096));
        {
            let mut q = lock(&queue.state);
            q.ready.push_back(Arc::clone(&ctx_vbo));
            queue.cv.notify_all();
        }
        wait_touch_calls(1);
        {
            let q = lock(&queue.state);
            assert_eq!(q.working, 0);
            assert_eq!(q.ready.len(), 1);
            assert_eq!(telemetry.bg_unbind_ops.load(Ordering::Acquire), 0);
            assert_eq!(queue.queued_ranges.load(Ordering::Acquire), 1);
        }

        // 2. Reaching `BG_UNBIND_HIGH_WATER` bypasses touch deferral immediately, then re-defers below high water.
        let gate = UnbindGate::new(vbo_id, 0x1000);
        dev.state.lock().unwrap().unbind_gate = Some(Arc::clone(&gate));
        FAKE_TOUCH_NS.store(xh_core::time::monotonic_ns(), Ordering::Release);
        for i in 1..BG_UNBIND_HIGH_WATER {
            assert!(ctx_vbo.enqueue_pending_unbind((i as u64 + 1) * 0x1000, 4096));
        }
        assert_eq!(queue.queued_ranges.load(Ordering::Acquire), BG_UNBIND_HIGH_WATER);
        assert!(queue.touch_defer_ns().is_none());
        queue.notify_worker();
        gate.wait_entered();

        dev.state.lock().unwrap().unbind_gate = None;
        FAKE_TOUCH_NS.store(xh_core::time::monotonic_ns(), Ordering::Release);
        let calls_before = *TOUCH_STATE.0.lock().unwrap();
        gate.release();

        wait_touch_calls(calls_before + 2);
        {
            let q = lock(&queue.state);
            assert_eq!(q.working, 0);
            assert_eq!(q.ready.len(), 1);
            assert_eq!(telemetry.bg_unbind_ops.load(Ordering::Acquire), 1);
            assert_eq!(queue.queued_ranges.load(Ordering::Acquire), BG_UNBIND_HIGH_WATER - 1);
        }

        // 3. Once the quiet window expires naturally, `unbind_worker` wakes and drains all remaining ranges.
        {
            let mut q = lock(&queue.state);
            while !q.ready.is_empty() || q.working > 0 {
                q = queue.idle_cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        }
        assert_eq!(telemetry.bg_unbind_ops.load(Ordering::Acquire), BG_UNBIND_HIGH_WATER as u64);
        assert_eq!(queue.queued_ranges.load(Ordering::Acquire), 0);

        queue.stop_flag.store(true, Ordering::Release);
        {
            let mut q = lock(&queue.state);
            q.stop = true;
            queue.cv.notify_all();
        }
        worker.join().unwrap();
    }

    #[test]
    fn probe_ctx_parks_and_reuses_vbo_across_competing_process() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        let query_va_start = |ctx_id: u32, shmem_off: u64, seqno: u32| -> u64 {
            let mut body = vec![0u8; 4 + 24];
            le::put_u32(&mut body, 0, (DRM_COMMAND_BASE + DRM_MSM_GET_PARAM) | IOC_OUT | (24 << 16));
            le::put_u32(&mut body, 4, 0x10);
            le::put_u32(&mut body, 8, MSM_PARAM_VA_START);
            r.pool_write(shmem_off + SHMEM_HDR_SIZE as u64, &32u32.to_le_bytes());
            r.submit(ctx_id, &mk_ccmd(MSM_CCMD_IOCTL_SIMPLE, seqno, 0, &body)).unwrap();
            let lo = u64::from(r.pool_read32(shmem_off + SHMEM_HDR_SIZE as u64 + 16));
            let hi = u64::from(r.pool_read32(shmem_off + SHMEM_HDR_SIZE as u64 + 20));
            lo | (hi << 32)
        };

        // 1. Short-lived enumeration probe context (no BOs created/submitted): destroys -> parks VBO.
        let _q1 = setup_shmem_named(&r, 1, 100, b"xnu:backboardd");
        let (off1, _) = r.map_blob(100).unwrap();
        let va1 = query_va_start(1, off1, 2);
        let vbo1_id = ctx_vbo_of(&r, 1).vbo_id;
        r.unref(100);
        r.ctx_destroy(1);
        {
            let st_vbo = r.st();
            assert_eq!(st_vbo.parked_vbos.len(), 1);
            assert_eq!(st_vbo.parked_vbos[0].name, "xnu:backboardd");
        }
        assert!(dev.state.lock().unwrap().vbo_ids.contains(&vbo1_id));

        // 2. Competing process opens a context between probe close and real VkDevice init.
        let _q2 = setup_shmem_named(&r, 2, 101, b"xnu:cameracaptured");
        let (off2, _) = r.map_blob(101).unwrap();
        let va2 = query_va_start(2, off2, 2);
        let vbo2_id = ctx_vbo_of(&r, 2).vbo_id;
        assert_ne!(vbo2_id, vbo1_id);
        assert_ne!(va2, va1);

        // 3. Same process creates its real VkDevice context -> reuses exact parked VBO & VA range.
        let _q3 = setup_shmem_named(&r, 3, 102, b"xnu:backboardd");
        let (off3, _) = r.map_blob(102).unwrap();
        let va3 = query_va_start(3, off3, 2);
        let vbo3_id = ctx_vbo_of(&r, 3).vbo_id;
        assert_eq!(vbo3_id, vbo1_id);
        assert_eq!(va3, va1);
        assert!(r.st().parked_vbos.is_empty());

        // 4. Reused context still unbinds freed BOs normally (`unbind.destroyed == false`), and freeing
        //    after real BO use releases the VBO without re-parking it.
        bind_guest_blob(&r, 3, 3, 200, 1, va3 + 0x1000, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }]);
        r.unref(200);
        r.arena.flush_pending_unbinds();
        assert_eq!(r.arena.telemetry.bg_unbind_ops.load(Ordering::Relaxed), 1);

        r.unref(102);
        r.ctx_destroy(3);
        assert!(r.st().parked_vbos.is_empty());
        assert!(!dev.state.lock().unwrap().vbo_ids.contains(&vbo1_id));
    }

    #[test]
    fn parked_probe_vbo_evicted_when_slices_full() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        dev.state.lock().unwrap().vbo_reject_above = 4 << 30;
        let backing = ArenaBacking::DmaHeap { ram_fd: 3, total_size: ram.total_bytes() };
        let pool_ptr = ram.pool_ptr();
        let r = open_with_dev(
            dev.clone(),
            backing,
            ram.phys,
            ram.total_bytes(),
            pool_ptr,
            ram.phys + ram.pool_off,
            ram.pool_size,
            noop_log,
        )
        .unwrap();

        let nslices = r.nslices;
        assert!(nslices >= 2, "expected at least 2 slices, got {nslices}");
        let child_id = {
            let ArenaChild::DmaHeap { child_id } = r.arena.child else {
                panic!("expected single DmaHeap child");
            };
            child_id
        };

        // Park slice 0 (no BOs used).
        r.ctx_create(1, gpu3d::CAPSET_DRM, b"xnu:parked_first").unwrap();
        let parked1_id = ctx_vbo_of(&r, 1).vbo_id;
        r.ctx_destroy(1);
        assert_eq!(r.st().parked_vbos.len(), 1);

        // Fill remaining slices with active contexts (not parked).
        for i in 1..nslices {
            let ctx_id = 10 + i as u32;
            r.ctx_create(ctx_id, gpu3d::CAPSET_DRM, format!("xnu:active_{i}").as_bytes()).unwrap();
        }
        assert_eq!(dev.state.lock().unwrap().vbo_ids.len(), nslices);

        // Creating one more context with a different name evicts `parked_first` before `alloc_vbo`.
        r.ctx_create(100, gpu3d::CAPSET_DRM, b"xnu:new_owner").unwrap();
        let new_id = ctx_vbo_of(&r, 100).vbo_id;
        assert_ne!(new_id, parked1_id);
        {
            let st = dev.state.lock().unwrap();
            assert!(!st.vbo_ids.contains(&parked1_id));
            assert!(st.vbo_ids.contains(&new_id));
            assert_eq!(st.ops.iter().filter(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == parked1_id)).count(), 1);
        }

        // Now all slices are genuinely occupied by active contexts -> ENOMEM.
        let err = r.ctx_create(101, gpu3d::CAPSET_DRM, b"xnu:overflow").unwrap_err();
        assert_eq!(err, Errno(libc::ENOMEM));

        // Park one context again, then verify `reap_expired_parked_vbos` after TTL and `Drop` ordering.
        r.ctx_destroy(100);
        let parked2_id = r.st().parked_vbos.back().unwrap().ctx_vbo.vbo_id;
        {
            let mut st_vbo = r.st();
            st_vbo.parked_vbos[0].parked_at_us = now_us().saturating_sub(PARKED_VBO_TTL_US + 1);
            let expired = st_vbo.reap_expired_parked_vbos(now_us());
            assert_eq!(expired.len(), 1);
            drop(st_vbo);
            drop(expired);
        }
        assert!(!dev.state.lock().unwrap().vbo_ids.contains(&parked2_id));

        // Leave a parked probe in `parked_vbos` across `Drop for KgslVbo` and check it frees before `child_id`.
        r.ctx_create(102, gpu3d::CAPSET_DRM, b"xnu:parked_at_drop").unwrap();
        let parked3_id = ctx_vbo_of(&r, 102).vbo_id;
        r.ctx_destroy(102);
        drop(r);

        let st = dev.state.lock().unwrap();
        let parked3_free = st.ops.iter().position(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == parked3_id)).unwrap();
        let child_free = st.ops.iter().position(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == child_id)).unwrap();
        assert!(parked3_free < child_free, "parked probe VBO must be freed before Arena child gpuobj");
    }
}
