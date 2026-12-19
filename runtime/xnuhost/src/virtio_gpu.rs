// SPDX-License-Identifier: MIT
//! The virtio-gpu device (VirtIO 1.2, 5.7).
//!
//! 2D: the scanout the guest's display driver presents frames on (UniXNU-droidvm's DroidVMVirtioGpuDisplay.cpp under
//! IOMobileFramebufferLegacy); the first frame says the guest is up.
//!
//! 3D ([`create_3d`]): crosvm's DRM native context as UniXNU-droidvm's DroidVMVirtioGpu3D.cpp drives it -- capset 6,
//! CTX_CREATE, RESOURCE_CREATE_BLOB (HOST3D for a context's shmem, HOST3D_GUEST over guest pages), MAP_BLOB answered
//! with MAP_INFO_POOL and the offset in /arm-io/virtio-gpu drm-host-pool, SUBMIT_3D with per-ring fences (a fenced
//! command is returned when its fence retires). The renderer is behind gpu3d.rs's [`Gpu3d`] (drm2kgsl on KGSL). Its
//! control queue is served by a thread of its own: a 3D command never runs in a vCPU's trap handler, and a command
//! fenced on a context's ring is returned to the guest only when its fence retires (what crosvm does, and what
//! UniXNU-droidvm's DroidVMVirtioGpu3D.cpp waits for). Guest blobs can be the scanout (SET_SCANOUT_BLOB); the 2D
//! commands stay.
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use xh_core::thread::lock;

use xh_core::bytes::le;
use xh_core::pixels::{self, BGRX8, LIT_LEVEL, LIT_STEP, RGBA16F, VIRTIO_GPU_FORMAT_RGBA16F};
use xh_core::virtio::{self, Viov, Virtio};
use xh_core::{logi, time};

use crate::display::Frame;
use crate::gpu3d::{self, Entry, Gpu3d};

const CMD_GET_DISPLAY_INFO: u32 = 0x100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x101;
const CMD_RESOURCE_UNREF: u32 = 0x102;
const CMD_SET_SCANOUT: u32 = 0x103;
const CMD_RESOURCE_FLUSH: u32 = 0x104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x107;
const CMD_GET_CAPSET_INFO: u32 = 0x108;
const CMD_GET_CAPSET: u32 = 0x109;
const CMD_RESOURCE_CREATE_BLOB: u32 = 0x10c;
const CMD_SET_SCANOUT_BLOB: u32 = 0x10d;
const CMD_CTX_CREATE: u32 = 0x200;
const CMD_CTX_DESTROY: u32 = 0x201;
const CMD_CTX_ATTACH_RESOURCE: u32 = 0x202;
const CMD_CTX_DETACH_RESOURCE: u32 = 0x203;
const CMD_SUBMIT_3D: u32 = 0x207;
const CMD_RESOURCE_MAP_BLOB: u32 = 0x208;
const CMD_RESOURCE_UNMAP_BLOB: u32 = 0x209;
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_CAPSET_INFO: u32 = 0x1102;
const RESP_OK_CAPSET: u32 = 0x1103;
const RESP_OK_MAP_INFO: u32 = 0x1106;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_CONTEXT_ID: u32 = 0x1204;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

const FMT_BGRA: u32 = 1;
const FMT_BGRX: u32 = 2;
const FMT_ARGB: u32 = 3;
const FMT_XRGB: u32 = 4;
const FMT_RGBA: u32 = 67;
const FMT_XBGR: u32 = 68;
const FMT_ABGR: u32 = 121;
const FMT_RGBX: u32 = 134;
/// Half floats (R,G,B,A, linear extended sRGB): xnuhost's own code, include/xnuhost/pixels.h.
const FMT_RGBA16F: u32 = VIRTIO_GPU_FORMAT_RGBA16F;

const FLAG_FENCE: u32 = 1;
const FLAG_RING_IDX: u32 = 2;
const MAP_INFO_POOL: u32 = 1 << 31;
const F_VIRGL: u64 = 1 << 0;
const F_RESOURCE_BLOB: u64 = 1 << 3;
const F_CONTEXT_INIT: u64 = 1 << 4;
const F_CREATE_GUEST_HANDLE: u64 = 1 << 6;

const MAX_RES: usize = 64;
/// The guest display's MaxEntries (DroidVMVirtioGpu.h: 64 MiB in 4 KiB pages): a 2D surface of scattered 4 KiB pages
/// (1440x3120 has 4388)
const MAX_BACKING: u32 = 16384;
const MAX_CTX: usize = 128;
/// The guest's 3D blobs: DroidVMVirtioGpu3D.cpp MaxBlobEntries, (HugeRequest - sizeof(CreateBlob)) / sizeof(Entry) =
/// (1 MiB - 56) / 16, one entry a page of up to 256 MiB of scattered pages; the request is the 1 MiB `command` takes.
/// It was 16384 (the display's MaxEntries), and an 80 MiB blob of single pages (20480 entries: Unity2025Poster,
/// 2026-11-23 18:24) was refused. udmabufs() splits a blob into pieces of at most 1024 runs and 64 MiB.
const MAX_BLOB_ENTRIES: u32 = ((1 << 20) - 56) / 16;
/// gpu-blob-entries= (docs/switches.md): the most the device takes, MAX_BLOB_ENTRIES unless the config asks fewer (16384:
/// the size before 78c4b86).
static BLOB_ENTRIES: AtomicU32 = AtomicU32::new(MAX_BLOB_ENTRIES);

/// session.rs, once before the device starts.
pub fn set_blob_entries(n: u32) {
    BLOB_ENTRIES.store(n.min(MAX_BLOB_ENTRIES), Ordering::Relaxed);
}
/// The live blobs at most (C: an open-addressed table of 1 << 15 slots, three quarters full at most).
const MAX_BLOBS: usize = (1 << 15) / 4 * 3;
const WORKER_IOV: usize = 256;
const SLOW_WORKERS: usize = 2;
const HDR: usize = 24;

fn format_known(f: u32) -> bool {
    matches!(f, FMT_BGRA | FMT_BGRX | FMT_ARGB | FMT_XRGB | FMT_RGBA | FMT_XBGR | FMT_ABGR | FMT_RGBX | FMT_RGBA16F)
}

/// Bytes a pixel of a scanout format takes in guest memory.
fn format_bpp(f: u32) -> u32 {
    if f == FMT_RGBA16F {
        8
    } else {
        4
    }
}

/// The command header (struct virtio_gpu_ctrl_hdr, 24 bytes).
#[derive(Clone, Copy, Debug, Default)]
struct Hdr {
    kind: u32,
    flags: u32,
    fence: u64,
    ctx: u32,
    ring: u8,
    pad: [u8; 3],
}

impl Hdr {
    fn decode(b: &[u8]) -> Hdr {
        Hdr {
            kind: le::u32(b, 0),
            flags: le::u32(b, 4),
            fence: le::u64(b, 8),
            ctx: le::u32(b, 16),
            ring: b[20],
            pad: [b[21], b[22], b[23]],
        }
    }

    fn encode(&self, out: &mut [u8]) {
        out[0..4].copy_from_slice(&self.kind.to_le_bytes());
        out[4..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.fence.to_le_bytes());
        out[16..20].copy_from_slice(&self.ctx.to_le_bytes());
        out[20] = self.ring;
        out[21..24].copy_from_slice(&self.pad);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Rect {
    fn decode(b: &[u8]) -> Rect {
        Rect { x: le::u32(b, 0), y: le::u32(b, 4), w: le::u32(b, 8), h: le::u32(b, 12) }
    }

    fn ok(&self, w: u32, h: u32) -> bool {
        self.w != 0 && self.h != 0 && self.x <= w && self.y <= h && self.w <= w - self.x && self.h <= h - self.y
    }

    /// Clipped to a display of `w` x `h`.
    fn clip(&self, w: u32, h: u32) -> (u32, u32) {
        let cw = if self.x < w { self.w.min(w - self.x) } else { 0 };
        let ch = if self.y < h { self.h.min(h - self.y) } else { 0 };
        (cw, ch)
    }
}

/// True when `inner` lies completely inside `outer` (checked against u32 addition overflow).
fn rect_contained(inner: Rect, outer: Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x.checked_add(inner.w).is_some_and(|ix| outer.x.checked_add(outer.w).is_some_and(|ox| ix <= ox))
        && inner.y.checked_add(inner.h).is_some_and(|iy| outer.y.checked_add(outer.h).is_some_and(|oy| iy <= oy))
}

/// Guest memory `[pa, pa + len)` as bytes, when it is all RAM.
///
/// The guest does not change a buffer it gave the device until the device answers (virtio's contract); a guest that
/// does anyway only gets wrong pixels: no Rust invariant hangs on a byte's value.
fn guest<'a>(pa: u64, len: u64) -> Option<&'a [u8]> {
    let p = xh_core::hooks::ram(pa, len)?;
    // SAFETY: the hook says the whole range is mapped guest RAM, mapped for the process's life (see above).
    Some(unsafe { std::slice::from_raw_parts(p.as_ptr(), len as usize) })
}

/// Copies `out.len()` bytes at linear `offset` of guest segments into `out`.
fn segments_read(entries: &[Entry], mut offset: u64, out: &mut [u8]) -> bool {
    let mut at = 0;
    for e in entries {
        if at == out.len() {
            break;
        }
        let size = e.length as u64;
        if offset >= size {
            offset -= size;
            continue;
        }
        let n = (size - offset).min((out.len() - at) as u64);
        let Some(p) = guest(e.addr + offset, n) else { return false };
        out[at..at + n as usize].copy_from_slice(p);
        at += n as usize;
        offset = 0;
    }
    at == out.len()
}

/// Byte order of a format's pixel in guest memory -> B,G,R,X.
fn convert(to: &mut [u8], from: &[u8], format: u32, pixels: usize) {
    let (to, from) = (&mut to[..pixels * 4], &from[..pixels * 4]);
    match format {
        FMT_BGRA | FMT_BGRX => to.copy_from_slice(from),
        FMT_RGBA | FMT_RGBX => {
            for (t, f) in to.chunks_exact_mut(4).zip(from.chunks_exact(4)) {
                t.copy_from_slice(&[f[2], f[1], f[0], f[3]]);
            }
        }
        FMT_ARGB | FMT_XRGB => {
            for (t, f) in to.chunks_exact_mut(4).zip(from.chunks_exact(4)) {
                t.copy_from_slice(&[f[3], f[2], f[1], f[0]]);
            }
        }
        _ => {
            // ABGR, XBGR
            for (t, f) in to.chunks_exact_mut(4).zip(from.chunks_exact(4)) {
                t.copy_from_slice(&[f[1], f[2], f[3], f[0]]);
            }
        }
    }
}

/// A row of a scanout format's pixels into the display's (`dformat`). Half floats into half floats are copied; into
/// 8 bits they are encoded to sRGB and clamped (what is outside sRGB and above white is lost, as in the guest's own CPU
/// conversion); 8-bit pixels into half floats are decoded to linear light.
fn convert_to(to: &mut [u8], dformat: u32, from: &[u8], format: u32, n: usize) {
    if format == FMT_RGBA16F {
        if dformat == RGBA16F {
            to[..n * 8].copy_from_slice(&from[..n * 8]);
        } else {
            pixels::rgba16f_to_8(&mut to[..n * 4], &from[..n * 8], false);
        }
        return;
    }
    if dformat != RGBA16F {
        convert(to, from, format, n);
        return;
    }
    if format == FMT_BGRA || format == FMT_BGRX {
        pixels::bgrx8_to_rgba16f(&mut to[..n * 8], &from[..n * 4]);
        return;
    }
    let mut row = [0u8; 4 * 256]; // another byte order: through B,G,R,X, 256 pixels at a time
    let mut done = 0;
    while done < n {
        let k = (n - done).min(256);
        convert(&mut row, &from[done * 4..], format, k);
        pixels::bgrx8_to_rgba16f(&mut to[done * 8..(done + k) * 8], &row[..k * 4]);
        done += k;
    }
}

// ---- what the device needs of the rest of xnuhost ---------------------------------------------------------------------
/// The display helper's answer to a posted frame: every frame up to this seq is in its layer (or was given up on).
pub type Done = Arc<dyn Fn(u64) + Send + Sync>;

/// What the device needs of the machine: the display's frame and helper (display.rs), the session's ready rule and
/// where the boot framebuffer is. The unit tests put a fake one here.
pub trait Board: Send + Sync {
    /// xnuhost's shadow of the visible frame (None: none yet).
    fn frame(&self) -> Option<Frame>;
    /// The rectangle changed (already copied into the frame).
    fn flush(&self, x: u32, y: u32, w: u32, h: u32);
    /// The DRM back end: `write(view, rect)` copies the frame's rectangle straight into the panel's next buffer (`view`:
    /// B,G,R,X 8-bit, the frame's size), which is then put on the panel (display.rs scanout_write). Some(whether the
    /// copy went); None: no such buffer, the caller copies into the frame and calls flush.
    fn scanout_write(&self, _damage: [u32; 4], _write: &mut dyn FnMut(&Frame, [u32; 4]) -> bool) -> Option<bool> {
        None
    }
    /// Whether a helper that copies frames from guest RAM itself is connected and has the RAM.
    fn direct(&self) -> bool;
    /// Hands the helper a frame (display.rs post); false: not posted, the caller copies it.
    #[allow(clippy::too_many_arguments)]
    fn post(
        &self,
        entries: &[Entry],
        offset: u64,
        stride: u32,
        width: u32,
        height: u32,
        rect: [u32; 4],
        seq: u64,
        done: &Done,
    ) -> bool;
    /// A frame of the guest's own was shown (the session's ready rule; `lit`: it has content). True once the guest is
    /// ready, after which it need not be called again.
    fn guest_frame(&self, lit: bool) -> bool;
    /// The guest's boot framebuffer (boot_args video), 0 when it has none.
    fn boot_framebuffer(&self) -> u64;
}

/// xnuhost's own: display.rs, the session, the host-call vector's boot arguments.
struct Machine;

impl Board for Machine {
    fn frame(&self) -> Option<Frame> {
        crate::display::get()
    }
    fn flush(&self, x: u32, y: u32, w: u32, h: u32) {
        crate::display::flush(x, y, w, h)
    }
    fn direct(&self) -> bool {
        crate::display::direct()
    }
    fn scanout_write(&self, damage: [u32; 4], write: &mut dyn FnMut(&Frame, [u32; 4]) -> bool) -> Option<bool> {
        let [x, y, w, h] = damage;
        crate::display::scanout_write((x, y, w, h), &mut |view, (x, y, w, h)| write(view, [x, y, w, h]))
    }
    fn post(
        &self,
        e: &[Entry],
        offset: u64,
        stride: u32,
        width: u32,
        height: u32,
        r: [u32; 4],
        seq: u64,
        done: &Done,
    ) -> bool {
        crate::display::post(e, offset, stride, width, height, r, seq, done)
    }
    fn guest_frame(&self, lit: bool) -> bool {
        crate::session::guest_frame(lit)
    }
    fn boot_framebuffer(&self) -> u64 {
        crate::hostcalls::info().video[0]
    }
}

// ---- the device's state -----------------------------------------------------------------------------------------------
struct Resource {
    id: u32,
    format: u32,
    width: u32,
    height: u32,
    /// host copy, in the display's pixels (dformat: B,G,R,X 8-bit or R,G,B,A half floats)
    pixels: Vec<u8>,
    dformat: u32,
    dbpp: u32,
    backing: Vec<Entry>,
}

/// A blob resource. Guest blobs (GUEST: the display's surfaces; HOST3D_GUEST: a context's BOs) keep the guest's
/// segments, so a blob can be a scanout; HOST3D blobs (a context's shmem) are the renderer's alone.
struct Blob {
    mem: u32,
    size: u64,
    entries: Vec<Entry>,
    /// True when created by or attached to a non-fast (slow-lane) context, so RESOURCE_UNREF (ctx=0) must wait behind
    /// pending slow-lane commands instead of unbinding/freeing the BO out from under a queued SUBMIT_3D.
    slow_used: bool,
}

#[derive(Clone, Copy)]
struct Ctx {
    id: u32,
    /// that context's commands are the fast lane's (the render server's: "xnu:backboardd")
    fast: bool,
}

/// The scanout when it is a blob.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Scan {
    width: u32,
    height: u32,
    format: u32,
    stride: u32,
    offset: u32,
}

/// A flush of the blob scanout handed to the display helper: set by flush_blob, posted by work() once the command's
/// reply is held as the display's (ctx 0, which no context has), and answered when the helper has the frame.
#[derive(Clone, Copy)]
struct Post {
    blob: u32,
    rect: Rect,
    seq: u64,
    scan: Scan,
}

/// The copy of each scanout flush, one log line per 10 s while frames come: `display: 10 s: flushes N, copy mean X us
/// max Y us (Z MiB)` (also display.rs's DRM copy thread's, the same line), plus `display-damage:` for guest blob
/// flushes recorded via [`Self::note_damage`].
#[derive(Default)]
pub(crate) struct FlushNote {
    since: u64,
    n: u64,
    sum: u64,
    max: u64,
    total: u64,
    full: u64,
    partial: u64,
    invalid: u64,
}

impl FlushNote {
    /// One copy of `bytes` that took `took` us.
    pub(crate) fn note(&mut self, took: u64, bytes: u64) {
        let now = time::monotonic_ns() / 1000;
        self.record(now, now, took, bytes, None);
    }

    /// One guest-blob scanout copy over `[start_ns, end_ns]` (CLOCK_MONOTONIC ns), reusing those timestamps instead of
    /// reading the clock again and recording full/partial/invalid guest damage rectangles.
    pub(crate) fn note_damage(&mut self, start_ns: u64, end_ns: u64, bytes: u64, valid: bool, full: bool) {
        if start_ns == 0 || end_ns < start_ns {
            return;
        }
        let start_us = start_ns / 1000;
        let now = end_ns / 1000;
        let took = (end_ns - start_ns) / 1000;
        self.record(start_us, now, took, bytes, Some((valid, full)));
    }

    fn record(&mut self, start_us: u64, now: u64, took: u64, bytes: u64, damage: Option<(bool, bool)>) {
        if self.since == 0 {
            self.since = start_us;
        }
        self.n += 1;
        self.sum += took;
        self.total += bytes;
        self.max = self.max.max(took);
        if let Some((valid, full)) = damage {
            if !valid {
                self.invalid += 1;
            } else if full {
                self.full += 1;
            } else {
                self.partial += 1;
            }
        }
        if now >= self.since && now - self.since >= 10_000_000 {
            logi!(
                "display: {} s: flushes {}, copy mean {} us max {} us ({} MiB)",
                (now - self.since) / 1_000_000,
                self.n,
                self.sum / self.n,
                self.max,
                self.total >> 20
            );
            if damage.is_some() || self.full != 0 || self.partial != 0 || self.invalid != 0 {
                logi!(
                    "display-damage: mono_ms={} window_ms={} blob_full={} blob_partial={} blob_invalid_or_empty={}",
                    now / 1000,
                    (now - self.since) / 1000,
                    self.full,
                    self.partial,
                    self.invalid
                );
            }
            *self = FlushNote { since: now, ..FlushNote::default() };
        }
    }
}

const FAST_LANE_NICE: i32 = -5;
const FAST_LANE_UCLAMP_MIN: u32 = 384;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchedAttr {
    size: u32,
    policy: u32,
    flags: u64,
    nice: i32,
    priority: u32,
    runtime: u64,
    deadline: u64,
    period: u64,
    util_min: u32,
    util_max: u32,
}

const fn fast_lane_sched_attr() -> SchedAttr {
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20):
    // Keep SCHED_OTHER (never realtime) while applying CFS nice = -5 and uclamp.min = 384.
    SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        policy: 0,
        flags: 0x08 | 0x20,
        nice: FAST_LANE_NICE,
        priority: 0,
        runtime: 0,
        deadline: 0,
        period: 0,
        util_min: FAST_LANE_UCLAMP_MIN,
        util_max: 0,
    }
}

/// Non-realtime UI utilisation clamp (`uclamp.min = 384`, matching Samsung One UI Hyper `UCLAMP_MIN_BOOST` 350-400 so
/// copy threads land on fast mid/big cores without pinning them to 3.4 GHz / 95 C; keeping `SCHED_OTHER` and existing
/// nice/cgroup/namespace). Best-effort: silently ignored on hosts without uclamp (`ENOSYS`/`EINVAL`/`EPERM`).
fn apply_ui_uclamp() {
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_KEEP_PARAMS (0x10) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20)
    const FLAGS: u64 = 0x08 | 0x10 | 0x20;
    const UI_UCLAMP_MIN: u32 = 384;
    while crate::task::sched_setattr_uclamp(0, FLAGS, UI_UCLAMP_MIN, 0) != 0 && xh_core::sys::errno() == libc::EINTR {}
}

/// Gives the `virtio-gpu-f` fast-lane worker CFS `SCHED_OTHER` priority `nice = -5` plus `uclamp.min = 384`
/// (matching `input::reader_main` and One UI Hyper `UCLAMP_MIN_BOOST`, never realtime). Falls back to
/// [`apply_ui_uclamp`] on `EPERM`/`EACCES` (e.g. unprivileged test runs without `CAP_SYS_NICE`).
fn apply_fast_lane_priority() {
    let attr = fast_lane_sched_attr();
    loop {
        // SAFETY: `attr` is a complete `sched_attr` struct of `attr.size` bytes; pid 0 targets the calling thread.
        let rc = unsafe { libc::syscall(libc::SYS_sched_setattr, 0i32, &attr as *const SchedAttr, 0u32) };
        if rc == 0 {
            return;
        }
        let err = xh_core::sys::errno();
        if err == libc::EINTR {
            continue;
        }
        if err == libc::EPERM || err == libc::EACCES {
            apply_ui_uclamp();
        }
        return;
    }
}

/// Number of horizontal strips for large DRM scanout copies (`xh-drm-copy` + 3 persistent workers `xh-drm-cp1..3`).
const COPY_STRIPS: usize = 4;
const COPY_WORKERS: usize = COPY_STRIPS - 1;
/// Minimum rectangle dimensions to fan out across the 4-strip worker pool; smaller dirty rects stay single-threaded.
const PARALLEL_MIN_HEIGHT: u32 = 256;
const PARALLEL_MIN_PIXELS: u64 = 262_144;

