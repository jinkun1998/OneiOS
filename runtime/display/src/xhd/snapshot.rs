// SPDX-License-Identifier: MIT
//! The helper's own copy of the guest's frame (B,G,R,X), and the hash of each tile: the picture the layer is to show,
//! which every post fills its buffer from. [`Snapshot::update`] reads each guest row once (zero-copy when a row fits in
//! a single contiguous guest RAM segment, else copied into a per-strip scratch row), hashes tiles with ARMv8.1 CRC32C
//! when supported (or the 4-lane scalar mix), and copies changed tiles into `pixels` (re-hashing copied bytes on the
//! zero-copy path so `hash` always describes `pixels`). Wide frames use up to 24 horizontal tiles (60 pixels at the S24
//! Ultra's 1440-pixel width); small frames keep the original four-tile layout. A tile's hash covers B,G,R, not X.
//! `full`: every pixel is the newest picture's (the first update or put of the whole frame makes it so).
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use super::direct::{Direct, RowBytes, Slot, Walk};
use super::protocol::FrameRef;
use super::{Rect, FORMAT_BGRX};
use crate::sys::{Errno, Result};
use xh_core::bytes::le;

pub const TILES: u32 = 4;
const WIDE_TILES: u32 = 24;
const WIDE_WIDTH: u32 = 256;
const PARALLEL_MIN_HEIGHT: u32 = 256;

#[derive(Clone, Copy)]
struct SendConstPtr(*const u8);
// SAFETY: Callers (`Snapshot::update` / `Snapshot::copy_to`) borrow source slices immutably and wait synchronously for all workers before returning.
unsafe impl Send for SendConstPtr {}
// SAFETY: Shared only via immutable pointers within `StripWork` during synchronous `StripPool` execution.
unsafe impl Sync for SendConstPtr {}

#[derive(Clone, Copy)]
struct SendMutPtr<T>(*mut T);
// SAFETY: Each task owns strictly disjoint slices of `pixels`/`hash` or `dst`, and callers wait synchronously for all workers before returning.
unsafe impl<T> Send for SendMutPtr<T> {}
// SAFETY: Shared only inside synchronized `StripPool` handoff while slices remain disjoint per strip/band.
unsafe impl<T> Sync for SendMutPtr<T> {}

struct UpdateTask {
    ram: SendConstPtr,
    ram_len: usize,
    segs: SendConstPtr,
    segs_len: usize,
    slot: Slot,
    start_at: u32,
    start_off: u64,
    width: u32,
    y0: u32,
    y1: u32,
    tile: u32,
    tiles_x: u32,
    stride: usize,
    pixels: SendMutPtr<u8>,
    pixels_len: usize,
    hash: SendMutPtr<u64>,
    hash_len: usize,
}

struct CopyTask {
    dst: SendMutPtr<u8>,
    dst_len: usize,
    dst_stride: usize,
    buffer: i32,
    src: SendConstPtr,
    src_len: usize,
    src_stride: usize,
    band: Rect,
}

enum StripWork {
    Update(UpdateTask),
    Copy(CopyTask),
}

enum StripOutcome {
    Update(Rect, Result<()>),
    Copy(Result<()>),
}

struct StripPoolState {
    generation: u64,
    stop: bool,
    work: Vec<Option<StripWork>>,
    results: Vec<Option<StripOutcome>>,
    pending: usize,
}

