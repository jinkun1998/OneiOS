// SPDX-License-Identifier: MIT
//! The helper's run loop, portable (jni.rs gives it the layer's window; the host tests a stand-in layer): frames from
//! xnuhost's socket into the layer until the socket closes or a signal asks to stop.
//!
//! Two threads since 2026-11-24 (fix/frame-path). **The reader** (a thread of its own) takes xnuhost's messages, reads
//! each direct frame from guest RAM into the snapshot in one pass, and answers `done` at once; xnuhost then answers the
//! guest's flush, and the guest's display driver posts its next frame only after that answer
//! (DroidVMVirtioGpuDisplay.cpp, land()). **The poster** (the caller's thread, the one the Java half runs nRun on)
//! waits for a change, locks a buffer of the layer (ANativeWindow_lock: to the panel's vsync when the queue is full),
//! fills from the snapshot what that buffer lacks and posts it. Until then both were one loop: a frame that came while
//! the loop waited for a buffer or filled one was read only after the post, so the answer started late ("from 5.5 ms
//! after xnuhost sent the frame", buffer wait mean 3.6 ms; the phone's helper line of 2026-11-23 19:06), and the guest's
//! next frame waited for the panel's vsync on top of the read. Now the read starts when the frame comes, and the poster
//! posts the newest picture the snapshot holds: frames that come while it waits for a buffer are one post.
//!
//! The snapshot is under one lock: the reader holds it while it reads a frame into it, the poster while it fills a
//! buffer from it, so a post is always one whole frame as read (never half of the next). The reader waits for a fill at
//! most (about 1 ms on the phone), never for a buffer.
use super::{
    Buffers, Direct, Frame, Rect, Snapshot, BUFFER_BGRA_8888, BUFFER_RGBA_8888, BUFFER_RGBA_FP16, BUFFER_RGBX_8888,
    DATASPACE_SCRGB, DATASPACE_SCRGB_LINEAR, DATASPACE_SRGB, DONE_FAILED, DONE_UNCHANGED, FORMAT_BGRX,
    OPTION_SERIAL_POST,
};
use crate::sys::{self, Errno};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, MutexGuard};

/// A locked buffer of the layer: `stride` pixels a row, `format` the buffer's (AHARDWAREBUFFER_FORMAT_*). `key` tells
/// the buffers apart for xhd::buffers (the window's: the address it is mapped at; the write-only ones: their slot).
pub struct Locked {
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: i32,
    pub bits: *mut u8,
    pub key: usize,
}

/// What the run loop needs of the layer (jni.rs: the NDK's ANativeWindow on the layer's Surface). Only the poster's
/// thread (the caller's) uses it.
pub trait Layer {
    fn set_geometry(&self, width: u32, height: u32, format: i32);
    /// 0, or the NDK's error.
    fn set_dataspace(&self, dataspace: i32) -> i32;
    fn dataspace(&self) -> i32;
    /// Locks a buffer whole (the rectangle asked for: all of it). The error is the NDK's (negative) number.
    fn lock(&self, width: u32, height: u32) -> Result<Locked, i32>;
    /// Posts the locked buffer; `changed`: what this post changes against the last one (its damage).
    fn unlock_and_post(&self, changed: &Rect);
    /// Discards a locked buffer without posting when supported (write-only AHB); defaults to posting an empty damage rect.
    fn unlock_discard(&self) {
        self.unlock_and_post(&Rect::EMPTY);
    }
    /// True when the layer presents into write-only AHB buffers and supports single-pass direct writes.
    fn direct_ahb_ready(&self) -> bool {
        false
    }
    /// xnuhost's options (OPTION_*), before the first lock (xhd::present chooses its path by them). The window: nothing.
    fn choose(&self, _options: u32) {}
}

/// How the run loop ended (nRun's answer to the Java half).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Closed = 0,
    Stopped = 1,
    Hinge = 2,
    Resize = 3,
    LockFailed = -2,
    PollFailed = -3,
}

/// printf's %#x: 0 is "0", anything else 0x and its hex digits.
pub fn alt_hex(v: u32) -> String {
    if v == 0 {
        "0".into()
    } else {
        format!("{v:#x}")
    }
}

pub fn format_name(format: i32) -> &'static str {
    match format {
        BUFFER_RGBA_8888 => "RGBA_8888",
        BUFFER_BGRA_8888 => "BGRA_8888",
        BUFFER_RGBX_8888 => "RGBX_8888",
        BUFFER_RGBA_FP16 => "RGBA_FP16",
        _ => "other",
    }
}

/// Tags the layer's buffers with the dataspace: what the numbers in them mean, so that surfaceflinger turns them into
/// the panel's colours (One UI's colour mode decides how; nothing of it is changed here). Logs what the layer has.
pub fn set_dataspace(layer: &dyn Layer, dataspace: i32) {
    let error = layer.set_dataspace(dataspace);
    let now = layer.dataspace();
    if error != 0 {
        eprintln!(
            "oneios-display: the dataspace {} ({}) was refused ({error}); the buffers say {} ({})",
            super::dataspace_name(dataspace),
            alt_hex(dataspace as u32),
            super::dataspace_name(now),
            alt_hex(now as u32)
        );
    } else {
        eprintln!("oneios-display: buffers tagged {} (dataspace {})", super::dataspace_name(now), alt_hex(now as u32));
    }
}

/// The 10 s statistics, both threads'.
#[derive(Default)]
struct Stats {
    posted: u64,
    direct: u64,
    unchanged: u64,
    reads: u64,
    delays: u64,
    lock_us: i64,
    copy_us: i64,
    copy_max: i64,
    rows_changed: i64,
    rows_filled: i64,
    read_us: i64,
    read_max: i64,
    delay_us: i64,
    delay_max: i64,
    /// from a read's answer to the post that showed it (the buffer wait, the fill), per post
    shown_us: i64,
    shown_max: i64,
    since: i64,
    cpu: i64,
}

impl Stats {
    fn new(since: i64, cpu: i64) -> Stats {
        Stats { since, cpu, ..Stats::default() }
    }

    /// Reported when a frame comes and 10 s have passed since the last report: no timer, so nothing at all when idle.
    fn report(&mut self, frame_height: u32, buffers_seen: usize, forgotten: u64) {
        let now = sys::now_us();
        if now - self.since < 10_000_000 {
            return;
        }
        let cpu = sys::cpu_us();
        let seen = self.posted + self.unchanged;
        let mean = |sum: i64, n: u64| if n > 0 { sum as f64 / 1000.0 / n as f64 } else { 0.0 };
        let delay = if self.delays > 0 {
            format!(
                "from {:.1} ms after xnuhost sent the frame (mean; max {:.1} ms)",
                self.delay_us as f64 / 1000.0 / self.delays as f64,
                self.delay_max as f64 / 1000.0
            )
        } else {
            "the send times not known (an xnuhost before 2026-11-22)".to_string()
        };
        let share =
            |rows: i64, n: u64| if n > 0 { rows as f64 * 100.0 / (n as f64 * frame_height as f64) } else { 0.0 };
        eprintln!(
            "oneios-display: {:.0} s: {seen} frames from xnuhost, {} unchanged (nothing posted), {} posted ({} from guest \
             RAM, {:.0}% of the rows changed, {:.0}% filled); guest pages read in one pass for mean {:.1} ms, max {:.1} \
             ms, {delay}; buffer wait mean {:.1} ms; copy mean {:.1} ms, max {:.1} ms; posted mean {:.1} ms, max {:.1} \
             ms after the read's answer; {} buffers seen ({} forgotten); this process {:.0}% of a core",
            (now - self.since) as f64 / 1e6,
            self.unchanged,
            self.posted,
            self.direct,
            share(self.rows_changed, self.reads),
            share(self.rows_filled, self.posted),
            mean(self.read_us, self.reads),
            self.read_max as f64 / 1000.0,
            mean(self.lock_us, self.posted),
            mean(self.copy_us, self.posted),
            self.copy_max as f64 / 1000.0,
            mean(self.shown_us, self.posted),
            self.shown_max as f64 / 1000.0,
            buffers_seen,
            forgotten,
            (cpu - self.cpu) as f64 * 100.0 / (now - self.since) as f64
        );
        *self = Stats::new(now, cpu);
    }
}

const DIRECT_AHB_ENV: &str = "ONEIOS_DISPLAY_DIRECT_AHB";

fn direct_ahb_enabled() -> bool {
    std::env::var(DIRECT_AHB_ENV).ok().as_deref() != Some("0")
}

/// Classifies a direct-frame read error (`read_loop`, `post_loop` direct-AHB, or Window fallback): transient ring
/// wrap (`ESTALE`) keeps `xnuhost`'s direct path enabled (`DONE_UNCHANGED`), while structural errors permanently fall
/// back to `xnuhost` copies (`DONE_FAILED`).
fn handle_direct_read_error(e: Errno, shared: &mut Shared) -> u32 {
    if e.0 == libc::ESTALE {
        shared.stale_skips += 1;
        if shared.stale_skips <= 4 {
            eprintln!("oneios-display: direct frame skipped (slot reused before read); keeping direct path");
        }
        DONE_UNCHANGED
    } else {
        shared.refused += 1;
        if shared.refused == 1 {
            eprintln!("oneios-display: a direct frame could not be read from guest RAM ({e})");
        }
        DONE_FAILED
    }
}