/// Copies a horizontal strip `[y0..y1)` (relative to `rect.y`) of a raw-layout scanout (`FMT_BGRX`/`FMT_BGRA` ->
/// `BGRX8`, or `FMT_RGBA16F` -> `RGBA16F`) from `entries` into `strip_dst` with zero heap allocations.
///
/// `strip_dst` starts at destination row `rect.y + y0` (byte offset `(rect.y + y0) * d_stride`) and must cover at
/// least `(y1 - y0 - 1) * d_stride + (rect.x + rect.w) * bpp` bytes.
#[allow(clippy::too_many_arguments)]
fn copy_raw_strip(
    scan: &Scan,
    entries: &[Entry],
    rect: &Rect,
    y0: u32,
    y1: u32,
    d_width: u32,
    d_stride: u32,
    bpp: usize,
    strip_dst: &mut [u8],
) -> bool {
    if y0 >= y1 || rect.w == 0 {
        return true;
    }
    let strip_h = y1 - y0;
    let bpp_u64 = bpp as u64;
    let Some(row_bytes) = (rect.w as usize).checked_mul(bpp) else {
        return false;
    };
    let row_bytes_u64 = row_bytes as u64;

    // Full-width strip with matching layout and stride: copy all rows in one contiguous pass per guest segment,
    // including intermediate row padding and omitting the final row's trailing stride padding when `y1 == rect.h`
    // (which the guest blob may omit; Clysmic590/OneIOS-s25plus e5b1ccdc).
    if rect.x == 0 && rect.w == d_width && scan.stride == d_stride && (d_stride as u64) >= row_bytes_u64 {
        let Some(start) = ((rect.y as u64) + (y0 as u64))
            .checked_mul(scan.stride as u64)
            .and_then(|v| v.checked_add(scan.offset as u64))
        else {
            return false;
        };
        let bytes_opt = if y1 < rect.h {
            (strip_h as u64).checked_mul(scan.stride as u64)
        } else {
            (strip_h as u64 - 1).checked_mul(scan.stride as u64).and_then(|v| v.checked_add(row_bytes_u64))
        };
        let Some(bytes_u64) = bytes_opt else {
            return false;
        };
        let Ok(bytes) = usize::try_from(bytes_u64) else {
            return false;
        };
        let Some(dst) = strip_dst.get_mut(..bytes) else {
            return false;
        };
        return segments_read(entries, start, dst);
    }

    // General row-by-row raw path (e.g. scan.stride 5888 != d_stride 5760, or partial rect): seek `entries` once to
    // the starting segment of row `rect.y + y0`, then walk forward monotonically across rows `y0..y1`.
    let Some(first_at) = ((rect.y as u64) + (y0 as u64))
        .checked_mul(scan.stride as u64)
        .and_then(|v| v.checked_add(scan.offset as u64))
        .and_then(|v| v.checked_add(rect.x as u64 * bpp_u64))
    else {
        return false;
    };
    let mut seg = 0usize;
    let mut seg_start = 0u64;
    while seg < entries.len() {
        let Some(seg_end) = seg_start.checked_add(entries[seg].length as u64) else {
            return false;
        };
        if first_at < seg_end {
            break;
        }
        seg_start = seg_end;
        seg += 1;
    }

    let d_stride_usize = d_stride as usize;
    let Some(x_off) = (rect.x as usize).checked_mul(bpp) else {
        return false;
    };
    let scan_stride_u64 = scan.stride as u64;

    for row_idx in 0..strip_h {
        let Some(mut at) = (row_idx as u64).checked_mul(scan_stride_u64).and_then(|v| first_at.checked_add(v)) else {
            return false;
        };
        let mut left = row_bytes_u64;
        let Some(mut to) = (row_idx as usize).checked_mul(d_stride_usize).and_then(|v| v.checked_add(x_off)) else {
            return false;
        };
        if to.checked_add(row_bytes).is_none_or(|end| end > strip_dst.len()) {
            return false;
        }
        if at < seg_start {
            (seg, seg_start) = (0, 0);
        }
        while left > 0 {
            while seg < entries.len() {
                let Some(seg_end) = seg_start.checked_add(entries[seg].length as u64) else {
                    return false;
                };
                if at < seg_end {
                    break;
                }
                seg_start = seg_end;
                seg += 1;
            }
            if seg >= entries.len() {
                return false;
            }
            let inside = at - seg_start;
            let n = (entries[seg].length as u64 - inside).min(left);
            let Some(from) = guest(entries[seg].addr + inside, n) else {
                return false;
            };
            strip_dst[to..to + n as usize].copy_from_slice(from);
            to += n as usize;
            at += n;
            left -= n;
        }
    }
    true
}

#[derive(Clone, Copy)]
struct StripTask {
    entries_ptr: *const Entry,
    entries_len: usize,
    scan: Scan,
    rect: Rect,
    y0: u32,
    y1: u32,
    d_width: u32,
    d_stride: u32,
    dst_ptr: *mut u8,
    dst_len: usize,
}

// SAFETY: `StripTask` is dispatched only while the caller holds `CopyPool::call_lock` and blocks on `done_cv` until
// all workers finish; `entries_ptr..entries_len` is immutably borrowed for the entire dispatch and each strip holds a
// strictly disjoint writable slice carved from the caller's `Frame` via `split_at_mut`.
unsafe impl Send for StripTask {}

struct PoolState {
    gen: u64,
    tasks: [Option<StripTask>; COPY_WORKERS],
    remaining: usize,
    ok: bool,
}

struct PoolShared {
    mu: Mutex<PoolState>,
    start_cv: Condvar,
    done_cv: Condvar,
}

struct CopyPool {
    /// Serializes pool dispatches (already serialized by `d.drm_write` in production; protects concurrent unit tests).
    call_lock: Mutex<()>,
    workers: usize,
    shared: Arc<PoolShared>,
}

static COPY_POOL: OnceLock<CopyPool> = OnceLock::new();

/// Drains this CPU core's ARM64 write-combining buffer to the outer-shareable domain so non-coherent DMA consumers
/// (Qualcomm SDE DPU scanout) see every pixel written into `pgprot_writecombine` KMS dumb buffers before
/// `DRM_IOCTL_MODE_ATOMIC` flips the framebuffer.
#[inline]
fn wc_store_barrier() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Pure memory barrier with no stack or flag side effects.
    unsafe {
        std::arch::asm!("dsb oshst", options(nostack, preserves_flags));
    }
}

fn copy_worker_main(shared: Arc<PoolShared>, idx: usize) {
    apply_ui_uclamp();
    let mut seen_gen = 0u64;
    loop {
        let task = {
            let mut st = lock(&shared.mu);
            while st.gen == seen_gen {
                st = shared.start_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            seen_gen = st.gen;
            st.tasks[idx].take()
        };
        let Some(task) = task else { continue };
        struct FinishGuard<'a> {
            shared: &'a PoolShared,
            ok: bool,
        }
        impl Drop for FinishGuard<'_> {
            fn drop(&mut self) {
                let mut st = lock(&self.shared.mu);
                if !self.ok {
                    st.ok = false;
                }
                st.remaining -= 1;
                if st.remaining == 0 {
                    self.shared.done_cv.notify_one();
                }
            }
        }
        let mut guard = FinishGuard { shared: &shared, ok: false };
        // SAFETY: caller holds `call_lock` and blocks on `done_cv` until `remaining == 0`, keeping `entries` alive
        // and immutably borrowed for the duration of `copy_raw_strip`.
        let entries = unsafe { std::slice::from_raw_parts(task.entries_ptr, task.entries_len) };
        // SAFETY: `task.dst_ptr..task.dst_len` is a strictly disjoint writable slice carved via `split_at_mut` from
        // the caller's exclusively borrowed `Frame`, alive until `remaining` reaches 0.
        let strip_dst = unsafe { std::slice::from_raw_parts_mut(task.dst_ptr, task.dst_len) };
        guard.ok = copy_raw_strip(
            &task.scan,
            entries,
            &task.rect,
            task.y0,
            task.y1,
            task.d_width,
            task.d_stride,
            4,
            strip_dst,
        );
        // Drain this worker core's write-combining buffer before FinishGuard signals completion to `xh-drm-copy`.
        wc_store_barrier();
    }
}