struct StripPoolShared {
    state: Mutex<StripPoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct StripPool {
    call_lock: Mutex<()>,
    shared: Arc<StripPoolShared>,
    threads: Vec<JoinHandle<()>>,
}

impl StripPool {
    fn new(workers: usize, stride: usize) -> Option<Self> {
        if workers == 0 {
            return None;
        }
        let mut work = Vec::with_capacity(workers);
        work.resize_with(workers, || None);
        let mut results = Vec::with_capacity(workers);
        results.resize_with(workers, || None);
        let shared = Arc::new(StripPoolShared {
            state: Mutex::new(StripPoolState { generation: 0, stop: false, work, results, pending: 0 }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let mut threads: Vec<JoinHandle<()>> = Vec::with_capacity(workers);
        for idx in 0..workers {
            let shared_c = shared.clone();
            let Ok(h) = std::thread::Builder::new()
                .name(format!("xhd-snap-{idx}"))
                .spawn(move || strip_worker_main(idx, stride, &shared_c))
            else {
                {
                    let mut st = shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.stop = true;
                }
                shared.work_cv.notify_all();
                for th in threads {
                    let _ = th.join();
                }
                return None;
            };
            threads.push(h);
        }
        Some(Self { call_lock: Mutex::new(()), shared, threads })
    }

    fn worker_count(&self) -> usize {
        self.threads.len()
    }

    fn dispatch(&self, fill: impl FnOnce(&mut [Option<StripWork>]) -> usize) -> usize {
        let mut st = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert_eq!(st.pending, 0);
        for slot in &mut st.results {
            *slot = None;
        }
        for slot in &mut st.work {
            *slot = None;
        }
        let count = fill(&mut st.work);
        assert!(count <= st.work.len());
        if count == 0 {
            return 0;
        }
        st.generation = st.generation.wrapping_add(1).max(1);
        st.pending = count;
        drop(st);
        self.shared.work_cv.notify_all();
        count
    }

    fn wait_and_collect(&self, count: usize, mut on_outcome: impl FnMut(StripOutcome)) {
        let mut st = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while st.pending > 0 {
            st = self.shared.done_cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        for slot in st.results.iter_mut().take(count) {
            if let Some(out) = slot.take() {
                on_outcome(out);
            }
        }
    }
}

impl Drop for StripPool {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stop = true;
        }
        self.shared.work_cv.notify_all();
        for th in self.threads.drain(..) {
            let _ = th.join();
        }
    }
}

fn run_strip_work(task: StripWork, scratch: &mut [u8]) -> StripOutcome {
    match task {
        StripWork::Update(t) => {
            // SAFETY: `Snapshot::update` keeps `ram`/`segs` valid and disjoint `pixels`/`hash` slices live until `wait_and_collect()`.
            let (ram, segs, pixels_strip, hash_strip) = unsafe {
                (
                    std::slice::from_raw_parts(t.ram.0, t.ram_len),
                    std::slice::from_raw_parts(t.segs.0, t.segs_len),
                    std::slice::from_raw_parts_mut(t.pixels.0, t.pixels_len),
                    std::slice::from_raw_parts_mut(t.hash.0, t.hash_len),
                )
            };
            let mut walk = Walk::from_raw_parts_at(ram, segs, t.slot, t.start_at, t.start_off);
            let (r, res) = update_strip(
                &mut walk,
                t.width,
                t.y0,
                t.y1,
                t.tile,
                t.tiles_x,
                t.stride,
                pixels_strip,
                hash_strip,
                scratch,
            );
            StripOutcome::Update(r, res)
        }
        StripWork::Copy(t) => {
            // SAFETY: `Snapshot::copy_to` keeps `src` valid and assigns each band a disjoint `dst` slice until `wait_and_collect()`.
            let (dst_band, src_band) = unsafe {
                (std::slice::from_raw_parts_mut(t.dst.0, t.dst_len), std::slice::from_raw_parts(t.src.0, t.src_len))
            };
            StripOutcome::Copy(super::copy(
                dst_band,
                t.dst_stride,
                t.buffer,
                src_band,
                t.src_stride,
                FORMAT_BGRX,
                t.band,
            ))
        }
    }
}

fn strip_worker_main(idx: usize, stride: usize, shared: &StripPoolShared) {
    crate::sys::boost_pcore_fit_uclamp();
    let mut scratch = vec![0u8; stride];
    let mut last_gen = 0u64;
    loop {
        let (gen, task) = {
            let mut st = shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if st.stop {
                    return;
                }
                if st.generation != last_gen {
                    last_gen = st.generation;
                    if let Some(task) = st.work[idx].take() {
                        break (last_gen, task);
                    }
                }
                st = shared.work_cv.wait(st).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };

        let outcome = run_strip_work(task, &mut scratch);

        let mut st = shared.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert_eq!(st.generation, gen);
        let _ = gen;
        st.results[idx] = Some(outcome);
        st.pending -= 1;
        if st.pending == 0 {
            shared.done_cv.notify_all();
        }
    }
}

pub struct Snapshot {
    pixels: Vec<u8>,
    row: Vec<u8>,
    hash: Vec<u64>,
    pub stride: usize,
    pub width: u32,
    pub height: u32,
    pub tile: u32,
    tiles_x: u32,
    pub full: bool,
    pool: Option<StripPool>,
}

/// A zeroed vector of n items, or ENOMEM (the snapshot is 18 MB at 1440x3120: no memory is a case the helper handles).
fn zeroed<T: Copy + Default>(n: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Errno(libc::ENOMEM))?;
    v.resize(n, T::default());
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
fn update_strip(
    k: &mut Walk<'_>,
    width: u32,
    y0: u32,
    y1: u32,
    tile: u32,
    tiles_x: u32,
    stride: usize,
    pixels_strip: &mut [u8],
    hash_strip: &mut [u64],
    scratch: &mut [u8],
) -> (Rect, Result<()>) {
    let (mut x0, mut x1, mut cy0, mut cy1) = (u32::MAX, 0, u32::MAX, 0);
    let mut result = Ok(());
    let row_bytes = width as usize * 4;
    let scratch_row = &mut scratch[..row_bytes];
    let use_crc32 = {
        #[cfg(target_arch = "aarch64")]
        {
            has_crc32()
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            false
        }
    };
    #[cfg(not(target_arch = "aarch64"))]
    let _ = use_crc32;
    for row in y0..y1 {
        let read = match k.row_or_copy(row, row_bytes, scratch_row) {
            Ok(r) => r,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let is_direct = matches!(read, RowBytes::Direct(_));
        let line = read.as_slice();
        let rel_row = (row - y0) as usize;
        let pix_row = rel_row * stride;
        let hash_row = rel_row * tiles_x as usize;
        for t in 0..tiles_x {
            let x = t * tile;
            let w = if x >= width { 0 } else { (width - x).min(tile) };
            if w == 0 {
                continue;
            }
            let at = x as usize * 4;
            let len = w as usize * 4;
            #[cfg(target_arch = "aarch64")]
            if at + len < row_bytes {
                // SAFETY: `at + len < row_bytes == line.len()`, so `line.as_ptr().add(at + len)` is within `line`.
                unsafe { prefetch_stream(line.as_ptr().add(at + len)) };
            }
            let tile_bytes = &line[at..at + len];
            #[cfg(target_arch = "aarch64")]
            let h = if use_crc32 {
                // SAFETY: `tile_bytes` has `w as usize * 4` readable bytes and `use_crc32` verified `has_crc32()`.
                unsafe { hash_tile_crc32(tile_bytes.as_ptr(), w as usize) }
            } else {
                hash_tile(tile_bytes, w)
            };
            #[cfg(not(target_arch = "aarch64"))]
            let h = hash_tile(tile_bytes, w);
            let slot = &mut hash_strip[hash_row + t as usize];
            if *slot == h {
                continue;
            }
            let dst = &mut pixels_strip[pix_row + at..pix_row + at + len];
            #[cfg(target_arch = "aarch64")]
            if use_crc32 && is_direct {
                // SAFETY: `dst` and `tile_bytes` have `w as usize * 4` valid bytes and `use_crc32` verified `has_crc32()`.
                *slot = unsafe { copy_and_hash_tile_crc32(dst.as_mut_ptr(), tile_bytes.as_ptr(), w as usize) };
            } else {
                dst.copy_from_slice(tile_bytes);
                // If `Direct` read live guest RAM concurrently with guest writes, re-hash `dst` so `hash` always matches `pixels`.
                *slot = if is_direct {
                    if use_crc32 {
                        // SAFETY: `dst` has `w as usize * 4` readable bytes and `use_crc32` verified `has_crc32()`.
                        unsafe { hash_tile_crc32(dst.as_ptr(), w as usize) }
                    } else {
                        hash_tile(dst, w)
                    }
                } else {
                    h
                };
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                dst.copy_from_slice(tile_bytes);
                // If `Direct` read live guest RAM concurrently with guest writes, re-hash `dst` so `hash` always matches `pixels`.
                *slot = if is_direct { hash_tile(dst, w) } else { h };
            }
            x0 = x0.min(x);
            x1 = x1.max(x + w);
            cy0 = cy0.min(row);
            cy1 = row + 1;
        }
    }
    let changed = if cy0 != u32::MAX { Rect::new(x0, cy0, x1 - x0, cy1 - cy0) } else { Rect::EMPTY };
    (changed, result)
}

impl Snapshot {
    /// ENOMEM for a size of 0 or no memory.
    pub fn new(width: u32, height: u32) -> Result<Snapshot> {
        if width == 0 || height == 0 {
            return Err(Errno(libc::ENOMEM));
        }
        let stride = width as usize * 4;
        let tile = if width >= WIDE_WIDTH { width.div_ceil(WIDE_TILES) } else { width.div_ceil(TILES) };
        let tiles_x = width.div_ceil(tile);
        let pool = if height >= PARALLEL_MIN_HEIGHT {
            let workers = std::thread::available_parallelism().map(|n| n.get().saturating_sub(4).clamp(1, 3)).unwrap_or(1);
            StripPool::new(workers, stride)
        } else {
            None
        };
        Ok(Snapshot {
            pixels: zeroed(height as usize * stride)?,
            row: zeroed(stride)?,
            hash: zeroed(height as usize * tiles_x as usize)?,
            stride,
            width,
            height,
            tile,
            tiles_x,
            full: false,
            pool,
        })
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Reads each complete row of the pending direct frame once, then hashes and copies changed tiles (zero-copy when a
    /// row is contiguous in guest RAM, parallelized across horizontal strips for `height >= 256`). Returns the bounding
    /// rectangle of changed tiles (empty: the snapshot already holds the frame) and any error from Direct slot reads.
    /// Rows completed before a fault are in the snapshot; the incomplete row is ignored.
    pub fn update(&mut self, d: &Direct) -> (Rect, Result<()>) {
        let mut k = match d.walk() {
            Ok(k) => k,
            Err(e) => return (Rect::EMPTY, Err(e)),
        };
        let width = k.s.width.min(self.width);
        let height = k.s.height.min(self.height);
        let (changed, result) = match self.pool.as_ref() {
            Some(pool) if height >= PARALLEL_MIN_HEIGHT && width > 0 => {
                let _call = pool.call_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let strips = (pool.worker_count() + 1).min(height as usize);
                let rows_per = (height as usize).div_ceil(strips);
                let (ram, segs, slot) = k.raw_parts();
                let ram_ptr = SendConstPtr(ram.as_ptr());
                let ram_len = ram.len();
                let segs_ptr = SendConstPtr(segs.as_ptr());
                let segs_len = segs.len();

                let pix_all = &mut self.pixels[..height as usize * self.stride];
                let hash_all = &mut self.hash[..height as usize * self.tiles_x as usize];
                let strip0_rows = rows_per.min(height as usize);
                let (pix0, mut pix_rest) = pix_all.split_at_mut(strip0_rows * self.stride);
                let (hash0, mut hash_rest) = hash_all.split_at_mut(strip0_rows * self.tiles_x as usize);

                let stride = self.stride;
                let tile = self.tile;
                let tiles_x = self.tiles_x;
                let dispatched = pool.dispatch(|work| {
                    let mut cur_at = 0u32;
                    let mut cur_start = 0u64;
                    let mut y = strip0_rows as u32;
                    let mut n = 0usize;
                    while y < height {
                        let n_rows = (height - y).min(rows_per as u32);
                        let (start_at, start_off) = k.advance_to_row(y, cur_at, cur_start);
                        cur_at = start_at;
                        cur_start = start_off;
                        let pix_n = n_rows as usize * stride;
                        let hash_n = n_rows as usize * tiles_x as usize;
                        let (p_slice, p_next) = std::mem::take(&mut pix_rest).split_at_mut(pix_n);
                        let (h_slice, h_next) = std::mem::take(&mut hash_rest).split_at_mut(hash_n);
                        pix_rest = p_next;
                        hash_rest = h_next;
                        work[n] = Some(StripWork::Update(UpdateTask {
                            ram: ram_ptr,
                            ram_len,
                            segs: segs_ptr,
                            segs_len,
                            slot,
                            start_at,
                            start_off,
                            width,
                            y0: y,
                            y1: y + n_rows,
                            tile,
                            tiles_x,
                            stride,
                            pixels: SendMutPtr(p_slice.as_mut_ptr()),
                            pixels_len: pix_n,
                            hash: SendMutPtr(h_slice.as_mut_ptr()),
                            hash_len: hash_n,
                        }));
                        n += 1;
                        y += n_rows;
                    }
                    n
                });

                let res0 = update_strip(
                    &mut k,
                    width,
                    0,
                    strip0_rows as u32,
                    tile,
                    tiles_x,
                    stride,
                    pix0,
                    hash0,
                    &mut self.row,
                );
                let mut rect = res0.0;
                let mut first_err = res0.1;
                pool.wait_and_collect(dispatched, |outcome| {
                    let StripOutcome::Update(r, res) = outcome else {
                        unreachable!("Update task returned non-Update outcome");
                    };
                    if !r.is_empty() {
                        rect.union(&r);
                    }
                    if first_err.is_ok() {
                        if let Err(e) = res {
                            first_err = Err(e);
                        }
                    }
                });
                (rect, first_err)
            }
            _ => update_strip(
                &mut k,
                width,
                0,
                height,
                self.tile,
                self.tiles_x,
                self.stride,
                &mut self.pixels,
                &mut self.hash,
                &mut self.row,
            ),
        };
        // Whole only when the guest's frame covers the snapshot: a smaller frame leaves the rest unknown.
        if result.is_ok() && !self.full {
            self.full = width == self.width && height == self.height;
        }
        (changed, result)
    }

    /// Copies rectangle `r` from the snapshot (`FORMAT_BGRX`) into `dst` laid out as `buffer` (`BUFFER_*`),
    /// parallelized across disjoint horizontal bands on [`StripPool`] when `r.h >= 256` and bounds check out cleanly.
    pub fn copy_to(&self, dst: &mut [u8], dst_stride: usize, buffer: i32, r: Rect) -> Result<()> {
        let out_bpp = match buffer {
            super::BUFFER_BGRA_8888 | super::BUFFER_RGBX_8888 => 4usize,
            super::BUFFER_RGBA_FP16 => 8usize,
            _ => return super::copy(dst, dst_stride, buffer, self.pixels(), self.stride, FORMAT_BGRX, r),
        };
        let Some(pool) = self.pool.as_ref() else {
            return super::copy(dst, dst_stride, buffer, self.pixels(), self.stride, FORMAT_BGRX, r);
        };
        if r.is_empty() || r.h < PARALLEL_MIN_HEIGHT || r.w == 0 {
            return super::copy(dst, dst_stride, buffer, self.pixels(), self.stride, FORMAT_BGRX, r);
        }
        let in_bpp = 4usize;
        let row_in_end = (r.x as usize).checked_add(r.w as usize).and_then(|v| v.checked_mul(in_bpp));
        let row_out_end = (r.x as usize).checked_add(r.w as usize).and_then(|v| v.checked_mul(out_bpp));
        let y_last = (r.y as usize).checked_add(r.h as usize - 1);
        let y_end = r.y.checked_add(r.h);
        let src_need = y_last
            .and_then(|yl| yl.checked_mul(self.stride))
            .and_then(|off| row_in_end.and_then(|end| off.checked_add(end)));
        let dst_need = y_last
            .and_then(|yl| yl.checked_mul(dst_stride))
            .and_then(|off| row_out_end.and_then(|end| off.checked_add(end)));
        let bounds_ok = matches!(
            (row_in_end, row_out_end, y_end, src_need, dst_need),
            (Some(ri), Some(ro), Some(_), Some(sn), Some(dn))
                if self.stride >= ri && dst_stride >= ro && self.pixels.len() >= sn && dst.len() >= dn
        );
        if !bounds_ok {
            return super::copy(dst, dst_stride, buffer, self.pixels(), self.stride, FORMAT_BGRX, r);
        }

        let _call = pool.call_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let strips = (pool.worker_count() + 1).min(r.h as usize);
        let rows_per = (r.h as usize).div_ceil(strips);
        let band0_rows = rows_per.min(r.h as usize) as u32;
        let y_end = r.y + r.h;

        let (_, dst_tail_all) = dst.split_at_mut(r.y as usize * dst_stride);
        let (dst0, mut dst_rest) = if band0_rows < r.h {
            dst_tail_all.split_at_mut(band0_rows as usize * dst_stride)
        } else {
            (dst_tail_all, &mut [][..])
        };

        let src0_off = r.y as usize * self.stride;
        let src0_end = if band0_rows < r.h { src0_off + band0_rows as usize * self.stride } else { self.pixels.len() };
        let src0 = &self.pixels[src0_off..src0_end];
        let src_base = self.pixels.as_ptr();
        let src_total = self.pixels.len();
        let src_stride = self.stride;

        let dispatched = pool.dispatch(|work| {
            let mut y = r.y + band0_rows;
            let mut n = 0usize;
            while y < y_end {
                let n_rows = (y_end - y).min(rows_per as u32);
                let is_last = y + n_rows == y_end;
                let cur = std::mem::take(&mut dst_rest);
                let (d_slice, d_next) =
                    if is_last { (cur, &mut [][..]) } else { cur.split_at_mut(n_rows as usize * dst_stride) };
                dst_rest = d_next;
                let s_off = y as usize * src_stride;
                let s_len = if is_last { src_total - s_off } else { n_rows as usize * src_stride };
                // SAFETY: `s_off <= src_total` was validated before dispatching.
                let s_ptr = unsafe { src_base.add(s_off) };
                work[n] = Some(StripWork::Copy(CopyTask {
                    dst: SendMutPtr(d_slice.as_mut_ptr()),
                    dst_len: d_slice.len(),
                    dst_stride,
                    buffer,
                    src: SendConstPtr(s_ptr),
                    src_len: s_len,
                    src_stride,
                    band: Rect::new(r.x, 0, r.w, n_rows),
                }));
                n += 1;
                y += n_rows;
            }
            n
        });

        let mut first_err =
            super::copy(dst0, dst_stride, buffer, src0, src_stride, FORMAT_BGRX, Rect::new(r.x, 0, r.w, band0_rows));
        pool.wait_and_collect(dispatched, |outcome| {
            let StripOutcome::Copy(res) = outcome else {
                unreachable!("Copy task returned non-Copy outcome");
            };
            if first_err.is_ok() {
                if let Err(e) = res {
                    first_err = Err(e);
                }
            }
        });
        first_err
    }

    /// xnuhost's own pixels (the memfd, B,G,R,X) over rectangle r of the snapshot; those tiles' hashes are dropped, so
    /// the next direct frame copies them again. EINVAL for another format.
    pub fn put(&mut self, f: &FrameRef<'_>, mut r: Rect) -> Result<()> {
        if f.pixels.is_empty() || f.format != FORMAT_BGRX {
            return Err(Errno(libc::EINVAL));
        }
        if !r.clip(self.width.min(f.width), self.height.min(f.height)) {
            return Ok(());
        }
        let bytes = r.w as usize * 4;
        for row in r.y..r.y + r.h {
            let to = row as usize * self.stride + r.x as usize * 4;
            let from = row as usize * f.stride as usize + r.x as usize * 4;
            self.pixels[to..to + bytes].copy_from_slice(&f.pixels[from..from + bytes]);
            let last = ((r.x + r.w - 1) / self.tile).min(self.tiles_x - 1);
            for t in r.x / self.tile..=last {
                self.hash[row as usize * self.tiles_x as usize + t as usize] = 0;
            }
        }
        if r == Rect::whole(self.width, self.height) {
            self.full = true;
        }
        Ok(())
    }
}

#[cfg(target_arch = "aarch64")]
pub(super) fn has_crc32() -> bool {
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

/// Issues a streaming L1 data prefetch hint for upcoming tile bytes.
///
/// # Safety
/// `p` should point within (or just ahead of) a mapped readable buffer; `prfm` is a non-faulting hint.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn prefetch_stream(p: *const u8) {
    // SAFETY: `prfm pldl1strm` only hints the memory subsystem without modifying registers, flags, or memory.
    unsafe {
        core::arch::asm!("prfm pldl1strm, [{0}]", in(reg) p, options(nostack, preserves_flags, readonly));
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn finalize_tile_crc32(c0: u32, c1: u32, c2: u32, c3: u32, pixels: usize) -> u64 {
    let lo = u64::from(c0) | (u64::from(c1) << 32);
    let hi = u64::from(c2) | (u64::from(c3) << 32);
    let mut x = lo ^ hi.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29) ^ ((pixels as u64) << 48);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x | 1
}

/// 4-lane hardware ARMv8.1 CRC32C hash of `pixels` BGRX pixels (masking off X bytes, never returning 0).
///
/// # Safety
/// `p` must be valid for reads of `pixels * 4` bytes and caller must have verified `has_crc32()`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn hash_tile_crc32(p: *const u8, pixels: usize) -> u64 {
    use core::arch::aarch64::__crc32cd;

    const MASK_PAIR: u64 = 0x00ff_ffff_00ff_ffff;
    let mut c0: u32 = 0x9e37_79b9;
    let mut c1: u32 = 0xc2b2_ae3d;
    let mut c2: u32 = 0x1656_67b1;
    let mut c3: u32 = 0x27d4_eb2f;

    let mut i = 0usize;
    while i + 8 <= pixels {
        let at = i * 4;
        // SAFETY: `i + 8 <= pixels` guarantees 32 readable bytes at `p.add(at)`.
        unsafe {
            c0 = __crc32cd(c0, p.add(at).cast::<u64>().read_unaligned() & MASK_PAIR);
            c1 = __crc32cd(c1, p.add(at + 8).cast::<u64>().read_unaligned() & MASK_PAIR);
            c2 = __crc32cd(c2, p.add(at + 16).cast::<u64>().read_unaligned() & MASK_PAIR);
            c3 = __crc32cd(c3, p.add(at + 24).cast::<u64>().read_unaligned() & MASK_PAIR);
        }
        i += 8;
    }
    while i + 2 <= pixels {
        let at = i * 4;
        // SAFETY: `i + 2 <= pixels` guarantees 8 readable bytes at `p.add(at)`.
        unsafe {
            c0 = __crc32cd(c0, p.add(at).cast::<u64>().read_unaligned() & MASK_PAIR);
        }
        i += 2;
    }
    if i < pixels {
        let at = i * 4;
        // SAFETY: `i < pixels` guarantees 4 readable bytes at `p.add(at)`.
        unsafe {
            c1 = __crc32cd(c1, u64::from(p.add(at).cast::<u32>().read_unaligned() & 0x00ff_ffff));
        }
    }
    finalize_tile_crc32(c0, c1, c2, c3, pixels)
}

/// Copies `pixels` BGRX pixels from `src` to `dst` while computing the exact same 4-lane ARMv8.1 CRC32C hash as
/// `hash_tile_crc32` from the register values stored to `dst` (so `hash` matches `dst` without re-reading `dst`).
///
/// # Safety
/// `src` must be valid for reads of `pixels * 4` bytes, `dst` must be valid for writes of `pixels * 4` bytes (and
/// non-overlapping with `src`), and caller must have verified `has_crc32()`.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
pub(super) unsafe fn copy_and_hash_tile_crc32(dst: *mut u8, src: *const u8, pixels: usize) -> u64 {
    use core::arch::aarch64::__crc32cd;

    const MASK_PAIR: u64 = 0x00ff_ffff_00ff_ffff;
    let mut c0: u32 = 0x9e37_79b9;
    let mut c1: u32 = 0xc2b2_ae3d;
    let mut c2: u32 = 0x1656_67b1;
    let mut c3: u32 = 0x27d4_eb2f;

    let mut i = 0usize;
    while i + 8 <= pixels {
        let at = i * 4;
        // SAFETY: `i + 8 <= pixels` guarantees 32 readable bytes at `src.add(at)` and 32 writable bytes at `dst.add(at)`.
        unsafe {
            let w0 = src.add(at).cast::<u64>().read_unaligned();
            let w1 = src.add(at + 8).cast::<u64>().read_unaligned();
            let w2 = src.add(at + 16).cast::<u64>().read_unaligned();
            let w3 = src.add(at + 24).cast::<u64>().read_unaligned();
            dst.add(at).cast::<u64>().write_unaligned(w0);
            dst.add(at + 8).cast::<u64>().write_unaligned(w1);
            dst.add(at + 16).cast::<u64>().write_unaligned(w2);
            dst.add(at + 24).cast::<u64>().write_unaligned(w3);
            c0 = __crc32cd(c0, w0 & MASK_PAIR);
            c1 = __crc32cd(c1, w1 & MASK_PAIR);
            c2 = __crc32cd(c2, w2 & MASK_PAIR);
            c3 = __crc32cd(c3, w3 & MASK_PAIR);
        }
        i += 8;
    }
    while i + 2 <= pixels {
        let at = i * 4;
        // SAFETY: `i + 2 <= pixels` guarantees 8 readable bytes at `src.add(at)` and 8 writable bytes at `dst.add(at)`.
        unsafe {
            let w = src.add(at).cast::<u64>().read_unaligned();
            dst.add(at).cast::<u64>().write_unaligned(w);
            c0 = __crc32cd(c0, w & MASK_PAIR);
        }
        i += 2;
    }
    if i < pixels {
        let at = i * 4;
        // SAFETY: `i < pixels` guarantees 4 readable bytes at `src.add(at)` and 4 writable bytes at `dst.add(at)`.
        unsafe {
            let w = src.add(at).cast::<u32>().read_unaligned();
            dst.add(at).cast::<u32>().write_unaligned(w);
            c1 = __crc32cd(c1, u64::from(w & 0x00ff_ffff));
        }
    }
    finalize_tile_crc32(c0, c1, c2, c3, pixels)
}

/// Four lanes of two pixels each (one 64-bit word, the X bytes masked off), a rotate and a multiply a step: the four
/// chains run side by side, and the rotate brings every bit of a change into the low bits the next multiply spreads
/// up (a multiply alone only carries a change upwards: two pixels' high bytes could then cancel in 16 bits).
#[inline]
fn hash_step(lane: u64, w: u64) -> u64 {
    let lane = lane.wrapping_add((w & 0x00ff_ffff_00ff_ffff).wrapping_add(1));
    lane.rotate_left(23).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// The hash of a tile of `pixels` B,G,R,X pixels at the start of p. Never 0 (0: no hash, a tile xnuhost drew or not
/// read yet).
pub fn hash_tile(p: &[u8], pixels: u32) -> u64 {
    let pixels_n = pixels as usize;
    #[cfg(target_arch = "aarch64")]
    if pixels_n.checked_mul(4).is_some_and(|n| p.len() >= n) && has_crc32() {
        // SAFETY: slice length checked above and `has_crc32()` verified `HWCAP_CRC32`.
        return unsafe { hash_tile_crc32(p.as_ptr(), pixels_n) };
    }

    let (mut a, mut b, mut c, mut e) = (1u64, 2u64, 3u64, 4u64);
    let mut i = 0;
    while i + 8 <= pixels_n {
        let at = i * 4;
        a = hash_step(a, le::u64(p, at));
        b = hash_step(b, le::u64(p, at + 8));
        c = hash_step(c, le::u64(p, at + 16));
        e = hash_step(e, le::u64(p, at + 24));
        i += 8;
    }
    while i + 2 <= pixels_n {
        a = hash_step(a, le::u64(p, i * 4));
        i += 2;
    }
    if i < pixels_n {
        b = hash_step(b, le::u32(p, i * 4) as u64);
    }
    let mut h = a ^ b.wrapping_mul(3) ^ c.wrapping_mul(5) ^ e.wrapping_mul(7) ^ ((pixels_n as u64) << 48);
    h ^= h >> 31;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 29;
    h | 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{self, Map};
    use crate::xhd::direct::{Seg, Slot};
    use crate::xhd::protocol::{drain_direct, memfd, Kind, Message};
    use std::hint::black_box;
    use std::os::fd::AsFd;
    use std::time::{Duration, Instant};

    #[test]
    fn row_view_zero_copy_and_non_contiguous_fallback() {
        const W: u32 = 16;
        const H: u32 = 4;
        const STRIDE: usize = W as usize * 4; // 64 bytes/row
        const RAM: usize = 4096;
        const SLOT_BYTES: usize = 4096;

        let ram_fd = memfd("test-rv-ram", RAM).unwrap();
        let tab_fd = memfd("test-rv-tab", SLOT_BYTES).unwrap();
        let mut ram_map = Map::new(ram_fd.as_fd(), RAM, true).unwrap();
        let mut tab_map = Map::new(tab_fd.as_fd(), SLOT_BYTES, true).unwrap();

        // Populate two non-contiguous regions in RAM:
        // seg 0: [0..96) (row 0 = 0..64 fits in 1 seg; row 1 = 64..128 crosses non-contiguous seg 0 -> seg 1)
        // seg 1: [512..672) (160 bytes: second half of row 1 + row 2 + row 3)
        for i in 0..RAM {
            ram_map.bytes_mut()[i] = ((i * 7 + 3) & 0xff) as u8;
        }
        let slot = Slot {
            seq: 1,
            offset: 0,
            stride: STRIDE as u32,
            width: W,
            height: H,
            nsegs: 2,
            x: 0,
            y: 0,
            w: W,
            h: H,
            format: 1,
        };
        tab_map.bytes_mut()[..Slot::BYTES].copy_from_slice(&slot.encode());
        let segs = [Seg { offset: 0, length: 96 }, Seg { offset: 512, length: 160 }];
        for (i, seg) in segs.iter().enumerate() {
            let at = Slot::BYTES + i * Seg::BYTES;
            tab_map.bytes_mut()[at..at + Seg::BYTES].copy_from_slice(&seg.encode());
        }

        let (x, helper) = sys::seqpacket_pair().unwrap();
        Message::new(Kind::Memory, RAM as u32, 0, 1, SLOT_BYTES as u32)
            .send(x.as_fd(), &[ram_fd.as_fd(), tab_fd.as_fd()], 0)
            .unwrap();
        Message::new(Kind::Frame, 0, 1, 0, 0).send(x.as_fd(), &[], 0).unwrap();

        let mut direct = Direct::new();
        let mut damage = Rect::EMPTY;
        assert!(drain_direct(helper.as_fd(), W, H, &mut damage, Some(&mut direct)));

        let mut walk = direct.walk().unwrap();
        // Row 0 fits inside seg 0 -> Some zero-copy view.
        assert_eq!(walk.row_view(0, 0, STRIDE).unwrap().unwrap(), &ram_map.bytes()[0..64]);
        // Row 1 crosses non-contiguous seg 0 -> seg 1 -> None (fallback required).
        assert!(walk.row_view(1, 0, STRIDE).unwrap().is_none());
        // Row 2 fits inside seg 1 -> Some zero-copy view at 512 + 32..512 + 96.
        assert_eq!(walk.row_view(2, 0, STRIDE).unwrap().unwrap(), &ram_map.bytes()[544..608]);

        // Verify Snapshot::update matches Direct::copy_direct byte-for-byte.
        let mut snap = Snapshot::new(W, H).unwrap();
        let (r, res) = snap.update(&direct);
        assert!(res.is_ok() && r == Rect::whole(W, H));
        let mut expected = vec![0u8; H as usize * STRIDE];
        direct.copy_direct(&mut expected, STRIDE, W, H, false, None).unwrap();
        assert_eq!(snap.pixels(), &expected);
        // Second unchanged update must report empty rect.
        let (r2, res2) = snap.update(&direct);
        assert!(res2.is_ok() && r2.is_empty());
    }

    #[test]
    #[ignore]
    fn bench_snapshot_update_1440x3120() {
        const W: u32 = 1440;
        const H: u32 = 3120;
        const STRIDE: usize = W as usize * 4;
        const FRAME_BYTES: usize = STRIDE * H as usize;
        const RAM: usize = 18 << 20;
        const SEG_LEN: usize = 16 << 10; // realistic 16 KiB guest pages
        const NSEGS: usize = FRAME_BYTES.div_ceil(SEG_LEN);
        const SLOTS: usize = 2;
        const SLOT_BYTES: usize = 32 << 10;
        const FRAMES: usize = 30;
        const CHANGED_ROWS: usize = (H as usize) / 20; // 5% of rows (156 rows)

        const { assert!(FRAME_BYTES <= RAM) };
        const { assert!(Slot::BYTES + NSEGS * Seg::BYTES <= SLOT_BYTES) };

        let ram_fd = memfd("bench-snap-ram", RAM).unwrap();
        let tab_fd = memfd("bench-snap-tab", SLOTS * SLOT_BYTES).unwrap();
        let mut ram_map = Map::new(ram_fd.as_fd(), RAM, true).unwrap();
        let mut tab_map = Map::new(tab_fd.as_fd(), SLOTS * SLOT_BYTES, true).unwrap();

        // Populate synthetic 18 MiB BGRX frame deterministically.
        for (i, b) in ram_map.bytes_mut()[..FRAME_BYTES].iter_mut().enumerate() {
            *b = ((i as u32).wrapping_mul(2654435761) >> 24) as u8;
        }

        // Write slot 0 + 16 KiB segment table.
        let slot = Slot {
            seq: 1,
            offset: 0,
            stride: STRIDE as u32,
            width: W,
            height: H,
            nsegs: NSEGS as u32,
            x: 0,
            y: 0,
            w: W,
            h: H,
            format: 1,
        };
        tab_map.bytes_mut()[..Slot::BYTES].copy_from_slice(&slot.encode());
        for i in 0..NSEGS {
            let off = i * SEG_LEN;
            let len = SEG_LEN.min(RAM - off);
            let seg = Seg { offset: off as u64, length: len as u64 };
            let at = Slot::BYTES + i * Seg::BYTES;
            tab_map.bytes_mut()[at..at + Seg::BYTES].copy_from_slice(&seg.encode());
        }

        let (x, helper) = sys::seqpacket_pair().unwrap();
        let mem_msg = Message::new(Kind::Memory, RAM as u32, 0, SLOTS as u32, SLOT_BYTES as u32);
        let frame_msg = Message::new(Kind::Frame, 0, 1, 0, 0);
        mem_msg.send(x.as_fd(), &[ram_fd.as_fd(), tab_fd.as_fd()], 0).unwrap();
        frame_msg.send(x.as_fd(), &[], 0).unwrap();

        let mut direct = Direct::new();
        let mut damage = Rect::EMPTY;
        assert!(drain_direct(helper.as_fd(), W, H, &mut damage, Some(&mut direct)));

        let mut snap = Snapshot::new(W, H).unwrap();
        let tile_bytes = snap.tile as usize * 4;
        let tiles_x = snap.tiles_x as usize;

        // Prime 1 full frame.
        let (r0, e0) = snap.update(&direct);
        assert!(e0.is_ok() && snap.full && r0 == Rect::whole(W, H));

        let mutate_5pct = |ram: &mut [u8], step: usize| {
            for r in 0..CHANGED_ROWS {
                let row = (step * CHANGED_ROWS + r) % H as usize;
                let row_off = row * STRIDE;
                for t in 0..tiles_x {
                    // Flip a B byte in every tile of this row so the whole row is dirty.
                    ram[row_off + t * tile_bytes] ^= 0x5a;
                }
            }
        };

        // Warmup (2 frames)
        for w in 0..2 {
            mutate_5pct(ram_map.bytes_mut(), w);
            let (rect, res) = snap.update(black_box(&direct));
            assert!(res.is_ok() && !rect.is_empty());
            black_box(rect);
        }

        // Timed: 30 frames with 5% rows changed each frame.
        let mut total = Duration::ZERO;
        let mut changed_rows_sum = 0u64;
        for f in 0..FRAMES {
            mutate_5pct(ram_map.bytes_mut(), f + 2);
            let t0 = Instant::now();
            let (rect, res) = snap.update(black_box(&direct));
            total += t0.elapsed();
            assert!(res.is_ok() && !rect.is_empty());
            changed_rows_sum += u64::from(rect.h);
            black_box(rect);
        }
        black_box(changed_rows_sum);

        let ms = total.as_secs_f64() * 1e3;
        let ms_per_frame = ms / FRAMES as f64;
        let mb_s = (FRAMES * FRAME_BYTES) as f64 / total.as_secs_f64() / 1e6;
        println!(
            "BENCH bench_snapshot_update_1440x3120: {FRAMES} frames (1440x3120, 5% dirty) in {ms:.2} ms \
             ({ms_per_frame:.2} ms/frame, {mb_s:.1} MB/s)"
        );
    }
}
