// SPDX-License-Identifier: MIT
//! Write-only present buffers (xnuhost's `display-present=ahb`, 2026-11-25). Ported from YumikoHayamato/OneiOS
//! cdb297bbf (runtime/display/src/jni.c, "the present path without the CPU caches' maintenance"; a fork of this
//! repository, CREDITS.md), rewritten here on the run loop's [`Layer`].
//!
//! Why. The window path's buffers are the CPU's cached ones: `ANativeWindow_lock` is Surface::lock, which asks for
//! SW_READ_OFTEN | SW_WRITE_OFTEN, and each lock and each post cleans and invalidates the CPU's caches over the whole
//! buffer, whatever was written. The fork measured it on the S25 (simpleperf, 1080x2340 at 60 frames a second):
//! `dcache_inval_poc` 36%, `dcache_clean_poc` 31%, `arch_sync_dma_for_cpu` and `_for_device` 9% each, the copy itself
//! 10%; with these buffers 114 frames a second at 17.1% of a core against 60 at 49.5%. Our frame is 1440x3120, 1.8
//! times theirs.
//!
//! How. Three AHardwareBuffers of the frame's size that the CPU only writes (`CPU_WRITE_RARELY | CPU_READ_NEVER |
//! GPU_SAMPLED_IMAGE | COMPOSER_OVERLAY`: not cached by the CPU, nothing to maintain), B,G,R,A (else R,G,B,X), on a
//! child of the layer's surface (`ASurfaceControl_createFromWindow`: the layer's matrix and position, which
//! OneiOSDisplay.java sets, place it too), posted with ASurfaceTransaction (`setBuffer` with the unlock's fence,
//! `setDamageRegion`; the first one shown, opaque, with the frame's dataspace and the panel's rate). The run loop's
//! [`super::Buffers`] fills each buffer with what it lacks, told apart by its slot ([`Locked::key`]). At most
//! [`IN_FLIGHT`] transactions are in flight, and a buffer is filled again only after the release fence the compositor
//! gave when it was replaced. The helper never reads the layer's buffers (it fills them from its snapshot), so buffers
//! the CPU cannot read lose nothing. 8-bit frames only: half floats keep the window path.
//!
//! The fallback. Whatever of it is missing (an option not asked, half floats, no such buffers, no child surface, an
//! allocation, a lock or a post refused), the helper says why once and posts through the layer's window, as before.
//! The way back to One UI: the child is hidden and taken off the layer when the run ends ([`Present`]'s drop), and
//! the Java half then removes the layer itself (which takes its children with it); every buffer goes with the process.
use super::run::{Layer, Locked};
use super::{
    Rect, BUFFER_BGRA_8888, BUFFER_RGBA_8888, BUFFER_RGBX_8888, FORMAT_BGRX, OPTION_PRESENT_AHB,
};
use crate::sys;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The buffers of the write-only path.
pub const SLOTS: usize = 3;
/// Transactions in flight at most (the next lock waits for a completion, up to [`IN_FLIGHT_WAIT`]).
pub const IN_FLIGHT: usize = 2;
pub const IN_FLIGHT_WAIT: Duration = Duration::from_secs(1);
/// The longest wait for a buffer's release fence.
pub const RELEASE_WAIT_MS: i32 = 200;
/// The environment's word (the helper's own, for a test by hand; it wins over xnuhost's option): `ahb` or `window`.
pub const ENV: &str = "ONEIOS_DISPLAY_PRESENT";

/// Called once when a post's transaction is complete, with the release fence of the buffer that post replaced (None:
/// none, or nothing was replaced).
pub type Done = Box<dyn FnOnce(Option<OwnedFd>) + Send>;