fn copy_pool() -> &'static CopyPool {
    COPY_POOL.get_or_init(|| {
        let shared = Arc::new(PoolShared {
            mu: Mutex::new(PoolState { gen: 0, tasks: [None; COPY_WORKERS], remaining: 0, ok: true }),
            start_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut workers = 0usize;
        for idx in 0..COPY_WORKERS {
            let name = format!("xh-drm-cp{}", idx + 1);
            let s = shared.clone();
            if std::thread::Builder::new().name(name).spawn(move || copy_worker_main(s, idx)).is_ok() {
                workers += 1;
            } else {
                break;
            }
        }
        CopyPool { call_lock: Mutex::new(()), workers, shared }
    })
}

/// Initializes the DRM copy thread's non-realtime UI `uclamp.min` hint and spawns the persistent `xh-drm-cp1..3`
/// worker pool once before the first frame arrives.
pub(crate) fn drm_copy_init() {
    apply_ui_uclamp();
    let _ = copy_pool();
}

/// Parallel 4-strip copy for a large BGRX8 blob scanout rectangle. Returns `None` when parallel fan-out is not
/// applicable (no workers spawned or malformed narrow stride), so the caller falls back to single-threaded `rows_into`.
fn blob_rows_bgrx_parallel(scan: &Scan, entries: &[Entry], rect: &Rect, dst: &Frame) -> Option<bool> {
    let pool = copy_pool();
    if pool.workers == 0 || rect.h < (pool.workers + 1) as u32 {
        return None;
    }
    let stride = dst.stride as usize;
    let row_end_off = (rect.x as usize).checked_add(rect.w as usize)?.checked_mul(4)?;
    if stride < row_end_off {
        return None;
    }
    if entries.is_empty() {
        return Some(false);
    }

    let strips = pool.workers + 1;
    // Compute strictly disjoint row ranges and byte offsets `[start..end)` for every strip before waking workers.
    let mut bounds = [(0u32, 0u32, 0usize, 0usize); COPY_STRIPS];
    let mut prev_end = 0usize;
    for (i, slot) in bounds.iter_mut().enumerate().take(strips) {
        let y0 = (rect.h as usize * i / strips) as u32;
        let y1 = (rect.h as usize * (i + 1) / strips) as u32;
        debug_assert!(y0 < y1);
        let start_byte = (rect.y as usize).checked_add(y0 as usize)?.checked_mul(stride)?;
        let end_byte = if y1 < rect.h {
            (rect.y as usize).checked_add(y1 as usize)?.checked_mul(stride)?
        } else {
            (rect.y as usize).checked_add(y1 as usize - 1)?.checked_mul(stride)?.checked_add(row_end_off)?
        };
        assert!(start_byte >= prev_end && end_byte >= start_byte, "DRM copy strips must be strictly disjoint");
        prev_end = end_byte;
        *slot = (y0, y1, start_byte, end_byte);
    }

    // SAFETY: caller owns exclusive write access to `dst` (`d.drm_write` in production, exclusive frame in tests);
    // `split_at_mut` below partitions `px` into strictly disjoint strip slices before any worker runs.
    let px = unsafe { dst.bytes_mut() };
    if prev_end > px.len() {
        return Some(false);
    }

    let _call = lock(&pool.call_lock);

    let (y0_0, y1_0, s0, e0) = bounds[0];
    let (_, after_prefix) = px.split_at_mut(s0);
    let (strip0_dst, mut rest) = after_prefix.split_at_mut(e0 - s0);
    let mut cur_off = e0;

    let mut worker_tasks = [None; COPY_WORKERS];
    for w in 0..pool.workers {
        let (y0, y1, sb, eb) = bounds[w + 1];
        let skip = sb - cur_off;
        let (_, after_skip) = rest.split_at_mut(skip);
        let (strip_slice, tail) = after_skip.split_at_mut(eb - sb);
        rest = tail;
        cur_off = eb;
        worker_tasks[w] = Some(StripTask {
            entries_ptr: entries.as_ptr(),
            entries_len: entries.len(),
            scan: *scan,
            rect: *rect,
            y0,
            y1,
            d_width: dst.width,
            d_stride: dst.stride,
            dst_ptr: strip_slice.as_mut_ptr(),
            dst_len: strip_slice.len(),
        });
    }

    {
        let mut st = lock(&pool.shared.mu);
        debug_assert_eq!(st.remaining, 0);
        st.tasks = worker_tasks;
        st.remaining = pool.workers;
        st.ok = true;
        st.gen = st.gen.wrapping_add(1);
        pool.shared.start_cv.notify_all();
    }

    // Strip 0 runs directly on `xh-drm-copy` in parallel with `xh-drm-cp1..3`.
    let my_ok = copy_raw_strip(scan, entries, rect, y0_0, y1_0, dst.width, dst.stride, 4, strip0_dst);
    // Drain strip 0's write-combining stores on this core before returning to KMS atomic commit.
    wc_store_barrier();

    let workers_ok = {
        let mut st = lock(&pool.shared.mu);
        while st.remaining > 0 {
            st = pool.shared.done_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.ok
    };

    Some(my_ok && workers_ok)
}

/// A B,G,R,X/A blob scanout's rectangle `r` (x, y, w, h) from the guest's pages (`entries`; rows of `stride` bytes
/// from byte `offset`; the scanout `width` x `height`) into `dst` (B,G,R,X 8-bit) at the same coordinates, clipped to
/// both. For display.rs's DRM copy thread: fans out large rectangles across the persistent 4-strip copy pool
/// (`xh-drm-copy` + `xh-drm-cp1..3`), and stays single-threaded for small dirty rects. False: a segment is not guest
/// RAM, or the blob is shorter than the rows.
pub(crate) fn blob_rows_bgrx(
    entries: &[Entry],
    offset: u64,
    stride: u32,
    (width, height): (u32, u32),
    r: [u32; 4],
    dst: &Frame,
) -> bool {
    let Ok(offset) = u32::try_from(offset) else { return false };
    let scan = Scan { width, height, format: FMT_BGRX, stride, offset };
    let rect = Rect { x: r[0], y: r[1], w: r[2], h: r[3] };
    let (w, h) = rect.clip(width.min(dst.width), height.min(dst.height));
    if w == 0 || h == 0 {
        return true;
    }
    let clipped = Rect { x: rect.x, y: rect.y, w, h };
    if h >= PARALLEL_MIN_HEIGHT && w as u64 * h as u64 >= PARALLEL_MIN_PIXELS {
        if let Some(ok) = blob_rows_bgrx_parallel(&scan, entries, &clipped, dst) {
            return ok;
        }
    }
    Gpu::rows_into(&scan, entries, &clipped, dst, BGRX8) == RESP_OK_NODATA
}

/// What the command lanes share (C: everything `cmd` guards).
struct Core {
    res: Vec<Resource>,
    scanout_resource: u32,
    scanout2_resource: u32,
    last_primary_flush_ns: u64,
    last_secondary_flush_ns: u64,
    active_scanout: u8,
    first_frame: bool,
    /// 3D: the blobs (None: the 2D device)
    blobs: Option<HashMap<u32, Blob>>,
    /// Blob resource IDs currently being created outside `self.core` (`work_concurrent`).
    creating_blobs: HashSet<u32>,
    ctx: Vec<Ctx>,
    // The blobs the host holds (2026-11-13): bytes of the live ones, made and unref'd since the start, and the last
    // line's figures (blob_note).
    blob_bytes: u64,
    blobs_made: u64,
    blobs_unref: u64,
    blob_note_us: u64,
    noted_made: u64,
    noted_unref: u64,
    scan: Scan,
    scan2: Scan,
    post: Option<Post>,
    display_seq: u64,
    last_posted_blob: u32,
    last_posted_rect: Rect,
    last_posted_gen: u64,
    last_posted_ns: u64,
    last_posted_direct: bool,
    elided_flushes: u64,
    elided_since_ns: u64,
    flush_note: FlushNote,
    /// a command's bytes (whole words: drm2kgsl reads the stream as words in place) and its response, kept
    req: Vec<u32>,
    resp: Vec<u8>,
    row: Vec<u8>,
}

/// A fenced command whose chain goes back to the guest when its context's ring passes the fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    head: u16,
    written: u32,
    ctx: u32,
    ring: u32,
    fence: u64,
    gen: u64,
}

#[derive(Default)]
struct ContextFences {
    next_order: u64,
    rings: HashMap<u32, Vec<(u64, Pending)>>,
}

#[derive(Default)]
struct RetiredFences {
    first: Option<Pending>,
    rest: Vec<Pending>,
}

impl RetiredFences {
    fn push(&mut self, p: Pending) {
        if self.first.is_none() {
            self.first = Some(p);
        } else {
            self.rest.push(p);
        }
    }

    fn into_pending(self) -> impl Iterator<Item = Pending> {
        self.first.into_iter().chain(self.rest)
    }
}

/// Pending fenced commands indexed by `(ctx, ring)` with per-context ordering for cross-ring teardown.
#[derive(Default)]
struct PendingFences {
    contexts: HashMap<u32, ContextFences>,
}

impl PendingFences {
    fn push(&mut self, p: Pending) {
        let ctx = self.contexts.entry(p.ctx).or_default();
        let order = ctx.next_order;
        ctx.next_order += 1;
        ctx.rings.entry(p.ring).or_default().push((order, p));
    }

    fn take_completed(&mut self, ctx: u32, ring: Option<u32>, fence: u64) -> RetiredFences {
        let mut done = RetiredFences::default();
        if let Some(ring) = ring {
            let Some(ctx_fences) = self.contexts.get_mut(&ctx) else {
                return done;
            };
            let empty_ring = if let Some(list) = ctx_fences.rings.get_mut(&ring) {
                list.retain(|&(_, p)| {
                    if p.fence <= fence {
                        done.push(p);
                        false
                    } else {
                        true
                    }
                });
                list.is_empty()
            } else {
                false
            };
            if empty_ring {
                ctx_fences.rings.remove(&ring);
                if ctx_fences.rings.is_empty() {
                    self.contexts.remove(&ctx);
                }
            }
            return done;
        }
        let Some(ctx_fences) = self.contexts.remove(&ctx) else {
            return done;
        };
        let mut all: Vec<(u64, Pending)> = ctx_fences.rings.into_values().flatten().collect();
        all.sort_unstable_by_key(|&(order, _)| order);
        for (_, p) in all {
            done.push(p);
        }
        done
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }

    fn clear(&mut self) {
        self.contexts.clear();
    }
}

struct FastJob {
    seq: u64,
    slow_before: u64,
    head: u16,
    gen: u64,
    #[allow(dead_code)]
    ctx: u32,
    #[allow(dead_code)]
    kind: u32,
    created_res: Option<u32>,
    iov: Vec<Viov>,
}

struct SlowJob {
    seq: u64,
    after_fast: u64,
    head: u16,
    gen: u64,
    ctx: u32,
    kind: u32,
    created_res: Option<u32>,
    target_res: Option<u32>,
    iov: Vec<Viov>,
}

/// The pending fences and the lanes' bookkeeping (C: `pl`).
#[derive(Default)]
struct Lanes {
    fences: PendingFences,
    kicks: u64,
    served: u64,
    reset_requested: bool,
    fast_waiting: u32,
    /// Active fast-lane wait for a slow-lane resource (`fast_wait_res == 0` falls back to `fast_wait_before`).
    /// `slow_worker` hands `fast_waiting += 1` back atomically under `lanes` the moment the target resource is
    /// created (or `all_slow_before_done(fast_wait_before)`), preventing `slow_worker` from popping the next
    /// non-concurrent slow command ahead of `worker()` / `fast_worker()`.
    fast_wait_active: bool,
    fast_wait_res: u32,
    fast_wait_before: u64,
    fast: VecDeque<FastJob>,
    fast_queued: u64,
    fast_done: u64,
    fast_active: bool,
    fast_active_res: Option<(u64, u32)>,
    slow: VecDeque<SlowJob>,
    active_slow: Vec<(u64, u32, Option<u32>)>,
    slow_queued: u64,
    slow_done: u64,
}

impl Lanes {
    fn can_pick(&self, idx: usize, concurrent_backend: bool) -> bool {
        if !concurrent_backend {
            return idx == 0 && self.active_slow.is_empty() && self.fast_waiting == 0;
        }
        let job = &self.slow[idx];
        if job.after_fast > self.fast_done {
            return false;
        }
        if !is_concurrent_cmd(job.kind) && self.fast_waiting != 0 {
            return false;
        }
        if job.ctx == 0 {
            return idx == 0 && self.active_slow.iter().all(|&(s, _, _)| s > job.seq);
        }
        if self.slow.iter().take(idx).any(|prev| prev.ctx == 0)
            || self.active_slow.iter().any(|&(s, c, _)| c == 0 && s < job.seq)
        {
            return false;
        }
        if self.active_slow.iter().any(|&(_, c, _)| c == job.ctx)
            || self.slow.iter().take(idx).any(|prev| prev.ctx == job.ctx)
        {
            return false;
        }
        if matches!(job.kind, CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE) {
            if let Some(res) = job.target_res {
                if self.active_slow.iter().any(|&(s, _, cr)| s < job.seq && cr == Some(res))
                    || self.slow.iter().take(idx).any(|prev| prev.created_res == Some(res))
                {
                    return false;
                }
            }
        }
        true
    }

    fn pick_slow_job(&mut self, concurrent_backend: bool) -> Option<SlowJob> {
        let mut picked = None;
        if concurrent_backend && self.fast_wait_active && self.fast_wait_res != 0 {
            let target_ctx = self
                .slow
                .iter()
                .find(|j| j.created_res == Some(self.fast_wait_res))
                .map(|j| j.ctx)
                .or_else(|| {
                    self.active_slow
                        .iter()
                        .find(|&&(_, _, cr)| cr == Some(self.fast_wait_res))
                        .map(|&(_, c, _)| c)
                })
                .filter(|&c| c != 0);
            if let Some(tctx) = target_ctx {
                picked = (0..self.slow.len()).find(|&idx| self.slow[idx].ctx == tctx && self.can_pick(idx, true));
                if picked.is_none() && self.active_slow.iter().any(|&(_, c, _)| c == tctx) {
                    // Hold other slow workers idle while `tctx` is actively running so unrelated contexts do not
                    // contend on KGSL's SMMU pagetable lock ahead of `fast_wait_res`.
                    return None;
                }
            }
        }
        let idx = picked.or_else(|| (0..self.slow.len()).find(|&idx| self.can_pick(idx, concurrent_backend)))?;
        let job = self.slow.remove(idx)?;
        self.active_slow.push((job.seq, job.ctx, job.created_res));
        Some(job)
    }

    fn all_slow_before_done(&self, before: u64) -> bool {
        self.slow.iter().all(|j| j.seq > before) && self.active_slow.iter().all(|&(s, _, _)| s > before)
    }

    fn is_idle(&self) -> bool {
        self.served == self.kicks && self.fast_done == self.fast_queued && self.slow_done == self.slow_queued
    }

    fn finish_slow(&mut self, current: bool, created_res: Option<u32>) -> bool {
        self.slow_done += 1;
        if self.fast_wait_active
            && ((self.fast_wait_res != 0 && current && created_res == Some(self.fast_wait_res))
                || self.all_slow_before_done(self.fast_wait_before))
        {
            self.fast_wait_active = false;
            self.fast_wait_res = 0;
            self.fast_waiting += 1;
            true
        } else {
            false
        }
    }
}

/// The virtio-gpu device.
pub struct Gpu {
    width: u32,
    height: u32,
    secondary: Option<(u32, u32)>,
    primary_is_cover: bool,
    b: Option<Box<dyn Gpu3d>>,
    board: Arc<dyn Board>,
    /// Read-locked by concurrent 3D commands (`work_concurrent`); write-locked before `core` on teardown.
    /// Strict lock order: `submit_gate -> core -> lanes`.
    submit_gate: RwLock<()>,
    core: Mutex<Core>,
    lanes: Mutex<Lanes>,
    idle: Condvar,
    fast_cv: Condvar,
    fast_wait_cv: Condvar,
    slow_cv: Condvar,
    /// bumped at every device reset, under the device's lock
    gen: AtomicU64,
    /// set by [`shutdown`] so fast/slow worker threads stop accepting commands, tear down contexts, and exit cleanly
    stopping: AtomicBool,
    /// eventfd: the control queue was kicked (written from the trap handler)
    wake: Option<OwnedFd>,
    dev: OnceLock<Weak<Virtio<Gpu>>>,
    done: OnceLock<Done>,
}

/// The board's virtio-gpu device.
pub type GpuDev = Arc<Virtio<Gpu>>;

static HALF_SAID: AtomicU32 = AtomicU32::new(0);
/// RESOURCE_CREATE_BLOBs refused as INVALID_PARAMETER (create_blob's line).
static BLOB_REFUSED: AtomicU32 = AtomicU32::new(0);

struct CreateBlobSpec {
    res: u32,
    mem: u32,
    flags: u32,
    n: u32,
    blob_id: u64,
    size: u64,
    guest_mem: bool,
    host: bool,
}

/// Logs rare details for a refused `CMD_RESOURCE_CREATE_BLOB` (first 32, then every 1024th) and returns
/// `RESP_ERR_INVALID_PARAMETER`.
fn refuse_blob(spec: &CreateBlobSpec, ctx: u32, why: std::fmt::Arguments) -> u32 {
    let k = BLOB_REFUSED.fetch_add(1, Ordering::Relaxed);
    if k < 32 || k % 1024 == 0 {
        logi!(
            "virtio-gpu: blob {} of context {} refused ({} so far): mem {} flags {:#x}, {} bytes, {} entries: {}",
            spec.res,
            ctx,
            k + 1,
            spec.mem,
            spec.flags,
            spec.size,
            spec.n,
            why
        );
    }
    RESP_ERR_INVALID_PARAMETER
}

fn is_concurrent_cmd(kind: u32) -> bool {
    matches!(
        kind,
        CMD_SUBMIT_3D
            | CMD_RESOURCE_CREATE_BLOB
            | CMD_CTX_ATTACH_RESOURCE
            | CMD_CTX_DETACH_RESOURCE
            | CMD_RESOURCE_UNREF
            | CMD_CTX_DESTROY
    )
}

/// A view of `v`'s bytes.
fn words_as_bytes(v: &mut [u32]) -> &mut [u8] {
    // SAFETY: u32 and u8 have no invalid values; the byte view covers exactly the words' memory, borrowed mutably.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast(), v.len() * 4) }
}

impl Core {
    fn find(&self, id: u32) -> Option<usize> {
        if id == 0 {
            return None;
        }
        self.res.iter().position(|r| r.id == id)
    }

    fn blob(&self, id: u32) -> Option<&Blob> {
        self.blobs.as_ref()?.get(&id)
    }

    fn ctx_find(&self, id: u32) -> Option<usize> {
        if id == 0 {
            return None;
        }
        self.ctx.iter().position(|c| c.id == id)
    }

    fn blob_del(&mut self, id: u32) {
        if let Some(b) = self.blobs.as_mut().and_then(|t| t.remove(&id)) {
            self.blob_bytes -= b.size;
        }
    }

    /// The blobs the host holds, one line per 10 s while they change: `gpu: 10 s: host blobs N (M MiB), made +A unref'd
    /// +B, refused R` (R: the CREATE_BLOBs refused since the start; the first 32 each have a `virtio-gpu: blob ...
    /// refused` line naming the check). Against the guest's `oneios-gpu-memory` live count (and the sum of its own and
    /// wired MiB): the host holding more than the guest has live is blobs the guest released and the host kept; the same
    /// is the guest's own holding.
    fn blob_note(&mut self) {
        let now = time::monotonic_ns() / 1000;
        if self.blob_note_us == 0 {
            self.blob_note_us = now;
        }
        if now - self.blob_note_us < 10_000_000 {
            return;
        }
        if self.blobs_made != self.noted_made || self.blobs_unref != self.noted_unref {
            logi!(
                "gpu: {} s: host blobs {} ({} MiB), made +{} unref'd +{}, refused {}",
                (now - self.blob_note_us) / 1_000_000,
                self.blobs.as_ref().map_or(0, |t| t.len()),
                self.blob_bytes >> 20,
                self.blobs_made - self.noted_made,
                self.blobs_unref - self.noted_unref,
                BLOB_REFUSED.load(Ordering::Relaxed)
            );
        }
        self.blob_note_us = now;
        self.noted_made = self.blobs_made;
        self.noted_unref = self.blobs_unref;
    }

    /// The copy of each scanout flush, one log line per 10 s while frames come: `display: 10 s: flushes N, copy mean X
    /// us max Y us (Z MiB)` and `display-damage:` (full/partial/invalid guest damage counts). The device's one thread
    /// does it, so the guest's next commands (a frame's submissions, its blobs) wait behind it.
    fn flush_note_damage(&mut self, start_ns: u64, end_ns: u64, bytes: u64, valid: bool, full: bool) {
        self.flush_note.note_damage(start_ns, end_ns, bytes, valid, full);
    }
}

impl Gpu {
    fn dev(&self) -> Option<Arc<Virtio<Gpu>>> {
        self.dev.get()?.upgrade()
    }

    /// The display's pixels (display-format=): what a resource's host copy and a blob's flush are written in.
    fn display_format(&self) -> u32 {
        // 0: a display made before formats (B,G,R,X)
        self.board.frame().map_or(BGRX8, |d| if d.format != 0 { d.format } else { BGRX8 })
    }

    // ---- the ready rule ---------------------------------------------------------------------------------------------
    /// xh_pixels_lit of a B,G,R,X (or B,G,R,A) blob scanout read where it lies, in the guest's pages: a frame the
    /// display helper copies itself (the direct path) never reaches the display's own buffer, so that buffer cannot say
    /// whether it is lit. Before this, every session with direct frames read the stale buffer as black and
    /// session/ready waited the whole ready-content-wait (out/session-logs/2026-11-22/kbd-debug: the first frame at
    /// 4768.157 s, ready at 4888.240 s, "no frame with content in 120 s" while the helper showed iOS's frames). The same
    /// grid and level as pixels::lit.
    fn blob_lit(scan: &Scan, entries: &[Entry]) -> bool {
        let (w, h) = (scan.width, scan.height);
        let x0 = if w >= LIT_STEP { LIT_STEP / 2 } else { w / 2 };
        let y0 = if h >= LIT_STEP { LIT_STEP / 2 } else { h / 2 };
        let (mut seg, mut seg_start) = (0usize, 0u64); // the blob offset at which entries[seg] begins
        for y in (y0..h).step_by(LIT_STEP as usize) {
            for x in (x0..w).step_by(LIT_STEP as usize) {
                // rising: the segments walked once
                let at = scan.offset as u64 + y as u64 * scan.stride as u64 + x as u64 * 4;
                while seg < entries.len() && at >= seg_start + entries[seg].length as u64 {
                    seg_start += entries[seg].length as u64;
                    seg += 1;
                }
                if seg >= entries.len() {
                    return false;
                }
                if at + 4 > seg_start + entries[seg].length as u64 {
                    continue; // a pixel split between segments
                }
                if let Some(p) = guest(entries[seg].addr + (at - seg_start), 4) {
                    if p[0] > LIT_LEVEL || p[1] > LIT_LEVEL || p[2] > LIT_LEVEL {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The guest's display driver also scans out the boot framebuffer itself (DroidVMVirtioGpuDisplay.cpp's `boot`
    /// resource: the kernel console until the compositor's first frame, and later whenever a blank or CPU-copied frame
    /// was drawn there). That picture is shown like any other, but it is the console's. A frame of a surface of the
    /// guest's own goes to the session's ready rule (ready.rs) with whether the display's frame now shows anything:
    /// backboardd's first frames are black, and the guest is ready (session/ready) at the first that is not
    /// (2026-11-15). Called before the frame is posted to the display helper, so that session/ready is there when the
    /// helper sees the frame. `first_frame` stops the calls once the rule has said yes.
    fn frame_shown(&self, c: &mut Core, entries: &[Entry], direct: bool) {
        let boot = self.board.boot_framebuffer();
        if c.first_frame || (!entries.is_empty() && boot != 0 && entries[0].addr == boot) {
            return;
        }
        let lit = if direct { Gpu::blob_lit(&c.scan, entries) } else { self.board.frame().is_some_and(|d| d.lit()) };
        if self.board.guest_frame(lit) {
            c.first_frame = true;
        }
    }

    // ---- flushes ---------------------------------------------------------------------------------------------------
    /// The rows of a blob scanout's rectangle (clipped to the display) into xnuhost's frame, then the helper is told.
    /// B,G,R,X/A (the guest's display driver's format) goes straight from the guest's pages into the frame.
    fn flush_copy(&self, c: &mut Core, entries: &[Entry], rect: &Rect) -> u32 {
        let Some(d) = self.board.frame() else { return RESP_OK_NODATA };
        let same = c.scan.format == FMT_BGRX || c.scan.format == FMT_BGRA;
        // SAFETY: the device's lanes (one at a time, under `core`) are the frame's only writer.
        let px = unsafe { d.bytes_mut() };
        let mut row = std::mem::take(&mut c.row);
        row.resize(rect.w as usize * 4 + 4, 0);
        let mut status = RESP_OK_NODATA;
        for y in 0..rect.h {
            let to = (rect.y + y) as usize * d.stride as usize + rect.x as usize * 4;
            let n = rect.w as usize * 4;
            let at = c.scan.offset as u64 + (rect.y + y) as u64 * c.scan.stride as u64 + rect.x as u64 * 4;
            let into = if same { &mut px[to..to + n] } else { &mut row[..n] };
            if !segments_read(entries, at, into) {
                status = RESP_ERR_INVALID_PARAMETER;
                break;
            }
            if !same {
                convert(&mut px[to..to + n], &row, c.scan.format, rect.w as usize);
            }
        }
        c.row = row;
        if status == RESP_OK_NODATA && rect.w != 0 && rect.h != 0 {
            self.board.flush(rect.x, rect.y, rect.w, rect.h);
        }
        status
    }

    const DUAL_SCANOUT_STALE_NS: u64 = 500_000_000;

    pub(crate) fn should_present_dual_scanout(
        is_primary: bool,
        want_primary: bool,
        now_ns: u64,
        last_primary_ns: u64,
        last_secondary_ns: u64,
    ) -> bool {
        if is_primary == want_primary {
            return true;
        }
        let preferred_last = if want_primary { last_primary_ns } else { last_secondary_ns };
        preferred_last == 0 || now_ns.saturating_sub(preferred_last) >= Self::DUAL_SCANOUT_STALE_NS
    }

    /// RESOURCE_FLUSH of a blob: when it is the scanout (SET_SCANOUT_BLOB), its rows go from the guest's pages to the
    /// display: handed to a helper that copies them itself (work() posts it), else copied here.
    fn flush_blob(&self, c: &mut Core, id: u32, rect: &Rect) -> u32 {
        let Some(d) = self.board.frame() else { return RESP_OK_NODATA };
        let is_primary = id == c.scanout_resource && c.scan.width != 0;
        let is_secondary = !is_primary && self.secondary.is_some() && id == c.scanout2_resource && c.scan2.width != 0;
        if !is_primary && !is_secondary {
            return RESP_OK_NODATA;
        }
        let scan = if is_primary { c.scan } else { c.scan2 };
        if self.secondary.is_some() {
            let now_ns = time::monotonic_ns();
            if is_primary {
                c.last_primary_flush_ns = now_ns;
            } else {
                c.last_secondary_flush_ns = now_ns;
            }
            let want_primary = crate::display::is_folded() == self.primary_is_cover;
            if !Self::should_present_dual_scanout(
                is_primary,
                want_primary,
                now_ns,
                c.last_primary_flush_ns,
                c.last_secondary_flush_ns,
            ) {
                return RESP_OK_NODATA;
            }
            let scanout_idx = if is_primary { 0 } else { 1 };
            if c.active_scanout != scanout_idx {
                c.active_scanout = scanout_idx;
                let why = if is_primary == want_primary { "preferred" } else { "fallback" };
                logi!("display: dual scanout active -> scanout{} ({}x{}, {})", scanout_idx, scan.width, scan.height, why);
            }
        }
        if !rect.ok(scan.width, scan.height) {
            return RESP_ERR_INVALID_PARAMETER;
        }
        let (clip_w, clip_h) = if self.secondary.is_some() { (scan.width, scan.height) } else { (d.width, d.height) };
        let (w, hgt) = rect.clip(clip_w, clip_h);
        if w == 0 || hgt == 0 {
            return RESP_OK_NODATA;
        }
        let entries = std::mem::take(&mut c.blobs.as_mut().unwrap().get_mut(&id).unwrap().entries);
        let saved_scan = c.scan;
        c.scan = scan;
        let status = self.flush_blob_rows(c, &d, &entries, id, rect, w, hgt);
        c.scan = saved_scan;
        c.blobs.as_mut().unwrap().get_mut(&id).unwrap().entries = entries;
        status
    }

    #[allow(clippy::too_many_arguments)]
    fn flush_blob_rows(
        &self,
        c: &mut Core,
        d: &Frame,
        entries: &[Entry],
        id: u32,
        rect: &Rect,
        w: u32,
        hgt: u32,
    ) -> u32 {
        let start_ns = time::monotonic_ns();
        let clipped = Rect { x: rect.x, y: rect.y, w, h: hgt };
        let is_bgr_3d = self.b.is_some() && (c.scan.format == FMT_BGRX || c.scan.format == FMT_BGRA);
        let direct_bgr = is_bgr_3d && self.board.direct();
        let scanout_gen = self.b.as_deref().and_then(|b| b.scanout_write_gen()).filter(|&g| g > 0);
        if let Some(gen) = scanout_gen.filter(|_| is_bgr_3d) {
            if id == c.last_posted_blob
                && gen == c.last_posted_gen
                && direct_bgr == c.last_posted_direct
                && rect_contained(clipped, c.last_posted_rect)
                && start_ns.saturating_sub(c.last_posted_ns) < 250_000_000
            {
                c.elided_flushes += 1;
                if c.elided_since_ns == 0 {
                    c.elided_since_ns = start_ns;
                } else if start_ns.saturating_sub(c.elided_since_ns) >= 10_000_000_000 {
                    logi!("display: 10 s: {} unchanged no-GPU scanout flushes elided", c.elided_flushes);
                    c.elided_flushes = 0;
                    c.elided_since_ns = start_ns;
                }
                return RESP_OK_NODATA;
            }
            c.last_posted_blob = id;
            c.last_posted_rect = clipped;
            c.last_posted_gen = gen;
            c.last_posted_ns = start_ns;
            c.last_posted_direct = direct_bgr;
        } else {
            c.last_posted_blob = 0;
        }
        crate::frame_path::flush(start_ns / 1000);
        if direct_bgr {
            c.display_seq += 1;
            c.post = Some(Post { blob: id, rect: clipped, seq: c.display_seq, scan: c.scan });
            self.frame_shown(c, entries, true);
            return RESP_OK_NODATA;
        }
        let full = rect.x == 0 && rect.y == 0 && w == d.width && hgt == d.height;
        let gbpp = format_bpp(c.scan.format) as u64;
        // The DRM back end: the rows go straight into the panel's next buffer (one copy a frame, not two: until
        // 2026-11-28 into xnuhost's frame, then from it into the buffer, and the flush waited for the flip before it).
        // The rectangle copied is the damage plus what that buffer missed; clipped to the scanout.
        let scan = c.scan;
        let mut copied = 0u64;
        let mut status = RESP_OK_NODATA;
        let drm = self.board.scanout_write([rect.x, rect.y, w, hgt], &mut |view, [x, y, rw, rh]| {
            let r = Rect { x, y, w: rw, h: rh };
            let (rw, rh) = r.clip(scan.width.min(view.width), scan.height.min(view.height));
            if rw == 0 || rh == 0 {
                return true;
            }
            copied = rw as u64 * rh as u64 * gbpp;
            status = Gpu::rows_into(&scan, entries, &Rect { x, y, w: rw, h: rh }, view, BGRX8);
            status == RESP_OK_NODATA
        });
        if let Some(drm_ok) = drm {
            let end_ns = time::monotonic_ns();
            let ok = drm_ok && status == RESP_OK_NODATA;
            c.flush_note_damage(start_ns, end_ns, copied, ok && w != 0 && hgt != 0, full);
            if ok {
                self.frame_shown(c, entries, true); // xnuhost's frame was not written: the guest's pages say
            } else {
                c.last_posted_blob = 0;
            }
            return status;
        }
        let status = Gpu::rows_into(&c.scan, entries, &clipped, d, self.display_format());
        let end_ns = time::monotonic_ns();
        c.flush_note_damage(
            start_ns,
            end_ns,
            w as u64 * hgt as u64 * gbpp,
            status == RESP_OK_NODATA && w != 0 && hgt != 0,
            full,
        );
        if status == RESP_OK_NODATA {
            self.frame_shown(c, entries, false); // first: session/ready before the helper is told of the frame
            self.board.flush(rect.x, rect.y, w, hgt);
        } else {
            c.last_posted_blob = 0;
        }
        status
    }

    /// The rows of a blob scanout's rectangle `rect` (inside the scanout and `d`) from the guest's pages into `d`, in
    /// `dformat`, the blob's segments walked once for the whole rectangle: rows lie at rising offsets. (Each row used to
    /// be read into a buffer of its own, the segment list searched from its start for every row: 3120 rows of a
    /// 1440x3120 frame over about 1100 segments of 16 KiB pages.) A half-float scanout is 8 bytes a pixel in the guest.
    fn rows_into(scan: &Scan, entries: &[Entry], rect: &Rect, d: &Frame, dformat: u32) -> u32 {
        let (w, hgt) = (rect.w, rect.h);
        if w == 0 || hgt == 0 {
            return RESP_OK_NODATA;
        }
        let gbpp = format_bpp(scan.format) as u64;
        let dbpp = pixels::bpp(dformat) as usize;
        // SAFETY: the device's lanes (one at a time, under `core`) are the frame's only writer; a DRM buffer's view is
        // written only by the writer display.rs gave it to.
        let px = unsafe { d.bytes_mut() };
        // The same layout in the guest and in `d` (half floats into half floats, B,G,R,X/A into B,G,R,X): a row is its
        // bytes, copied segment by segment, a pixel split between two segments too (no carry, no conversion call per
        // segment; YMGPwcca/OneiOS 8be9ec18). Every other pair goes through convert_to.
        let raw = (scan.format == FMT_RGBA16F && dformat == RGBA16F)
            || ((scan.format == FMT_BGRX || scan.format == FMT_BGRA) && dformat == BGRX8);
        if raw {
            let Some(start_byte) = (rect.y as usize).checked_mul(d.stride as usize) else {
                return RESP_ERR_INVALID_PARAMETER;
            };
            let Some(strip_dst) = px.get_mut(start_byte..) else {
                return RESP_ERR_INVALID_PARAMETER;
            };
            let ok = copy_raw_strip(scan, entries, rect, 0, hgt, d.width, d.stride, dbpp, strip_dst);
            wc_store_barrier();
            return if ok { RESP_OK_NODATA } else { RESP_ERR_INVALID_PARAMETER };
        }
        let (mut seg, mut seg_start) = (0usize, 0u64); // the blob offset at which entries[seg] begins
        for y in 0..hgt {
            let mut at = scan.offset as u64 + (rect.y + y) as u64 * scan.stride as u64 + rect.x as u64 * gbpp;
            let mut left = w as u64 * gbpp;
            let mut to = (rect.y + y) as usize * d.stride as usize + rect.x as usize * dbpp;
            let mut carry = [0u8; 8]; // a pixel split between two segments
            let mut have = 0usize;
            if at < seg_start {
                (seg, seg_start) = (0, 0); // not expected: rows only rise
            }
            while left > 0 {
                while seg < entries.len() && at >= seg_start + entries[seg].length as u64 {
                    seg_start += entries[seg].length as u64;
                    seg += 1;
                }
                if seg >= entries.len() {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let inside = at - seg_start;
                let n = (entries[seg].length as u64 - inside).min(left);
                let Some(from) = guest(entries[seg].addr + inside, n).filter(|_| n & 3 == 0) else {
                    return RESP_ERR_INVALID_PARAMETER;
                };
                let mut off = 0usize;
                if have != 0 {
                    off = (gbpp as usize - have).min(n as usize);
                    carry[have..have + off].copy_from_slice(&from[..off]);
                    have += off;
                    if have == gbpp as usize {
                        convert_to(&mut px[to..], dformat, &carry, scan.format, 1);
                        to += dbpp;
                        have = 0;
                    }
                }
                let whole = (n as usize - off) / gbpp as usize;
                let rest = n as usize - off - whole * gbpp as usize;
                convert_to(&mut px[to..], dformat, &from[off..], scan.format, whole);
                to += whole * dbpp;
                if rest != 0 {
                    let from_rest = off + whole * gbpp as usize;
                    carry[..rest].copy_from_slice(&from[from_rest..from_rest + rest]);
                    have = rest;
                }
                at += n;
                left -= n;
            }
        }
        wc_store_barrier();
        RESP_OK_NODATA
    }

    // ---- fences ----------------------------------------------------------------------------------------------------
    fn push_pending(&self, p: &Pending) {
        let Some(dev) = self.dev() else { return };
        let _g = dev.lock();
        if p.gen == self.gen.load(Ordering::Acquire) {
            dev.push(0, p.head, p.written); // a chain from before a reset is the old queue's
        }
    }

    /// Takes the pending fences that match off the index and returns their commands in a single transport batch when
    /// more than one completes together. `ring` None: every ring of the context.
    fn retire(&self, ctx: u32, ring: Option<u32>, fence: u64) {
        let done = lock(&self.lanes).fences.take_completed(ctx, ring, fence);
        let Some(first) = done.first else { return };
        if done.rest.is_empty() {
            self.push_pending(&first);
            return;
        }
        let Some(dev) = self.dev() else { return };
        let guard = dev.lock();
        let generation = self.gen.load(Ordering::Acquire);
        guard.push_batch(0, done.into_pending().filter(|p| p.gen == generation).map(|p| (p.head, p.written)));
    }

    fn hold(&self, p: Pending) {
        lock(&self.lanes).fences.push(p);
    }

    // ---- the commands ----------------------------------------------------------------------------------------------
    /// The 3D commands and the blob ones. None: not one of them (command() goes on to the 2D ones).
    fn command3d(&self, c: &mut Core, h: &Hdr, body: &[u8], resp: &mut [u8], resp_size: &mut usize) -> Option<u32> {
        let b = self.b.as_deref();
        let left = body.len();
        let resp_max = resp.len();
        let a = |i: usize| le::u32(body, i * 4);
        Some(match h.kind {
            CMD_GET_CAPSET_INFO => {
                if left < 8 || resp_max < HDR + 16 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let mut info = [0u32; 4];
                if let Some(b) = b.filter(|b| a(0) < b.capset_count()) {
                    if let Some((id, version, size)) = b.capset_info(a(0)) {
                        info[..3].copy_from_slice(&[id, version, size]);
                    }
                }
                for (i, v) in info.iter().enumerate() {
                    resp[HDR + i * 4..HDR + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                *resp_size = HDR + 16;
                RESP_OK_CAPSET_INFO
            }
            CMD_GET_CAPSET => {
                if left < 8 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let n = b.map_or(0, |b| b.capset(a(0), a(1), &mut resp[HDR..]));
                if n == 0 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                *resp_size = HDR + n;
                RESP_OK_CAPSET
            }
            CMD_CTX_CREATE => {
                if left < 8 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let name_len = (left - 8).min(64).min(a(0) as usize);
                let Some(b) = b.filter(|_| h.ctx != 0 && c.ctx_find(h.ctx).is_none()) else {
                    return Some(RESP_ERR_INVALID_CONTEXT_ID);
                };
                if c.ctx.len() >= MAX_CTX {
                    return Some(RESP_ERR_OUT_OF_MEMORY);
                }
                let name = &body[8..8 + name_len];
                if let Err(e) = b.ctx_create(h.ctx, a(1) & 0xff, name) {
                    return Some(if e.0 == libc::ENOMEM { RESP_ERR_OUT_OF_MEMORY } else { RESP_ERR_UNSPEC });
                }
                c.ctx.push(Ctx { id: h.ctx, fast: name.starts_with(b"xnu:backboardd") });
                // context_init's bits 8-23: the creating task's role and its thread's QoS (OneiOSAdreno.cpp
                // oneios_gpu_hint).
                b.hint(h.ctx, [(a(1) >> 8) as u8, (a(1) >> 16) as u8, 0]);
                RESP_OK_NODATA
            }
            CMD_CTX_DESTROY => {
                let Some(i) = c.ctx_find(h.ctx) else { return Some(RESP_ERR_INVALID_CONTEXT_ID) };
                if let Some(b) = b {
                    b.ctx_destroy(h.ctx);
                }
                c.ctx.remove(i);
                self.retire(h.ctx, None, 0); // its rings are gone: nothing would retire these
                RESP_OK_NODATA
            }
            CMD_SUBMIT_3D => Self::run_submit_3d(b, h, body, c.ctx_find(h.ctx).is_some()),
            CMD_RESOURCE_CREATE_BLOB => return Some(self.create_blob(c, h, body)),
            CMD_RESOURCE_MAP_BLOB => {
                if left < 16 || resp_max < HDR + 8 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let Some(bl) = c.blob(a(0)) else { return Some(RESP_ERR_INVALID_RESOURCE_ID) };
                // Only what lies in the pool can be mapped: the guest maps pool base + offset from its own RAM.
                let mapped = b.filter(|_| bl.mem == gpu3d::BLOB_HOST3D).and_then(|b| b.map_blob(a(0)).ok());
                let Some((offset, info)) = mapped.filter(|&(o, _)| o <= u32::MAX as u64) else {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                };
                resp[HDR..HDR + 4].copy_from_slice(&(info | MAP_INFO_POOL).to_le_bytes());
                resp[HDR + 4..HDR + 8].copy_from_slice(&(offset as u32).to_le_bytes());
                *resp_size = HDR + 8;
                RESP_OK_MAP_INFO
            }
            CMD_RESOURCE_UNMAP_BLOB => {
                if left < 4 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                if c.blob(a(0)).is_some() {
                    RESP_OK_NODATA
                } else {
                    RESP_ERR_INVALID_RESOURCE_ID
                }
            }
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE => {
                if left < 4 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let Some(ctx_idx) = c.ctx_find(h.ctx) else {
                    return Some(RESP_ERR_INVALID_CONTEXT_ID);
                };
                if c.blob(a(0)).is_none() {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                }
                let slow_ctx = !c.ctx[ctx_idx].fast;
                match b?.attach(h.ctx, a(0), h.kind == CMD_CTX_ATTACH_RESOURCE) {
                    Ok(()) => {
                        if slow_ctx {
                            if let Some(bl) = c.blobs.as_mut().and_then(|t| t.get_mut(&a(0))) {
                                bl.slow_used = true;
                            }
                        }
                        RESP_OK_NODATA
                    }
                    Err(_) => RESP_ERR_UNSPEC,
                }
            }
            CMD_RESOURCE_UNREF => {
                if left < 4 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let id = a(0);
                if !Self::prepare_blob_unref(c, id) {
                    return None; // a 2D resource, or nothing
                }
                if let Some(b) = b {
                    b.unref(id);
                }
                RESP_OK_NODATA
            }
            CMD_SET_SCANOUT_BLOB => {
                // scanout, resource, width, height, format, padding, strides[4], offsets[4]
                if left < 16 + 56 {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let rect = Rect::decode(body);
                let v = |i: usize| le::u32(body, 16 + i * 4);
                let scanout = v(0);
                if scanout != 0 && !(scanout == 1 && self.secondary.is_some()) {
                    return Some(RESP_ERR_INVALID_SCANOUT_ID);
                }
                if v(1) == 0 {
                    if scanout == 0 {
                        c.scanout_resource = 0;
                        c.scan.width = 0;
                    } else {
                        c.scanout2_resource = 0;
                        c.scan2.width = 0;
                    }
                    c.last_posted_blob = 0;
                    return Some(RESP_OK_NODATA);
                }
                let Some(bl) = c.blob(v(1)).filter(|bl| !bl.entries.is_empty()) else {
                    return Some(RESP_ERR_INVALID_RESOURCE_ID);
                };
                let (w, hh, format, stride, offset) = (v(2), v(3), v(4), v(6), v(10));
                if !format_known(format) {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                let row = w as u64 * format_bpp(format) as u64;
                if w == 0
                    || hh == 0
                    || w > 16384
                    || hh > 16384
                    || (stride as u64) < row
                    || stride % format_bpp(format) != 0
                    || !rect.ok(w, hh)
                    || offset as u64 + (hh as u64 - 1) * stride as u64 + row > bl.size
                {
                    return Some(RESP_ERR_INVALID_PARAMETER);
                }
                if format == FMT_RGBA16F
                    && c.scan.format != FMT_RGBA16F
                    && HALF_SAID.fetch_add(1, Ordering::Relaxed) < 4
                {
                    logi!(
                        "display: the guest scans out half floats (R,G,B,A 16F, {}x{}, stride {}) onto a {} frame",
                        w,
                        hh,
                        stride,
                        pixels::name(self.display_format())
                    );
                }
                let new_scan = Scan { width: w, height: hh, format, stride, offset };
                let prev_scan = if scanout == 0 { c.scan } else { c.scan2 };
                if v(1) != c.last_posted_blob || new_scan != prev_scan {
                    c.last_posted_blob = 0;
                }
                if scanout == 0 {
                    c.scanout_resource = v(1);
                    c.scan = new_scan;
                } else {
                    c.scanout2_resource = v(1);
                    c.scan2 = new_scan;
                }
                if let Some(b) = b {
                    b.note_scanout(v(1));
                }
                RESP_OK_NODATA
            }
            _ => return None,
        })
    }

    /// Validates the header/reservation side of `CMD_RESOURCE_CREATE_BLOB` under `core`, optionally reserving `res` in
    /// `creating_blobs` when `create_blob` will release `core` around entry validation and `Gpu3d::create_blob`.
    fn prepare_create_blob(c: &mut Core, h: &Hdr, body: &[u8], reserve: bool) -> Result<CreateBlobSpec, u32> {
        let left = body.len();
        if left < 32 {
            return Err(RESP_ERR_INVALID_PARAMETER);
        }
        let a = |i: usize| le::u32(body, i * 4);
        let (res, mem, flags, n) = (a(0), a(1), a(2), a(3)); // resource, blob_mem, blob_flags, nr_entries
        let (blob_id, size) = (le::u64(body, 16), le::u64(body, 24));
        if res == 0 || c.find(res).is_some() || c.blob(res).is_some() || c.creating_blobs.contains(&res) {
            return Err(RESP_ERR_INVALID_RESOURCE_ID);
        }
        let guest_mem = mem == gpu3d::BLOB_GUEST || mem == gpu3d::BLOB_HOST3D_GUEST;
        let host = mem == gpu3d::BLOB_HOST3D || mem == gpu3d::BLOB_HOST3D_GUEST;
        let spec = CreateBlobSpec { res, mem, flags, n, blob_id, size, guest_mem, host };
        if !guest_mem && !host {
            return Err(refuse_blob(&spec, h.ctx, format_args!("no such blob memory")));
        }
        let max = BLOB_ENTRIES.load(Ordering::Relaxed);
        if size == 0 || n > max || (if guest_mem { n == 0 } else { n != 0 }) {
            return Err(refuse_blob(
                &spec,
                h.ctx,
                format_args!("size or entry count (at most {max}; guest memory needs entries)"),
            ));
        }
        if left - 32 < n as usize * 16 {
            return Err(refuse_blob(
                &spec,
                h.ctx,
                format_args!("the request holds {} bytes of entries, not {}", left - 32, n as usize * 16),
            ));
        }
        if host && c.ctx_find(h.ctx).is_none() {
            return Err(RESP_ERR_INVALID_CONTEXT_ID);
        }
        if reserve {
            if c.blobs.as_ref().is_some_and(|t| t.len() + c.creating_blobs.len() >= MAX_BLOBS) {
                return Err(RESP_ERR_OUT_OF_MEMORY);
            }
            c.creating_blobs.insert(res);
        }
        Ok(spec)
    }

    /// Decodes and validates guest-RAM scatter entries for `CMD_RESOURCE_CREATE_BLOB` (no `core` lock needed).
    fn parse_blob_entries(spec: &CreateBlobSpec, h: &Hdr, body: &[u8]) -> Result<Vec<Entry>, u32> {
        let mut entries = Vec::new();
        if spec.guest_mem {
            // The segments are guest RAM, whole host pages each (udmabuf takes nothing else), and cover the blob.
            entries.reserve_exact(spec.n as usize);
            let mut total = 0u64;
            for i in 0..spec.n as usize {
                let e = Entry::decode(&body[32 + i * 16..]);
                if e.length == 0 || (e.addr | e.length as u64) & 0xfff != 0 {
                    return Err(refuse_blob(
                        spec,
                        h.ctx,
                        format_args!("entry {i} at {:#x}, {} bytes, is not whole 4 KiB pages", e.addr, e.length),
                    ));
                }
                if xh_core::hooks::ram(e.addr, e.length as u64).is_none() {
                    return Err(refuse_blob(
                        spec,
                        h.ctx,
                        format_args!("entry {i} at {:#x}, {} bytes, is not guest RAM", e.addr, e.length),
                    ));
                }
                total += e.length as u64;
                entries.push(e);
            }
            if total < spec.size {
                return Err(refuse_blob(spec, h.ctx, format_args!("the entries hold {total} bytes")));
            }
        }
        Ok(entries)
    }

    /// Invokes `Gpu3d::create_blob` when a host blob or guest-handle display blob requires renderer registration.
    fn call_create_blob(
        b: Option<&dyn Gpu3d>,
        h: &Hdr,
        spec: &CreateBlobSpec,
        entries: &[Entry],
    ) -> Result<(), gpu3d::Errno> {
        // The renderer makes every blob of a context, and a display blob it may be asked to attach to one later.
        match b {
            Some(b) if spec.host || spec.flags & gpu3d::BLOB_FLAG_GUEST_HANDLE != 0 => b.create_blob(
                if spec.host { h.ctx } else { 0 },
                spec.res,
                spec.mem,
                spec.flags,
                spec.blob_id,
                spec.size,
                entries,
            ),
            _ => Ok(()),
        }
    }

    /// Commits a created blob into `Core` (preserving `!host` error-ignore semantics from the locked path).
    fn finish_create_blob(
        c: &mut Core,
        h: &Hdr,
        spec: &CreateBlobSpec,
        entries: Vec<Entry>,
        made: Result<(), gpu3d::Errno>,
    ) -> u32 {
        if let (Err(e), true) = (made, spec.host) {
            return if e.0 == libc::ENOMEM { RESP_ERR_OUT_OF_MEMORY } else { RESP_ERR_UNSPEC };
        }
        let slow_used = spec.host && c.ctx_find(h.ctx).is_some_and(|i| !c.ctx[i].fast);
        if let Some(t) = c.blobs.as_mut() {
            t.insert(spec.res, Blob { mem: spec.mem, size: spec.size, entries, slow_used });
        }
        c.blob_bytes += spec.size;
        c.blobs_made += 1;
        RESP_OK_NODATA
    }

    /// Removes blob `id` from `Core` before calling `Gpu3d::unref`, returning `false` if `id` is not a live blob.
    fn prepare_blob_unref(c: &mut Core, id: u32) -> bool {
        if c.blob(id).is_none() {
            return false;
        }
        if c.scanout_resource == id {
            c.scanout_resource = 0;
            c.scan.width = 0;
        }
        if c.scanout2_resource == id {
            c.scanout2_resource = 0;
            c.scan2.width = 0;
        }
        if c.last_posted_blob == id {
            c.last_posted_blob = 0;
        }
        c.blob_del(id);
        c.blobs_unref += 1;
        true
    }

    fn unref_2d(c: &mut Core, id: u32) -> u32 {
        let Some(i) = c.find(id) else { return RESP_ERR_INVALID_RESOURCE_ID };
        if c.scanout_resource == id {
            c.scanout_resource = 0;
        }
        if c.scanout2_resource == id {
            c.scanout2_resource = 0;
            c.scan2.width = 0;
        }
        if c.last_posted_blob == id {
            c.last_posted_blob = 0;
        }
        c.res.swap_remove(i);
        RESP_OK_NODATA
    }

    fn create_blob(&self, c: &mut Core, h: &Hdr, body: &[u8]) -> u32 {
        let spec = match Self::prepare_create_blob(c, h, body, false) {
            Ok(spec) => spec,
            Err(status) => return status,
        };
        let entries = match Self::parse_blob_entries(&spec, h, body) {
            Ok(entries) => entries,
            Err(status) => return status,
        };
        if c.blobs.as_ref().is_some_and(|t| t.len() >= MAX_BLOBS) {
            return RESP_ERR_OUT_OF_MEMORY;
        }
        let made = Self::call_create_blob(self.b.as_deref(), h, &spec, &entries);
        Self::finish_create_blob(c, h, &spec, entries, made)
    }

    fn command(&self, c: &mut Core, req: &[u8], resp: &mut [u8], resp_size: &mut usize) -> u32 {
        let h = Hdr::decode(req);
        let body = &req[HDR..];
        let left = body.len();
        let resp_max = resp.len();
        *resp_size = HDR;
        if c.blobs.is_some() {
            c.blob_note();
            if let Some(status) = self.command3d(c, &h, body, resp, resp_size) {
                return status;
            }
        }
        let a = |i: usize| le::u32(body, i * 4);
        match h.kind {
            CMD_GET_DISPLAY_INFO => {
                if resp_max < HDR + 16 * 24 {
                    return RESP_ERR_UNSPEC;
                }
                resp[HDR..HDR + 16 * 24].fill(0);
                for (i, v) in [0, 0, self.width, self.height, 1, 0].iter().enumerate() {
                    resp[HDR + i * 4..HDR + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
                if let Some((sw, sh)) = self.secondary {
                    for (i, v) in [0, 0, sw, sh, 1, 0].iter().enumerate() {
                        resp[HDR + 24 + i * 4..HDR + 24 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                *resp_size = HDR + 16 * 24;
                RESP_OK_DISPLAY_INFO
            }
            CMD_RESOURCE_CREATE_2D => {
                if left < 16 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let (id, format, w, hh) = (a(0), a(1), a(2), a(3));
                if id == 0 || c.find(id).is_some() || c.blob(id).is_some() {
                    return RESP_ERR_INVALID_RESOURCE_ID;
                }
                if w == 0 || hh == 0 || w > 16384 || hh > 16384 || !format_known(format) {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                if c.res.len() >= MAX_RES {
                    return RESP_ERR_OUT_OF_MEMORY;
                }
                let dformat = self.display_format();
                let dbpp = pixels::bpp(dformat);
                let mut pixels = Vec::new();
                if pixels.try_reserve_exact(w as usize * hh as usize * dbpp as usize).is_err() {
                    return RESP_ERR_OUT_OF_MEMORY;
                }
                pixels.resize(w as usize * hh as usize * dbpp as usize, 0);
                c.res.push(Resource { id, format, width: w, height: hh, pixels, dformat, dbpp, backing: Vec::new() });
                RESP_OK_NODATA
            }
            CMD_RESOURCE_UNREF => {
                if left < 4 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                Self::unref_2d(c, a(0))
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                if left < 8 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let Some(i) = c.find(a(0)) else { return RESP_ERR_INVALID_RESOURCE_ID };
                let n = a(1);
                if n == 0 || n > MAX_BACKING || left - 8 < n as usize * 16 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                c.res[i].backing = (0..n as usize).map(|k| Entry::decode(&body[8 + k * 16..])).collect();
                RESP_OK_NODATA
            }
            CMD_RESOURCE_DETACH_BACKING => {
                if left < 4 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let Some(i) = c.find(a(0)) else { return RESP_ERR_INVALID_RESOURCE_ID };
                c.res[i].backing = Vec::new();
                RESP_OK_NODATA
            }
            CMD_SET_SCANOUT => {
                if left < 24 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let rect = Rect::decode(body);
                let (scanout, id) = (a(4), a(5));
                if scanout != 0 && !(scanout == 1 && self.secondary.is_some()) {
                    return RESP_ERR_INVALID_SCANOUT_ID;
                }
                if id == 0 {
                    if scanout == 0 {
                        c.scanout_resource = 0; // scanout disabled
                    } else {
                        c.scanout2_resource = 0;
                        c.scan2.width = 0;
                    }
                    c.last_posted_blob = 0;
                    return RESP_OK_NODATA;
                }
                let Some(i) = c.find(id) else { return RESP_ERR_INVALID_RESOURCE_ID };
                if !rect.ok(c.res[i].width, c.res[i].height) {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                if scanout == 0 {
                    c.scanout_resource = id;
                    c.scan.width = 0;
                } else {
                    c.scanout2_resource = id;
                    c.scan2.width = 0;
                }
                c.last_posted_blob = 0;
                RESP_OK_NODATA
            }
            CMD_TRANSFER_TO_HOST_2D => {
                if left < 28 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let rect = Rect::decode(body);
                let (offset, id) = (le::u64(body, 16), a(6));
                let Some(i) = c.find(id) else { return RESP_ERR_INVALID_RESOURCE_ID };
                let mut row = std::mem::take(&mut c.row);
                let r = &mut c.res[i];
                if !rect.ok(r.width, r.height) || r.backing.is_empty() {
                    c.row = row;
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let gbpp = format_bpp(r.format) as u64;
                row.resize(rect.w as usize * gbpp as usize, 0);
                let mut status = RESP_OK_NODATA;
                for y in 0..rect.h {
                    // `offset` is where the rectangle's first pixel is in the backing; rows follow at the resource's
                    // stride.
                    if !segments_read(&r.backing, offset + y as u64 * r.width as u64 * gbpp, &mut row) {
                        status = RESP_ERR_INVALID_PARAMETER;
                        break;
                    }
                    let to = ((rect.y + y) as usize * r.width as usize + rect.x as usize) * r.dbpp as usize;
                    convert_to(&mut r.pixels[to..], r.dformat, &row, r.format, rect.w as usize);
                }
                c.row = row;
                status
            }
            CMD_RESOURCE_FLUSH => {
                if left < 20 {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let rect = Rect::decode(body);
                let id = a(4);
                if c.blob(id).is_some() {
                    return self.flush_blob(c, id, &rect);
                }
                let Some(i) = c.find(id) else { return RESP_ERR_INVALID_RESOURCE_ID };
                if !rect.ok(c.res[i].width, c.res[i].height) {
                    return RESP_ERR_INVALID_PARAMETER;
                }
                let d = self.board.frame();
                let is_scanout = id == c.scanout_resource || (self.secondary.is_some() && id == c.scanout2_resource);
                if let Some(d) =
                    d.filter(|_| is_scanout && c.res[i].dbpp == pixels::bpp(self.display_format()))
                {
                    let (w, hgt) = rect.clip(d.width, d.height);
                    let r = &c.res[i];
                    let bpp = r.dbpp as usize;
                    // SAFETY: the device's lanes (one at a time, under `core`) are the frame's only writer.
                    let px = unsafe { d.bytes_mut() };
                    for y in 0..hgt as usize {
                        let (ry, n) = (rect.y as usize + y, w as usize * bpp);
                        let to = ry * d.stride as usize + rect.x as usize * bpp;
                        let from = (ry * r.width as usize + rect.x as usize) * bpp;
                        px[to..to + n].copy_from_slice(&r.pixels[from..from + n]);
                    }
                    wc_store_barrier();
                    let backing = std::mem::take(&mut c.res[i].backing);
                    self.frame_shown(c, &backing, false); // first: session/ready before the helper is told of the frame
                    c.res[i].backing = backing;
                    if w != 0 && hgt != 0 {
                        self.board.flush(rect.x, rect.y, w, hgt);
                    }
                }
                RESP_OK_NODATA
            }
            _ => RESP_ERR_UNSPEC,
        }
    }

    /// Runs the command of a chain on queue 0 and writes its response. Returns the response's length (0: a chain that
    /// is no command), the command's header and the status. With `core` held (C: `cmd`).
    fn serve(&self, c: &mut Core, iov: &[Viov]) -> (u32, Hdr, u32) {
        // Gather the readable parts (the command), find the writable ones (the response).
        let (req_size, resp_max) = (virtio::readable_len(iov), virtio::writable_len(iov));
        if !(HDR..=1 << 20).contains(&req_size) || resp_max < HDR {
            return (0, Hdr::default(), 0);
        }
        let mut req = std::mem::take(&mut c.req);
        let mut resp = std::mem::take(&mut c.resp);
        req.clear();
        req.resize(req_size.div_ceil(4), 0);
        let req_bytes = &mut words_as_bytes(&mut req)[..req_size];
        virtio::read_chain(iov, 0, req_bytes);
        resp.clear();
        resp.resize(resp_max.max(4096), 0);
        let input = Hdr::decode(req_bytes);
        let mut resp_size = HDR;
        let status = self.command(c, req_bytes, &mut resp[..resp_max], &mut resp_size);
        let out = self.answer(&input, status);
        out.encode(&mut resp);
        let resp_size = resp_size.min(resp_max);
        virtio::write_chain(iov, 0, &resp[..resp_size]);
        c.req = req;
        c.resp = resp;
        (resp_size as u32, input, status)
    }

    /// The cursor queue's chain: accepted, not drawn.
    fn serve_cursor(&self, iov: &[Viov]) -> u32 {
        let req_size = virtio::readable_len(iov);
        if !(HDR..=1 << 20).contains(&req_size) || virtio::writable_len(iov) < HDR {
            return 0;
        }
        let mut h = [0u8; HDR];
        virtio::read_chain(iov, 0, &mut h);
        let mut resp = [0u8; HDR];
        self.answer(&Hdr::decode(&h), RESP_OK_NODATA).encode(&mut resp);
        virtio::write_chain(iov, 0, &resp);
        HDR as u32
    }

    fn answer(&self, input: &Hdr, status: u32) -> Hdr {
        let mut out = Hdr { kind: status, ..Hdr::default() };
        if input.flags & FLAG_FENCE != 0 {
            out.flags = input.flags & (FLAG_FENCE | FLAG_RING_IDX);
            out.fence = input.fence;
            out.ctx = input.ctx;
            out.ring = input.ring;
        }
        out
    }

    fn teardown(&self, c: &mut Core) {
        c.res.clear();
        c.scanout_resource = 0;
        c.scanout2_resource = 0;
        c.scan.width = 0;
        c.scan2.width = 0;
        c.last_posted_blob = 0;
        c.last_posted_rect = Rect::default();
        c.last_posted_gen = 0;
        c.last_posted_ns = 0;
        c.last_posted_direct = false;
        c.elided_flushes = 0;
        c.elided_since_ns = 0;
        c.creating_blobs.clear();
        let Some(blobs) = c.blobs.as_mut() else { return };
        // Destroy contexts first so KGSL draw contexts detach and drain any in-flight GPU work before guest blobs are
        // unbound/freed on a device reset.
        for ctx in c.ctx.drain(..) {
            if let Some(b) = self.b.as_deref() {
                b.ctx_destroy(ctx.id);
            }
        }
        if let Some(b) = self.b.as_deref() {
            for id in blobs.keys() {
                b.unref(*id);
            }
        }
        blobs.clear();
        c.blob_bytes = 0;
        lock(&self.lanes).fences.clear(); // their chains were the old queue's
    }

    // ---- the 3D device's control queue: its own threads --------------------------------------------------------------
    fn wake(&self, reset: bool) {
        {
            let mut l = lock(&self.lanes);
            l.kicks += 1;
            if reset {
                l.reset_requested = true;
            }
        }
        if let Some(fd) = &self.wake {
            let one = 1u64.to_ne_bytes();
            // SAFETY: writes 8 bytes of ours to our eventfd.
            let _ = xh_core::fd::retry(|| unsafe { libc::write(fd.as_raw_fd(), one.as_ptr().cast(), 8) });
        }
    }

    fn slow_pending(&self) -> bool {
        let l = lock(&self.lanes);
        l.slow_done != l.slow_queued
    }

    fn fast_pending(&self) -> bool {
        let l = lock(&self.lanes);
        l.fast_done != l.fast_queued
    }

    fn any_pending(&self) -> bool {
        let l = lock(&self.lanes);
        l.slow_done != l.slow_queued || l.fast_done != l.fast_queued
    }

    fn run_submit_3d(b: Option<&dyn Gpu3d>, h: &Hdr, body: &[u8], ctx_ok: bool) -> u32 {
        if body.len() < 8 {
            return RESP_ERR_INVALID_PARAMETER;
        }
        if !ctx_ok {
            return RESP_ERR_INVALID_CONTEXT_ID;
        }
        let size = le::u32(body, 0) as usize;
        if size == 0 || size > body.len() - 8 {
            return RESP_ERR_INVALID_PARAMETER;
        }
        let Some(b) = b else {
            return RESP_ERR_UNSPEC;
        };
        b.hint(h.ctx, h.pad); // the submitting task's role, QoS and frame deadline
        if b.submit(h.ctx, &body[8..8 + size]).is_err() {
            RESP_ERR_UNSPEC
        } else {
            RESP_OK_NODATA
        }
    }

    fn finish_cmd(&self, p: Pending, hold: bool, status: u32) -> u32 {
        if !hold {
            self.push_pending(&p);
            return status;
        }
        self.hold(p);
        // May retire it before it returns. A refused fence is retired here.
        let b = self.b.as_deref().expect("a 3D device");
        if b.submit_fence(p.ctx, p.ring, p.fence).is_err() {
            self.retire(p.ctx, Some(p.ring), p.fence);
        }
        status
    }

    fn should_hold(input: &Hdr, status: u32, ctx_ok: bool) -> bool {
        status < RESP_ERR_UNSPEC && input.flags & FLAG_FENCE != 0 && input.flags & FLAG_RING_IDX != 0 && ctx_ok
    }

    fn run_concurrent_create_blob(&self, b: &dyn Gpu3d, h: &Hdr, body: &[u8]) -> (u32, bool) {
        let spec = {
            let mut c = lock(&self.core);
            c.blob_note();
            match Self::prepare_create_blob(&mut c, h, body, true) {
                Ok(spec) => spec,
                Err(status) => return (status, c.ctx_find(h.ctx).is_some()),
            }
        };
        let (entries_res, made) = match Self::parse_blob_entries(&spec, h, body) {
            Ok(entries) => {
                let made = Self::call_create_blob(Some(b), h, &spec, &entries);
                (Ok(entries), made)
            }
            Err(status) => (Err(status), Ok(())),
        };
        let mut c = lock(&self.core);
        c.creating_blobs.remove(&spec.res);
        let status = match entries_res {
            Ok(entries) => Self::finish_create_blob(&mut c, h, &spec, entries, made),
            Err(status) => status,
        };
        let ctx_ok = c.ctx_find(h.ctx).is_some();
        (status, ctx_ok)
    }

    fn run_concurrent_attach(&self, b: &dyn Gpu3d, h: &Hdr, body: &[u8]) -> (u32, bool) {
        if body.len() < 4 {
            return (RESP_ERR_INVALID_PARAMETER, false);
        }
        let id = le::u32(body, 0);
        let slow_ctx = {
            let mut c = lock(&self.core);
            c.blob_note();
            let Some(ctx_idx) = c.ctx_find(h.ctx) else {
                return (RESP_ERR_INVALID_CONTEXT_ID, false);
            };
            let slow_ctx = !c.ctx[ctx_idx].fast;
            let Some(bl) = c.blobs.as_mut().and_then(|t| t.get_mut(&id)) else {
                return (RESP_ERR_INVALID_RESOURCE_ID, false);
            };
            if slow_ctx {
                bl.slow_used = true;
            }
            slow_ctx
        };
        match b.attach(h.ctx, id, h.kind == CMD_CTX_ATTACH_RESOURCE) {
            Ok(()) => {
                if slow_ctx {
                    let c = lock(&self.core);
                    let ctx_ok = c.ctx_find(h.ctx).is_some();
                    return (RESP_OK_NODATA, ctx_ok);
                }
                (RESP_OK_NODATA, true)
            }
            Err(_) => (RESP_ERR_UNSPEC, false),
        }
    }

    fn run_concurrent_unref(&self, b: &dyn Gpu3d, h: &Hdr, body: &[u8]) -> (u32, bool) {
        if body.len() < 4 {
            return (RESP_ERR_INVALID_PARAMETER, false);
        }
        let id = le::u32(body, 0);
        let (was_blob, status, ctx_ok) = {
            let mut c = lock(&self.core);
            c.blob_note();
            if Self::prepare_blob_unref(&mut c, id) {
                (true, RESP_OK_NODATA, c.ctx_find(h.ctx).is_some())
            } else {
                let status = Self::unref_2d(&mut c, id);
                let ctx_ok = status < RESP_ERR_UNSPEC && c.ctx_find(h.ctx).is_some();
                (false, status, ctx_ok)
            }
        };
        if was_blob {
            b.unref(id);
        }
        (status, ctx_ok)
    }

    fn run_concurrent_ctx_destroy(&self, b: &dyn Gpu3d, h: &Hdr) -> (u32, bool) {
        let found = {
            let mut c = lock(&self.core);
            c.blob_note();
            if let Some(i) = c.ctx_find(h.ctx) {
                c.ctx.remove(i);
                true
            } else {
                false
            }
        };
        if !found {
            return (RESP_ERR_INVALID_CONTEXT_ID, false);
        }
        b.ctx_destroy(h.ctx);
        self.retire(h.ctx, None, 0); // its rings are gone: nothing would retire these
        (RESP_OK_NODATA, false)
    }

    /// Executes blocking 3D renderer commands (`SUBMIT_3D`, `RESOURCE_CREATE_BLOB`, `CTX_ATTACH/DETACH_RESOURCE`,
    /// `RESOURCE_UNREF`, `CTX_DESTROY`) outside `self.core` so slow-lane renderer calls never block the fast lane or
    /// display flushes.
    fn work_concurrent(&self, b: &dyn Gpu3d, head: u16, iov: &[Viov], gen: u64, may_wait: bool) -> Option<u32> {
        let _gate = self.submit_gate.read().unwrap_or_else(|e| e.into_inner());
        let (req_size, resp_max) = (virtio::readable_len(iov), virtio::writable_len(iov));
        if !(HDR..=1 << 20).contains(&req_size) || resp_max < HDR {
            self.push_pending(&Pending { head, written: 0, ctx: 0, ring: 0, fence: 0, gen });
            return Some(0);
        }
        let mut req = vec![0u32; req_size.div_ceil(4)];
        let req_bytes = &mut words_as_bytes(&mut req)[..req_size];
        virtio::read_chain(iov, 0, req_bytes);
        let input = Hdr::decode(req_bytes);
        let body = &req_bytes[HDR..];
        let (status, ctx_ok) = match input.kind {
            CMD_SUBMIT_3D => {
                let ctx_ok = lock(&self.core).ctx_find(input.ctx).is_some();
                (Self::run_submit_3d(Some(b), &input, body, ctx_ok), ctx_ok)
            }
            CMD_RESOURCE_CREATE_BLOB => self.run_concurrent_create_blob(b, &input, body),
            CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE => self.run_concurrent_attach(b, &input, body),
            CMD_RESOURCE_UNREF => self.run_concurrent_unref(b, &input, body),
            CMD_CTX_DESTROY => self.run_concurrent_ctx_destroy(b, &input),
            _ => {
                drop(_gate);
                return self.work_locked(head, iov, gen, may_wait);
            }
        };
        if may_wait && status == RESP_ERR_INVALID_RESOURCE_ID && self.slow_pending() {
            return None;
        }
        let mut resp = [0u8; HDR];
        self.answer(&input, status).encode(&mut resp);
        virtio::write_chain(iov, 0, &resp);
        let hold = Self::should_hold(&input, status, ctx_ok);
        let p = Pending { head, written: HDR as u32, ctx: input.ctx, ring: input.ring as u32, fence: input.fence, gen };
        Some(self.finish_cmd(p, hold, status))
    }

    /// Serves a chain and answers it (now, or when its fence retires). With `may_wait`, a command that names a
    /// resource the slow lane may still be making is not answered: None, and the caller runs it again later.
    fn work(&self, head: u16, iov: &[Viov], gen: u64, may_wait: bool) -> Option<u32> {
        if let Some(b) = self
            .b
            .as_deref()
            .filter(|b| b.concurrent_submit() && peek_hdr(iov).is_some_and(|h| is_concurrent_cmd(h.kind)))
        {
            return self.work_concurrent(b, head, iov, gen, may_wait);
        }
        self.work_locked(head, iov, gen, may_wait)
    }

    fn work_locked(&self, head: u16, iov: &[Viov], gen: u64, may_wait: bool) -> Option<u32> {
        let mut c = lock(&self.core);
        let (written, input, status) = self.serve(&mut c, iov);
        // A command of the fast lane that names a resource the slow lane (or `fast_worker`) has not made yet (an app's
        // IOSurface the render server attaches, the unref of an app's blob, or an inline scanout/flush) waits for the
        // earlier lane commands that came before it, and runs again.
        if may_wait && status == RESP_ERR_INVALID_RESOURCE_ID && self.any_pending() {
            return None;
        }
        // A command fenced on a context's ring is returned when the ring passes the fence; any other at once (a fence
        // on the device's own ring has nothing to wait for: the 2D commands are done when they return).
        let hold = written > 0 && Self::should_hold(&input, status, c.ctx_find(input.ctx).is_some());
        let mut p = Pending { head, written, ctx: input.ctx, ring: input.ring as u32, fence: input.fence, gen };
        if let Some(post) = c.post.take() {
            // A frame for the helper: its flush is answered when the helper has it in the layer. Held before it is
            // posted, since the answer may come first. Not posted after all (the helper went): copied here, answered
            // now.
            (p.ctx, p.ring, p.fence) = (0, 0, post.seq);
            self.hold(p);
            let entries = std::mem::take(&mut c.blobs.as_mut().unwrap().get_mut(&post.blob).unwrap().entries);
            let r = post.rect;
            let done = self.done.get().expect("the device's done");
            let s = post.scan;
            let posted = self.board.post(
                &entries,
                s.offset as u64,
                s.stride,
                s.width,
                s.height,
                [r.x, r.y, r.w, r.h],
                post.seq,
                done,
            );
            if !posted {
                let saved_scan = c.scan;
                c.scan = s;
                self.flush_copy(&mut c, &entries, &r);
                c.scan = saved_scan;
                c.last_posted_blob = 0;
            }
            c.blobs.as_mut().unwrap().get_mut(&post.blob).unwrap().entries = entries;
            if !posted {
                self.retire(0, Some(0), post.seq);
            }
            return Some(status);
        }
        Some(self.finish_cmd(p, hold, status))
    }

    /// The fast lane's claim on `core`: from its first command to the ring's end, dropped while it waits for the slow
    /// lane. A mutex is not fair: the slow lane's thread, unlocking and locking it again on its own CPU between an
    /// app's blobs, mostly won it back, and a frame of the render server waited for several blobs, not one. And between
    /// two commands of the fast lane's thread (the lane choice of an app's next blob, then the render server's submit)
    /// the slow lane took the next blob's turn.
    fn fast_want(&self, on: bool) {
        let mut l = lock(&self.lanes);
        if on {
            l.fast_waiting += 1;
        } else {
            l.fast_waiting -= 1;
            if l.fast_waiting == 0 {
                self.slow_cv.notify_all();
            }
        }
    }

    /// Whether a command belongs on the concurrent fast-lane worker (`virtio-gpu-r`): concurrent 3D commands for a
    /// fast context, or a ctx-0 `CMD_RESOURCE_UNREF` while fast-lane work is pending. Display/scanout/2D and context
    /// creation commands return `false` so they execute inline on `worker()`.
    fn fast_lane(&self, h: &Hdr) -> bool {
        if h.ctx == 0 {
            return h.kind == CMD_RESOURCE_UNREF && self.fast_pending();
        }
        if !is_concurrent_cmd(h.kind) {
            return false;
        }
        lock(&self.core).ctx.iter().any(|x| x.id == h.ctx && x.fast)
    }

    /// Whether a command is the slow lane's: a non-render-server context's command, or a ctx-0 `CMD_RESOURCE_UNREF`
    /// while slow-lane work is pending for a resource that a slow context created, attached, or may still be creating.
    /// Routing those unrefs onto the slow lane preserves FIFO order after queued slow `SUBMIT_3D` / `DETACH` without
    /// stalling the fast lane's own blobs (`backboardd`). Context creation stays in the fast lane (it decides the lane
    /// of what follows).
    fn slow_lane(&self, h: &Hdr, chain: &[Viov]) -> bool {
        if h.kind == CMD_CTX_CREATE {
            return false;
        }
        if h.ctx == 0 {
            if h.kind != CMD_RESOURCE_UNREF || !self.slow_pending() {
                return false;
            }
            let Some(res_id) = peek_body_u32(chain) else { return false };
            let c = lock(&self.core);
            let l = lock(&self.lanes);
            if l.slow_done == l.slow_queued {
                return false;
            }
            return match c.blob(res_id) {
                Some(bl) => {
                    bl.slow_used
                        || l.slow.iter().any(|j| {
                            matches!(j.kind, CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE)
                                && j.target_res == Some(res_id)
                        })
                }
                None => c.find(res_id).is_none(), // not a 2D resource: may be a slow CREATE_BLOB still queued
            };
        }
        let mut c = lock(&self.core);
        let slow = c.ctx.iter().find(|x| x.id == h.ctx).is_some_and(|x| !x.fast);
        if slow && (h.kind == CMD_CTX_ATTACH_RESOURCE || h.kind == CMD_CTX_DETACH_RESOURCE) {
            if let Some(res_id) = peek_body_u32(chain) {
                if let Some(bl) = c.blobs.as_mut().and_then(|t| t.get_mut(&res_id)) {
                    bl.slow_used = true;
                }
            }
        }
        slow
    }

    /// Yields `fast_waiting` while waiting on `fast_wait_cv` for a missing resource (`wanted_res` or `slow_before`
    /// barrier) to appear, preserving strict `core -> lanes` lock order and restoring `fast_waiting` before returning.
    fn wait_for_slow_resource(&self, iov: &[Viov], slow_before: Option<u64>) {
        let wanted_res = missing_resource_id(iov);
        let mut handed_back = false;
        {
            // Strict `core -> lanes` lock order: atomically check if `wanted_res` is already registered before
            // yielding `fast_waiting` to `slow_worker`. Read `slow_queued` here, not before every fast command
            // (a lock and unlock of `lanes` per command saved: YMGPwcca/OneiOS 8be9ec18).
            let c = lock(&self.core);
            let already = wanted_res.is_some_and(|id| c.blob(id).is_some() || c.find(id).is_some());
            let mut l = lock(&self.lanes);
            let before = slow_before.unwrap_or(l.slow_queued);
            let done = match slow_before {
                Some(b) => l.all_slow_before_done(b),
                None => l.slow_done >= l.slow_queued,
            };
            if already || done {
                handed_back = true;
            } else {
                l.fast_wait_active = true;
                l.fast_wait_res = wanted_res.unwrap_or(0);
                l.fast_wait_before = before;
                l.fast_waiting -= 1;
                self.slow_cv.notify_all();
                drop(c); // drop `core` before waiting on `fast_wait_cv`
                while l.fast_wait_active {
                    if self.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    l = self.fast_wait_cv.wait(l).unwrap_or_else(|e| e.into_inner());
                }
                if l.fast_wait_active {
                    l.fast_wait_active = false;
                    l.fast_wait_res = 0;
                } else {
                    // `slow_worker` already restored `l.fast_waiting += 1` before dropping `lanes`.
                    handed_back = true;
                }
            }
        }
        if !handed_back {
            self.fast_want(true);
        }
    }

    /// Waits on `fast_cv` then `slow_cv` (strict `core -> lanes` lock order) until `wanted_res` is registered or all
    /// fast/slow jobs queued before this inline command finish, without touching `fast_worker`'s `fast_wait_active`.
    fn wait_inline_missing_resource(&self, iov: &[Viov]) {
        let wanted_res = missing_resource_id(iov);
        let (fast_before, slow_before) = {
            let l = lock(&self.lanes);
            (l.fast_queued, l.slow_queued)
        };
        for (wait_fast, before) in [(true, fast_before), (false, slow_before)] {
            loop {
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                let c = lock(&self.core);
                let already = wanted_res.is_some_and(|id| c.blob(id).is_some() || c.find(id).is_some());
                let mut l = lock(&self.lanes);
                let done = if wait_fast { l.fast_done >= before } else { l.slow_done >= before };
                if already || done {
                    break;
                }
                drop(c);
                loop {
                    let cur = if wait_fast { l.fast_done } else { l.slow_done };
                    if cur >= before || self.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let cv = if wait_fast { &self.fast_cv } else { &self.slow_cv };
                    l = cv.wait(l).unwrap_or_else(|e| e.into_inner());
                    let next = if wait_fast { l.fast_done } else { l.slow_done };
                    if wanted_res.is_some() && next != cur {
                        break;
                    }
                }
            }
        }
    }
}

/// The header of a chain, read without taking it (None: shorter than a header).
fn peek_hdr(iov: &[Viov]) -> Option<Hdr> {
    let mut h = [0u8; HDR];
    (virtio::read_chain(iov, 0, &mut h) == HDR).then(|| Hdr::decode(&h))
}

/// First 32-bit word of a command's body (resource_id for UNREF / ATTACH / DETACH), read without taking the chain.
fn peek_body_u32(iov: &[Viov]) -> Option<u32> {
    let mut buf = [0u8; HDR + 4];
    (virtio::read_chain(iov, 0, &mut buf) == HDR + 4).then(|| le::u32(&buf, HDR))
}

/// Extracts the referenced resource ID from a control-queue command chain when it failed with
/// `RESP_ERR_INVALID_RESOURCE_ID`, so the fast lane can wake as soon as that specific resource is registered instead
/// of draining every unrelated slow-lane `create_blob` queued behind it. Returns `None` for create commands or
/// unrecognized/truncated chains (which fall back to the `slow_done >= before` bound).
fn missing_resource_id(iov: &[Viov]) -> Option<u32> {
    let mut buf = [0u8; HDR + 28];
    let n = virtio::read_chain(iov, 0, &mut buf);
    if n < HDR {
        return None;
    }
    let h = Hdr::decode(&buf[..HDR]);
    let body = &buf[HDR..n];
    let u32_at = |off: usize| (body.len() >= off + 4).then(|| le::u32(body, off));
    let id = match h.kind {
        CMD_CTX_ATTACH_RESOURCE
        | CMD_CTX_DETACH_RESOURCE
        | CMD_RESOURCE_MAP_BLOB
        | CMD_RESOURCE_UNMAP_BLOB
        | CMD_RESOURCE_UNREF
        | CMD_RESOURCE_ATTACH_BACKING
        | CMD_RESOURCE_DETACH_BACKING => u32_at(0)?,
        CMD_RESOURCE_FLUSH => u32_at(16)?,
        CMD_SET_SCANOUT | CMD_SET_SCANOUT_BLOB => u32_at(20)?,
        CMD_TRANSFER_TO_HOST_2D => u32_at(24)?,
        _ => return None,
    };
    (id != 0).then_some(id)
}

/// Extracts the created resource ID from `CMD_RESOURCE_CREATE_BLOB` or `CMD_RESOURCE_CREATE_2D` so `slow_worker` can
/// hand the `core` baton straight back to a waiting fast-lane command as soon as its target resource is registered.
fn created_resource_id(iov: &[Viov]) -> Option<u32> {
    let mut buf = [0u8; HDR + 4];
    if virtio::read_chain(iov, 0, &mut buf) < HDR + 4 {
        return None;
    }
    let kind = le::u32(&buf, 0);
    if kind == CMD_RESOURCE_CREATE_BLOB || kind == CMD_RESOURCE_CREATE_2D {
        let id = le::u32(&buf, HDR);
        (id != 0).then_some(id)
    } else {
        None
    }
}

fn slow_worker(dev: Arc<Virtio<Gpu>>) {
    crate::gpu3d_kgsl_svm::boost_thread_if_active();
    let g = dev.device();
    let concurrent_backend = g.b.as_deref().is_some_and(|b| b.concurrent_submit());
    loop {
        let job = {
            let mut l = lock(&g.lanes);
            loop {
                if g.stopping.load(Ordering::Acquire) {
                    return;
                }
                if let Some(j) = l.pick_slow_job(concurrent_backend) {
                    break j;
                }
                l = g.slow_cv.wait(l).unwrap_or_else(|e| e.into_inner());
            }
        };
        let current = !g.stopping.load(Ordering::Acquire) && {
            let _d = dev.lock();
            job.gen == g.gen.load(Ordering::Acquire) // a chain from before a reset is the old queue's: dropped
        };
        if current {
            g.work(job.head, &job.iov, job.gen, false);
        }
        let mut l = lock(&g.lanes);
        if let Some(pos) = l.active_slow.iter().position(|&(s, _, _)| s == job.seq) {
            l.active_slow.swap_remove(pos);
        }
        if l.finish_slow(current, job.created_res) {
            g.fast_wait_cv.notify_one();
        }
        g.slow_cv.notify_all();
        if l.is_idle() {
            g.idle.notify_all();
        }
    }
}

fn fast_worker(dev: Arc<Virtio<Gpu>>) {
    apply_fast_lane_priority();
    crate::gpu3d_kgsl_svm::boost_thread_if_active();
    let g = dev.device();
    loop {
        let job = {
            let mut l = lock(&g.lanes);
            loop {
                if g.stopping.load(Ordering::Acquire) {
                    return;
                }
                if let Some(j) = l.fast.pop_front() {
                    l.fast_active = true;
                    l.fast_active_res = j.created_res.map(|r| (j.seq, r));
                    l.fast_waiting += 1;
                    break j;
                }
                l = g.fast_cv.wait(l).unwrap_or_else(|e| e.into_inner());
            }
        };
        let current = !g.stopping.load(Ordering::Acquire) && {
            let _d = dev.lock();
            job.gen == g.gen.load(Ordering::Acquire)
        };
        if current && g.work(job.head, &job.iov, job.gen, true).is_none() {
            g.wait_for_slow_resource(&job.iov, Some(job.slow_before));
            if !g.stopping.load(Ordering::Acquire) {
                let still_current = {
                    let _d = dev.lock();
                    job.gen == g.gen.load(Ordering::Acquire)
                };
                if still_current {
                    g.work(job.head, &job.iov, job.gen, false);
                }
            }
        }
        let mut l = lock(&g.lanes);
        l.fast_active = false;
        l.fast_active_res = None;
        l.fast_done += 1;
        l.fast_waiting -= 1;
        if l.fast_waiting == 0 || !l.slow.is_empty() {
            g.slow_cv.notify_all();
        }
        g.fast_cv.notify_all();
        if l.is_idle() {
            g.idle.notify_all();
        }
    }
}

fn worker(dev: Arc<Virtio<Gpu>>) {
    apply_fast_lane_priority();
    crate::gpu3d_kgsl_svm::boost_thread_if_active();
    let g = dev.device();
    let concurrent_backend = g.b.as_deref().is_some_and(|b| b.concurrent_submit());
    let wake = g.wake.as_ref().expect("the 3D device's eventfd").as_raw_fd();
    let mut iov = vec![Viov::EMPTY; WORKER_IOV];
    loop {
        if g.stopping.load(Ordering::Acquire) {
            break;
        }
        let mut count = [0u8; 8];
        // SAFETY: reads 8 bytes into ours from our eventfd.
        let r = unsafe { libc::read(wake, count.as_mut_ptr().cast(), 8) };
        if r < 0 && xh_core::sys::errno() != libc::EINTR {
            break;
        }
        if g.stopping.load(Ordering::Acquire) {
            break;
        }
        let (upto, reset) = {
            let mut l = lock(&g.lanes);
            let reset = std::mem::take(&mut l.reset_requested);
            (l.kicks, reset)
        };
        if !concurrent_backend {
            g.fast_want(true);
        }
        if reset {
            if concurrent_backend {
                let mut l = lock(&g.lanes);
                let dropped = l.fast.len() as u64;
                l.fast.clear();
                l.fast_done = l.fast_done.saturating_add(dropped);
                g.fast_cv.notify_all();
                while l.fast_active && !g.stopping.load(Ordering::Acquire) {
                    l = g.fast_cv.wait(l).unwrap_or_else(|e| e.into_inner());
                }
            }
            let _gate = g.submit_gate.write().unwrap_or_else(|e| e.into_inner());
            let mut c = lock(&g.core);
            g.teardown(&mut c);
        }
        loop {
            if g.stopping.load(Ordering::Acquire) {
                break;
            }
            let (gen, popped) = {
                let _d = dev.lock();
                (g.gen.load(Ordering::Acquire), dev.pop(0, &mut iov))
            };
            let Some((head, n)) = popped else { break };
            let chain = &iov[..n];
            let hdr = peek_hdr(chain);
            if let Some(h) = hdr.filter(|h| g.slow_lane(h, chain)) {
                let created_res = created_resource_id(chain);
                let target_res = peek_body_u32(chain);
                let mut l = lock(&g.lanes);
                let after_fast = if !concurrent_backend {
                    0
                } else if h.ctx == 0 {
                    l.fast_queued
                } else if matches!(h.kind, CMD_CTX_ATTACH_RESOURCE | CMD_CTX_DETACH_RESOURCE) {
                    target_res
                        .and_then(|res| {
                            l.fast
                                .iter()
                                .rev()
                                .find(|j| j.created_res == Some(res))
                                .map(|j| j.seq)
                                .or_else(|| l.fast_active_res.and_then(|(s, r)| (r == res).then_some(s)))
                        })
                        .unwrap_or(0)
                } else {
                    0
                };
                l.slow_queued += 1;
                let seq = l.slow_queued;
                l.slow.push_back(SlowJob {
                    seq,
                    after_fast,
                    head,
                    gen,
                    ctx: h.ctx,
                    kind: h.kind,
                    created_res,
                    target_res,
                    iov: chain.to_vec(),
                });
                g.slow_cv.notify_all();
                continue;
            }
            if concurrent_backend {
                if let Some(h) = hdr.filter(|h| g.fast_lane(h)) {
                    let created_res = created_resource_id(chain);
                    let mut l = lock(&g.lanes);
                    l.fast_queued += 1;
                    let seq = l.fast_queued;
                    let slow_before = l.slow_queued;
                    l.fast.push_back(FastJob {
                        seq,
                        slow_before,
                        head,
                        gen,
                        ctx: h.ctx,
                        kind: h.kind,
                        created_res,
                        iov: chain.to_vec(),
                    });
                    g.fast_cv.notify_all();
                    continue;
                }
                if let Some(h) = hdr {
                    if h.kind == CMD_CTX_CREATE {
                        if lock(&g.core).ctx_find(h.ctx).is_some() {
                            let mut l = lock(&g.lanes);
                            while l.fast_done != l.fast_queued && !g.stopping.load(Ordering::Acquire) {
                                l = g.fast_cv.wait(l).unwrap_or_else(|e| e.into_inner());
                            }
                            while l.slow_done != l.slow_queued && !g.stopping.load(Ordering::Acquire) {
                                l = g.slow_cv.wait(l).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                    } else if h.ctx != 0
                        && !is_concurrent_cmd(h.kind)
                        && !matches!(h.kind, CMD_SET_SCANOUT_BLOB | CMD_RESOURCE_FLUSH)
                    {
                        let mut l = lock(&g.lanes);
                        while l.fast_done != l.fast_queued && !g.stopping.load(Ordering::Acquire) {
                            l = g.fast_cv.wait(l).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    if g.stopping.load(Ordering::Acquire) {
                        break;
                    }
                }
            }
            if g.work(head, chain, gen, true).is_none() {
                if concurrent_backend {
                    g.wait_inline_missing_resource(chain);
                    if g.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let current = {
                        let _d = dev.lock();
                        gen == g.gen.load(Ordering::Acquire)
                    };
                    if current {
                        g.work(head, chain, gen, false);
                    }
                } else {
                    g.wait_for_slow_resource(chain, None);
                    if g.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    g.work(head, chain, gen, false);
                }
            }
        }
        if !concurrent_backend {
            g.fast_want(false);
        }
        let mut l = lock(&g.lanes);
        l.served = upto;
        if l.is_idle() {
            g.idle.notify_all();
        }
    }
    if g.stopping.load(Ordering::Acquire) {
        let _gate = g.submit_gate.write().unwrap_or_else(|e| e.into_inner());
        let mut c = lock(&g.core);
        g.teardown(&mut c);
        drop(c);
        drop(_gate);
        g.fast_wait_cv.notify_all();
        g.fast_cv.notify_all();
        g.slow_cv.notify_all();
        g.idle.notify_all();
    }
}

impl virtio::Device for Gpu {
    fn handle(&self, _dev: &Virtio<Self>, queue: u32, _head: u16, iov: &[Viov]) -> Option<u32> {
        Some(if queue == 0 { self.serve(&mut lock(&self.core), iov).0 } else { self.serve_cursor(iov) })
    }

    fn config_read(&self, _dev: &Virtio<Self>, offset: u32, _size: u32) -> u32 {
        // events_read, events_clear, num_scanouts = 1 (or 2 when dual), num_capsets
        match offset {
            8 => {
                if self.secondary.is_some() {
                    2
                } else {
                    1
                }
            }
            12 => self.b.as_deref().map_or(0, |b| b.capset_count()),
            _ => 0,
        }
    }

    fn reset(&self, _dev: &Virtio<Self>) {
        if self.b.is_none() {
            let _gate = self.submit_gate.write().unwrap_or_else(|e| e.into_inner());
            let mut c = lock(&self.core);
            self.teardown(&mut c);
            return;
        }
        // With the device's lock held: the queues are already gone; the worker forgets the rest before its next
        // command.
        self.gen.fetch_add(1, Ordering::AcqRel);
        self.wake(true);
    }

    fn kick(&self, _dev: &Virtio<Self>, _queue: u32) {
        if !self.stopping.load(Ordering::Acquire) {
            self.wake(false);
        }
    }
}

/// The 2D virtio-gpu device at `base` (0: not on the MMIO bus), its display `width` x `height`.
pub fn create(base: u64, spi: u32, width: u32, height: u32) -> Option<GpuDev> {
    create_with(base, spi, width, height, None, Arc::new(Machine))
}

/// The virtio-gpu device with 3D (features VIRGL, RESOURCE_BLOB, CONTEXT_INIT, CREATE_GUEST_HANDLE; capsets from
/// `b`). With `b` None it is [`create`]'s 2D device.
pub fn create_3d(base: u64, spi: u32, width: u32, height: u32, b: Option<Box<dyn Gpu3d>>) -> Option<GpuDev> {
    create_3d_dual(base, spi, width, height, None, b)
}

/// [`create_3d`] with an optional secondary scanout `(width, height)` for dual-display foldables.
pub fn create_3d_dual(
    base: u64,
    spi: u32,
    width: u32,
    height: u32,
    secondary: Option<(u32, u32)>,
    b: Option<Box<dyn Gpu3d>>,
) -> Option<GpuDev> {
    create_in_dual(virtio::Registry::global(), base, spi, width, height, secondary, b, Arc::new(Machine))
}

/// [`create_3d`] on a given board (a test's).
pub fn create_with(
    base: u64,
    spi: u32,
    width: u32,
    height: u32,
    b: Option<Box<dyn Gpu3d>>,
    board: Arc<dyn Board>,
) -> Option<GpuDev> {
    create_in(virtio::Registry::global(), base, spi, width, height, b, board)
}

/// [`create_with`] on a registry of the test's own.
pub fn create_in(
    registry: &virtio::Registry,
    base: u64,
    spi: u32,
    width: u32,
    height: u32,
    b: Option<Box<dyn Gpu3d>>,
    board: Arc<dyn Board>,
) -> Option<GpuDev> {
    create_in_dual(registry, base, spi, width, height, None, b, board)
}

#[allow(clippy::too_many_arguments)]
fn create_in_dual(
    registry: &virtio::Registry,
    base: u64,
    spi: u32,
    width: u32,
    height: u32,
    secondary: Option<(u32, u32)>,
    b: Option<Box<dyn Gpu3d>>,
    board: Arc<dyn Board>,
) -> Option<GpuDev> {
    let three_d = b.is_some();
    let wake = if three_d {
        // SAFETY: a new eventfd of ours.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: as above.
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    } else {
        None
    };
    let core = Core {
        res: Vec::new(),
        scanout_resource: 0,
        scanout2_resource: 0,
        last_primary_flush_ns: 0,
        last_secondary_flush_ns: 0,
        active_scanout: 0xff,
        first_frame: false,
        blobs: three_d.then(HashMap::new),
        creating_blobs: HashSet::new(),
        ctx: Vec::new(),
        blob_bytes: 0,
        blobs_made: 0,
        blobs_unref: 0,
        blob_note_us: 0,
        noted_made: 0,
        noted_unref: 0,
        scan: Scan::default(),
        scan2: Scan::default(),
        post: None,
        display_seq: 0,
        last_posted_blob: 0,
        last_posted_rect: Rect::default(),
        last_posted_gen: 0,
        last_posted_ns: 0,
        last_posted_direct: false,
        elided_flushes: 0,
        elided_since_ns: 0,
        flush_note: FlushNote::default(),
        req: Vec::new(),
        resp: Vec::new(),
        row: Vec::new(),
    };
    let gpu = Gpu {
        width,
        height,
        secondary,
        primary_is_cover: secondary.is_some_and(|(sw, _)| width < sw),
        b,
        board,
        submit_gate: RwLock::new(()),
        core: Mutex::new(core),
        lanes: Mutex::new(Lanes::default()),
        idle: Condvar::new(),
        fast_cv: Condvar::new(),
        fast_wait_cv: Condvar::new(),
        slow_cv: Condvar::new(),
        gen: AtomicU64::new(0),
        stopping: AtomicBool::new(false),
        wake,
        dev: OnceLock::new(),
        done: OnceLock::new(),
    };
    let info = if three_d {
        virtio::Info {
            device_id: 16,
            features: F_VIRGL | F_RESOURCE_BLOB | F_CONTEXT_INIT | F_CREATE_GUEST_HANDLE,
            nqueues: 2,
            manual: 1,
        }
    } else {
        virtio::Info { device_id: 16, features: 0, nqueues: 2, manual: 0 }
    };
    let dev = Virtio::create_in(registry, base, spi, info, gpu, "virtio-gpu").ok()?;
    let g = dev.device();
    let _ = g.dev.set(Arc::downgrade(&dev));
    let weak = Arc::downgrade(&dev);
    // The display helper has a posted frame in its layer (or it was given up on): its flush goes back to the guest.
    let _ = g.done.set(Arc::new(move |seq| {
        if let Some(d) = weak.upgrade() {
            d.device().retire(0, Some(0), seq)
        }
    }));
    if let Some(b) = g.b.as_deref() {
        let weak = Arc::downgrade(&dev);
        b.set_retire(Arc::new(move |ctx, ring, fence| {
            if let Some(d) = weak.upgrade() {
                d.device().retire(ctx, Some(ring), fence)
            }
        }));
        let concurrent = b.concurrent_submit();
        let slow_workers = if concurrent { SLOW_WORKERS } else { 1 };
        let d1 = dev.clone();
        std::thread::Builder::new().name("virtio-gpu-f".into()).spawn(move || worker(d1)).ok()?;
        if concurrent {
            let d_fast = dev.clone();
            std::thread::Builder::new().name("virtio-gpu-r".into()).spawn(move || fast_worker(d_fast)).ok()?;
        }
        for i in 0..slow_workers {
            let d = dev.clone();
            std::thread::Builder::new().name(format!("virtio-gpu-s{i}")).spawn(move || slow_worker(d)).ok()?;
        }
    }
    Some(dev)
}

/// Stops the 3D device's fast/slow worker threads, drops renderer power holds immediately, and tears down all open
/// GPU contexts and blobs (non-blocking if a worker is currently stuck inside a host ioctl: that worker runs the
/// idempotent `teardown()` as soon as it returns).
pub fn shutdown(dev: &GpuDev) {
    let g = dev.device();
    g.stopping.store(true, Ordering::Release);
    if let Some(b) = g.b.as_deref() {
        b.shutdown();
    }
    {
        let mut l = lock(&g.lanes);
        let dropped = l.slow.len() as u64;
        l.slow.clear();
        l.slow_done = l.slow_done.saturating_add(dropped);
        let dropped_fast = l.fast.len() as u64;
        l.fast.clear();
        l.fast_done = l.fast_done.saturating_add(dropped_fast);
    }
    g.fast_wait_cv.notify_all();
    g.fast_cv.notify_all();
    g.slow_cv.notify_all();
    g.idle.notify_all();
    g.wake(false);
    if let Ok(_gate) = g.submit_gate.try_write() {
        if let Ok(mut c) = g.core.try_lock() {
            g.teardown(&mut c);
        }
    }
}

/// Test hook: waits until the 3D device's threads have nothing left to do.
pub fn idle(dev: &GpuDev) {
    let g = dev.device();
    if g.b.is_none() {
        return;
    }
    let mut l = lock(&g.lanes);
    while !l.is_idle() && !g.stopping.load(Ordering::Acquire) {
        l = g.idle.wait(l).unwrap_or_else(|e| e.into_inner());
    }
}

/// Test hook: whether the 3D device's fast lane (the render server's) has commands to serve (the slow lane waits).
pub fn fast_waiting(dev: &GpuDev) -> u32 {
    lock(&dev.device().lanes).fast_waiting
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod concurrent_tests {
    use super::*;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use xh_core::mmio::MmioDevice;
    use xh_core::pixels::BGRX8;
    use xh_core::virtio::testing::{self, Driver, GuestRam};

    use crate::display::Frame;
    use crate::gpu3d::{self, Entry, Errno, Gpu3d};

    #[derive(Default)]
    struct TestBoardState {
        frame: Option<Frame>,
        buffers: Vec<Box<[u8]>>,
        flushes: u32,
        flush_rect: [u32; 4],
        kms: Option<Box<[u8]>>,
        kms_writes: u32,
    }

    #[derive(Default)]
    struct TestBoard(Mutex<TestBoardState>);

    impl TestBoard {
        fn st(&self) -> std::sync::MutexGuard<'_, TestBoardState> {
            self.0.lock().unwrap()
        }

        fn display(&self, w: u32, h: u32, stride: u32, format: u32) {
            let mut s = self.st();
            let mut b = vec![0u8; (stride * h) as usize].into_boxed_slice();
            // SAFETY: the backing allocation stays in `s.buffers` for the lifetime of the test.
            let frame = unsafe { Frame::new(NonNull::new(b.as_mut_ptr()).unwrap(), b.len(), w, h, stride, format) };
            s.frame = Some(frame);
            s.buffers.push(b);
        }

        #[allow(clippy::mut_from_ref)]
        fn pixels(&self) -> &mut [u8] {
            // SAFETY: test inspects pixels only after the synchronous device command finishes.
            unsafe { self.st().frame.unwrap().bytes_mut() }
        }
    }

    impl Board for TestBoard {
        fn frame(&self) -> Option<Frame> {
            self.st().frame
        }
        fn flush(&self, x: u32, y: u32, w: u32, h: u32) {
            let mut s = self.st();
            s.flush_rect = [x, y, w, h];
            s.flushes += 1;
        }
        fn scanout_write(&self, _damage: [u32; 4], write: &mut dyn FnMut(&Frame, [u32; 4]) -> bool) -> Option<bool> {
            let view = {
                let mut s = self.st();
                let f = s.frame?;
                let buf = s.kms.as_mut()?;
                // SAFETY: `s.kms` remains allocated inside `TestBoardState` for the test's lifetime.
                let view =
                    unsafe { Frame::new(NonNull::new(buf.as_mut_ptr()).unwrap(), buf.len(), f.width, f.height, 64, BGRX8) };
                s.kms_writes += 1;
                view
            };
            Some(write(&view, [0, 0, view.width, view.height]))
        }
        fn direct(&self) -> bool {
            false
        }
        fn post(
            &self,
            _entries: &[Entry],
            _offset: u64,
            _stride: u32,
            _width: u32,
            _height: u32,
            _rect: [u32; 4],
            _seq: u64,
            _done: &Done,
        ) -> bool {
            false
        }
        fn guest_frame(&self, _lit: bool) -> bool {
            true
        }
        fn boot_framebuffer(&self) -> u64 {
            0
        }
    }

    #[derive(Default)]
    struct DestroyGateState {
        block_ctx: u32,
        entered: bool,
        release: bool,
    }

    #[derive(Default)]
    struct DestroyGate {
        mu: Mutex<DestroyGateState>,
        cv: Condvar,
    }

    #[derive(Default)]
    struct BlobBarrierState {
        entered: usize,
        in_flight: usize,
        max_in_flight: usize,
    }

    #[derive(Default)]
    struct BlobBarrier {
        mu: Mutex<BlobBarrierState>,
        cv: Condvar,
    }

    impl BlobBarrier {
        fn enter_and_wait(&self) {
            let mut s = self.mu.lock().unwrap();
            s.entered += 1;
            s.in_flight += 1;
            s.max_in_flight = s.max_in_flight.max(s.in_flight);
            self.cv.notify_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while s.entered < 2 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (guard, _) = self.cv.wait_timeout(s, rem).unwrap();
                s = guard;
            }
            s.in_flight -= 1;
        }
    }

    #[derive(Default)]
    struct ResHoldState {
        held: HashSet<u32>,
        entered: Vec<u32>,
    }

    #[derive(Default)]
    struct ResHold {
        mu: Mutex<ResHoldState>,
        cv: Condvar,
    }

    impl ResHold {
        fn hold(&self, res: u32) {
            self.mu.lock().unwrap().held.insert(res);
        }

        fn release(&self, res: u32) {
            let mut s = self.mu.lock().unwrap();
            s.held.remove(&res);
            self.cv.notify_all();
        }

        fn enter(&self, res: u32) {
            let mut s = self.mu.lock().unwrap();
            s.entered.push(res);
            self.cv.notify_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while s.held.contains(&res) {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for release of res {res}");
                let (guard, _) = self.cv.wait_timeout(s, rem).unwrap();
                s = guard;
            }
        }

        fn wait_entered(&self, res: u32) {
            let mut s = self.mu.lock().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !s.entered.contains(&res) {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "res {res} did not enter create_blob");
                let (guard, _) = self.cv.wait_timeout(s, rem).unwrap();
                s = guard;
            }
        }
    }

    #[derive(Default)]
    struct ProbeGpu {
        dev: OnceLock<Weak<Virtio<Gpu>>>,
        retire: Mutex<Option<gpu3d::Retire>>,
        scanout_gen_enabled: AtomicBool,
        scanout_gen: AtomicU64,
        records: Mutex<Vec<(&'static str, bool)>>,
        events: Mutex<Vec<(&'static str, u32, u32)>>,
        destroy_gate: Option<Arc<DestroyGate>>,
        blob_barrier: Option<Arc<BlobBarrier>>,
        res_hold: Option<Arc<ResHold>>,
    }

    impl ProbeGpu {
        fn record_core_unlocked(&self, op: &'static str) {
            if let Some(dev) = self.dev.get().and_then(Weak::upgrade) {
                let unlocked = dev.device().core.try_lock().is_ok();
                self.records.lock().unwrap().push((op, unlocked));
            }
        }
    }

    impl Gpu3d for Arc<ProbeGpu> {
        fn capset_count(&self) -> u32 {
            1
        }
        fn capset_info(&self, index: u32) -> Option<(u32, u32, u32)> {
            (index == 0).then_some((6, 0, 64))
        }
        fn capset(&self, _id: u32, _version: u32, _out: &mut [u8]) -> usize {
            0
        }
        fn ctx_create(&self, _ctx: u32, _capset: u32, _name: &[u8]) -> Result<(), Errno> {
            Ok(())
        }
        fn ctx_destroy(&self, ctx: u32) {
            self.record_core_unlocked("ctx_destroy");
            self.events.lock().unwrap().push(("ctx_destroy", ctx, 0));
            if let Some(gate) = &self.destroy_gate {
                let mut g = gate.mu.lock().unwrap();
                if ctx == g.block_ctx {
                    g.entered = true;
                    gate.cv.notify_all();
                    while !g.release {
                        g = gate.cv.wait(g).unwrap();
                    }
                }
            }
        }
        fn submit(&self, ctx: u32, _commands: &[u8]) -> Result<(), Errno> {
            self.record_core_unlocked("submit");
            self.events.lock().unwrap().push(("submit", ctx, 0));
            Ok(())
        }
        fn submit_fence(&self, ctx: u32, ring: u32, fence: u64) -> Result<(), Errno> {
            if let Some(r) = self.retire.lock().unwrap().clone() {
                r(ctx, ring, fence);
            }
            Ok(())
        }
        fn create_blob(
            &self,
            ctx: u32,
            res: u32,
            _blob_mem: u32,
            _flags: u32,
            _blob_id: u64,
            _size: u64,
            _entries: &[Entry],
        ) -> Result<(), Errno> {
            self.record_core_unlocked("create_blob");
            self.events.lock().unwrap().push(("create_blob", ctx, res));
            if let Some(barrier) = &self.blob_barrier {
                barrier.enter_and_wait();
            }
            if let Some(hold) = &self.res_hold {
                hold.enter(res);
            }
            Ok(())
        }
        fn map_blob(&self, _res: u32) -> Result<(u64, u32), Errno> {
            Err(Errno(libc::EINVAL))
        }
        fn attach(&self, ctx: u32, res: u32, attach: bool) -> Result<(), Errno> {
            self.record_core_unlocked("attach");
            self.events.lock().unwrap().push((if attach { "attach" } else { "detach" }, ctx, res));
            Ok(())
        }
        fn unref(&self, res: u32) {
            self.record_core_unlocked("unref");
            self.events.lock().unwrap().push(("unref", 0, res));
        }
        fn set_retire(&self, retire: gpu3d::Retire) {
            *self.retire.lock().unwrap() = Some(retire);
        }
        fn concurrent_submit(&self) -> bool {
            true
        }
        fn scanout_write_gen(&self) -> Option<u64> {
            self.scanout_gen_enabled.load(Ordering::Acquire).then(|| self.scanout_gen.load(Ordering::Acquire))
        }
    }

    struct Harness {
        ram: GuestRam,
        d: Driver,
        board: Arc<TestBoard>,
        dev: GpuDev,
    }

    impl Harness {
        fn new(spi: u32, probe: Arc<ProbeGpu>) -> Harness {
            testing::install();
            let ram = GuestRam::new(1 << 20);
            let board = Arc::new(TestBoard::default());
            board.display(8, 4, 32, BGRX8);
            let reg = virtio::Registry::new();
            let dev = create_in(&reg, 0, spi, 8, 4, Some(Box::new(probe.clone())), board.clone()).unwrap();
            let _ = probe.dev.set(Arc::downgrade(&dev));
            let d = Driver::up(dev.clone() as Arc<dyn MmioDevice>, 0x59, 2, 16, ram.pa(0x10000)).unwrap();
            Harness { ram, d, board, dev }
        }

        fn run_cmd(&mut self, words: u32, extra: &[(u64, u64)]) -> u32 {
            let (req, extra_off, resp) = (self.ram.pa(0x30000), self.ram.pa(0x32000), self.ram.pa(0x31000));
            for (i, &(addr, len)) in extra.iter().enumerate() {
                self.ram.set_u64(0x32000 + i * 16, addr);
                self.ram.set_u64(0x32008 + i * 16, len);
            }
            self.ram.fill(0x31000, 0xee, 32);
            if extra.is_empty() {
                self.d.send(0, &[(req, words * 4, false), (resp, 24, true)], false);
            } else {
                self.d.send(
                    0,
                    &[(req, words * 4, false), (extra_off, (extra.len() * 16) as u32, false), (resp, 24, true)],
                    false,
                );
            }
            self.d.kick(0);
            idle(&self.dev);
            let mut n = 0;
            while self.d.reap(0).is_some() {
                n += 1;
            }
            assert_eq!(n, 1);
            self.ram.u32(0x31000)
        }

        fn prep(&self, words: &[(usize, u32)]) {
            self.ram.fill(0x30000, 0, 256);
            for &(i, v) in words {
                self.ram.set_u32(0x30000 + i * 4, v);
            }
        }

        fn create_ctx(&mut self, ctx: u32, name: &[u8]) {
            self.prep(&[(0, CMD_CTX_CREATE), (4, ctx), (6, name.len() as u32), (7, 6)]);
            self.ram.write(0x30000 + 32, name);
            assert_eq!(self.run_cmd(24, &[]), RESP_OK_NODATA);
        }

        fn send_slot(&mut self, slot: usize, req_words: u32, words: &[(usize, u32)]) -> (u16, usize) {
            let req = 0x50000 + slot * 0x100;
            let resp = 0x52000 + slot * 0x40;
            let head = (slot * 2) as u16;
            self.ram.fill(req, 0, 0x100);
            self.ram.fill(resp, 0xee, 0x40);
            for &(i, v) in words {
                self.ram.set_u32(req + i * 4, v);
            }
            self.d.send_at(0, head, &[(self.ram.pa(req), req_words * 4, false), (self.ram.pa(resp), 24, true)], false);
            (head, resp)
        }

        fn reap_until(&mut self, reaped: &mut Vec<u32>, head: u32) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !reaped.contains(&head) && std::time::Instant::now() < deadline {
                if let Some((h, _)) = self.d.reap(0) {
                    reaped.push(h);
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            assert!(reaped.contains(&head), "timed out waiting for head {head}; got {reaped:?}");
        }
    }

    #[test]
    fn concurrent_3d_ops_release_core_during_renderer_calls() {
        let gate = Arc::new(DestroyGate {
            mu: Mutex::new(DestroyGateState { block_ctx: 5, entered: false, release: false }),
            cv: Condvar::new(),
        });
        let probe = Arc::new(ProbeGpu { destroy_gate: Some(gate.clone()), ..Default::default() });
        let mut h = Harness::new(146, probe.clone());

        for (ctx, name) in [(5u32, b"test".as_slice()), (6u32, b"xnu:backboardd".as_slice())] {
            h.prep(&[(0, CMD_CTX_CREATE), (4, ctx), (6, name.len() as u32), (7, 6)]);
            h.ram.write(0x30000 + 32, name);
            assert_eq!(h.run_cmd(24, &[]), RESP_OK_NODATA);
        }

        // HOST3D blob (ctx 5, res 10) and HOST3D_GUEST blob (ctx 6, res 11).
        h.prep(&[(0, CMD_RESOURCE_CREATE_BLOB), (4, 5), (6, 10), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 16384)]);
        assert_eq!(h.run_cmd(14, &[]), RESP_OK_NODATA);

        let backing = h.ram.pa(0x40000);
        h.prep(&[
            (0, CMD_RESOURCE_CREATE_BLOB),
            (4, 6),
            (6, 11),
            (7, gpu3d::BLOB_HOST3D_GUEST),
            (8, gpu3d::BLOB_FLAG_MAPPABLE | gpu3d::BLOB_FLAG_GUEST_HANDLE),
            (9, 1),
            (12, 0x1000),
        ]);
        assert_eq!(h.run_cmd(14, &[(backing, 0x1000)]), RESP_OK_NODATA);

        // Attach (fast and slow ctx), detach, submit, and unref (blob + 2D + missing).
        h.prep(&[(0, CMD_CTX_ATTACH_RESOURCE), (4, 6), (6, 11)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_CTX_ATTACH_RESOURCE), (4, 5), (6, 11)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_CTX_DETACH_RESOURCE), (4, 5), (6, 11)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_SUBMIT_3D), (4, 5), (6, 4), (8, 0x1234_5678)]);
        assert_eq!(h.run_cmd(9, &[]), RESP_OK_NODATA);

        h.prep(&[(0, CMD_RESOURCE_UNREF), (6, 11)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_RESOURCE_UNREF), (6, 10)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);

        h.prep(&[(0, CMD_RESOURCE_CREATE_2D), (6, 12), (7, FMT_RGBA), (8, 8), (9, 4)]);
        assert_eq!(h.run_cmd(10, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_RESOURCE_UNREF), (6, 12)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_RESOURCE_UNREF), (6, 999)]);
        assert_eq!(h.run_cmd(8, &[]), RESP_ERR_INVALID_RESOURCE_ID);

        // Set up a scanout blob (res 20) so we can verify fast-lane flush proceeds while slow ctx_destroy blocks.
        h.prep(&[
            (0, CMD_RESOURCE_CREATE_BLOB),
            (6, 20),
            (7, gpu3d::BLOB_GUEST),
            (8, gpu3d::BLOB_FLAG_GUEST_HANDLE),
            (9, 1),
            (12, 0x1000),
        ]);
        assert_eq!(h.run_cmd(14, &[(backing, 0x1000)]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_SET_SCANOUT_BLOB), (8, 8), (9, 4), (11, 20), (12, 8), (13, 4), (14, FMT_BGRX), (16, 32)]);
        assert_eq!(h.run_cmd(24, &[]), RESP_OK_NODATA);

        let (req0, resp0) = (0x33000usize, 0x34000usize);
        let (req1, resp1) = (0x33400usize, 0x34100usize);
        h.ram.fill(req0, 0, 64);
        h.ram.fill(resp0, 0xee, 32);
        h.ram.set_u32(req0, CMD_CTX_DESTROY);
        h.ram.set_u32(req0 + 16, 5);
        h.d.send_at(0, 0, &[(h.ram.pa(req0), 6 * 4, false), (h.ram.pa(resp0), 24, true)], false);
        h.d.kick(0);

        {
            let mut st = gate.mu.lock().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !st.entered {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "slow ctx_destroy did not enter ProbeGpu::ctx_destroy");
                let (guard, _) = gate.cv.wait_timeout(st, rem).unwrap();
                st = guard;
            }
        }

        h.ram.fill(req1, 0, 64);
        h.ram.fill(resp1, 0xee, 32);
        for (i, v) in [(0, CMD_RESOURCE_FLUSH), (8, 8), (9, 4), (10, 20)] {
            h.ram.set_u32(req1 + i * 4, v);
        }
        h.d.send_at(0, 2, &[(h.ram.pa(req1), 12 * 4, false), (h.ram.pa(resp1), 24, true)], false);
        h.d.kick(0);

        let mut reaped = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !reaped.contains(&2) && std::time::Instant::now() < deadline {
            if let Some((head, _)) = h.d.reap(0) {
                reaped.push(head);
            } else {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        assert_eq!(reaped, vec![2], "fast-lane flush must finish while slow ctx_destroy blocks");
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);
        assert_eq!(h.board.st().flushes, 1);

        {
            let mut st = gate.mu.lock().unwrap();
            st.release = true;
            gate.cv.notify_all();
        }
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert!(reaped.contains(&0));
        assert_eq!(h.ram.u32(resp0), RESP_OK_NODATA);

        h.prep(&[(0, CMD_CTX_DESTROY), (4, 6)]);
        assert_eq!(h.run_cmd(6, &[]), RESP_OK_NODATA);

        let records = probe.records.lock().unwrap();
        assert!(records.iter().all(|&(_, unlocked)| unlocked), "self.core held during callback: {records:?}");
        for expected in ["create_blob", "attach", "submit", "unref", "ctx_destroy"] {
            assert!(records.iter().any(|&(op, _)| op == expected), "missing callback record for {expected}");
        }
        drop(records);
        shutdown(&h.dev);
    }

    #[test]
    fn non_direct_bgrx_flush_elided_until_scanout_gen_advances() {
        let probe = Arc::new(ProbeGpu::default());
        probe.scanout_gen_enabled.store(true, Ordering::Release);
        let mut h = Harness::new(147, probe.clone());

        h.ram.fill(0x40000, 0x22, 0x1000);
        let backing = h.ram.pa(0x40000);
        h.prep(&[
            (0, CMD_RESOURCE_CREATE_BLOB),
            (6, 20),
            (7, gpu3d::BLOB_GUEST),
            (8, gpu3d::BLOB_FLAG_GUEST_HANDLE),
            (9, 1),
            (12, 0x1000),
        ]);
        assert_eq!(h.run_cmd(14, &[(backing, 0x1000)]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_SET_SCANOUT_BLOB), (8, 8), (9, 4), (11, 20), (12, 8), (13, 4), (14, FMT_BGRX), (16, 32)]);
        assert_eq!(h.run_cmd(24, &[]), RESP_OK_NODATA);

        let flush = |h: &mut Harness, x: u32, y: u32, w: u32, hh: u32| {
            h.prep(&[(0, CMD_RESOURCE_FLUSH), (6, x), (7, y), (8, w), (9, hh), (10, 20)]);
            assert_eq!(h.run_cmd(12, &[]), RESP_OK_NODATA);
        };

        // gen = 0: never elided (2 flushes -> 2 board flushes).
        flush(&mut h, 0, 0, 8, 4);
        flush(&mut h, 0, 0, 8, 4);
        assert_eq!(h.board.st().flushes, 2);
        assert_eq!(h.board.pixels()[0], 0x22);

        // gen = 1: first flush copies and flushes; consecutive flushes within 250 ms elide copy + board.flush().
        probe.scanout_gen.store(1, Ordering::Release);
        flush(&mut h, 0, 0, 8, 4);
        assert_eq!(h.board.st().flushes, 3);
        assert_eq!(h.board.pixels()[0], 0x22);

        h.ram.fill(0x40000, 0x77, 0x1000);
        flush(&mut h, 0, 0, 8, 4);
        flush(&mut h, 1, 1, 4, 2);
        assert_eq!(h.board.st().flushes, 3, "unchanged non-direct BGRX flushes must elide within 250 ms");
        assert_eq!(h.board.pixels()[0], 0x22, "elided flush must skip pixel copy");

        // Advancing scanout_write_gen to 2 forces a fresh copy and board.flush().
        probe.scanout_gen.store(2, Ordering::Release);
        flush(&mut h, 0, 0, 8, 4);
        assert_eq!(h.board.st().flushes, 4);
        assert_eq!(h.board.pixels()[0], 0x77);

        // Non-direct DRM scanout_write() path also elides within 250 ms until gen advances.
        h.board.st().kms = Some(vec![0u8; 64 * 4].into_boxed_slice());
        probe.scanout_gen.store(3, Ordering::Release);
        flush(&mut h, 0, 0, 8, 4);
        flush(&mut h, 0, 0, 8, 4);
        assert_eq!(h.board.st().kms_writes, 1);

        probe.scanout_gen.store(4, Ordering::Release);
        flush(&mut h, 0, 0, 8, 4);
        assert_eq!(h.board.st().kms_writes, 2);

        shutdown(&h.dev);
    }

    #[test]
    fn concurrent_slow_contexts_run_create_blob_in_parallel() {
        let barrier = Arc::new(BlobBarrier::default());
        let probe = Arc::new(ProbeGpu { blob_barrier: Some(barrier.clone()), ..Default::default() });
        let mut h = Harness::new(148, probe);
        h.create_ctx(2, b"app2");
        h.create_ctx(3, b"app3");

        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 10), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp1) = h.send_slot(
            1,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 11), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);
        idle(&h.dev);

        let mut reaped = Vec::new();
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 2);
        assert_eq!(h.ram.u32(resp0), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);
        let st = barrier.mu.lock().unwrap();
        assert_eq!(st.entered, 2);
        assert_eq!(st.max_in_flight, 2, "two slow contexts must run CREATE_BLOB concurrently");
        drop(st);
        shutdown(&h.dev);
    }

    #[test]
    fn same_context_slow_cmds_stay_fifo() {
        let hold = Arc::new(ResHold::default());
        hold.hold(10);
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(149, probe.clone());
        h.create_ctx(2, b"app2");
        h.create_ctx(3, b"app3");

        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 10), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp1) = h.send_slot(1, 9, &[(0, CMD_SUBMIT_3D), (4, 2), (6, 4), (8, 0x1234_5678)]);
        let (head2, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 20), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);

        hold.wait_entered(10);
        let mut reaped = Vec::new();
        h.reap_until(&mut reaped, u32::from(head2));
        assert_eq!(h.ram.u32(resp2), RESP_OK_NODATA);
        assert!(
            !probe.events.lock().unwrap().contains(&("submit", 2, 0)),
            "same-context SUBMIT_3D must wait behind blocked CREATE_BLOB even when second slow worker is idle"
        );

        hold.release(10);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 3);
        assert_eq!(h.ram.u32(resp0), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);

        let ev = probe.events.lock().unwrap();
        let pos_blob = ev.iter().position(|&e| e == ("create_blob", 2, 10)).unwrap();
        let pos_submit = ev.iter().position(|&e| e == ("submit", 2, 0)).unwrap();
        assert!(pos_blob < pos_submit, "expected FIFO order on ctx 2: {ev:?}");
        drop(ev);
        shutdown(&h.dev);
    }

    #[test]
    fn fast_wait_res_prioritizes_target_slow_context() {
        let hold = Arc::new(ResHold::default());
        hold.hold(40);
        hold.hold(50);
        hold.hold(21);
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(150, probe.clone());
        h.create_ctx(1, b"xnu:backboardd");
        h.create_ctx(2, b"app2");
        h.create_ctx(3, b"app3");
        h.create_ctx(4, b"app4");
        h.create_ctx(5, b"app5");

        let (head0, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 4), (6, 40), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head1, resp1) = h.send_slot(
            1,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 5), (6, 50), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);
        hold.wait_entered(40);
        hold.wait_entered(50);

        let (head2, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 21), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head3, resp3) = h.send_slot(
            3,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 22), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp4) = h.send_slot(4, 9, &[(0, CMD_SUBMIT_3D), (4, 3), (6, 4), (8, 0xabcd_0003)]);
        let (_, resp5) = h.send_slot(
            5,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 31), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head6, resp6) = h.send_slot(6, 8, &[(0, CMD_CTX_ATTACH_RESOURCE), (4, 1), (6, 31)]);
        h.d.kick(0);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            {
                let l = lock(&h.dev.device().lanes);
                if l.fast_wait_active && l.fast_wait_res == 31 {
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline, "fast lane did not start waiting on res 31");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        hold.release(50);
        let mut reaped = Vec::new();
        h.reap_until(&mut reaped, u32::from(head6));
        assert!(reaped.contains(&u32::from(head1)));
        assert!(!reaped.contains(&u32::from(head0)));
        assert!(!reaped.contains(&u32::from(head2)));
        assert!(!reaped.contains(&u32::from(head3)));
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp4), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp5), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp6), RESP_OK_NODATA);

        hold.release(21);
        hold.release(40);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 7);
        for resp in [resp0, resp2, resp3] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }

        let ev = probe.events.lock().unwrap();
        let pos_submit3 = ev.iter().position(|&e| e == ("submit", 3, 0)).unwrap();
        let pos_blob31 = ev.iter().position(|&e| e == ("create_blob", 3, 31)).unwrap();
        let pos_blob21 = ev.iter().position(|&e| e == ("create_blob", 2, 21)).unwrap();
        let pos_blob22 = ev.iter().position(|&e| e == ("create_blob", 2, 22)).unwrap();
        assert!(
            pos_submit3 < pos_blob31 && pos_blob31 < pos_blob21 && pos_blob21 < pos_blob22,
            "ctx 3 work for fast_wait_res=31 must preempt unrelated ctx 2 queue: {ev:?}"
        );
        drop(ev);
        shutdown(&h.dev);
    }

    #[test]
    fn ctx_zero_unref_acts_as_slow_barrier_and_orders_cross_ctx_attach() {
        let hold = Arc::new(ResHold::default());
        hold.hold(11);
        hold.hold(60);
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(151, probe.clone());
        h.create_ctx(2, b"app2");
        h.create_ctx(3, b"app3");

        h.prep(&[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 10), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)]);
        assert_eq!(h.run_cmd(14, &[]), RESP_OK_NODATA);
        probe.events.lock().unwrap().clear();

        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 11), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head1, resp1) = h.send_slot(
            1,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 12), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp2) = h.send_slot(2, 8, &[(0, CMD_RESOURCE_UNREF), (4, 0), (6, 10)]);
        let (_, resp3) = h.send_slot(
            3,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 13), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);

        hold.wait_entered(11);
        let mut reaped = Vec::new();
        h.reap_until(&mut reaped, u32::from(head1));
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while lock(&h.dev.device().lanes).slow_queued < 4 {
            assert!(std::time::Instant::now() < deadline, "slow jobs did not finish queuing");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        {
            let ev = probe.events.lock().unwrap();
            assert!(!ev.contains(&("unref", 0, 10)), "ctx=0 UNREF must wait behind active slow job: {ev:?}");
            assert!(!ev.contains(&("create_blob", 3, 13)), "later slow job must wait behind ctx=0 barrier: {ev:?}");
        }

        hold.release(11);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 4);
        for resp in [resp0, resp2, resp3] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }
        {
            let ev = probe.events.lock().unwrap();
            let pos11 = ev.iter().position(|&e| e == ("create_blob", 2, 11)).unwrap();
            let pos12 = ev.iter().position(|&e| e == ("create_blob", 3, 12)).unwrap();
            let pos_unref = ev.iter().position(|&e| e == ("unref", 0, 10)).unwrap();
            let pos13 = ev.iter().position(|&e| e == ("create_blob", 3, 13)).unwrap();
            assert!(pos11 < pos_unref && pos12 < pos_unref && pos_unref < pos13, "unexpected barrier order: {ev:?}");
        }

        // Cross-context dependency: ctx 2 CTX_ATTACH_RESOURCE(res=60) must wait for ctx 3 CREATE_BLOB(res=60).
        probe.events.lock().unwrap().clear();
        let (_, resp_c) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 60), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp_a) = h.send_slot(1, 8, &[(0, CMD_CTX_ATTACH_RESOURCE), (4, 2), (6, 60)]);
        h.d.kick(0);
        hold.wait_entered(60);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while lock(&h.dev.device().lanes).slow_queued < 6 {
            assert!(std::time::Instant::now() < deadline, "cross-ctx attach did not queue");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            !probe.events.lock().unwrap().contains(&("attach", 2, 60)),
            "cross-context attach must wait until CREATE_BLOB(res=60) finishes"
        );
        hold.release(60);
        idle(&h.dev);
        reaped.clear();
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 2);
        assert_eq!(h.ram.u32(resp_c), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp_a), RESP_OK_NODATA);
        let ev = probe.events.lock().unwrap();
        let pos_c = ev.iter().position(|&e| e == ("create_blob", 3, 60)).unwrap();
        let pos_a = ev.iter().position(|&e| e == ("attach", 2, 60)).unwrap();
        assert!(pos_c < pos_a, "expected CREATE_BLOB before cross-context ATTACH: {ev:?}");
        drop(ev);
        shutdown(&h.dev);
    }

    #[test]
    fn pick_slow_job_holds_second_worker_while_fast_wait_target_ctx_active() {
        let mk_job = |seq: u64, ctx: u32, kind: u32, created_res: Option<u32>| SlowJob {
            seq,
            after_fast: 0,
            head: seq as u16,
            gen: 0,
            ctx,
            kind,
            created_res,
            target_res: None,
            iov: Vec::new(),
        };

        // Case 1: target ctx=2 is directly running fast_wait_res=31 in active_slow while unrelated ctx=3 is queued.
        let mut lanes = Lanes {
            fast_wait_active: true,
            fast_wait_res: 31,
            fast_wait_before: 2,
            ..Lanes::default()
        };
        lanes.active_slow.push((1, 2, Some(31)));
        lanes.slow.push_back(mk_job(2, 3, CMD_RESOURCE_CREATE_BLOB, Some(40)));
        assert!(
            lanes.pick_slow_job(true).is_none(),
            "second worker must stay idle while target ctx=2 is actively creating fast_wait_res=31"
        );
        lanes.active_slow.clear();
        lanes.fast_wait_active = false;
        lanes.fast_wait_res = 0;
        let picked = lanes.pick_slow_job(true).expect("unrelated ctx=3 job must resume once fast wait clears");
        assert_eq!((picked.seq, picked.ctx), (2, 3));

        // Case 2: target ctx=2 is running an earlier job in active_slow with res=31 queued behind unrelated ctx=3.
        let mut lanes = Lanes {
            fast_wait_active: true,
            fast_wait_res: 31,
            fast_wait_before: 3,
            ..Lanes::default()
        };
        lanes.active_slow.push((1, 2, None));
        lanes.slow.push_back(mk_job(2, 3, CMD_RESOURCE_CREATE_BLOB, Some(40)));
        lanes.slow.push_back(mk_job(3, 2, CMD_RESOURCE_CREATE_BLOB, Some(31)));
        assert!(
            lanes.pick_slow_job(true).is_none(),
            "must hold second worker while target ctx=2 has an active job ahead of queued res=31"
        );
        lanes.active_slow.clear();
        let target_job = lanes.pick_slow_job(true).expect("must pick ctx=2 res=31 once earlier ctx=2 job finishes");
        assert_eq!((target_job.seq, target_job.ctx, target_job.created_res), (3, 2, Some(31)));
        assert!(
            lanes.pick_slow_job(true).is_none(),
            "must keep holding second worker while ctx=2 runs res=31 in active_slow"
        );
        lanes.active_slow.clear();
        lanes.fast_wait_active = false;
        lanes.fast_wait_res = 0;
        let picked = lanes.pick_slow_job(true).expect("must pick ctx=3 once target ctx=2 finishes");
        assert_eq!((picked.seq, picked.ctx), (2, 3));

        // Case 3: target_res already retired (not in slow or active_slow) must not starve unrelated ctx=3.
        let mut lanes = Lanes {
            fast_wait_active: true,
            fast_wait_res: 99,
            fast_wait_before: 2,
            ..Lanes::default()
        };
        lanes.slow.push_back(mk_job(2, 3, CMD_RESOURCE_CREATE_BLOB, Some(40)));
        let picked = lanes.pick_slow_job(true).expect("absent fast_wait_res must fall back to unrelated work");
        assert_eq!((picked.seq, picked.ctx), (2, 3));

        // Case 4: ctx=0 barrier ahead of target ctx=2 when ctx=2 is not active must still run to avoid deadlock.
        let mut lanes = Lanes {
            fast_wait_active: true,
            fast_wait_res: 31,
            fast_wait_before: 2,
            ..Lanes::default()
        };
        lanes.slow.push_back(mk_job(1, 0, CMD_RESOURCE_UNREF, None));
        lanes.slow.push_back(mk_job(2, 2, CMD_RESOURCE_CREATE_BLOB, Some(31)));
        let barrier = lanes.pick_slow_job(true).expect("ctx=0 barrier blocking target ctx must not deadlock");
        assert_eq!((barrier.seq, barrier.ctx), (1, 0));

        // End-to-end verification with live slow_worker threads: freeing worker 0 while ctx 3 creates res=31
        // keeps ctx 2 queued until res=31 finishes, then wakes worker to drain ctx 2 without stranding it.
        let hold = Arc::new(ResHold::default());
        hold.hold(40);
        hold.hold(31);
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(152, probe.clone());
        h.create_ctx(1, b"xnu:backboardd");
        h.create_ctx(2, b"app2");
        h.create_ctx(3, b"app3");
        h.create_ctx(4, b"app4");

        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 4), (6, 40), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp1) = h.send_slot(
            1,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 3), (6, 31), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);
        hold.wait_entered(40);
        hold.wait_entered(31);

        let (_, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 21), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp3) = h.send_slot(3, 8, &[(0, CMD_CTX_ATTACH_RESOURCE), (4, 1), (6, 31)]);
        h.d.kick(0);

        {
            let g = h.dev.device();
            let mut l = lock(&g.lanes);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !(l.fast_wait_active && l.fast_wait_res == 31 && l.slow_queued == 3) {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for fast_wait_res=31");
                let (guard, _) = g.slow_cv.wait_timeout(l, rem).unwrap();
                l = guard;
            }
        }

        hold.release(40);
        {
            let g = h.dev.device();
            let mut l = lock(&g.lanes);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while l.slow_done < 1 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for unrelated worker 0 to retire res=40");
                let (guard, _) = g.slow_cv.wait_timeout(l, rem).unwrap();
                l = guard;
            }
            assert_eq!(l.active_slow.len(), 1);
            assert_eq!(l.active_slow[0].1, 3);
            assert_eq!(l.slow.len(), 1);
            assert_eq!(l.slow[0].ctx, 2);
        }
        assert!(
            !probe.events.lock().unwrap().contains(&("create_blob", 2, 21)),
            "unrelated ctx=2 job must stay queued while ctx=3 creates fast_wait_res=31"
        );

        hold.release(31);
        idle(&h.dev);
        let mut reaped = Vec::new();
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 4);
        for resp in [resp0, resp1, resp2, resp3] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }

        let ev = probe.events.lock().unwrap();
        let pos31 = ev.iter().position(|&e| e == ("create_blob", 3, 31)).unwrap();
        let pos21 = ev.iter().position(|&e| e == ("create_blob", 2, 21)).unwrap();
        assert!(pos31 < pos21, "ctx=3 res=31 must complete before unrelated ctx=2 res=21 starts: {ev:?}");
        drop(ev);
        shutdown(&h.dev);
    }

    #[test]
    fn fast_lane_sched_attr_and_priority_keep_sched_other() {
        let attr = fast_lane_sched_attr();
        assert_eq!(attr.size, std::mem::size_of::<SchedAttr>() as u32);
        assert_eq!(attr.policy, 0);
        assert_eq!(attr.flags, 0x08 | 0x20);
        assert_eq!(attr.nice, -5);
        assert_eq!(attr.priority, 0);
        assert_eq!(attr.util_min, 384);
        assert_eq!(attr.util_max, 0);

        // Verify applying priority on an ephemeral thread handles both CAP_SYS_NICE and non-root fallback cleanly.
        std::thread::spawn(apply_fast_lane_priority).join().unwrap();
    }

    #[test]
    fn fast_create_blob_does_not_block_display_flush_or_slow_dispatch() {
        let hold = Arc::new(ResHold::default());
        hold.hold(100);
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(153, probe.clone());
        h.create_ctx(1, b"xnu:backboardd");
        h.create_ctx(2, b"app2");

        let backing = h.ram.pa(0x40000);
        h.prep(&[
            (0, CMD_RESOURCE_CREATE_BLOB),
            (6, 20),
            (7, gpu3d::BLOB_GUEST),
            (8, gpu3d::BLOB_FLAG_GUEST_HANDLE),
            (9, 1),
            (12, 0x1000),
        ]);
        assert_eq!(h.run_cmd(14, &[(backing, 0x1000)]), RESP_OK_NODATA);
        h.prep(&[(0, CMD_SET_SCANOUT_BLOB), (8, 8), (9, 4), (11, 20), (12, 8), (13, 4), (14, FMT_BGRX), (16, 32)]);
        assert_eq!(h.run_cmd(24, &[]), RESP_OK_NODATA);
        probe.events.lock().unwrap().clear();

        let (head0, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, 100), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);
        hold.wait_entered(100);

        let (head1, resp1) = h.send_slot(1, 12, &[(0, CMD_RESOURCE_FLUSH), (8, 8), (9, 4), (10, 20)]);
        let (head2, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 200), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        h.d.kick(0);

        let mut reaped = Vec::new();
        h.reap_until(&mut reaped, u32::from(head1));
        h.reap_until(&mut reaped, u32::from(head2));
        assert!(!reaped.contains(&u32::from(head0)), "fast CREATE_BLOB(100) must still be held");
        assert_eq!(h.ram.u32(resp1), RESP_OK_NODATA);
        assert_eq!(h.ram.u32(resp2), RESP_OK_NODATA);
        assert_eq!(h.board.st().flushes, 1);
        assert!(probe.events.lock().unwrap().contains(&("create_blob", 2, 200)));

        hold.release(100);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 3);
        assert_eq!(h.ram.u32(resp0), RESP_OK_NODATA);
        assert_eq!(fast_waiting(&h.dev), 0);
        shutdown(&h.dev);
    }

    #[test]
    fn ctx_zero_unref_waits_for_earlier_fast_and_slow_work() {
        let hold = Arc::new(ResHold::default());
        let probe = Arc::new(ProbeGpu { res_hold: Some(hold.clone()), ..Default::default() });
        let mut h = Harness::new(154, probe.clone());
        h.create_ctx(1, b"xnu:backboardd");
        h.create_ctx(2, b"app2");

        for res in [300u32, 400] {
            h.prep(&[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, res), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)]);
            assert_eq!(h.run_cmd(14, &[]), RESP_OK_NODATA);
            h.prep(&[(0, CMD_CTX_ATTACH_RESOURCE), (4, 2), (6, res)]);
            assert_eq!(h.run_cmd(8, &[]), RESP_OK_NODATA);
        }

        let dev_lanes = Arc::clone(&h.dev);
        let wait_queued = move |fast_target: u64, slow_target: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                {
                    let l = lock(&dev_lanes.device().lanes);
                    if l.fast_queued >= fast_target && l.slow_queued >= slow_target {
                        break;
                    }
                }
                assert!(std::time::Instant::now() < deadline, "timed out waiting for jobs to queue");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };

        // Case A: slow lane finishes first while fast lane is held -> ctx=0 UNREF(300) must still wait for fast lane.
        hold.hold(301);
        hold.hold(302);
        probe.events.lock().unwrap().clear();
        let (fast0, slow0) = {
            let l = lock(&h.dev.device().lanes);
            (l.fast_queued, l.slow_queued)
        };
        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, 301), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp1) = h.send_slot(1, 9, &[(0, CMD_SUBMIT_3D), (4, 1), (6, 4), (8, 0x1111_0001)]);
        let (_, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 302), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head3, resp3) = h.send_slot(3, 9, &[(0, CMD_SUBMIT_3D), (4, 2), (6, 4), (8, 0x2222_0001)]);
        let (head4, resp4) = h.send_slot(4, 8, &[(0, CMD_RESOURCE_UNREF), (4, 0), (6, 300)]);
        h.d.kick(0);
        hold.wait_entered(301);
        hold.wait_entered(302);
        wait_queued(fast0 + 2, slow0 + 3);

        hold.release(302);
        let mut reaped = Vec::new();
        h.reap_until(&mut reaped, u32::from(head3));
        assert!(!reaped.contains(&u32::from(head4)), "ctx=0 UNREF(300) must wait for held fast-lane work");
        assert!(
            !probe.events.lock().unwrap().contains(&("unref", 0, 300)),
            "ctx=0 UNREF(300) must not run before fast-lane work completes"
        );

        hold.release(301);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 5);
        for resp in [resp0, resp1, resp2, resp3, resp4] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }
        {
            let ev = probe.events.lock().unwrap();
            let pos_f = ev.iter().position(|&e| e == ("submit", 1, 0)).unwrap();
            let pos_s = ev.iter().position(|&e| e == ("submit", 2, 0)).unwrap();
            let pos_u = ev.iter().position(|&e| e == ("unref", 0, 300)).unwrap();
            assert!(pos_f < pos_u && pos_s < pos_u, "expected fast and slow work before UNREF(300): {ev:?}");
        }

        // Case B: fast lane finishes first while slow lane is held -> ctx=0 UNREF(400) must wait for slow lane.
        hold.hold(401);
        hold.hold(402);
        probe.events.lock().unwrap().clear();
        let (fast0, slow0) = {
            let l = lock(&h.dev.device().lanes);
            (l.fast_queued, l.slow_queued)
        };
        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, 401), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head1, resp1) = h.send_slot(1, 9, &[(0, CMD_SUBMIT_3D), (4, 1), (6, 4), (8, 0x1111_0002)]);
        let (_, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 402), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp3) = h.send_slot(3, 9, &[(0, CMD_SUBMIT_3D), (4, 2), (6, 4), (8, 0x2222_0002)]);
        let (head4, resp4) = h.send_slot(4, 8, &[(0, CMD_RESOURCE_UNREF), (4, 0), (6, 400)]);
        h.d.kick(0);
        hold.wait_entered(401);
        hold.wait_entered(402);
        wait_queued(fast0 + 2, slow0 + 3);

        hold.release(401);
        reaped.clear();
        h.reap_until(&mut reaped, u32::from(head1));
        assert!(!reaped.contains(&u32::from(head4)), "ctx=0 UNREF(400) must wait for held slow-lane work");
        assert!(
            !probe.events.lock().unwrap().contains(&("unref", 0, 400)),
            "ctx=0 UNREF(400) must not run before slow-lane work completes"
        );

        hold.release(402);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 5);
        for resp in [resp0, resp1, resp2, resp3, resp4] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }
        {
            let ev = probe.events.lock().unwrap();
            let pos_f = ev.iter().position(|&e| e == ("submit", 1, 0)).unwrap();
            let pos_s = ev.iter().position(|&e| e == ("submit", 2, 0)).unwrap();
            let pos_u = ev.iter().position(|&e| e == ("unref", 0, 400)).unwrap();
            assert!(pos_f < pos_u && pos_s < pos_u, "expected fast and slow work before UNREF(400): {ev:?}");
        }

        // Case C: single-kick fast CREATE_BLOB(500) -> slow ATTACH(500) -> slow SUBMIT_3D -> ctx=0 UNREF(500).
        hold.hold(501);
        hold.hold(502);
        probe.events.lock().unwrap().clear();
        let (fast0, slow0) = {
            let l = lock(&h.dev.device().lanes);
            (l.fast_queued, l.slow_queued)
        };
        let (_, resp0) = h.send_slot(
            0,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, 501), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp1) = h.send_slot(
            1,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 1), (6, 500), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (head2, resp2) = h.send_slot(
            2,
            14,
            &[(0, CMD_RESOURCE_CREATE_BLOB), (4, 2), (6, 502), (7, gpu3d::BLOB_HOST3D), (8, 1), (12, 4096)],
        );
        let (_, resp3) = h.send_slot(3, 8, &[(0, CMD_CTX_ATTACH_RESOURCE), (4, 2), (6, 500)]);
        let (_, resp4) = h.send_slot(4, 9, &[(0, CMD_SUBMIT_3D), (4, 2), (6, 4), (8, 0x2222_0003)]);
        let (_, resp5) = h.send_slot(5, 8, &[(0, CMD_RESOURCE_UNREF), (4, 0), (6, 500)]);
        h.d.kick(0);
        hold.wait_entered(501);
        hold.wait_entered(502);
        wait_queued(fast0 + 2, slow0 + 4);

        hold.release(502);
        reaped.clear();
        h.reap_until(&mut reaped, u32::from(head2));
        {
            let ev = probe.events.lock().unwrap();
            assert!(!ev.contains(&("attach", 2, 500)), "slow ATTACH(500) must wait for fast CREATE_BLOB(500): {ev:?}");
            assert!(!ev.contains(&("unref", 0, 500)), "ctx=0 UNREF(500) must wait for fast/slow work: {ev:?}");
        }

        hold.release(501);
        idle(&h.dev);
        while let Some((head, _)) = h.d.reap(0) {
            reaped.push(head);
        }
        assert_eq!(reaped.len(), 6);
        for resp in [resp0, resp1, resp2, resp3, resp4, resp5] {
            assert_eq!(h.ram.u32(resp), RESP_OK_NODATA);
        }
        let ev = probe.events.lock().unwrap();
        let p_c = ev.iter().position(|&e| e == ("create_blob", 1, 500)).unwrap();
        let p_a = ev.iter().position(|&e| e == ("attach", 2, 500)).unwrap();
        let p_s = ev.iter().position(|&e| e == ("submit", 2, 0)).unwrap();
        let p_u = ev.iter().position(|&e| e == ("unref", 0, 500)).unwrap();
        assert!(p_c < p_a && p_a < p_s && p_s < p_u, "unexpected ordering for res=500 lifecycle: {ev:?}");
        drop(ev);
        shutdown(&h.dev);
    }

    #[test]
    fn dual_scanout_display_info_and_set_scanout() {
        use xh_core::virtio::Device as _;
        testing::install();
        let ram = GuestRam::new(1 << 20);
        let board = Arc::new(TestBoard::default());
        board.display(904, 2316, 904 * 4, BGRX8);
        let reg = virtio::Registry::new();
        let dev = create_in_dual(&reg, 0, 0, 904, 2316, Some((2007, 2412)), None, board).unwrap();
        assert_eq!(dev.device().config_read(&dev, 8, 4), 2);
        let mut d = Driver::up(dev.clone() as Arc<dyn MmioDevice>, 0x59, 2, 16, ram.pa(0x10000)).unwrap();
        let (req, resp) = (0x30000usize, 0x31000usize);
        ram.fill(req, 0, 64);
        ram.set_u32(req, CMD_GET_DISPLAY_INFO);
        let resp_len = (HDR + 16 * 24) as u32;
        d.send(0, &[(ram.pa(req), HDR as u32, false), (ram.pa(resp), resp_len, true)], false);
        d.kick(0);
        assert!(d.reap(0).is_some());
        assert_eq!(ram.u32(resp), RESP_OK_DISPLAY_INFO);
        assert_eq!(ram.u32(resp + HDR + 8), 904);
        assert_eq!(ram.u32(resp + HDR + 12), 2316);
        assert_eq!(ram.u32(resp + HDR + 16), 1);
        assert_eq!(ram.u32(resp + HDR + 24 + 8), 2007);
        assert_eq!(ram.u32(resp + HDR + 24 + 12), 2412);
        assert_eq!(ram.u32(resp + HDR + 24 + 16), 1);
        // SET_SCANOUT_BLOB with resource=0 disables scanout 0 and 1, rejects scanout 2.
        for (scanout, want) in [(0, RESP_OK_NODATA), (1, RESP_OK_NODATA), (2, RESP_ERR_INVALID_SCANOUT_ID)] {
            ram.fill(req, 0, 96);
            ram.set_u32(req, CMD_SET_SCANOUT_BLOB);
            ram.set_u32(req + HDR + 16, scanout);
            d.send(0, &[(ram.pa(req), (HDR + 16 + 56) as u32, false), (ram.pa(resp), HDR as u32, true)], false);
            d.kick(0);
            assert!(d.reap(0).is_some());
            assert_eq!(ram.u32(resp), want);
        }
        shutdown(&dev);
    }
}
