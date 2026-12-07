// SPDX-License-Identifier: MIT
//! Pure-Rust zero-copy virtio-gpu 3D (`msm` native context) renderer over KGSL VBOs
//! (`KGSL_MEMFLAGS_VBO` + `IOCTL_KGSL_GPUMEM_BIND_RANGES`).
//!
//! Designed for stock Qualcomm Android kernels (such as SM8475 / Galaxy Z Fold4 on Linux 5.10) that support
//! `KGSL_MEMFLAGS_VBO` and `BIND_RANGES` with non-zero `child_offset` even when `/dev/udmabuf` is absent:
//! - Guest RAM is imported directly into KGSL ONCE as a child gpuobj — either via `/dev/dma_heap/system`
//!   (`KGSL_USER_MEM_TYPE_DMABUF`, Route 2A) or lazily via 256 MiB closed-view `/proc/self/fd/<ram_fd>` VMAs
//!   (`KGSL_USER_MEM_TYPE_ADDR`, Route 1) — requiring zero extra KGSL copy RAM and zero per-frame CPU page-diff scans.
//! - A single process-wide VBO covers `[vbo_base, vbo_base + vbo_size)` (sized from [`VBO_LADDER`] with IOMMU VA
//!   headroom verified by importing the child) and is partitioned into up to 32 disjoint per-context VA slices.
//!   The VBO is allocated without `KGSL_MEMFLAGS_VBO_NO_MAP_ZERO` so unbound reads hit KGSL's safe zero page.
//! - `GEM_SET_IOVA` and `BLOB_HOST3D_GUEST` bind guest RAM `Entry` segments into the VBO with `BIND_RANGES` in batches
//!   of [`MAX_BIND_BATCH`] (rolling back earlier batches on error) and defer `UNBIND` via `Arc<VboMapping>` until
//!   in-flight submits retire. `CmdIb` sets `id = vbo_id`, `gpuaddr = bo.iova + submit_offset`, `offset = 0`.
use std::collections::HashMap;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use xh_core::bytes::le;
use xh_core::thread::lock;

use crate::gpu3d::{self, Entry, Errno, Gpu3d, LogFn, Retire};
use crate::gpu3d_kgsl::policy::{self, Action, Class, Frame};
use crate::gpu3d_kgsl_svm::fences::{self, WaitJob, Waiter};
use crate::gpu3d_kgsl_svm::uapi::*;
use crate::gpu3d_kgsl_svm::{
    BoostSource, CCMD_NAMES, CCMD_REQ_SIZE, ConstraintOps, HDR, IOC_OUT, MAX_IOCTL_PAYLOAD, MAX_PRIORITIES,
    MAX_QUERY_LEN, MSM_PREP_NOSYNC, PAGE_SIZE, PENDING_MAX, POOL_GUARD, PWR_RENEW_INTERVAL_NS, PolicyCtrl, Pool, Rsp,
    align_up_page, apply_policy_action, assign_ctxt, boost_svm_thread_uclamp, clear_ctxt_constraint, coalesce_entries,
    compute_slice_geometry, init_kgsl_policy, iova_in_range, now_us, plan_policy_action, quiesce, ranges_overlap,
    select_cache_mode, trigger_interactive_boost, validate_entries, write_guest_entries,
};

/// Process-wide VBO reservation ladder (`drm2kgsl` sizes) before verifying child import headroom.
pub const VBO_LADDER: [u64; 5] = [192 << 30, 128 << 30, 64 << 30, 16 << 30, 4 << 30];
/// Default closed-view slice size (256 MiB) for Route 1 `KGSL_USER_MEM_TYPE_ADDR` imports of `ram_fd`.
pub const USERADDR_SLICE_BYTES: u64 = 256 << 20;
const MAX_BIND_BATCH: usize = 512;

/// Backing strategy for zero-copy child imports into the process-wide VBO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArenaBacking {
    /// Whole-RAM `/dev/dma_heap/system` dma-buf fd imported once via `KGSL_USER_MEM_TYPE_DMABUF`.
    DmaHeap { ram_fd: RawFd, total_size: u64 },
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
    UserAddr {
        ram_fd: RawFd,
        total_size: u64,
        slice_bytes: u64,
        child_flags: u64,
        slices: Mutex<Vec<Option<UserSlice>>>,
    },
}

#[derive(Default)]
struct VboTelemetry {
    bind_ops: AtomicU64,
    unbind_ops: AtomicU64,
    bind_us: AtomicU64,
    unbind_us: AtomicU64,
    unbacked_total: AtomicU64,
    refused_total: AtomicU64,
}