/// The NDK's half (jni.rs: AHardwareBuffer and ASurfaceTransaction on the layer's window; the host tests: a fake).
/// Only the poster's thread calls it; `done` may run on any thread.
pub trait Backend: Send {
    /// AHardwareBuffer_isSupported for a write-only buffer of this size and format.
    fn supported(&mut self, width: u32, height: u32, format: i32) -> bool;
    /// The child surface of the layer. Err: why not.
    fn open_child(&mut self) -> Result<(), String>;
    /// The buffer of `slot`; its stride in pixels. Err: the NDK's number.
    fn allocate(&mut self, slot: usize, width: u32, height: u32, format: i32) -> Result<u32, i32>;
    /// The buffer of `slot` mapped for writing. Err: the NDK's number.
    fn lock(&mut self, slot: usize) -> Result<*mut u8, i32>;
    /// Unmapped: the fence the writes are done at (None: done). Err: the NDK's number.
    fn unlock(&mut self, slot: usize) -> Result<Option<OwnedFd>, i32>;
    /// Posts `slot`'s buffer on the child with its acquire fence and the damage; `first`: Some(dataspace) for the first
    /// post (shown, opaque, the dataspace, the frame rate). `done` is called when the transaction completes. Err: the
    /// NDK's number (done is then never called).
    fn post(
        &mut self,
        slot: usize,
        acquire: Option<OwnedFd>,
        damage: Rect,
        first: Option<i32>,
        done: Done,
    ) -> Result<(), i32>;
    /// The end: the child hidden and taken off the layer, the buffers and the child let go.
    fn close(&mut self);
}

/// Which path: xnuhost's option (bit OPTION_PRESENT_AHB), unless the environment says (`ahb` or `window`).
pub fn wanted(options: u32, env: Option<&str>) -> bool {
    match env {
        Some("ahb") => true,
        Some("window") => false,
        _ => options & OPTION_PRESENT_AHB != 0,
    }
}

/// What the completions change, shared with them.
#[derive(Default)]
struct Flight {
    /// Transactions currently in flight as `(tx_id, slot)` in submission order.
    pending: Vec<(u64, usize)>,
    next_id: u64,
    /// The slot currently latched on screen by SurfaceFlinger.
    on_screen: Option<usize>,
    /// Slots whose release is deferred to the next in-flight transaction because a prior completion returned no
    /// release fence while a newer transaction was already queued (SurfaceFlinger coalesced/superseded transaction
    /// or synchronous release; holding both candidates until the newer transaction finishes prevents overwriting a
    /// scanned-out buffer and ensures the real release fence is waited on).
    deferred: [bool; SLOTS],
    release: [Option<Arc<OwnedFd>>; SLOTS],
    /// Whether `lock_ahb` is currently blocked in `wait_for_fence` polling release fences and `fence_wake`.
    fence_waiting: bool,
    /// Completions that came (the end's log).
    completed: u64,
}

impl Flight {
    fn inflight(&self) -> usize {
        self.pending.len()
    }

    fn slot_busy(&self, slot: usize) -> bool {
        self.on_screen == Some(slot) || self.deferred[slot] || self.pending.iter().any(|&(_, s)| s == slot)
    }

    fn complete(&mut self, tx_id: u64, slot: usize, fence: Option<OwnedFd>) {
        let Some(pos) = self.pending.iter().position(|&(id, _)| id == tx_id) else {
            return;
        };
        self.pending.remove(pos);
        // If a transaction completes without a release fence while a newer transaction is already queued behind it
        // and another buffer was already on screen, SurfaceFlinger may have superseded this transaction without
        // unlatching `on_screen` yet (or latched `slot` without a fence). Hold both `on_screen` and `slot` in
        // `deferred` until the newer transaction completes and delivers the real release fence.
        if fence.is_none() && self.on_screen.is_some() && !self.pending.is_empty() {
            if let Some(prev) = self.on_screen {
                self.deferred[prev] = true;
            }
            self.deferred[slot] = true;
            self.completed += 1;
            return;
        }
        let mut attach = [false; SLOTS];
        if let Some(prev) = self.on_screen {
            if prev != slot {
                attach[prev] = true;
            }
        }
        for (s, flag) in self.deferred.iter_mut().enumerate() {
            if *flag {
                *flag = false;
                if s != slot {
                    attach[s] = true;
                }
            }
        }
        let fence = fence.map(Arc::new);
        for (s, &need) in attach.iter().enumerate() {
            if need {
                self.release[s] = fence.clone();
            }
        }
        self.on_screen = Some(slot);
        self.completed += 1;
    }
}

struct Flights {
    state: Mutex<Flight>,
    changed: Condvar,
    fence_wake: Option<OwnedFd>,
}

impl Default for Flights {
    fn default() -> Self {
        // SAFETY: `eventfd` creates a new non-blocking close-on-exec eventfd with no preconditions; returns -1 on error.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        let fence_wake = if fd >= 0 {
            // SAFETY: `fd` is a newly created valid file descriptor returned by `eventfd`.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        } else {
            None
        };
        Self { state: Mutex::new(Flight::default()), changed: Condvar::new(), fence_wake }
    }
}