#[derive(Clone, Copy)]
struct SendConstDirect(*const Direct);
// SAFETY: `read_loop` owns `&mut Direct` and blocks synchronously on `pipe.posted` waiting for `direct_job` to finish
// before touching `Direct` or leaving `read_loop`.
unsafe impl Send for SendConstDirect {}
// SAFETY: Shared only via immutable pointer while `read_loop` blocks synchronously on `pipe.posted`.
unsafe impl Sync for SendConstDirect {}

struct DirectJob {
    direct: SendConstDirect,
    sent_us: u32,
}

/// What the reader and the poster share, under one lock.
struct Shared {
    /// The picture of 8-bit frames (18 MB at 1440x3120, and its tiles' hashes); None: the memfd is the picture.
    snapshot: Option<Snapshot>,
    /// In the snapshot (or the memfd), not in the layer yet: the poster's work.
    changed: Rect,
    /// When the oldest change in `changed` was answered (0: none), for the stats.
    changed_at: i64,
    /// Set by either thread: the other one ends too.
    end: Option<End>,
    /// Posts made (the reader's hold looks at it: only the first post waits for `ready`).
    frames: u64,
    stats: Stats,
    buffers_seen: usize,
    forgotten: u64,
    /// The hold for session/ready ended: its seconds and the flushes that came meanwhile (the first post says them).
    held: Option<(f64, u64)>,
    /// xnuhost's options as the reader has them (the poster gives them to the layer before its first lock).
    options: u32,
    /// True once `layer.choose` picked write-only AHB mode and `ONEIOS_DISPLAY_DIRECT_AHB != "0"`.
    direct_ahb: bool,
    /// Synchronous single-pass handoff from `read_loop` to `post_loop` while `read_loop` waits on `pipe.posted`.
    direct_job: Option<DirectJob>,
    /// Completion flags (`0`, `DONE_UNCHANGED`, or `DONE_FAILED`) written by `post_loop` for `direct_job`.
    direct_result: Option<u32>,
    /// Number of refused direct reads across both paths (so the first refusal logs once).
    refused: u64,
    /// Number of transient `ESTALE` ring-wrap skips (rate-limited log; preserves direct mode).
    stale_skips: u64,
}

struct Pipe {
    shared: Mutex<Shared>,
    /// The poster waits on it for a change or the end.
    work: Condvar,
    /// The reader waits on it for a post (display-post=serial) or the end.
    posted: Condvar,
}

impl Pipe {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Posts frames until the socket closes (Closed) or a signal asks to stop (Stopped). The picture the layer is to show
/// is the helper's snapshot for 8-bit frames (xhd::snapshot): a direct frame (xnuhost's "frame") is read into it in one
/// pass as soon as it comes and answered, and xnuhost's own pixels (the memfd's flushes) are put over it. Unchanged,
/// the frame is answered at once and nothing is locked or posted, so surfaceflinger has nothing to compose and the
/// panel's refresh rate can drop by itself. Changed, the poster locks the layer's buffer whole and fills what that
/// buffer lacks from the snapshot (xhd::buffers: Surface's own copy-back loses changes once the queue has three buffers
/// or more). Half-float frames have no snapshot: the memfd is the picture, and a direct frame is refused (xnuhost then
/// copies the frames itself).
///
/// Pacing: the next buffer is only handed out when surfaceflinger has taken the last one, so the lock blocks to the
/// panel's vsync, and every frame that came meanwhile is one post.
///
/// `ready`: SESSION/ready (--session), or None (--socket): the first post waits for it (xhd::hold_first). Until the
/// first post the layer has no buffer and the OneOS boot screen under it shows. `signal`: the read end of the signal
/// pipe (a byte in it: stop); `stopping`: the signal handler's flag.
#[allow(clippy::too_many_arguments)]
pub fn run(
    fd: BorrowedFd<'_>,
    f: &Frame,
    direct: &mut Direct,
    layer: &dyn Layer,
    format: i32,
    dataspace: i32,
    ready: Option<PathBuf>,
    signal: Option<BorrowedFd<'_>>,
    stopping: &(dyn Fn() -> bool + Sync),
) -> End {
    run_with_direct_ahb(fd, f, direct, layer, format, dataspace, ready, signal, stopping, direct_ahb_enabled())
}

#[allow(clippy::too_many_arguments)]
fn run_with_direct_ahb(
    fd: BorrowedFd<'_>,
    f: &Frame,
    direct: &mut Direct,
    layer: &dyn Layer,
    format: i32,
    dataspace: i32,
    ready: Option<PathBuf>,
    signal: Option<BorrowedFd<'_>>,
    stopping: &(dyn Fn() -> bool + Sync),
    enable_direct_ahb: bool,
) -> End {
    layer.set_geometry(f.width, f.height, format);
    set_dataspace(layer, dataspace);
    let (snapshot, initial_changed) = if f.format == FORMAT_BGRX {
        match direct.last_snapshot.take() {
            Some(snap) if snap.width == f.width && snap.height == f.height => {
                let rect = if snap.has_reusable_frame() {
                    Rect::new(0, 0, f.width, f.height)
                } else {
                    Rect::EMPTY
                };
                (Some(snap), rect)
            }
            _ => (Snapshot::new(f.width, f.height).ok(), Rect::EMPTY),
        }
    } else {
        (None, Rect::EMPTY)
    };
    if f.format == FORMAT_BGRX && snapshot.is_none() {
        eprintln!(
            "oneios-display: no memory for the snapshot: direct frames are refused (xnuhost copies them), the memfd is \
             posted"
        );
    }
    let pipe = Pipe {
        shared: Mutex::new(Shared {
            snapshot,
            changed: initial_changed,
            changed_at: if initial_changed.w != 0 { sys::now_us() } else { 0 },
            end: None,
            frames: 0,
            stats: Stats::new(sys::now_us(), sys::cpu_us()),
            buffers_seen: 0,
            forgotten: 0,
            held: None,
            options: direct.options,
            direct_ahb: false,
            direct_job: None,
            direct_result: None,
            refused: 0,
            stale_skips: 0,
        }),
        work: Condvar::new(),
        posted: Condvar::new(),
    };
    // The poster's way to wake the reader when it ends (the reader may sleep in poll for good).
    let (wake_read, wake_write) = match sys::pipe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("oneios-display: no pipe for the reader ({e})");
            return End::PollFailed;
        }
    };
    let end = std::thread::scope(|scope| {
        let reader = std::thread::Builder::new().name("oneios-display-read".into()).spawn_scoped(scope, || {
            read_loop(fd, f, direct, &pipe, ready.as_ref(), signal, wake_read.as_fd(), stopping)
        });
        let Ok(reader) = reader else {
            eprintln!("oneios-display: the reader thread could not start");
            return End::PollFailed;
        };
        let end = post_loop(f, layer, format, dataspace, &pipe, enable_direct_ahb);
        if end == End::LockFailed {
            let mut s = pipe.lock();
            if s.end.is_none() {
                s.end = Some(end);
            }
            pipe.posted.notify_all();
            drop(s);
            let byte = 1u8;
            // SAFETY: one byte from a live buffer into the pipe's write end, which this scope owns.
            let _ = unsafe { libc::write(wake_write.as_raw_fd(), &byte as *const u8 as *const libc::c_void, 1) };
        }
        let read_end = reader.join().unwrap_or(End::PollFailed);
        if end == End::LockFailed {
            end
        } else {
            read_end
        }
    });
    drop((wake_read, wake_write));
    let frames = {
        let mut s = pipe.lock();
        if end == End::Hinge {
            if let Some(mut snap) = s.snapshot.take() {
                if !snap.has_reusable_frame() {
                    if let Some(last) = direct.last_direct_frame {
                        let _ = snap.update_from(direct, last);
                    }
                }
                direct.last_snapshot = Some(snap);
            }
        }
        s.frames
    };
    let what = match end {
        End::Closed => "the socket closed",
        End::Stopped => "asked to stop",
        End::Hinge => "the hinge moved",
        End::Resize => "the guest frame resized",
        _ => "error",
    };
    eprintln!("oneios-display: {what} after {frames} frames");
    end
}

fn record_delay(stats: &mut Stats, now_us: i64, sent_us: u32) {
    if sent_us == 0 {
        return;
    }
    let delay = (now_us as u32).wrapping_sub(sent_us);
    if delay < 10_000_000 {
        stats.delays += 1;
        stats.delay_us += delay as i64;
        stats.delay_max = stats.delay_max.max(delay as i64);
    }
}

fn record_read(stats: &mut Stats, read_us: i64) {
    stats.reads += 1;
    stats.read_us += read_us;
    stats.read_max = stats.read_max.max(read_us);
}

fn copy_into_locked(f: &Frame, buffer: &Locked, snap: Option<&Snapshot>, fill: Rect, layout: i32, bytes: usize) -> i64 {
    let dst_stride = buffer.stride as usize * bytes;
    // SAFETY: the locked buffer is stride x height pixels of `bytes` each, ours until unlock_and_post.
    let dst = unsafe { std::slice::from_raw_parts_mut(buffer.bits, dst_stride * buffer.height as usize) };
    let _ = match snap {
        Some(snap) => snap.copy_to(dst, dst_stride, layout, fill),
        None => super::copy(dst, dst_stride, layout, f.pixels(), f.stride as usize, f.format, fill),
    };
    fill.h as i64
}