struct Arena {
    dev: Arc<dyn KgslVboDev>,
    vbo_id: u32,
    vbo_base: u64,
    vbo_size: u64,
    child_writeback: bool,
    child_iocoherent: bool,
    child: ArenaChild,
    live_bytes: AtomicU64,
    live_bos: AtomicU64,
    telemetry: Arc<VboTelemetry>,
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

fn run_bind_batches(dev: &dyn KgslVboDev, vbo_id: u32, ops: &[BindRange]) -> Result<(), Errno> {
    if ops.is_empty() {
        return Ok(());
    }
    let mut bound = 0usize;
    for chunk in ops.chunks(MAX_BIND_BATCH) {
        if let Err(e) = dev.bind_ranges(vbo_id, chunk) {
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
                for rchunk in rollback.chunks(MAX_BIND_BATCH) {
                    let _ = dev.bind_ranges(vbo_id, rchunk);
                }
            }
            return Err(e);
        }
        bound += chunk.len();
    }
    Ok(())
}

fn run_unbind_batches(dev: &dyn KgslVboDev, vbo_id: u32, ops: &[BindRange]) {
    if ops.is_empty() {
        return;
    }
    for chunk in ops.chunks(MAX_BIND_BATCH) {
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
    ) -> Result<Self, String> {
        let (use_wb, use_ioc) = select_cache_mode(probe.use_writeback, probe.use_iocoherent);
        let candidates = child_flag_candidates(use_wb, use_ioc);

        match backing {
            ArenaBacking::DmaHeap { ram_fd, total_size } => {
                if ram_fd < 0 || total_size < PAGE_SIZE {
                    return Err(format!("invalid dma-heap backing (fd={ram_fd}, size={total_size})"));
                }
            }
            ArenaBacking::UserAddrSlices { total_size, slice_bytes, .. } => {
                if slice_bytes == 0 || (slice_bytes & (PAGE_SIZE - 1)) != 0 || total_size < PAGE_SIZE {
                    return Err(format!("invalid useraddr slice backing (size={total_size}, slice={slice_bytes})"));
                }
            }
        }

        let mut last_err = String::from("no VBO size succeeded");
        for &vbo_size in &VBO_LADDER {
            let (vbo_id, vbo_base) = match dev.alloc_vbo(vbo_size, 0) {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("alloc_vbo({} GiB): {e}", vbo_size >> 30);
                    continue;
                }
            };

            match backing {
                ArenaBacking::DmaHeap { ram_fd, .. } => {
                    let mut imported = None;
                    let mut imp_err = Errno(libc::EINVAL);
                    for &(flags, wb, ioc) in &candidates {
                        match dev.import_dmabuf(ram_fd, flags) {
                            Ok(id) => {
                                imported = Some((id, wb, ioc));
                                break;
                            }
                            Err(e) => imp_err = e,
                        }
                    }
                    let Some((child_id, child_writeback, child_iocoherent)) = imported else {
                        dev.free_gpuobj(vbo_id);
                        last_err = format!("import_dmabuf beside {} GiB VBO: {imp_err}", vbo_size >> 30);
                        continue;
                    };
                    return Ok(Self {
                        dev,
                        vbo_id,
                        vbo_base,
                        vbo_size,
                        child_writeback,
                        child_iocoherent,
                        child: ArenaChild::DmaHeap { child_id },
                        live_bytes: AtomicU64::new(0),
                        live_bos: AtomicU64::new(0),
                        telemetry,
                    });
                }
                ArenaBacking::UserAddrSlices { ram_fd, total_size, slice_bytes } => {
                    let (ptr, len, real_mmap) = match map_user_slice(ram_fd, 0, slice_bytes, total_size) {
                        Ok(m) => m,
                        Err(e) => {
                            dev.free_gpuobj(vbo_id);
                            return Err(format!("mmap slice 0 for USER_MEM_TYPE_ADDR: {e}"));
                        }
                    };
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
                    let Some((child_id, child_flags, child_writeback, child_iocoherent)) = imported else {
                        unmap_user_slice(ptr, len, real_mmap);
                        dev.free_gpuobj(vbo_id);
                        last_err = format!("import_useraddr slice 0 beside {} GiB VBO: {imp_err}", vbo_size >> 30);
                        continue;
                    };
                    let num_slices = total_size.div_ceil(slice_bytes) as usize;
                    let mut vec = Vec::with_capacity(num_slices);
                    vec.resize_with(num_slices, || None);
                    vec[0] = Some(UserSlice { ptr, len, real_mmap, child_id });
                    return Ok(Self {
                        dev,
                        vbo_id,
                        vbo_base,
                        vbo_size,
                        child_writeback,
                        child_iocoherent,
                        child: ArenaChild::UserAddr {
                            ram_fd,
                            total_size,
                            slice_bytes,
                            child_flags,
                            slices: Mutex::new(vec),
                        },
                        live_bytes: AtomicU64::new(0),
                        live_bos: AtomicU64::new(0),
                        telemetry,
                    });
                }
            }
        }
        Err(last_err)
    }

    fn backing_desc(&self) -> String {
        match &self.child {
            ArenaChild::DmaHeap { child_id } => format!("dma-heap (1 child id={child_id})"),
            ArenaChild::UserAddr { slice_bytes, slices, .. } => {
                let table = lock(slices);
                let active = table.iter().filter(|s| s.is_some()).count();
                let total = table.len();
                format!("useraddr ({active}/{total} x {} MiB slices)", slice_bytes >> 20)
            }
        }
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

    fn bind_bo(
        self: &Arc<Self>,
        entries: &[Entry],
        ram_phys: u64,
        ram_size: u64,
        iova: u64,
        alloc_size: u64,
    ) -> Result<Arc<VboMapping>, Errno> {
        let vbo_target_base = iova.checked_sub(self.vbo_base).ok_or(Errno(libc::EINVAL))?;
        if alloc_size == 0 || alloc_size > self.vbo_size || vbo_target_base > self.vbo_size - alloc_size {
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
            let mut ram_off = e.addr - ram_phys;
            let mut rem = e_len;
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
                ArenaChild::UserAddr { total_size, slice_bytes, .. } => {
                    while rem > 0 {
                        let slice_idx = (ram_off / *slice_bytes) as usize;
                        let slice_start = (slice_idx as u64) * *slice_bytes;
                        let in_slice = ram_off - slice_start;
                        let slice_len = (*slice_bytes).min(total_size.saturating_sub(slice_start));
                        if in_slice >= slice_len {
                            return Err(Errno(libc::EINVAL));
                        }
                        let take = rem.min(slice_len - in_slice);
                        let child_id = self.ensure_user_slice(slice_idx)?;
                        bind_ops.push(BindRange {
                            child_offset: in_slice,
                            target_offset: vbo_target_base + bo_off,
                            length: take,
                            child_id,
                            op: KGSL_GPUMEM_RANGE_OP_BIND,
                        });
                        if need_sync {
                            sync_ranges.push((child_id, in_slice, take));
                        }
                        ram_off += take;
                        bo_off += take;
                        rem -= take;
                    }
                }
            }
        }
        if bo_off < alloc_size {
            return Err(Errno(libc::EINVAL));
        }

        let t0 = now_us();
        run_bind_batches(self.dev.as_ref(), self.vbo_id, &bind_ops)?;
        self.telemetry.bind_ops.fetch_add(bind_ops.len() as u64, Ordering::Relaxed);
        self.telemetry.bind_us.fetch_add(now_us().saturating_sub(t0), Ordering::Relaxed);

        let unbind_ops = bind_ops
            .into_iter()
            .map(|r| BindRange {
                child_offset: 0,
                target_offset: r.target_offset,
                length: r.length,
                child_id: r.child_id,
                op: KGSL_GPUMEM_RANGE_OP_UNBIND,
            })
            .collect();

        self.live_bytes.fetch_add(alloc_size, Ordering::Relaxed);
        self.live_bos.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(VboMapping { arena: Arc::clone(self), iova, alloc_size, sync_ranges, unbind_ops }))
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        // Free parent VBO first so all VBO range references to children are gone, then free children BEFORE munmap.
        if self.vbo_id != 0 {
            self.dev.free_gpuobj(self.vbo_id);
        }
        match &mut self.child {
            ArenaChild::DmaHeap { child_id } => {
                if *child_id != 0 {
                    self.dev.free_gpuobj(*child_id);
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

/// Owned range bindings inside the process-wide VBO for one context BO.
///
/// Kept alive by `Arc<VboMapping>` inside both `CtxBo` and in-flight [`PendingSubmit`] closures so KGSL never unbinds
/// VA ranges while the GPU is executing against them.
struct VboMapping {
    arena: Arc<Arena>,
    iova: u64,
    alloc_size: u64,
    sync_ranges: Vec<(u32, u64, u64)>,
    unbind_ops: Vec<BindRange>,
}

impl Drop for VboMapping {
    fn drop(&mut self) {
        if !self.unbind_ops.is_empty() {
            let t0 = now_us();
            run_unbind_batches(self.arena.dev.as_ref(), self.arena.vbo_id, &self.unbind_ops);
            self.arena.telemetry.unbind_ops.fetch_add(self.unbind_ops.len() as u64, Ordering::Relaxed);
            self.arena.telemetry.unbind_us.fetch_add(now_us().saturating_sub(t0), Ordering::Relaxed);
        }
        self.arena.live_bytes.fetch_sub(self.alloc_size, Ordering::Relaxed);
        self.arena.live_bos.fetch_sub(1, Ordering::Relaxed);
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
    vbo: Option<Arc<VboMapping>>,
    failed_iova: u64,
}

struct PendingSubmit {
    drawctxt_id: u32,
    kgsl_ts: u32,
    submit_start_us: u64,
    is_render: bool,
    frame: Frame,
    keep_alive: Vec<Arc<VboMapping>>,
}

struct Context {
    name: String,
    cls: Class,
    hint: [u8; 3],
    va_slice_idx: usize,
    va_slice_base: u64,
    va_slice_size: u64,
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
    since: u64,
    retired_said: u64,
    submits_period: u64,
    context_lines: u64,
    priority_on: bool,
    background: Option<String>,
    front: Option<String>,
    quarantine: Vec<Arc<VboMapping>>,
    quarantine_bytes: u64,
}

impl State {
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
            if !self.arena.child_iocoherent && self.arena.child_writeback {
                let all_ranges: Vec<(u32, u64, u64)> =
                    p.keep_alive.iter().flat_map(|m| m.sync_ranges.iter().copied()).collect();
                sync_child_ranges(self.dev.as_ref(), &all_ranges, KGSL_GPUMEM_CACHE_FROM_GPU | KGSL_GPUMEM_CACHE_RANGE);
            }
            let done_us = now_us();
            let total_us = done_us.saturating_sub(p.submit_start_us);
            if p.is_render {
                crate::frame_path::render_retired(done_us, total_us);
            }
            let step_down = {
                let mut ctrl = lock(&self.pol);
                ctrl.pol.frame_done(&p.frame, total_us.min(u32::MAX as u64) as u32);
                ctrl.pol.take_step_down_action()
            };
            if let Some(action) = step_down {
                apply_policy_action(self.dev.as_ref(), &self.pol, action, None);
            }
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
        Ok(None)
    }

    fn ccmd_gem_set_iova(&self, ctx_id: u32, req: &[u8]) -> Result<Option<Rsp>, Errno> {
        let iova = le::u64(req, 16);
        let res_id = le::u32(req, 24);

        enum Plan {
            Done,
            Unmap(Option<Arc<VboMapping>>),
            OutOfSlice(u64),
            Bind { alloc_size: u64, entries: Arc<[Entry]>, old: Option<Arc<VboMapping>> },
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
                Plan::Bind { alloc_size: bo.alloc_size, entries, old }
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
            Plan::Bind { alloc_size, entries, old } => {
                if let Some(m) = old {
                    let busy = self.st().ctx.get(&ctx_id).is_some_and(|c| c.has_busy_work());
                    if busy {
                        if let Some(c) = self.st().ctx.get_mut(&ctx_id) {
                            c.retired_mappings.push(m);
                        }
                    } else {
                        drop(m);
                    }
                }
                self.clear_overlapping_va(ctx_id, Some(res_id), iova, alloc_size);
                match self.arena.bind_bo(&entries, self.ram_phys, self.ram_size, iova, alloc_size) {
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
        let entries = {
            let st = self.st();
            let c = st.ctx.get(&ctx_id).ok_or(Errno(libc::EINVAL))?;
            let bo = c.objects.get(&res_id).ok_or(Errno(libc::ENOENT))?;
            if off.checked_add(upload_len as u64).is_none_or(|end| end > bo.size.max(bo.alloc_size)) {
                return Err(Errno(libc::EFAULT));
            }
            match st.res.get(&res_id).map(|r| &r.kind) {
                Some(ResKind::Guest { entries, .. }) => Some(entries.clone()),
                _ => None,
            }
        };
        if let Some(entries) = entries {
            write_guest_entries(&entries, self.ram_host, self.ram_phys, self.ram_size, off, &req[32..32 + upload_len]);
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

        let (ring_idx, kcmds, keep_alive, cls, deadline_us, report_resets) = {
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
                    id: self.arena.vbo_id,
                    gpuaddr: bo.iova + u64::from(submit_offset),
                    size: u64::from(cmd_size),
                    offset: 0,
                    flags: KGSL_CMDLIST_IB,
                });
            }
            if kcmds.is_empty() {
                return Ok(None);
            }

            let keep_alive: Vec<Arc<VboMapping>> = c.objects.values().filter_map(|bo| bo.vbo.clone()).collect();
            let cls = c.cls;
            let deadline_us = u32::from(c.hint[2]) * policy::HINT_DEADLINE_US;
            let report_resets = c.report_resets;
            (ring_idx, kcmds, keep_alive, cls, deadline_us, report_resets)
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

        let kgsl_ts = fence.wrapping_add(1);
        if let Err(e) = self.dev.gpu_command(queue_id, kgsl_ts, &kcmds) {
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
        let Some(c) = st.ctx.get_mut(&ctx_id) else { return Err(Errno(libc::EINVAL)) };
        c.pending_ring.insert(
            ring_idx,
            PendingSubmit { drawctxt_id: queue_id, kgsl_ts, submit_start_us, is_render, frame, keep_alive },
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
        drop(st);

        let bind_ops = self.arena.telemetry.bind_ops.swap(0, Ordering::Relaxed);
        let unbind_ops = self.arena.telemetry.unbind_ops.swap(0, Ordering::Relaxed);
        let bind_us = self.arena.telemetry.bind_us.swap(0, Ordering::Relaxed);
        let unbind_us = self.arena.telemetry.unbind_us.swap(0, Ordering::Relaxed);
        let avg_us = sum_us.checked_div(fences_n).unwrap_or(0);
        let gpu_avg_us = gpu_us.checked_div(fences_n).unwrap_or(0);
        let live_mib = self.arena.live_bytes.load(Ordering::Relaxed) >> 20;
        let live_bos = self.arena.live_bos.load(Ordering::Relaxed);
        let backing = self.arena.backing_desc();
        (self.log)(
            1,
            &format!(
                "gpu: kgsl-vbo {secs}s: {submits} submits, {fences_n} fences (avg {avg_us} us, gpu {gpu_avg_us} us, max {max_us} us); bind {bind_ops} ({bind_us} us), unbind {unbind_ops} ({unbind_us} us); {live_bos} BOs ({live_mib} MiB) over {backing}; unbacked {unbacked}, refused {refused}, not retired {not_ret} ({q_mib} MiB kept)"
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
        let mut st = self.st();
        if st.ctx.contains_key(&ctx_id) {
            return Err(Errno(libc::EEXIST));
        }
        let slice_idx = (0..self.nslices).find(|&i| (st.used_slices & (1u32 << i)) == 0).ok_or_else(|| {
            err!(self, "gpu: kgsl-vbo: context {ctx_id}: out of VA slices ({} active)", self.nslices);
            Errno(libc::ENOMEM)
        })?;
        st.used_slices |= 1u32 << slice_idx;
        let va_slice_base = self.arena.vbo_base + (slice_idx as u64) * self.slice_size;
        let va_slice_size = self.slice_size;

        let name = String::from_utf8_lossy(name).into_owned();
        let cls = policy::class_of(name.as_bytes(), 0, 0, false, st.background.as_deref(), st.front.as_deref());
        st.context_lines += 1;
        let k = st.context_lines;
        if k <= 400 || k % 100 == 0 {
            (self.log)(
                1,
                &format!(
                    "gpu: context {ctx_id} {name}: kgsl-vbo slice {slice_idx} [0x{va_slice_base:x}, +{} MiB)",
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
            },
        );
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
                let log = self.log;
                let PendingSubmit { drawctxt_id, kgsl_ts, submit_start_us, is_render, frame, keep_alive } = pending;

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
                        return;
                    }
                    if !arena.child_iocoherent && arena.child_writeback {
                        let all_ranges: Vec<(u32, u64, u64)> =
                            keep_alive.iter().flat_map(|m| m.sync_ranges.iter().copied()).collect();
                        sync_child_ranges(dev.as_ref(), &all_ranges, KGSL_GPUMEM_CACHE_FROM_GPU | KGSL_GPUMEM_CACHE_RANGE);
                    }
                    let done_us = now_us();
                    let total_us = done_us.saturating_sub(submit_start_us);
                    if is_render {
                        crate::frame_path::render_retired(done_us, total_us);
                    }
                    let step_down = {
                        let mut ctrl = lock(&pol);
                        ctrl.pol.frame_done(&frame, total_us.min(u32::MAX as u64) as u32);
                        ctrl.pol.take_step_down_action()
                    };
                    if let Some(action) = step_down {
                        apply_policy_action(dev.as_ref(), &pol, action, None);
                    }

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
                let gem = {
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
                    g
                };

                let mappable = (flags & gpu3d::BLOB_FLAG_MAPPABLE) != 0;
                let entries_arc = coalesce_entries(entries);
                let mut vbo = None;
                let mut failed_iova = 0u64;
                if gem.iova != 0 {
                    self.clear_overlapping_va(ctx_id, None, gem.iova, alloc_size);
                    match self.arena.bind_bo(&entries_arc, self.ram_phys, self.ram_size, gem.iova, alloc_size) {
                        Ok(m) => vbo = Some(m),
                        Err(e) => {
                            failed_iova = gem.iova;
                            self.note_unbacked(ctx_id, gem.iova, alloc_size, &format!("blob {res}"), e);
                        }
                    }
                }

                let mut st = self.st();
                if st.res.contains_key(&res) {
                    drop(vbo);
                    return Err(Errno(libc::EINVAL));
                }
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
            let State { ctx, res: res_map, .. } = &mut *st;
            let (Some(c), Some(r)) = (ctx.get_mut(&ctx_id), res_map.get(&res)) else {
                return Err(Errno(libc::EINVAL));
            };
            let ResKind::Guest { mappable, .. } = r.kind else {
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
                c.objects.insert(
                    res,
                    CtxBo { size: r.size, alloc_size, iova: 0, mappable, vbo: None, failed_iova: 0 },
                );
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

    fn concurrent_submit(&self) -> bool {
        true
    }

    fn scanout_write_gen(&self) -> Option<u64> {
        None
    }
}

impl Drop for KgslVbo {
    fn drop(&mut self) {
        self.flush_everything();
        if lock(&self.pol).use_sysfs {
            quiesce();
        }
        let (ctxs, queues, quarantine): (Vec<Context>, Vec<u32>, Vec<Arc<VboMapping>>) = {
            let mut st = self.st();
            let mut ctxs = Vec::new();
            let mut queues = Vec::new();
            for (_, mut c) in st.ctx.drain() {
                queues.extend(c.queues.keys().copied());
                c.queues.clear();
                ctxs.push(c);
            }
            let quarantine = std::mem::take(&mut st.quarantine);
            (ctxs, queues, quarantine)
        };
        for q in queues {
            clear_ctxt_constraint(self.dev.as_ref(), &self.pol, q);
            self.dev.drawctxt_destroy(q);
        }
        drop(ctxs);
        drop(quarantine);
    }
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
    log: LogFn,
) -> Result<Box<dyn Gpu3d>, String> {
    if ram_fd < 0 {
        return Err("kgsl-vbo requires a valid RAM file descriptor".to_owned());
    }
    let dev = Arc::new(RealKgsl::open()?);
    let backing = if is_dma_heap {
        ArenaBacking::DmaHeap { ram_fd, total_size: ram_size }
    } else {
        ArenaBacking::UserAddrSlices { ram_fd, total_size: ram_size, slice_bytes: USERADDR_SLICE_BYTES }
    };
    let renderer = open_with_dev(dev, backing, ram_phys, ram_size, pool_host, pool_pa, pool_size, log)?;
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
    open_with_mode(ram_fd, ram_phys, ram_size, pool_host, pool_pa, pool_size, false, log)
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
    let arena = Arc::new(Arena::new(dev.clone(), &probe, backing, telemetry)?);
    let (nslices, slice_size) = compute_slice_geometry(arena.vbo_size)?;
    let capset = probe.encode_capset(MAX_PRIORITIES);
    let waiter = Waiter::new(dev.clone().as_kgsl_dev())?;

    let cache_mode = if arena.child_iocoherent {
        "iocoherent"
    } else if arena.child_writeback {
        "writeback+sync"
    } else {
        "writecombine"
    };
    let vbo_gib = arena.vbo_size as f64 / ((1u64 << 30) as f64);
    log(
        1,
        &format!(
            "gpu: kgsl-vbo on {KGSL_DEVICE_NODE}: chip 0x{:x} (gpu id {}), VBO id={} at 0x{:x} + {:.2} GiB ({nslices} x {} MiB slices), {}, cache {cache_mode}; pool {} MiB",
            probe.chip_id,
            probe.gpu_id,
            arena.vbo_id,
            arena.vbo_base,
            vbo_gib,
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
            quarantine: Vec::new(),
            quarantine_bytes: 0,
        })),
        waiter,
        retire: Mutex::new(None),
        pol: Arc::new(Mutex::new(PolicyCtrl::new_deadline())),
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

    struct FakeVboKgsl {
        state: Mutex<FakeVboState>,
    }

    struct FakeVboState {
        next_id: u32,
        next_ctxt: u32,
        vbo_base: u64,
        vbo_reject_above: u64,
        use_writeback: bool,
        use_iocoherent: bool,
        fail_bind_after_n_batches: Option<usize>,
        bind_batches_seen: usize,
        vbo_ids: HashSet<u32>,
        vbo_sizes: HashMap<u32, u64>,
        child_ids: HashSet<u32>,
        imported_useraddrs: Vec<u64>,
        active_bindings: BTreeMap<u64, BindRange>,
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
                    vbo_base: 0x10_0000_0000,
                    vbo_reject_above: u64::MAX,
                    use_writeback,
                    use_iocoherent,
                    fail_bind_after_n_batches: None,
                    bind_batches_seen: 0,
                    vbo_ids: HashSet::new(),
                    vbo_sizes: HashMap::new(),
                    child_ids: HashSet::new(),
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
            st.cmds.push((drawctxt_id, timestamp, cmds.to_vec()));
            st.retired.insert(drawctxt_id, timestamp);
            Ok(())
        }
        fn wait_timestamp(&self, drawctxt_id: u32, timestamp: u32, _timeout_ms: u32) -> Result<(), Errno> {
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
            st.next_id += 1;
            let id = st.next_id;
            st.vbo_ids.insert(id);
            st.vbo_sizes.insert(id, size);
            Ok((id, st.vbo_base))
        }
        fn free_gpuobj(&self, id: u32) {
            let mut st = self.state.lock().unwrap();
            st.vbo_ids.remove(&id);
            st.vbo_sizes.remove(&id);
            st.child_ids.remove(&id);
            st.ops.push(DevOp::FreeGpuobj(id));
        }
        fn import_dmabuf(&self, _fd: RawFd, _flags: u64) -> Result<u32, Errno> {
            let mut st = self.state.lock().unwrap();
            if st.vbo_sizes.values().any(|&sz| sz > st.vbo_reject_above) {
                return Err(Errno(libc::ENOMEM));
            }
            st.next_id += 1;
            let id = st.next_id;
            st.child_ids.insert(id);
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
            let mut st = self.state.lock().unwrap();
            let batch_idx = st.bind_batches_seen;
            st.bind_batches_seen += 1;
            if let Some(fail_at) = st.fail_bind_after_n_batches {
                if batch_idx == fail_at && ranges.first().is_some_and(|r| r.op == KGSL_GPUMEM_RANGE_OP_BIND) {
                    return Err(Errno(libc::ENOMEM));
                }
            }
            for &r in ranges {
                st.ops.push(DevOp::Bind(vbo_id, r));
                match r.op {
                    KGSL_GPUMEM_RANGE_OP_BIND => {
                        st.active_bindings.insert(r.target_offset, r);
                    }
                    KGSL_GPUMEM_RANGE_OP_UNBIND => {
                        st.active_bindings.remove(&r.target_offset);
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

    fn setup_shmem(r: &KgslVbo, ctx_id: u32, shmem_res: u32, ram_phys: u64) -> u64 {
        r.ctx_create(ctx_id, gpu3d::CAPSET_DRM, b"render").unwrap();
        r.create_blob(ctx_id, shmem_res, gpu3d::BLOB_HOST3D, gpu3d::BLOB_FLAG_MAPPABLE, 0, 4096, &[])
            .unwrap();
        let (off, _) = r.map_blob(shmem_res).unwrap();
        // Pre-populate first response buffer size = 1024 inside shmem[SHMEM_HDR_SIZE..].
        r.pool_write(off + SHMEM_HDR_SIZE as u64, &1024u32.to_le_bytes());
        let mut sq_new = vec![0u8; 4 + 12];
        le::put_u32(&mut sq_new, 0, (DRM_COMMAND_BASE + DRM_MSM_SUBMITQUEUE_NEW) | (IOC_OUT) | (12 << 16));
        let cmd = mk_ccmd(MSM_CCMD_IOCTL_SIMPLE, 1, 0, &sq_new);
        r.submit(ctx_id, &cmd).unwrap();
        let queue_id = r.pool_read32(off + SHMEM_HDR_SIZE as u64 + 16);
        let _ = ram_phys;
        u64::from(queue_id)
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
        assert_eq!(r.arena.vbo_size, 64 << 30);
        let ops = &dev.state.lock().unwrap().ops;
        assert!(ops.contains(&DevOp::FreeGpuobj(11)));
    }

    #[test]
    fn bind_ranges_splits_batches_and_rolls_back_on_error() {
        let mut ram = TestRam::new(16);
        let dev = Arc::new(FakeVboKgsl::new(true, true));
        // Fail on the 2nd batch (index 1, after first 512 entries succeeded).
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
        let mut entries = Vec::with_capacity(600);
        for i in 0..600u64 {
            entries.push(Entry { addr: ram.phys + i * PAGE_SIZE, length: PAGE_SIZE as u32, pad: 0 });
        }
        let err = r.arena.bind_bo(&entries, ram.phys, ram.total_bytes(), r.arena.vbo_base, 600 * PAGE_SIZE);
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
        let entries = [Entry { addr: ram.phys + (3 << 20), length: 2 << 20, pad: 0 }];
        let m = r.arena.bind_bo(&entries, ram.phys, ram.total_bytes(), r.arena.vbo_base, 2 << 20).unwrap();
        assert_eq!(dev.state.lock().unwrap().imported_useraddrs.len(), 2);
        assert_eq!(m.unbind_ops.len(), 2);
        assert_eq!(m.unbind_ops[0].target_offset, 0);
        assert_eq!(m.unbind_ops[0].length, 1 << 20);
        assert_eq!(m.unbind_ops[1].target_offset, 1 << 20);
        assert_eq!(m.unbind_ops[1].length, 1 << 20);
        drop(m);
        assert!(dev.state.lock().unwrap().active_bindings.is_empty());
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
        let iova = r.arena.vbo_base + 0x1000;
        let entries1 = [Entry { addr: ram.phys, length: 4096, pad: 0 }];
        let mut gem1 = vec![0u8; 24];
        le::put_u64(&mut gem1, 0, iova);
        le::put_u64(&mut gem1, 8, 4096);
        le::put_u32(&mut gem1, 20, 1);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_NEW, 2, 0, &gem1)).unwrap();
        r.create_blob(1, 200, gpu3d::BLOB_HOST3D_GUEST, 0, 1, 4096, &entries1).unwrap();

        // Submit work referencing res 200 (now in flight after submit_fence).
        let mut sub = vec![0u8; 20 + 16 + 32];
        le::put_u32(&mut sub, 4, queue_id);
        le::put_u32(&mut sub, 8, 1);
        le::put_u32(&mut sub, 12, 1);
        le::put_u32(&mut sub, 16, 1);
        le::put_u32(&mut sub, 20 + 4, 200);
        le::put_u32(&mut sub, 36, MSM_SUBMIT_CMD_BUF);
        le::put_u32(&mut sub, 36 + 12, 64);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_SUBMIT, 3, 0, &sub)).unwrap();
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
        let bound = st.active_bindings.get(&0x1000).expect("new BO must remain bound at 0x1000");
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
        assert_eq!(r.scanout_write_gen(), None);

        let queue_id = setup_shmem(&r, 1, 100, ram.phys) as u32;
        let iova = r.arena.vbo_base + 0x2000;
        let mut gem = vec![0u8; 24];
        le::put_u64(&mut gem, 0, iova);
        le::put_u64(&mut gem, 8, 4096);
        le::put_u32(&mut gem, 20, 7);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_NEW, 2, 0, &gem)).unwrap();
        r.create_blob(1, 300, gpu3d::BLOB_HOST3D_GUEST, 0, 7, 4096, &[Entry {
            addr: ram.phys + 8192,
            length: 4096,
            pad: 0,
        }])
            .unwrap();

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
        assert_eq!(cmds[0].2[0].id, r.arena.vbo_id);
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
        let iova = r.arena.vbo_base + 0x4000;
        let mut gem = vec![0u8; 24];
        le::put_u64(&mut gem, 0, iova);
        le::put_u64(&mut gem, 8, 4096);
        le::put_u32(&mut gem, 20, 9);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_NEW, 2, 0, &gem)).unwrap();
        r.create_blob(1, 400, gpu3d::BLOB_HOST3D_GUEST, 0, 9, 4096, &[Entry { addr: ram.phys, length: 4096, pad: 0 }])
            .unwrap();

        let mut sub = vec![0u8; 20 + 16 + 32];
        le::put_u32(&mut sub, 4, queue_id);
        le::put_u32(&mut sub, 8, 1);
        le::put_u32(&mut sub, 12, 1);
        le::put_u32(&mut sub, 16, 1);
        le::put_u32(&mut sub, 20 + 4, 400);
        le::put_u32(&mut sub, 36, MSM_SUBMIT_CMD_BUF);
        le::put_u32(&mut sub, 36 + 12, 32);
        r.submit(1, &mk_ccmd(MSM_CCMD_GEM_SUBMIT, 3, 0, &sub)).unwrap();
        r.submit_fence(1, 1, 99).unwrap();

        let vbo_id = r.arena.vbo_id;
        drop(r);

        let ops = &dev.state.lock().unwrap().ops;
        assert!(ops.iter().any(|op| matches!(op, DevOp::SyncCache(_, _, 4096, o) if (*o & KGSL_GPUMEM_CACHE_TO_GPU) != 0)));
        assert!(ops.iter().any(|op| matches!(op, DevOp::SyncCache(_, _, 4096, o) if (*o & KGSL_GPUMEM_CACHE_FROM_GPU) != 0)));
        let vbo_free_pos = ops.iter().position(|op| matches!(op, DevOp::FreeGpuobj(id) if *id == vbo_id)).unwrap();
        assert!(ops[vbo_free_pos + 1..].iter().any(|op| matches!(op, DevOp::FreeGpuobj(_))));
    }
}