impl Flights {
    fn lock(&self) -> MutexGuard<'_, Flight> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn signal_fence_waiter(&self) {
        let Some(wake) = &self.fence_wake else { return };
        let val = 1u64.to_ne_bytes();
        loop {
            // SAFETY: `wake` is a valid eventfd and `val` is an 8-byte stack buffer.
            let n = unsafe { libc::write(wake.as_raw_fd(), val.as_ptr() as *const libc::c_void, val.len()) };
            if n >= 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                break;
            }
        }
    }

    fn wait_for_fence<'a>(
        &'a self,
        mut state: MutexGuard<'a, Flight>,
        fences: &[Option<Arc<OwnedFd>>; SLOTS],
        deadline: Instant,
    ) -> MutexGuard<'a, Flight> {
        let now = Instant::now();
        if now >= deadline {
            return state;
        }
        let Some(wake) = &self.fence_wake else {
            let slice = (deadline - now).min(Duration::from_millis(4));
            return self.changed.wait_timeout(state, slice).unwrap_or_else(|e| e.into_inner()).0;
        };
        let mut buf = [0u8; 8];
        loop {
            // SAFETY: `wake` is a valid non-blocking eventfd and `buf` is an 8-byte stack buffer.
            let n = unsafe { libc::read(wake.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
        }
        state.fence_waiting = true;
        drop(state);

        let mut fds = [libc::pollfd { fd: wake.as_raw_fd(), events: libc::POLLIN, revents: 0 }; 1 + SLOTS];
        let mut nfds = 1usize;
        for fence in fences.iter().flatten() {
            fds[nfds].fd = fence.as_raw_fd();
            nfds += 1;
        }
        let mut remaining = deadline - now;
        loop {
            let ms = remaining.as_micros().div_ceil(1000).max(1).min(i32::MAX as u128) as libc::c_int;
            // SAFETY: `fds[..nfds]` holds valid live file descriptors (`wake` on `&self` and `Arc<OwnedFd>`s in `fences`).
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, ms) };
            if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                remaining = deadline - now;
                continue;
            }
            break;
        }

        let mut state = self.lock();
        state.fence_waiting = false;
        state
    }
}

enum Mode {
    /// Not chosen yet (the first lock chooses, once xnuhost's options are read).
    Open,
    Window,
    Ahb,
}

struct Inner<B: Backend> {
    backend: B,
    mode: Mode,
    width: u32,
    height: u32,
    /// The guest's frame format (only FORMAT_BGRX goes the write-only way).
    frame_format: u32,
    /// The buffer format the run loop asked for (set_geometry), and the one the buffers have.
    format: i32,
    layout: i32,
    dataspace: i32,
    stride: [u32; SLOTS],
    shown: Option<usize>,
    locked: Option<usize>,
    posts: u64,
    /// The waits of the locks: for a transaction in flight, for a release fence (the end's log).
    flight_waits: u64,
    late: u64,
    fence_waits: u64,
    in_flight_wait: Duration,
    paused: bool,
}

/// The run loop's layer: the write-only buffers when asked for and to be had, else the window `W`.
pub struct Present<W: Layer, B: Backend> {
    window: W,
    inner: Mutex<Inner<B>>,
    flights: Arc<Flights>,
    env: Option<String>,
}