/// The direct frame is answered: done (flags), and no longer pending.
fn answer(fd: BorrowedFd<'_>, direct: &mut Direct, flags: u32) {
    if let Some(p) = direct.pending.take() {
        let _ = super::send_done(fd, p.seq, flags);
    }
}

/// The reader: xnuhost's messages, the snapshot, the answers. Its end is the run's unless the poster failed.
#[allow(clippy::too_many_arguments)]
fn read_loop(
    fd: BorrowedFd<'_>,
    f: &Frame,
    direct: &mut Direct,
    pipe: &Pipe,
    ready: Option<&PathBuf>,
    signal: Option<BorrowedFd<'_>>,
    wake: BorrowedFd<'_>,
    stopping: &(dyn Fn() -> bool + Sync),
) -> End {
    sys::boost_pcore_fit_uclamp();
    let ready_name = ready.map_or(String::new(), |p| p.display().to_string());
    let whole = Rect::whole(f.width, f.height);
    let mut pending = if direct.is_mapped() { Rect::EMPTY } else { whole }; // xnuhost's own damage (the memfd's flushes), not in the snapshot yet
    let mut unposted = Rect::EMPTY; // read by a refused direct frame: goes with the next post
    let (mut held_flushes, mut direct_frames) = (0u64, 0u64);
    let (mut held, mut announced) = (false, false);
    let hinge = direct.hinge;
    let mut hold_start = 0i64;
    let end = loop {
        // Held: the guest's frame is not shown yet, the damage adds up, and `ready` is looked for at every flush and
        // every HOLD_POLL_MS between them (a guest that drew its frame with content and then nothing more).
        let first = pipe.lock().frames == 0;
        let hold = first && super::hold_first(ready.map(|p| p.as_path()));
        if hold && !held {
            held = true;
            hold_start = sys::now_us();
            eprintln!(
                "oneios-display: the first frame waits for {ready_name} (xnuhost's first frame of the guest's own with \
                 content); the boot screen stays"
            );
        }
        if !hold && held && first {
            // For the poster's "first frame posted" line, as before the split.
            let mut s = pipe.lock();
            if s.held.is_none() {
                s.held = Some(((sys::now_us() - hold_start) as f64 / 1e6, held_flushes));
            }
        }
        let timeout = if hold {
            super::HOLD_POLL_MS
        } else if pending.w != 0 || direct.pending.is_some() {
            0
        } else {
            -1
        };
        let mut watched = [
            libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: signal.map_or(-1, |s| s.as_raw_fd()), events: libc::POLLIN, revents: 0 },
        ];
        let n_watched = if signal.is_some() { 3 } else { 2 };
        let ready_count = match sys::poll_slice(&mut watched[..n_watched], timeout, false) {
            Ok(n) => n as i32,
            Err(Errno(libc::EINTR)) => -1,
            Err(_) => break End::PollFailed,
        };
        if stopping() || (ready_count > 0 && signal.is_some() && watched[2].revents != 0) {
            break End::Stopped;
        }
        if let Some(e) = pipe.lock().end {
            break e; // the poster ended
        }
        if !super::drain_direct(fd, f.width, f.height, &mut pending, Some(direct)) {
            break End::Closed;
        }
        if direct.hinge != hinge {
            break End::Hinge;
        }
        if hold {
            if ready_count > 0 {
                held_flushes += 1;
            }
            if super::hold_first(ready.map(|p| p.as_path())) {
                // Reply immediately so early boot flushes do not stall xnuhost for 100 ms each while the boot splash
                // intentionally stays up waiting for session/ready.
                answer(fd, direct, DONE_UNCHANGED);
                continue;
            }
            let mut s = pipe.lock();
            if s.held.is_none() {
                s.held = Some(((sys::now_us() - hold_start) as f64 / 1e6, held_flushes));
            }
        }
        if pending.w == 0 && direct.pending.is_none() {
            continue;
        }
        if let Some((sw, sh)) = direct.pending_size() {
            if sw != f.width || sh != f.height {
                direct.resized = Some((sw, sh));
                direct.last_direct_frame = None;
                direct.last_snapshot = None;
                eprintln!("oneios-display: guest frame resized {}x{} -> {}x{}", f.width, f.height, sw, sh);
                answer(fd, direct, DONE_UNCHANGED);
                break End::Resize;
            }
        }
        let mut s = pipe.lock();
        s.options = direct.options;
        if pending.w == 0 && unposted.w == 0 && s.frames > 0 && s.direct_ahb && s.changed.w == 0 {
            if let Some(p) = direct.pending {
                s.direct_result = None;
                s.direct_job = Some(DirectJob { direct: SendConstDirect(direct as *const Direct), sent_us: p.sent_us });
                pipe.work.notify_one();
                while (s.direct_job.is_some() || s.direct_result.is_none()) && s.end.is_none() {
                    s = pipe.posted.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                if let Some(e) = s.end {
                    s.direct_job = None;
                    break e;
                }
                let flags = s.direct_result.take().unwrap_or(DONE_FAILED);
                let (buffers_seen, forgotten) = (s.buffers_seen, s.forgotten);
                s.stats.report(f.height, buffers_seen, forgotten);
                drop(s);
                if flags == 0 || flags == DONE_UNCHANGED {
                    direct.last_direct_frame = Some(p);
                }
                answer(fd, direct, flags);
                if flags == 0 {
                    direct_frames += 1;
                    if !announced {
                        announced = true;
                        eprintln!(
                            "oneios-display: frames come straight from guest RAM now, straight into the write-only buffers"
                        );
                    }
                }
                continue;
            }
        }
        let sh = &mut *s;
        // What this round changes against the snapshot: xnuhost's own damage, the direct frame's changed tiles, and
        // what an earlier refused read put into the snapshot.
        let mut changed = std::mem::take(&mut unposted);
        if pending.w != 0 {
            match sh.snapshot.as_mut() {
                Some(snap) => {
                    // Until the snapshot is whole the memfd is the whole picture. Put first: a direct frame of the same
                    // round is the guest's scanout, newer than xnuhost's copy, and the put tiles have no hash, so the
                    // read below takes them.
                    let put = if snap.full { pending } else { whole };
                    let _ = snap.put(&f.view(), put);
                    changed.union(&put);
                }
                None => changed.union(&pending),
            }
            pending = Rect::EMPTY;
        }
        let mut flags = None;
        if let Some(p) = direct.pending {
            // The guest's pages, read once and at once (the time since xnuhost sent the frame is logged: a late start
            // is as bad as a long read).
            let t0 = sys::now_us();
            record_delay(&mut sh.stats, t0, p.sent_us);
            let (got, error) = match sh.snapshot.as_mut() {
                Some(snap) => snap.update(direct),
                None => (Rect::EMPTY, Err(Errno(libc::ENOMEM))),
            };
            record_read(&mut sh.stats, sys::now_us() - t0);
            match error {
                Err(e) => {
                    // Refused (non-ESTALE): xnuhost copies frames itself from now on. Transient ESTALE keeps the
                    // direct path active (`DONE_UNCHANGED`). Any partial tiles read go to `unposted` for the next post.
                    flags = Some(handle_direct_read_error(e, sh));
                    unposted.union(&got);
                }
                Ok(()) => {
                    changed.union(&got);
                    sh.stats.rows_changed += got.h as i64;
                    // Changed (the guest's tiles or xnuhost's own pixels): posted next, answered now. Unchanged: the
                    // layer shows it already.
                    flags = Some(if changed.w != 0 { 0 } else { DONE_UNCHANGED });
                    if changed.w != 0 {
                        direct_frames += 1;
                        sh.stats.direct += 1;
                    } else {
                        sh.stats.unchanged += 1;
                    }
                }
            }
        }
        let posts_before = sh.frames;
        let notified = changed.w != 0;
        if notified {
            if sh.changed.w == 0 {
                sh.changed_at = sys::now_us();
            }
            sh.changed.union(&changed);
            pipe.work.notify_one();
        }
        sh.stats.report(f.height, sh.buffers_seen, sh.forgotten);
        drop(s);
        // Answered once the frame is in the snapshot, the helper's own copy, which the poster fills from: the guest
        // draws its next frame while this one waits for a buffer and is posted.
        if let Some(flags) = flags {
            answer(fd, direct, flags);
        }
        // display-post=serial (xnuhost's options): nothing more is read until this change is posted, the timing of the
        // one loop before 2026-11-24 (a frame that comes meanwhile waits for the buffer and the fill).
        if notified && direct.options & OPTION_SERIAL_POST != 0 {
            let mut s = pipe.lock();
            while s.frames == posts_before && s.end.is_none() {
                s = pipe.posted.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        }
        if direct_frames > 0 && !announced {
            announced = true;
            eprintln!(
                "oneios-display: frames come straight from guest RAM now, read once into the snapshot; each buffer gets \
                 what it lacks"
            );
        }
    };
    let mut s = pipe.lock();
    if s.end.is_none() {
        s.end = Some(end);
    }
    pipe.work.notify_one();
    drop(s);
    // A frame still pending (the poster failed, or a stop): answered, so xnuhost does not wait for it.
    answer(fd, direct, DONE_FAILED);
    end
}

/// The poster: a buffer of the layer for each change, filled from the snapshot (or directly from guest RAM in AHB mode),
/// and posted.
fn post_loop(
    f: &Frame,
    layer: &dyn Layer,
    mut format: i32,
    mut dataspace: i32,
    pipe: &Pipe,
    enable_direct_ahb: bool,
) -> End {
    sys::boost_pcore_fit_uclamp();
    let whole = Rect::whole(f.width, f.height);
    let mut buffers = Buffers::new(f.width, f.height);
    let mut frames = 0u64;
    let mut chose = false;
    loop {
        let is_direct_job = {
            let mut s = pipe.lock();
            while s.changed.w == 0 && s.direct_job.is_none() && s.end.is_none() {
                s = pipe.work.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if let Some(e) = s.end {
                return e;
            }
            if !chose {
                // xnuhost's options come right after the hello, before any frame: the reader has them by now.
                let options = s.options;
                drop(s);
                layer.choose(options);
                chose = true;
                let ahb_ready = enable_direct_ahb && layer.direct_ahb_ready();
                let mut s = pipe.lock();
                s.direct_ahb = ahb_ready;
                if ahb_ready {
                    eprintln!(
                        "oneios-display: direct-ahb single-pass enabled (guest RAM -> write-only AHB, skipping snapshot copy)"
                    );
                }
                s.direct_job.is_some()
            } else {
                s.direct_job.is_some()
            }
        };
        // Locked whole: Surface then copies nothing back from the last buffer (xhd::buffers), and the poster fills
        // what this buffer lacks itself. No lock of ours is held while the layer hands out a buffer.
        let t0 = sys::now_us();
        let locked = layer.lock(f.width, f.height);
        let t1 = sys::now_us();
        let buffer = match locked {
            Ok(b) => b,
            Err(error) if error == -libc::EAGAIN => {
                let mut s = pipe.lock();
                if is_direct_job {
                    let _ = s.direct_job.take();
                    s.direct_result = Some(DONE_UNCHANGED);
                    pipe.posted.notify_all();
                }
                if let Some(e) = s.end {
                    return e;
                }
                continue;
            }
            Err(error) if frames == 0 && format != BUFFER_RGBX_8888 => {
                // No B,G,R,A buffers here: R,G,B,X and a swap. No RGBA_FP16 ones: B,G,R,A, the half floats encoded to
                // sRGB and clamped (what is outside sRGB is lost), tagged sRGB.
                let next = if format == BUFFER_RGBA_FP16 { BUFFER_BGRA_8888 } else { BUFFER_RGBX_8888 };
                eprintln!(
                    "oneios-display: no buffer in format {format} {} ({error}), using {}",
                    format_name(format),
                    format_name(next)
                );
                format = next;
                layer.set_geometry(f.width, f.height, format);
                if dataspace == DATASPACE_SCRGB_LINEAR || dataspace == DATASPACE_SCRGB {
                    dataspace = DATASPACE_SRGB;
                    set_dataspace(layer, dataspace);
                }
                buffers.reset(f.width, f.height); // new buffers
                continue; // the change stays for the next round
            }
            Err(error) => {
                eprintln!("oneios-display: the layer's buffer could not be locked ({error})");
                return End::LockFailed;
            }
        };
        let ahb_ready = layer.direct_ahb_ready();
        let width = (buffer.width as u32).min(f.width);
        let height = (buffer.height as u32).min(f.height);
        let usable = buffer.width > 0 && buffer.height > 0 && buffer.stride >= buffer.width && !buffer.bits.is_null();
        // Only a buffer of the frame's own size is filled to the last pixel and so known afterwards.
        let exact = usable && buffer.width as u32 == f.width && buffer.height as u32 == f.height;
        let key = buffer.key;
        // The buffer's own format decides the copy (RGBA_8888 and RGBX_8888 are both R,G,B bytes).
        let layout = if buffer.format == BUFFER_BGRA_8888 || buffer.format == BUFFER_RGBA_FP16 {
            buffer.format
        } else {
            BUFFER_RGBX_8888
        };
        let bytes = if layout == BUFFER_RGBA_FP16 { 8 } else { 4 };

        if is_direct_job {
            let mut s = pipe.lock();
            let job = s.direct_job.take().expect("direct_job vanished while poster owned it");
            record_delay(&mut s.stats, t0, job.sent_us);
            // SAFETY: `read_loop` is blocked synchronously on `pipe.posted` until `direct_result` is signaled.
            let direct_ref = unsafe { &*job.direct.0 };
            let can_direct = ahb_ready
                && usable
                && (buffer.width as u32) >= f.width
                && (buffer.height as u32) >= f.height
                && (layout == BUFFER_BGRA_8888 || layout == BUFFER_RGBX_8888)
                && s.snapshot.is_some();
            if can_direct {
                let serial_post = (s.options & OPTION_SERIAL_POST) != 0;
                let stale = if frames < 4 { whole } else { buffers.stale(key) };
                let dst_stride = buffer.stride as usize * 4;
                // SAFETY: the locked buffer is stride x height pixels of 4 bytes each, ours until unlock.
                let dst = unsafe { std::slice::from_raw_parts_mut(buffer.bits, dst_stride * buffer.height as usize) };
                let t_r0 = sys::now_us();
                let (changed, res) = s
                    .snapshot
                    .as_mut()
                    .expect("checked above")
                    .update_direct_into_buffer(direct_ref, dst, dst_stride, layout, stale);
                let t_r1 = sys::now_us();
                let discard_flags = match res {
                    Err(e) => {
                        let flag = handle_direct_read_error(e, &mut s);
                        record_read(&mut s.stats, t_r1 - t_r0);
                        Some(flag)
                    }
                    Ok(()) if changed.is_empty() => {
                        if exact {
                            buffers.clear_stale(key);
                        }
                        record_read(&mut s.stats, t_r1 - t_r0);
                        s.stats.unchanged += 1;
                        Some(DONE_UNCHANGED)
                    }
                    Ok(()) => None,
                };
                if let Some(flags) = discard_flags {
                    // All guest RAM reads and pixel writes finished above; unless OPTION_SERIAL_POST is set, wake
                    // `read_loop` before `unlock_discard` so XNU doesn't stall behind Binder IPC.
                    if !serial_post {
                        s.direct_result = Some(flags);
                        pipe.posted.notify_all();
                    }
                    drop(s);
                    layer.unlock_discard();
                    let still_ahb = layer.direct_ahb_ready();
                    if !still_ahb || serial_post {
                        let mut s = pipe.lock();
                        if !still_ahb {
                            s.direct_ahb = false;
                        }
                        if serial_post {
                            s.direct_result = Some(flags);
                            pipe.posted.notify_all();
                        }
                    }
                } else {
                    if exact {
                        buffers.posted(key, &changed);
                    } else {
                        buffers.reset(f.width, f.height);
                    }
                    frames += 1;
                    let mut filled_rect = stale;
                    filled_rect.union(&changed);
                    s.frames = frames;
                    s.buffers_seen = buffers.len();
                    s.forgotten = buffers.forgotten;
                    let st = &mut s.stats;
                    st.posted += 1;
                    st.direct += 1;
                    record_read(st, t_r1 - t_r0);
                    st.rows_changed += changed.h as i64;
                    st.rows_filled += filled_rect.h as i64;
                    st.lock_us += t1 - t0;
                    st.copy_us += t_r1 - t_r0;
                    st.copy_max = st.copy_max.max(t_r1 - t_r0);
                    // Pixel writes into the locked AHB are complete and `post_loop` owns the next `layer.lock()`;
                    // unless OPTION_SERIAL_POST is set, unblock `read_loop` before `unlock_and_post` Binder IPC.
                    if !serial_post {
                        s.direct_result = Some(0);
                        pipe.posted.notify_all();
                    }
                    drop(s);
                    layer.unlock_and_post(&changed);
                    let t3 = sys::now_us();
                    let still_ahb = layer.direct_ahb_ready();
                    let mut s = pipe.lock();
                    if !still_ahb {
                        s.direct_ahb = false;
                    }
                    s.stats.shown_us += t3 - t0;
                    s.stats.shown_max = s.stats.shown_max.max(t3 - t0);
                    if serial_post {
                        s.direct_result = Some(0);
                        pipe.posted.notify_all();
                    }
                }
                continue;
            }

            // Fallback when AHB gave up during lock() or buffer is non-BGRX/unusable: preserve the frame via Snapshot.
            s.direct_ahb = false;
            let t_r0 = sys::now_us();
            let (got, err) = match s.snapshot.as_mut() {
                Some(snap) => snap.update(direct_ref),
                None => (Rect::EMPTY, Err(Errno(libc::ENOMEM))),
            };
            let t_r1 = sys::now_us();
            record_read(&mut s.stats, t_r1 - t_r0);
            match err {
                Err(e) => {
                    let reply_flag = handle_direct_read_error(e, &mut s);
                    if ahb_ready {
                        if !got.is_empty() {
                            s.changed.union(&got);
                            if s.changed_at == 0 {
                                s.changed_at = t_r1;
                            }
                        }
                        drop(s);
                        layer.unlock_discard();
                        let mut s = pipe.lock();
                        s.direct_result = Some(reply_flag);
                        pipe.posted.notify_all();
                    } else {
                        // Window cannot discard a locked buffer without posting; fill what it lacks so it never flashes garbage.
                        let sh = &mut *s;
                        let mut fill = if frames < 4 { whole } else { buffers.fill(key, &got) };
                        let mut filled = 0;
                        if usable && fill.clip(width, height) {
                            filled = copy_into_locked(f, &buffer, sh.snapshot.as_ref(), fill, layout, bytes);
                        }
                        drop(s);
                        let t2 = sys::now_us();
                        layer.unlock_and_post(&got);
                        if exact {
                            buffers.posted(key, &got);
                        } else {
                            buffers.reset(f.width, f.height);
                        }
                        let t3 = sys::now_us();
                        frames += 1;
                        let mut s = pipe.lock();
                        s.frames = frames;
                        s.buffers_seen = buffers.len();
                        s.forgotten = buffers.forgotten;
                        s.direct_result = Some(reply_flag);
                        let st = &mut s.stats;
                        st.posted += 1;
                        st.rows_filled += filled;
                        st.lock_us += t1 - t0;
                        st.copy_us += t2 - t1;
                        st.copy_max = st.copy_max.max(t2 - t1);
                        st.shown_us += t3 - t_r1;
                        st.shown_max = st.shown_max.max(t3 - t_r1);
                        pipe.posted.notify_all();
                    }
                }
                Ok(()) => {
                    s.stats.rows_changed += got.h as i64;
                    if got.is_empty() && ahb_ready {
                        s.stats.unchanged += 1;
                        drop(s);
                        layer.unlock_discard();
                        let mut s = pipe.lock();
                        s.direct_result = Some(DONE_UNCHANGED);
                        pipe.posted.notify_all();
                    } else {
                        let sh = &mut *s;
                        let mut fill = if frames < 4 { whole } else { buffers.fill(key, &got) };
                        let mut filled = 0;
                        if usable && fill.clip(width, height) {
                            filled = copy_into_locked(f, &buffer, sh.snapshot.as_ref(), fill, layout, bytes);
                        }
                        drop(s);
                        let t2 = sys::now_us();
                        layer.unlock_and_post(&got);
                        if exact {
                            buffers.posted(key, &got);
                        } else {
                            buffers.reset(f.width, f.height);
                        }
                        let t3 = sys::now_us();
                        frames += 1;
                        let mut s = pipe.lock();
                        s.frames = frames;
                        s.buffers_seen = buffers.len();
                        s.forgotten = buffers.forgotten;
                        let flags = if got.is_empty() {
                            s.stats.unchanged += 1;
                            DONE_UNCHANGED
                        } else {
                            s.stats.direct += 1;
                            0
                        };
                        s.direct_result = Some(flags);
                        let st = &mut s.stats;
                        st.posted += 1;
                        st.rows_filled += filled;
                        st.lock_us += t1 - t0;
                        st.copy_us += t2 - t1;
                        st.copy_max = st.copy_max.max(t2 - t1);
                        st.shown_us += t3 - t_r1;
                        st.shown_max = st.shown_max.max(t3 - t_r1);
                        pipe.posted.notify_all();
                    }
                }
            }
            continue;
        }

        let mut s = pipe.lock();
        if !ahb_ready {
            s.direct_ahb = false;
        }
        // The newest picture: every change since the last post, the ones that came while the buffer was awaited too.
        let changed = std::mem::take(&mut s.changed);
        let changed_at = std::mem::take(&mut s.changed_at);
        // What this buffer lacks and what this post changes (the first four buffers: whole, as a buffer not seen yet
        // is).
        let mut fill = if frames < 4 { whole } else { buffers.fill(key, &changed) };
        let mut filled = 0;
        if usable && fill.clip(width, height) {
            filled = copy_into_locked(f, &buffer, s.snapshot.as_ref(), fill, layout, bytes);
        }
        drop(s);
        let t2 = sys::now_us();
        layer.unlock_and_post(&changed);
        if exact {
            buffers.posted(key, &changed);
        } else {
            buffers.reset(f.width, f.height); // none of them is known then
        }
        let t3 = sys::now_us();
        if frames == 0 {
            let now = layer.dataspace();
            let waited = match pipe.lock().held {
                Some((seconds, flushes)) => {
                    format!("; held {seconds:.1} s for session/ready, {flushes} wakes for flushes not shown")
                }
                None => String::new(),
            };
            eprintln!(
                "oneios-display: first frame posted ({}x{} buffer, stride {}, format {} {}, dataspace {} {}; the guest's \
                 frame: {}{waited})",
                buffer.width,
                buffer.height,
                buffer.stride,
                buffer.format,
                format_name(buffer.format),
                alt_hex(now as u32),
                super::dataspace_name(now),
                crate::pixels::name(f.format)
            );
        }
        frames += 1;
        let mut s = pipe.lock();
        s.frames = frames;
        pipe.posted.notify_all();
        s.buffers_seen = buffers.len();
        s.forgotten = buffers.forgotten;
        let st = &mut s.stats;
        st.posted += 1;
        st.rows_filled += filled;
        st.lock_us += t1 - t0;
        st.copy_us += t2 - t1;
        st.copy_max = st.copy_max.max(t2 - t1);
        if changed_at != 0 {
            st.shown_us += t3 - changed_at;
            st.shown_max = st.shown_max.max(t3 - changed_at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{self, Map};
    use crate::xhd::direct::{Seg, Slot};
    use crate::xhd::present;
    use crate::xhd::protocol::{memfd, recv_hello, send_flush, send_hello, Kind, Message};
    use crate::xhd::{swap_bgrx, OPTION_PRESENT_AHB};
    use std::os::fd::OwnedFd;
    use std::sync::Arc;

    const TW: u32 = 64;
    const TH: u32 = 48;
    const TSLOT: usize = 64 + 4 * 16;

    struct TestWinState {
        buffers: Vec<Vec<u8>>,
        fail_after: usize,
        locks: usize,
        locked: Option<usize>,
        posts: Vec<Vec<u8>>,
    }

    #[derive(Clone)]
    struct TestWin(Arc<(Mutex<TestWinState>, Condvar)>);

    impl TestWin {
        fn new(fail_after: usize) -> Self {
            Self(Arc::new((
                Mutex::new(TestWinState {
                    buffers: vec![vec![0u8; (TW * TH * 4) as usize]; 3],
                    fail_after,
                    locks: 0,
                    locked: None,
                    posts: Vec::new(),
                }),
                Condvar::new(),
            )))
        }
        fn st(&self) -> MutexGuard<'_, TestWinState> {
            self.0 .0.lock().unwrap()
        }
        fn wait_posts(&self, n: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut s = self.0 .0.lock().unwrap();
            while s.posts.len() < n {
                let now = std::time::Instant::now();
                assert!(now < deadline, "timed out waiting for win posts");
                s = self.0 .1.wait_timeout(s, deadline - now).unwrap().0;
            }
        }
    }

    impl Layer for TestWin {
        fn set_geometry(&self, _: u32, _: u32, _: i32) {}
        fn set_dataspace(&self, _: i32) -> i32 {
            0
        }
        fn dataspace(&self) -> i32 {
            DATASPACE_SRGB
        }
        fn lock(&self, _: u32, _: u32) -> Result<Locked, i32> {
            let mut s = self.0 .0.lock().unwrap();
            if s.locks >= s.fail_after {
                return Err(-22);
            }
            let idx = s.locks % 3;
            s.locks += 1;
            s.locked = Some(idx);
            let bits = s.buffers[idx].as_mut_ptr();
            Ok(Locked {
                width: TW as i32,
                height: TH as i32,
                stride: TW as i32,
                format: BUFFER_BGRA_8888,
                bits,
                key: bits as usize,
            })
        }
        fn unlock_and_post(&self, _: &Rect) {
            let mut s = self.0 .0.lock().unwrap();
            let idx = s.locked.take().unwrap();
            let copy = s.buffers[idx].clone();
            s.posts.push(copy);
            self.0 .1.notify_all();
        }
    }

    #[derive(Clone)]
    struct AhbPost {
        slot: usize,
        damage: Rect,
        bytes: Vec<u8>,
    }

    struct TestAhbState {
        supported: Vec<i32>,
        lock_fails_at: Option<usize>,
        block_post_idx: Option<usize>,
        in_post: bool,
        hold_posts: bool,
        held_done: Vec<present::Done>,
        buffers: Vec<Vec<u8>>,
        locks: usize,
        unlocks: usize,
        posts: Vec<AhbPost>,
    }

    struct TestAhbInner {
        state: Mutex<TestAhbState>,
        cv: Condvar,
    }

    #[derive(Clone)]
    struct TestAhb(Arc<TestAhbInner>);

    impl TestAhb {
        fn new(supported: Vec<i32>) -> Self {
            Self(Arc::new(TestAhbInner {
                state: Mutex::new(TestAhbState {
                    supported,
                    lock_fails_at: None,
                    block_post_idx: None,
                    in_post: false,
                    hold_posts: false,
                    held_done: Vec::new(),
                    buffers: Vec::new(),
                    locks: 0,
                    unlocks: 0,
                    posts: Vec::new(),
                }),
                cv: Condvar::new(),
            }))
        }
        fn st(&self) -> MutexGuard<'_, TestAhbState> {
            self.0.state.lock().unwrap()
        }
        fn unlocks_without_post(&self) -> usize {
            let s = self.st();
            s.unlocks.saturating_sub(s.posts.len())
        }
        fn wait_until(&self, what: &str, mut pred: impl FnMut(&TestAhbState) -> bool) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut s = self.0.state.lock().unwrap();
            while !pred(&s) {
                let now = std::time::Instant::now();
                assert!(now < deadline, "timed out waiting for {what}");
                s = self.0.cv.wait_timeout(s, deadline - now).unwrap().0;
            }
        }
        fn wait_posts(&self, n: usize) {
            self.wait_until("ahb posts", |s| s.posts.len() >= n);
        }
        fn wait_unlocks_without_post(&self, n: usize) {
            self.wait_until("ahb unlock_discard", |s| s.unlocks.saturating_sub(s.posts.len()) >= n);
        }
        fn wait_in_post(&self) {
            self.wait_until("ahb post entry", |s| s.in_post);
        }
        fn unblock_post(&self) {
            let mut s = self.st();
            s.block_post_idx = None;
            self.0.cv.notify_all();
        }
        fn release_held(&self) {
            let held = {
                let mut s = self.st();
                s.hold_posts = false;
                std::mem::take(&mut s.held_done)
            };
            for done in held {
                done(None);
            }
        }
    }

    impl present::Backend for TestAhb {
        fn supported(&mut self, _: u32, _: u32, format: i32) -> bool {
            self.st().supported.contains(&format)
        }
        fn open_child(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn allocate(&mut self, _: usize, w: u32, h: u32, _: i32) -> Result<u32, i32> {
            self.st().buffers.push(vec![0x55; (w * h * 4) as usize]);
            Ok(w)
        }
        fn lock(&mut self, slot: usize) -> Result<*mut u8, i32> {
            let mut s = self.st();
            let n = s.locks;
            s.locks += 1;
            if s.lock_fails_at == Some(n) {
                return Err(-22);
            }
            Ok(s.buffers[slot].as_mut_ptr())
        }
        fn unlock(&mut self, _: usize) -> Result<Option<OwnedFd>, i32> {
            let mut s = self.st();
            s.unlocks += 1;
            self.0.cv.notify_all();
            Ok(None)
        }
        fn post(
            &mut self,
            slot: usize,
            _: Option<OwnedFd>,
            damage: Rect,
            _: Option<i32>,
            done: present::Done,
        ) -> Result<(), i32> {
            let mut s = self.st();
            let idx = s.posts.len();
            if s.block_post_idx == Some(idx) {
                s.in_post = true;
                self.0.cv.notify_all();
                while s.block_post_idx == Some(idx) {
                    s = self.0.cv.wait(s).unwrap();
                }
                s.in_post = false;
            }
            let bytes = s.buffers[slot].clone();
            s.posts.push(AhbPost { slot, damage, bytes });
            if s.hold_posts {
                s.held_done.push(done);
                self.0.cv.notify_all();
            } else {
                self.0.cv.notify_all();
                drop(s);
                done(None);
            }
            Ok(())
        }
        fn close(&mut self) {}
    }

    fn pattern(seed: u32, bytes: usize) -> Vec<u8> {
        (0..bytes).map(|i| if i % 4 == 3 { 0x12 } else { (seed as usize * 37 + i * 7 + (i >> 8)) as u8 }).collect()
    }

    fn swapped(bgrx: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; bgrx.len()];
        swap_bgrx(&mut out, bgrx);
        out
    }

    struct TestGuest {
        x: OwnedFd,
        ram: Map,
        table: Map,
        shm: Map,
        bytes: usize,
    }

    fn spawn_guest() -> (TestGuest, OwnedFd, Frame) {
        let bytes = (TW * TH * 4) as usize;
        let ram = memfd("run-test-ram", bytes).unwrap();
        let tab = memfd("run-test-tab", 4 * TSLOT).unwrap();
        let shm = memfd("run-test-shm", bytes).unwrap();
        let shm_map = Map::new(shm.as_fd(), bytes, true).unwrap();
        let (x, helper) = sys::seqpacket_pair().unwrap();
        send_hello(x.as_fd(), TW, TH, TW * 4, FORMAT_BGRX, shm.as_fd()).unwrap();
        let frame = recv_hello(helper.as_fd(), 1000).unwrap();
        Message::new(Kind::Memory, bytes as u32, 0, 4, TSLOT as u32)
            .send(x.as_fd(), &[ram.as_fd(), tab.as_fd()], 0)
            .unwrap();
        Message::new(Kind::Options, OPTION_PRESENT_AHB, 0, 0, 0).send(x.as_fd(), &[], 0).unwrap();
        let g = TestGuest {
            x,
            ram: Map::new(ram.as_fd(), bytes, true).unwrap(),
            table: Map::new(tab.as_fd(), 4 * TSLOT, true).unwrap(),
            shm: shm_map,
            bytes,
        };
        (g, helper, frame)
    }

    impl TestGuest {
        fn write_frame_and_send(&mut self, seq: u32, pixels: &[u8]) {
            self.ram.bytes_mut().copy_from_slice(pixels);
            self.send_current(seq);
        }

        fn send_current(&mut self, seq: u32) {
            self.write_slot_and_send(seq, seq);
        }

        fn send_stale_frame(&mut self, sent_seq: u32, overwritten_seq: u32) {
            self.write_slot_and_send(overwritten_seq, sent_seq);
        }

        fn write_slot_and_send(&mut self, slot_seq: u32, send_seq: u32) {
            let base = (send_seq as usize % 4) * TSLOT;
            let s = Slot {
                seq: slot_seq as u64,
                offset: 0,
                stride: TW * 4,
                width: TW,
                height: TH,
                nsegs: 1,
                x: 0,
                y: 0,
                w: TW,
                h: TH,
                format: 1,
            };
            self.table.bytes_mut()[base..base + Slot::BYTES].copy_from_slice(&s.encode());
            let seg = Seg { offset: 0, length: self.bytes as u64 };
            self.table.bytes_mut()[base + Slot::BYTES..base + Slot::BYTES + Seg::BYTES].copy_from_slice(&seg.encode());
            Message::new(Kind::Frame, send_seq % 4, send_seq, 0, sys::now_us() as u32)
                .send(self.x.as_fd(), &[], 0)
                .unwrap();
        }

        fn wait_done(&self, seq: u32) -> u32 {
            let revents = sys::poll_one(self.x.as_fd(), libc::POLLIN, 5000, true).unwrap();
            assert_ne!(revents, 0, "timed out waiting for Done seq={seq}");
            let mut buf = [0u8; Message::BYTES];
            let got = sys::recv_packet(self.x.as_fd(), &mut buf, 0).unwrap();
            assert_eq!(got.length, Message::BYTES);
            let m = Message::parse(&buf).unwrap();
            assert!(m.is(Kind::Done) && m.a == seq, "unexpected message {m:?} for seq={seq}");
            m.c
        }
        fn queue_first_direct_frame(&mut self, pixels: &[u8]) {
            Message::new(Kind::Options, OPTION_PRESENT_AHB | OPTION_SERIAL_POST, 0, 0, 0)
                .send(self.x.as_fd(), &[], 0)
                .unwrap();
            self.write_frame_and_send(1, pixels);
        }

        fn finish_first_direct_frame(&self, ahb: &TestAhb) {
            assert_eq!(self.wait_done(1), 0);
            ahb.wait_posts(1);
            Message::new(Kind::Options, OPTION_PRESENT_AHB, 0, 0, 0).send(self.x.as_fd(), &[], 0).unwrap();
        }
    }

    #[test]
    fn direct_ahb_single_pass_changed_frames_rgbx_8888() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win.clone(), ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));

        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);
            for seq in 2..=6 {
                let px = pattern(seq, g.bytes);
                g.write_frame_and_send(seq, &px);
                assert_eq!(g.wait_done(seq), 0);
            }
            ahb.wait_posts(6);
            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
        assert!(p.direct_ahb_ready());
        assert!(win.st().posts.is_empty());
        let posts = &ahb.st().posts;
        assert_eq!(posts.len(), 6);
        for (idx, post) in posts.iter().enumerate() {
            let want = swapped(&pattern(idx as u32 + 1, (TW * TH * 4) as usize));
            assert_eq!(post.bytes, want, "post {idx} RGBX swap mismatch");
        }
    }

    #[test]
    fn direct_ahb_unchanged_frame_calls_unlock_discard() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));

        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);
            // Prime 4 frames so `frames == 4` (entering incremental stale tracking) and all 3 AHB slots are filled.
            let steady = pattern(10, g.bytes);
            for seq in 2..=4 {
                let px = if seq < 4 { pattern(seq, g.bytes) } else { steady.clone() };
                g.write_frame_and_send(seq, &px);
                assert_eq!(g.wait_done(seq), 0);
            }
            ahb.wait_posts(4);
            let posts_before = ahb.st().posts.len();
            assert_eq!(posts_before, 4);

            // Unchanged frames must discard without posting and return DONE_UNCHANGED.
            g.send_current(5);
            assert_eq!(g.wait_done(5), DONE_UNCHANGED);
            g.send_current(6);
            assert_eq!(g.wait_done(6), DONE_UNCHANGED);
            ahb.wait_unlocks_without_post(2);
            assert_eq!(ahb.st().posts.len(), posts_before);
            assert_eq!(ahb.unlocks_without_post(), 2);

            // Next changed frame posts accurately.
            let next_px = pattern(99, g.bytes);
            g.write_frame_and_send(7, &next_px);
            assert_eq!(g.wait_done(7), 0);
            ahb.wait_posts(posts_before + 1);
            assert_eq!(ahb.st().posts.len(), posts_before + 1);
            assert_eq!(ahb.st().posts.last().unwrap().bytes, swapped(&next_px));

            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
    }

    #[test]
    fn direct_ahb_3slot_stale_propagation() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);

        let mutate_rect = |buf: &mut [u8], r: Rect, val: u8| {
            for y in r.y..r.y + r.h {
                for x in r.x..r.x + r.w {
                    let at = (y * TW + x) as usize * 4;
                    buf[at] = val;
                    buf[at + 1] = val.wrapping_add(1);
                    buf[at + 2] = val.wrapping_add(2);
                    buf[at + 3] = 0;
                }
            }
        };

        g.queue_first_direct_frame(&pattern(1, g.bytes));
        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);
            // Prime remaining distinct frames 2..=4 -> slots 0, 1, 2, 0 posted (`frames == 4`).
            let mut img = Vec::new();
            for seq in 2..=4 {
                img = pattern(seq, g.bytes);
                g.write_frame_and_send(seq, &img);
                assert_eq!(g.wait_done(seq), 0);
            }
            ahb.wait_posts(4);
            assert_eq!(ahb.st().posts.last().unwrap().slot, 0);

            // Tile layout for width=64: tile=16 -> tiles at x=0, 16, 32, 48.
            let rect_a = Rect::new(2, 2, 4, 2); // tile x=0..16, y=2..4 -> posts on slot 1
            mutate_rect(&mut img, rect_a, 0xaa);
            g.write_frame_and_send(5, &img);
            assert_eq!(g.wait_done(5), 0);
            ahb.wait_posts(5);
            assert_eq!(ahb.st().posts.last().unwrap().slot, 1);

            let rect_b = Rect::new(20, 20, 4, 2); // tile x=16..32, y=20..22 -> posts on slot 2
            mutate_rect(&mut img, rect_b, 0xbb);
            g.write_frame_and_send(6, &img);
            assert_eq!(g.wait_done(6), 0);
            ahb.wait_posts(6);
            assert_eq!(ahb.st().posts.last().unwrap().slot, 2);

            // Unchanged frame 7: locks slot 0 (which lacked A and B), syncs A|B into slot 0, discards without
            // posting, and clears slot 0's stale rect!
            g.send_current(7);
            assert_eq!(g.wait_done(7), DONE_UNCHANGED);
            ahb.wait_unlocks_without_post(1);
            assert_eq!(ahb.unlocks_without_post(), 1);

            // Frame 8 changes disjoint rect C: locks slot 0 again (now stale == EMPTY), writes ONLY C, and posts!
            let rect_c = Rect::new(50, 40, 4, 2); // tile x=48..64, y=40..42 -> posts on slot 0
            mutate_rect(&mut img, rect_c, 0xcc);
            g.write_frame_and_send(8, &img);
            assert_eq!(g.wait_done(8), 0);
            ahb.wait_posts(7);
            let last_post = ahb.st().posts.last().unwrap().clone();
            assert_eq!(last_post.slot, 0);
            assert_eq!(last_post.damage, Rect::new(48, 40, 16, 2));
            // Slot 0 must contain all of A, B, and C accurately!
            assert_eq!(last_post.bytes, swapped(&img));

            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
    }

    #[test]
    fn direct_ahb_interleaved_memfd_flush_transitions_cleanly() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));

        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);

            // 1. Remaining direct AHB frames.
            for seq in 2..=3 {
                g.write_frame_and_send(seq, &pattern(seq, g.bytes));
                assert_eq!(g.wait_done(seq), 0);
            }
            ahb.wait_posts(3);
            assert_eq!(ahb.st().posts.len(), 3);

            // 2. Interleaved memfd Flush (partial damage sent, but Snapshot knows its pixels are dirty so full memfd
            //    must be pushed cleanly).
            let memfd_img = pattern(42, g.bytes);
            g.shm.bytes_mut().copy_from_slice(&memfd_img);
            send_flush(g.x.as_fd(), 8, 8, 16, 16).unwrap();
            let want_memfd = swapped(&memfd_img);
            ahb.wait_posts(4);
            assert_eq!(ahb.st().posts.last().unwrap().bytes, want_memfd, "memfd flush did not update AHB buffer cleanly");

            // 3. Resume direct AHB frames afterward.
            for seq in 4..=5 {
                g.write_frame_and_send(seq, &pattern(seq + 50, g.bytes));
                assert_eq!(g.wait_done(seq), 0);
            }
            ahb.wait_posts(6);
            assert_eq!(ahb.st().posts.last().unwrap().bytes, swapped(&pattern(55, g.bytes)));

            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
    }

    #[test]
    fn direct_ahb_answers_done_before_unlock_and_post_finishes() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));

        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });

            // Wait for frame 1 to commit (`s.frames == 1` and `s.direct_ahb == true`) before frame 2.
            g.finish_first_direct_frame(&ahb);

            // (a) Non-serial direct AHB frame: `read_loop` answers Done BEFORE blocked `unlock_and_post` finishes.
            ahb.st().block_post_idx = Some(1);
            let px2 = pattern(2, g.bytes);
            g.write_frame_and_send(2, &px2);
            ahb.wait_in_post();
            assert_eq!(ahb.st().posts.len(), 1);
            assert_eq!(g.wait_done(2), 0);
            {
                let st = ahb.st();
                assert!(st.in_post, "unlock_and_post should still be blocked when Done arrived");
                assert_eq!(st.posts.len(), 1);
            }
            ahb.unblock_post();
            ahb.wait_posts(2);
            assert_eq!(ahb.st().posts[1].bytes, swapped(&px2));

            // (b) OPTION_SERIAL_POST frame: `read_loop` waits until `unlock_and_post` unblocks.
            Message::new(Kind::Options, OPTION_PRESENT_AHB | OPTION_SERIAL_POST, 0, 0, 0)
                .send(g.x.as_fd(), &[], 0)
                .unwrap();
            ahb.st().block_post_idx = Some(2);
            let px3 = pattern(3, g.bytes);
            g.write_frame_and_send(3, &px3);
            ahb.wait_in_post();
            assert_eq!(
                sys::poll_one(g.x.as_fd(), libc::POLLIN, 50, true).unwrap(),
                0,
                "OPTION_SERIAL_POST frame answered Done before unlock_and_post unblocked"
            );
            {
                let st = ahb.st();
                assert!(st.in_post);
                assert_eq!(st.posts.len(), 2);
            }
            ahb.unblock_post();
            assert_eq!(g.wait_done(3), 0);
            ahb.wait_posts(3);
            assert_eq!(ahb.st().posts[2].bytes, swapped(&px3));

            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
        assert_eq!(ahb.st().posts.len(), 3);
    }

    #[test]
    fn direct_ahb_lock_failed_wakes_read_loop_without_deadlock() {
        let (mut g, helper, frame) = spawn_guest();
        // Window also fails lock immediately so after AHB lock #1 fails and gives up to Window, post_loop returns
        // LockFailed while read_loop is waiting on pipe.posted for direct_job seq=2.
        let win = TestWin::new(0);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        ahb.st().lock_fails_at = Some(1);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));

        let started = sys::now_us();
        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);

            g.write_frame_and_send(2, &pattern(2, g.bytes));
            assert_eq!(g.wait_done(2), DONE_FAILED);
            poster.join().unwrap()
        });
        assert_eq!(end, End::LockFailed);
        assert!(sys::now_us() - started < 3_000_000);
    }

    #[test]
    fn direct_ahb_kill_switch_disables_direct_pass() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);

        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run_with_direct_ahb(
                    helper.as_fd(),
                    &frame,
                    &mut d,
                    &p,
                    BUFFER_BGRA_8888,
                    DATASPACE_SRGB,
                    None,
                    None,
                    &|| false,
                    false,
                )
            });
            let steady = pattern(7, g.bytes);
            for seq in 1..=4 {
                let px = if seq < 4 { pattern(seq, g.bytes) } else { steady.clone() };
                g.write_frame_and_send(seq, &px);
                assert_eq!(g.wait_done(seq), 0);
            }
            // In 2-pass mode, unchanged frames never even lock/unlock an AHB slot.
            g.send_current(5);
            assert_eq!(g.wait_done(5), DONE_UNCHANGED);
            assert_eq!(ahb.unlocks_without_post(), 0);
            assert!(p.direct_ahb_ready());
            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
    }

    #[test]
    fn transient_estale_preserves_direct_path_and_copies_next_frame() {
        // 1. Direct-AHB (`post_loop` direct path)
        {
            let (mut g, helper, frame) = spawn_guest();
            let win = TestWin::new(usize::MAX);
            let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
            let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
            g.queue_first_direct_frame(&pattern(1, g.bytes));
            let end = std::thread::scope(|s| {
                let poster = s.spawn(|| {
                    let mut d = Direct::new();
                    run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
                });
                g.finish_first_direct_frame(&ahb);
                g.send_stale_frame(2, 6);
                assert_eq!(g.wait_done(2), DONE_UNCHANGED);
                ahb.wait_unlocks_without_post(1);
                let next_px = pattern(6, g.bytes);
                g.write_frame_and_send(6, &next_px);
                assert_eq!(g.wait_done(6), 0);
                ahb.wait_posts(2);
                assert_eq!(ahb.st().posts[1].bytes, swapped(&next_px));
                drop(g);
                poster.join().unwrap()
            });
            assert_eq!(end, End::Closed);
        }
        // 2. Window fallback (`!ahb_ready` inside `post_loop` after AHB lock failure)
        {
            let (mut g, helper, frame) = spawn_guest();
            let win = TestWin::new(usize::MAX);
            let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
            ahb.st().lock_fails_at = Some(1);
            let p = present::Present::new(win.clone(), ahb.clone(), FORMAT_BGRX, None);
            g.queue_first_direct_frame(&pattern(1, g.bytes));
            let end = std::thread::scope(|s| {
                let poster = s.spawn(|| {
                    let mut d = Direct::new();
                    run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
                });
                g.finish_first_direct_frame(&ahb);
                g.send_stale_frame(2, 6);
                assert_eq!(g.wait_done(2), DONE_UNCHANGED);
                assert!(!p.direct_ahb_ready());
                let next_px = pattern(6, g.bytes);
                g.write_frame_and_send(6, &next_px);
                assert_eq!(g.wait_done(6), 0);
                win.wait_posts(2);
                let got = win.st().posts.last().unwrap().clone();
                assert_eq!(got, next_px);
                drop(g);
                poster.join().unwrap()
            });
            assert_eq!(end, End::Closed);
        }
        // 3. 2-pass Snapshot (`read_loop`)
        {
            let (mut g, helper, frame) = spawn_guest();
            let win = TestWin::new(usize::MAX);
            let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
            let p = present::Present::new(win, ahb.clone(), FORMAT_BGRX, None);
            g.queue_first_direct_frame(&pattern(1, g.bytes));
            let end = std::thread::scope(|s| {
                let poster = s.spawn(|| {
                    let mut d = Direct::new();
                    run_with_direct_ahb(
                        helper.as_fd(),
                        &frame,
                        &mut d,
                        &p,
                        BUFFER_BGRA_8888,
                        DATASPACE_SRGB,
                        None,
                        None,
                        &|| false,
                        false,
                    )
                });
                g.finish_first_direct_frame(&ahb);
                g.send_stale_frame(2, 6);
                assert_eq!(g.wait_done(2), DONE_UNCHANGED);
                let next_px = pattern(6, g.bytes);
                g.write_frame_and_send(6, &next_px);
                assert_eq!(g.wait_done(6), 0);
                ahb.wait_posts(2);
                assert_eq!(ahb.st().posts.len(), 2);
                assert_eq!(ahb.st().posts[1].bytes, swapped(&next_px));
                drop(g);
                poster.join().unwrap()
            });
            assert_eq!(end, End::Closed);
        }
    }

    #[test]
    fn direct_ahb_eagain_pause_preserves_direct_path_and_resumes() {
        let (mut g, helper, frame) = spawn_guest();
        let win = TestWin::new(usize::MAX);
        let ahb = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p = present::Present::new(win.clone(), ahb.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&pattern(1, g.bytes));
        let end = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                let mut d = Direct::new();
                run(helper.as_fd(), &frame, &mut d, &p, BUFFER_BGRA_8888, DATASPACE_SRGB, None, None, &|| false)
            });
            g.finish_first_direct_frame(&ahb);
            ahb.st().hold_posts = true;
            p.set_in_flight_wait(std::time::Duration::from_millis(20));

            // Fill IN_FLIGHT (2) posts without completing them.
            for seq in 2..=3 {
                g.write_frame_and_send(seq, &pattern(seq, g.bytes));
                assert_eq!(g.wait_done(seq), 0);
                ahb.wait_posts(seq as usize);
            }

            // Frame 4 hits EAGAIN after wait: answered DONE_UNCHANGED, AHB/direct-ahb stays intact.
            g.write_frame_and_send(4, &pattern(4, g.bytes));
            assert_eq!(g.wait_done(4), DONE_UNCHANGED);
            assert!(p.is_ahb());
            assert!(p.direct_ahb_ready());
            assert!(win.st().posts.is_empty());

            // Resume compositor completions and verify frame 5 posts on direct-ahb with updated pixels.
            ahb.release_held();
            let p5 = pattern(5, g.bytes);
            g.write_frame_and_send(5, &p5);
            assert_eq!(g.wait_done(5), 0);
            ahb.wait_posts(4);
            assert!(p.is_ahb());
            assert!(p.direct_ahb_ready());
            assert_eq!(ahb.st().posts[3].bytes, swapped(&p5));
            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end, End::Closed);
    }

    #[test]
    fn hinge_switch_reposts_last_frame_when_idle() {
        let (mut g, helper, frame) = spawn_guest();
        let px = pattern(7, g.bytes);
        let mut d = Direct::new();

        // First panel receives frame 1, then a Hinge message while idle.
        let win1 = TestWin::new(usize::MAX);
        let ahb1 = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p1 = present::Present::new(win1, ahb1.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&px);
        let end1 = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                run_with_direct_ahb(
                    helper.as_fd(),
                    &frame,
                    &mut d,
                    &p1,
                    BUFFER_BGRA_8888,
                    DATASPACE_SRGB,
                    None,
                    None,
                    &|| false,
                    false,
                )
            });
            g.finish_first_direct_frame(&ahb1);
            assert_eq!(ahb1.st().posts[0].bytes, swapped(&px));
            Message::new(Kind::Hinge, 1, 0, 0, 0).send(g.x.as_fd(), &[], 0).unwrap();
            poster.join().unwrap()
        });
        assert_eq!(end1, End::Hinge);
        assert!(d.last_snapshot.is_some());

        // Second panel starts with no new guest frame: it immediately re-posts frame 1 from the saved snapshot.
        let win2 = TestWin::new(usize::MAX);
        let ahb2 = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p2 = present::Present::new(win2, ahb2.clone(), FORMAT_BGRX, None);
        let end2 = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                run_with_direct_ahb(
                    helper.as_fd(),
                    &frame,
                    &mut d,
                    &p2,
                    BUFFER_BGRA_8888,
                    DATASPACE_SRGB,
                    None,
                    None,
                    &|| false,
                    false,
                )
            });
            ahb2.wait_posts(1);
            assert_eq!(ahb2.st().posts.len(), 1);
            assert_eq!(ahb2.st().posts[0].bytes, swapped(&px));
            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end2, End::Closed);
    }

    #[test]
    fn hinge_switch_reposts_last_direct_ahb_frame_when_idle() {
        let (mut g, helper, frame) = spawn_guest();
        let px1 = pattern(11, g.bytes);
        let px2 = pattern(23, g.bytes);
        let mut d = Direct::new();

        // First panel posts frame 1 (populates Snapshot) then frame 2 through direct-to-AHB (bypasses Snapshot::pixels).
        let win1 = TestWin::new(usize::MAX);
        let ahb1 = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p1 = present::Present::new(win1, ahb1.clone(), FORMAT_BGRX, None);
        g.queue_first_direct_frame(&px1);
        let end1 = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                run_with_direct_ahb(
                    helper.as_fd(),
                    &frame,
                    &mut d,
                    &p1,
                    BUFFER_BGRA_8888,
                    DATASPACE_SRGB,
                    None,
                    None,
                    &|| false,
                    true,
                )
            });
            g.finish_first_direct_frame(&ahb1);
            assert_eq!(ahb1.st().posts[0].bytes, swapped(&px1));

            g.write_frame_and_send(2, &px2);
            assert_eq!(g.wait_done(2), 0);
            ahb1.wait_posts(2);
            assert!(p1.direct_ahb_ready());
            assert_eq!(ahb1.st().posts[1].bytes, swapped(&px2));

            Message::new(Kind::Hinge, 1, 0, 0, 0).send(g.x.as_fd(), &[], 0).unwrap();
            poster.join().unwrap()
        });
        assert_eq!(end1, End::Hinge);
        assert!(d.last_direct_frame.is_some());
        assert!(d.last_snapshot.as_ref().is_some_and(|s| s.has_reusable_frame()));

        // Second panel starts with no new guest frame: it immediately re-posts frame 2 materialized from guest RAM.
        let win2 = TestWin::new(usize::MAX);
        let ahb2 = TestAhb::new(vec![BUFFER_RGBX_8888]);
        let p2 = present::Present::new(win2, ahb2.clone(), FORMAT_BGRX, None);
        let end2 = std::thread::scope(|s| {
            let poster = s.spawn(|| {
                run_with_direct_ahb(
                    helper.as_fd(),
                    &frame,
                    &mut d,
                    &p2,
                    BUFFER_BGRA_8888,
                    DATASPACE_SRGB,
                    None,
                    None,
                    &|| false,
                    true,
                )
            });
            ahb2.wait_posts(1);
            assert_eq!(ahb2.st().posts.len(), 1);
            assert_eq!(ahb2.st().posts[0].bytes, swapped(&px2));
            drop(g);
            poster.join().unwrap()
        });
        assert_eq!(end2, End::Closed);
    }
}