impl<W: Layer, B: Backend> Present<W, B> {
    /// `env`: the helper's ONEIOS_DISPLAY_PRESENT, if set. `frame_format`: the guest frame's.
    pub fn new(window: W, backend: B, frame_format: u32, env: Option<String>) -> Present<W, B> {
        Present {
            window,
            inner: Mutex::new(Inner {
                backend,
                mode: Mode::Open,
                width: 0,
                height: 0,
                frame_format,
                format: BUFFER_BGRA_8888,
                layout: BUFFER_BGRA_8888,
                dataspace: 0,
                stride: [0; SLOTS],
                shown: None,
                locked: None,
                posts: 0,
                flight_waits: 0,
                late: 0,
                fence_waits: 0,
                in_flight_wait: IN_FLIGHT_WAIT,
                paused: false,
            }),
            flights: Arc::new(Flights::default()),
            env,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_in_flight_wait(&self, wait: Duration) {
        self.inner().in_flight_wait = wait;
    }

    #[cfg(test)]
    pub(crate) fn waiting_for_fence(&self) -> bool {
        self.flights.lock().fence_waiting
    }

    fn inner(&self) -> MutexGuard<'_, Inner<B>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the write-only buffers are in use.
    pub fn is_ahb(&self) -> bool {
        matches!(self.inner().mode, Mode::Ahb)
    }

    /// The buffers and the child, or why not (the window path then). Said once either way.
    fn open(&self, i: &mut Inner<B>, options: u32) {
        if !wanted(options, self.env.as_deref()) {
            i.mode = Mode::Window;
            eprintln!(
                "oneios-display: display-present=window: the frames go through the layer's window (its buffers locked \
                 and posted)"
            );
            return;
        }
        let refuse = |i: &mut Inner<B>, why: String| {
            i.backend.close();
            i.mode = Mode::Window;
            eprintln!("oneios-display: display-present=ahb: {why}: the window path");
        };
        if i.frame_format != FORMAT_BGRX
            || (i.format != BUFFER_BGRA_8888 && i.format != BUFFER_RGBX_8888 && i.format != BUFFER_RGBA_8888)
        {
            return refuse(i, format!("the frame is not 8-bit (buffer format {})", i.format));
        }
        let (w, h) = (i.width, i.height);
        let layout = if i.backend.supported(w, h, i.format) {
            i.format
        } else if i.format != BUFFER_RGBX_8888 && i.backend.supported(w, h, BUFFER_RGBX_8888) {
            BUFFER_RGBX_8888
        } else if i.format != BUFFER_RGBA_8888 && i.backend.supported(w, h, BUFFER_RGBA_8888) {
            BUFFER_RGBA_8888
        } else {
            return refuse(i, format!("no write-only buffers of {w}x{h} here (AHardwareBuffer_isSupported)"));
        };
        if let Err(why) = i.backend.open_child() {
            return refuse(i, format!("no child surface of the layer ({why})"));
        }
        for slot in 0..SLOTS {
            match i.backend.allocate(slot, w, h, layout) {
                Ok(stride) if stride >= w => i.stride[slot] = stride,
                Ok(stride) => return refuse(i, format!("buffer {slot} has a stride of {stride} pixels for {w}")),
                Err(e) => {
                    return refuse(
                        i,
                        format!("buffer {slot} of {w}x{h} could not be made (AHardwareBuffer_allocate {e})"),
                    )
                }
            }
        }
        i.layout = layout;
        i.mode = Mode::Ahb;
        eprintln!(
            "oneios-display: display-present=ahb: {SLOTS} write-only buffers ({w}x{h} {}, CPU_WRITE_RARELY: no CPU cache to \
             maintain) on a child surface of the layer; at most {IN_FLIGHT} posts in flight",
            super::run::format_name(layout)
        );
    }

    /// The write-only path given up for the window's (said once).
    fn give_up(&self, i: &mut Inner<B>, why: String) {
        eprintln!("oneios-display: display-present=ahb: {why}: the window path from now on");
        self.end_ahb(i);
        i.mode = Mode::Window;
        // the window's buffers say the dataspace (it was kept for the child's first post)
        self.window.set_dataspace(i.dataspace);
    }

    /// Waits (a little) for what is in flight, then hides the child and lets everything go.
    fn end_ahb(&self, i: &mut Inner<B>) {
        let deadline = Instant::now() + i.in_flight_wait;
        let mut f = self.flights.lock();
        while f.inflight() > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            f = self.flights.changed.wait_timeout(f, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        let (left, completed) = (f.inflight(), f.completed);
        f.pending.clear();
        for fence in f.release.iter_mut() {
            *fence = None;
        }
        drop(f);
        i.backend.close();
        eprintln!(
            "oneios-display: display-present=ahb: {} posts, {completed} completed{}; locks that waited for a post in \
             flight {} ({} past {} ms), for a release fence {}",
            i.posts,
            if left > 0 { format!(", {left} still in flight at the end") } else { String::new() },
            i.flight_waits,
            i.late,
            i.in_flight_wait.as_millis(),
            i.fence_waits
        );
    }

    fn lock_ahb(&self, i: &mut Inner<B>) -> Result<Locked, i32> {
        // At most IN_FLIGHT transactions and only a slot that is neither on screen, deferred, nor in flight, and
        // whose release fence (if any) has already signalled.
        let start = i.shown.map_or(0, |s| (s + 1) % SLOTS);
        let deadline = Instant::now() + i.in_flight_wait;
        let mut release_deadline: Option<Instant> = None;
        let mut counted_flight_wait = false;
        let mut f = self.flights.lock();
        let slot = loop {
            let mut ready = None;
            let mut fenced = false;
            let mut release_fds: [Option<Arc<OwnedFd>>; SLOTS] = Default::default();
            if f.inflight() < IN_FLIGHT {
                for slot in (0..SLOTS).map(|k| (start + k) % SLOTS) {
                    if f.slot_busy(slot) {
                        continue;
                    }
                    if let Some(fence) = &f.release[slot] {
                        let result = sys::poll_one(fence.as_fd(), libc::POLLIN, 0, true);
                        if matches!(result, Ok(r) if r & libc::POLLIN != 0) {
                            ready = Some(slot);
                            break;
                        }
                        fenced = true;
                        if matches!(result, Ok(0)) {
                            release_fds[slot] = Some(Arc::clone(fence));
                        }
                        continue;
                    }
                    ready = Some(slot);
                    break;
                }
            }
            if let Some(slot) = ready {
                f.release[slot] = None;
                break slot;
            }
            let now = Instant::now();
            if fenced {
                let release = *release_deadline.get_or_insert_with(|| {
                    i.fence_waits += 1;
                    now + Duration::from_millis(RELEASE_WAIT_MS as u64)
                });
                if now >= release {
                    return Err(-libc::ETIMEDOUT);
                }
                f = self.flights.wait_for_fence(f, &release_fds, release);
            } else {
                if !counted_flight_wait {
                    i.flight_waits += 1;
                    counted_flight_wait = true;
                }
                if now >= deadline {
                    i.late += 1;
                    if f.completed > 0 {
                        if !i.paused {
                            i.paused = true;
                            eprintln!(
                                "oneios-display: display-present=ahb: compositor paused ({} posts in flight past {} ms); \
                                 keeping AHB until completions resume",
                                f.inflight(),
                                i.in_flight_wait.as_millis()
                            );
                        }
                        return Err(-libc::EAGAIN);
                    }
                    // Do not overwrite a buffer SurfaceFlinger still owns: fall back cleanly to the window path.
                    return Err(-libc::ETIMEDOUT);
                }
                f = self.flights.changed.wait_timeout(f, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        drop(f);
        let bits = i.backend.lock(slot)?;
        if bits.is_null() {
            return Err(-libc::EFAULT);
        }
        if i.paused {
            i.paused = false;
            eprintln!("oneios-display: display-present=ahb: compositor resumed");
        }
        i.locked = Some(slot);
        Ok(Locked {
            width: i.width as i32,
            height: i.height as i32,
            stride: i.stride[slot] as i32,
            format: i.layout,
            bits,
            key: slot + 1,
        })
    }

    fn post_ahb(&self, i: &mut Inner<B>, changed: &Rect) -> Result<(), i32> {
        let Some(slot) = i.locked.take() else { return Ok(()) };
        let acquire = i.backend.unlock(slot)?;
        let first = i.shown.is_none();
        let mut damage = if first { Rect::whole(i.width, i.height) } else { *changed };
        if !damage.clip(i.width, i.height) {
            damage = Rect::whole(i.width, i.height);
        }
        let tx_id = {
            let mut f = self.flights.lock();
            f.next_id += 1;
            let id = f.next_id;
            f.pending.push((id, slot));
            id
        };
        let flights = self.flights.clone();
        let done: Done = Box::new(move |fence| {
            let mut f = flights.lock();
            f.complete(tx_id, slot, fence);
            let poller = f.fence_waiting;
            drop(f);
            flights.changed.notify_all();
            if poller {
                flights.signal_fence_waiter();
            }
        });
        if let Err(e) = i.backend.post(slot, acquire, damage, first.then_some(i.dataspace), done) {
            let mut f = self.flights.lock();
            if let Some(pos) = f.pending.iter().position(|&(id, _)| id == tx_id) {
                f.pending.remove(pos);
            }
            return Err(e);
        }
        i.shown = Some(slot);
        i.posts += 1;
        Ok(())
    }
}

impl<W: Layer, B: Backend> Layer for Present<W, B> {
    fn set_geometry(&self, width: u32, height: u32, format: i32) {
        {
            let mut i = self.inner();
            i.width = width;
            i.height = height;
            i.format = format;
        }
        self.window.set_geometry(width, height, format)
    }

    fn set_dataspace(&self, dataspace: i32) -> i32 {
        let ahb = {
            let mut i = self.inner();
            i.dataspace = dataspace;
            matches!(i.mode, Mode::Ahb)
        };
        // The window's too while it may still be the path (the child's first post says it to the compositor).
        if ahb {
            0
        } else {
            self.window.set_dataspace(dataspace)
        }
    }

    fn dataspace(&self) -> i32 {
        let i = self.inner();
        if matches!(i.mode, Mode::Ahb) {
            return i.dataspace;
        }
        drop(i);
        self.window.dataspace()
    }

    fn choose(&self, options: u32) {
        let mut i = self.inner();
        if matches!(i.mode, Mode::Open) {
            self.open(&mut i, options);
        }
    }

    fn lock(&self, width: u32, height: u32) -> Result<Locked, i32> {
        let mut i = self.inner();
        if matches!(i.mode, Mode::Open) {
            self.open(&mut i, 0); // a run loop that never said its options: xnuhost's default is not known
        }
        if matches!(i.mode, Mode::Ahb) {
            match self.lock_ahb(&mut i) {
                Ok(b) => return Ok(b),
                Err(e) if e == -libc::EAGAIN => return Err(e),
                Err(e) => self.give_up(&mut i, format!("a buffer could not be locked ({e})")),
            }
        }
        drop(i);
        self.window.lock(width, height)
    }

    fn direct_ahb_ready(&self) -> bool {
        matches!(self.inner().mode, Mode::Ahb)
    }

    fn unlock_and_post(&self, changed: &Rect) {
        let mut i = self.inner();
        if i.locked.is_some() {
            if let Err(e) = self.post_ahb(&mut i, changed) {
                // this frame is not shown; the next one goes through the window, filled whole (new buffers)
                self.give_up(&mut i, format!("a buffer could not be posted ({e})"));
            }
            return;
        }
        drop(i);
        self.window.unlock_and_post(changed)
    }

    fn unlock_discard(&self) {
        let mut i = self.inner();
        if let Some(slot) = i.locked.take() {
            if let Err(e) = i.backend.unlock(slot) {
                self.give_up(&mut i, format!("a buffer could not be unlocked ({e})"));
            }
            return;
        }
        drop(i);
        self.window.unlock_discard();
    }
}

impl<W: Layer, B: Backend> Drop for Present<W, B> {
    fn drop(&mut self) {
        let mut i = self.inner();
        if matches!(i.mode, Mode::Ahb) {
            self.end_ahb(&mut i);
            i.mode = Mode::Window;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xhd::DATASPACE_SRGB;

    #[derive(Default)]
    struct MockWinState {
        buffers: Vec<Vec<u8>>,
        posts: usize,
        discards: usize,
        dataspace: i32,
    }

    struct MockWin {
        w: u32,
        h: u32,
        state: Mutex<MockWinState>,
    }

    impl MockWin {
        fn new(w: u32, h: u32) -> Self {
            Self {
                w,
                h,
                state: Mutex::new(MockWinState {
                    buffers: vec![vec![0u8; (w * h * 4) as usize]; 2],
                    ..Default::default()
                }),
            }
        }
    }

    impl Layer for MockWin {
        fn set_geometry(&self, _: u32, _: u32, _: i32) {}
        fn set_dataspace(&self, d: i32) -> i32 {
            self.state.lock().unwrap().dataspace = d;
            0
        }
        fn dataspace(&self) -> i32 {
            self.state.lock().unwrap().dataspace
        }
        fn lock(&self, _: u32, _: u32) -> Result<Locked, i32> {
            let mut s = self.state.lock().unwrap();
            let bits = s.buffers[0].as_mut_ptr();
            Ok(Locked {
                width: self.w as i32,
                height: self.h as i32,
                stride: self.w as i32,
                format: BUFFER_BGRA_8888,
                bits,
                key: bits as usize,
            })
        }
        fn unlock_and_post(&self, _: &Rect) {
            self.state.lock().unwrap().posts += 1;
        }
        fn unlock_discard(&self) {
            self.state.lock().unwrap().discards += 1;
        }
    }

    #[derive(Default)]
    struct MockAhbState {
        buffers: Vec<Vec<u8>>,
        unlock_calls: usize,
        unlock_fails_at: Option<usize>,
        post_calls: usize,
        hold: bool,
        held: Vec<Done>,
        closed: bool,
    }

    #[derive(Clone, Default)]
    struct MockAhb(Arc<Mutex<MockAhbState>>);

    impl Backend for MockAhb {
        fn supported(&mut self, _: u32, _: u32, format: i32) -> bool {
            format == BUFFER_BGRA_8888 || format == BUFFER_RGBX_8888
        }
        fn open_child(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn allocate(&mut self, _: usize, w: u32, h: u32, _: i32) -> Result<u32, i32> {
            self.0.lock().unwrap().buffers.push(vec![0u8; (w * h * 4) as usize]);
            Ok(w)
        }
        fn lock(&mut self, slot: usize) -> Result<*mut u8, i32> {
            Ok(self.0.lock().unwrap().buffers[slot].as_mut_ptr())
        }
        fn unlock(&mut self, _: usize) -> Result<Option<OwnedFd>, i32> {
            let mut s = self.0.lock().unwrap();
            let n = s.unlock_calls;
            s.unlock_calls += 1;
            if s.unlock_fails_at == Some(n) {
                return Err(-5);
            }
            Ok(None)
        }
        fn post(&mut self, _: usize, _: Option<OwnedFd>, _: Rect, _: Option<i32>, done: Done) -> Result<(), i32> {
            let mut s = self.0.lock().unwrap();
            s.post_calls += 1;
            if s.hold {
                s.held.push(done);
                return Ok(());
            }
            drop(s);
            done(None);
            Ok(())
        }
        fn close(&mut self) {
            self.0.lock().unwrap().closed = true;
        }
    }

    #[test]
    fn direct_ahb_ready_and_unlock_discard_behavior() {
        let win = MockWin::new(8, 4);
        let ahb = MockAhb::default();
        let p = Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        p.set_geometry(8, 4, BUFFER_BGRA_8888);
        assert_eq!(p.set_dataspace(DATASPACE_SRGB), 0);
        assert!(!p.direct_ahb_ready(), "Mode::Open is not yet ready");

        p.choose(OPTION_PRESENT_AHB);
        assert!(p.direct_ahb_ready());

        // Lock slot 0 and discard without posting: 0 posts, on_screen unchanged, slot 0 stays free.
        let b0 = p.lock(8, 4).unwrap();
        assert_eq!(b0.key, 1);
        p.unlock_discard();
        assert_eq!(ahb.0.lock().unwrap().unlock_calls, 1);
        assert_eq!(ahb.0.lock().unwrap().post_calls, 0);
        assert_eq!(p.inner().posts, 0);
        assert_eq!(p.flights.lock().on_screen, None);
        assert!(p.flights.lock().pending.is_empty());

        // Same slot 0 is immediately reusable and posts cleanly.
        let b0_again = p.lock(8, 4).unwrap();
        assert_eq!(b0_again.key, 1);
        p.unlock_and_post(&Rect::whole(8, 4));
        assert_eq!(ahb.0.lock().unwrap().post_calls, 1);
        assert_eq!(p.inner().posts, 1);
        assert_eq!(p.flights.lock().on_screen, Some(0));

        // Lock slot 1 and discard: slot 0 stays on_screen, slot 1 stays free and reusable.
        let b1 = p.lock(8, 4).unwrap();
        assert_eq!(b1.key, 2);
        p.unlock_discard();
        assert_eq!(ahb.0.lock().unwrap().post_calls, 1);
        assert_eq!(p.inner().posts, 1);
        assert_eq!(p.flights.lock().on_screen, Some(0));
        let b1_again = p.lock(8, 4).unwrap();
        assert_eq!(b1_again.key, 2);

        // Error on backend.unlock during unlock_discard falls back to Window.
        let next_unlock = ahb.0.lock().unwrap().unlock_calls;
        ahb.0.lock().unwrap().unlock_fails_at = Some(next_unlock);
        p.unlock_discard();
        assert!(!p.direct_ahb_ready());
        assert!(ahb.0.lock().unwrap().closed);

        // Subsequent unlock_discard delegates to Window.
        let _bw = p.lock(8, 4).unwrap();
        p.unlock_discard();
        assert_eq!(p.window.state.lock().unwrap().discards, 1);
        assert_eq!(p.window.state.lock().unwrap().posts, 0);
    }

    #[test]
    fn direct_ahb_ready_false_when_window_chosen() {
        let win = MockWin::new(8, 4);
        let ahb = MockAhb::default();
        let p = Present::new(win, ahb, FORMAT_BGRX, None);
        p.set_geometry(8, 4, BUFFER_BGRA_8888);
        p.choose(0);
        assert!(!p.direct_ahb_ready());
        let _bw = p.lock(8, 4).unwrap();
        p.unlock_discard();
        assert_eq!(p.window.state.lock().unwrap().discards, 1);
    }

    #[test]
    fn ahb_timeout_after_completion_pauses_and_resumes() {
        let win = MockWin::new(8, 4);
        let ahb = MockAhb::default();
        let p = Present::new(win, ahb.clone(), FORMAT_BGRX, None);
        p.set_geometry(8, 4, BUFFER_BGRA_8888);
        p.choose(OPTION_PRESENT_AHB);
        p.set_in_flight_wait(Duration::from_millis(30));

        // Frame 1 completes (`completed == 1`), proving this compositor delivers AHB completions.
        let _b0 = p.lock(8, 4).unwrap();
        p.unlock_and_post(&Rect::whole(8, 4));
        assert!(p.is_ahb());
        assert_eq!(p.flights.lock().completed, 1);

        // Hold subsequent completions (simulating screen off / SurfaceFlinger pause) and fill IN_FLIGHT slots.
        ahb.0.lock().unwrap().hold = true;
        let _b1 = p.lock(8, 4).unwrap();
        p.unlock_and_post(&Rect::whole(8, 4));
        let _b2 = p.lock(8, 4).unwrap();
        p.unlock_and_post(&Rect::whole(8, 4));
        assert_eq!(p.flights.lock().inflight(), IN_FLIGHT);

        // Next lock times out with EAGAIN without tearing down AHB or falling back to Window.
        assert_eq!(p.lock(8, 4).err(), Some(-libc::EAGAIN));
        assert!(p.is_ahb());
        assert!(p.direct_ahb_ready());
        assert!(!ahb.0.lock().unwrap().closed);
        assert_eq!(p.window.state.lock().unwrap().posts, 0);

        // Release held completions: lock + post resumes cleanly on AHB.
        let held = {
            let mut s = ahb.0.lock().unwrap();
            s.hold = false;
            std::mem::take(&mut s.held)
        };
        for done in held {
            done(None);
        }
        let _b_resumed = p.lock(8, 4).unwrap();
        assert!(p.is_ahb());
        p.unlock_and_post(&Rect::whole(8, 4));
        assert_eq!(p.flights.lock().completed, 4);
    }

    #[test]
    fn rgbx_falls_back_to_rgba_8888_when_supported() {
        struct RgbaOnly(Vec<u8>);
        impl Backend for RgbaOnly {
            fn supported(&mut self, _: u32, _: u32, format: i32) -> bool {
                format == BUFFER_RGBA_8888
            }
            fn open_child(&mut self) -> Result<(), String> {
                Ok(())
            }
            fn allocate(&mut self, _: usize, w: u32, h: u32, _: i32) -> Result<u32, i32> {
                self.0.resize((w * h * 4) as usize, 0);
                Ok(w)
            }
            fn lock(&mut self, _: usize) -> Result<*mut u8, i32> {
                Ok(self.0.as_mut_ptr())
            }
            fn unlock(&mut self, _: usize) -> Result<Option<OwnedFd>, i32> {
                Ok(None)
            }
            fn post(&mut self, _: usize, _: Option<OwnedFd>, _: Rect, _: Option<i32>, done: Done) -> Result<(), i32> {
                done(None);
                Ok(())
            }
            fn close(&mut self) {}
        }
        let p = Present::new(MockWin::new(8, 4), RgbaOnly(Vec::new()), FORMAT_BGRX, None);
        p.set_geometry(8, 4, BUFFER_RGBX_8888);
        p.choose(OPTION_PRESENT_AHB);
        assert!(p.is_ahb());
        assert!(p.direct_ahb_ready());
        let b = p.lock(8, 4).unwrap();
        assert_eq!(b.format, BUFFER_RGBA_8888);
        p.unlock_discard();
    }
}
