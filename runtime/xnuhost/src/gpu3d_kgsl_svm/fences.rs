// SPDX-License-Identifier: MIT
//! Background fence retirement for the KGSL SVM renderer.
//!
//! Four priority-isolated non-realtime worker threads (`kgsl-svm-fence-render` for `is_render == true` and
//! `kgsl-svm-fence-1..3` for non-render contexts routed by `ctx_id`) drain per-lane FIFO queues of [`WaitJob`]s driven
//! by a [`Mutex`] + [`Condvar`] (no `sleep`, no polling). For each job, the worker blocks in
//! `dev.wait_timestamp(drawctxt_id, kgsl_ts, 5000)` when `drawctxt_id != 0`, runs `job.on_done` (shadow readback and
//! cache sync) strictly BEFORE invoking the virtio `retire` callback, records timing statistics in [`Figures`], and
//! wakes any [`Waiter::flush_context`] or [`Waiter::flush_all`] waiters.
//!
//! A wait that ends in `ETIMEDOUT` is retried ([`wait_retired`]: KGSL's own hang detection resets a stuck GPU well
//! within [`WAIT_ATTEMPTS`] x 5 s). When the timestamp is still not proven retired, `on_done(false)` tells the
//! renderer to keep every buffer of that submit mapped rather than free memory the GPU may still read: on SM6125 a
//! GPU translation fault is an XPU violation and a TrustZone reset (`docs/gpu.md` 2.4e).
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use xh_core::thread::lock;

use crate::gpu3d::{Errno, Retire};

use super::uapi::KgslDev;

const WAIT_TIMEOUT_MS: u32 = 5000;
/// Waits of 5 s each before a timestamp counts as not retired (60 s in all).
pub const WAIT_ATTEMPTS: u32 = 12;
const LANE_COUNT: usize = 4;

fn lane_index(ctx_id: u32, is_render: bool) -> usize {
    if is_render {
        0
    } else {
        1 + (ctx_id as usize % (LANE_COUNT - 1))
    }
}

fn lane_name(idx: usize) -> String {
    if idx == 0 {
        "kgsl-svm-fence-render".to_owned()
    } else {
        format!("kgsl-svm-fence-{idx}")
    }
}

/// Waits for `kgsl_ts` on `drawctxt_id`, retrying `ETIMEDOUT` up to [`WAIT_ATTEMPTS`] times. `Ok` only when KGSL says
/// the timestamp retired; any other answer (every wait timed out, `EDEADLK` of an invalidated context, `ENOENT`, ...)
/// is returned, so the caller never treats the submit's buffers as idle.
pub fn wait_retired(dev: &dyn KgslDev, drawctxt_id: u32, kgsl_ts: u32) -> Result<(), Errno> {
    let mut last = Errno(libc::ETIMEDOUT);
    for _ in 0..WAIT_ATTEMPTS {
        match dev.wait_timestamp(drawctxt_id, kgsl_ts, WAIT_TIMEOUT_MS) {
            Ok(()) => return Ok(()),
            Err(e) if e.0 == libc::ETIMEDOUT => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Per-interval fence retirement statistics: count, cumulative latency, max latency, and GPU wait time (microseconds).
#[derive(Default)]
pub struct Figures {
    pub retired: AtomicU64,
    pub sum_us: AtomicU64,
    pub max_us: AtomicU64,
    pub gpu_us: AtomicU64,
    /// Waits that never proved their timestamp retired, since the start (their buffers stay mapped).
    pub not_retired: AtomicU64,
}

/// One queued fence wait + post-GPU completion hook.
pub struct WaitJob {
    pub ctx_id: u32,
    pub ring_idx: u32,
    pub virtio_fence: u64,
    pub drawctxt_id: u32,
    pub kgsl_ts: u32,
    pub is_render: bool,
    /// Runs after the wait: `true` when KGSL said the timestamp retired (or there was nothing to wait for).
    pub on_done: Box<dyn FnOnce(bool) + Send>,
}

struct QueuedJob {
    job: WaitJob,
    enqueued_us: u64,
}

#[derive(Default)]
struct LaneState {
    queue: VecDeque<QueuedJob>,
    in_flight_ctx: Option<u32>,
    stop: bool,
}

impl LaneState {
    fn has_context(&self, ctx_id: u32) -> bool {
        self.in_flight_ctx == Some(ctx_id) || self.queue.iter().any(|q| q.job.ctx_id == ctx_id)
    }

    fn has_any(&self) -> bool {
        self.in_flight_ctx.is_some() || !self.queue.is_empty()
    }
}

struct Lane {
    dev: Arc<dyn KgslDev>,
    state: Mutex<LaneState>,
    work_cv: Condvar,
    done_cv: Condvar,
    retire: Arc<Mutex<Option<Retire>>>,
    figures: Arc<Figures>,
}

fn now_us() -> u64 {
    xh_core::time::monotonic_ns() / 1000
}

fn wait_cv<'a, T>(cv: &Condvar, guard: std::sync::MutexGuard<'a, T>) -> std::sync::MutexGuard<'a, T> {
    cv.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Multi-lane priority-isolated FIFO fence waiter: lane 0 for render (`backboardd`), lanes `1..LANE_COUNT` for apps.
pub struct Waiter {
    lanes: Vec<Arc<Lane>>,
    retire: Arc<Mutex<Option<Retire>>>,
    figures: Arc<Figures>,
    threads: Vec<JoinHandle<()>>,
}

impl Waiter {
    /// Spawns the `kgsl-svm-fence-render` and `kgsl-svm-fence-1..3` worker threads (non-realtime).
    pub fn new(dev: Arc<dyn KgslDev>) -> Result<Self, String> {
        let retire = Arc::new(Mutex::new(None));
        let figures = Arc::new(Figures::default());
        let mut lanes = Vec::with_capacity(LANE_COUNT);
        for _ in 0..LANE_COUNT {
            lanes.push(Arc::new(Lane {
                dev: dev.clone(),
                state: Mutex::new(LaneState::default()),
                work_cv: Condvar::new(),
                done_cv: Condvar::new(),
                retire: retire.clone(),
                figures: figures.clone(),
            }));
        }
        let mut waiter = Self { lanes, retire, figures, threads: Vec::with_capacity(LANE_COUNT) };
        for (idx, lane) in waiter.lanes.iter().enumerate() {
            let name = lane_name(idx);
            let l = lane.clone();
            let thread = xh_core::thread::spawn(&name, move || run(l, idx == 0))
                .map_err(|e| format!("{name} thread: {}", xh_core::sys::error_text(&e)))?;
            waiter.threads.push(thread);
        }
        Ok(waiter)
    }

    /// Installs the virtio-gpu retirement callback.
    pub fn set_retire(&self, retire: Retire) {
        *lock(&self.retire) = Some(retire);
    }

    /// Enqueues `job` in FIFO order on its context's lane and wakes that lane's worker thread.
    pub fn enqueue(&self, job: WaitJob) {
        let lane = &self.lanes[lane_index(job.ctx_id, job.is_render)];
        let mut g = lock(&lane.state);
        g.queue.push_back(QueuedJob { job, enqueued_us: now_us() });
        drop(g);
        lane.work_cv.notify_one();
    }

    /// Blocks until every queued and in-flight job belonging to `ctx_id` has finished both `on_done` and `retire`.
    pub fn flush_context(&self, ctx_id: u32) {
        for lane in &self.lanes {
            let mut g = lock(&lane.state);
            while g.has_context(ctx_id) {
                g = wait_cv(&lane.done_cv, g);
            }
        }
    }

    /// Blocks until every queued and in-flight job across all contexts has finished both `on_done` and `retire`.
    pub fn flush_all(&self) {
        for lane in &self.lanes {
            let mut g = lock(&lane.state);
            while g.has_any() {
                g = wait_cv(&lane.done_cv, g);
            }
        }
    }

    /// Timing counters for periodic diagnostics.
    pub fn figures(&self) -> &Figures {
        &self.figures
    }

    /// Number of jobs currently queued or executing across all worker lanes.
    pub fn pending(&self) -> usize {
        self.lanes
            .iter()
            .map(|lane| {
                let g = lock(&lane.state);
                g.queue.len() + usize::from(g.in_flight_ctx.is_some())
            })
            .sum()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        for lane in &self.lanes {
            {
                let mut g = lock(&lane.state);
                g.stop = true;
            }
            lane.work_cv.notify_all();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(any(target_os = "android", target_os = "linux", test))]
const RENDER_FENCE_NICE: i32 = -5;

#[cfg(any(target_os = "android", target_os = "linux", test))]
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

#[cfg(any(target_os = "android", target_os = "linux", test))]
const fn render_fence_sched_attr(uclamp_min: u32) -> SchedAttr {
    // SCHED_FLAG_KEEP_POLICY (0x08) | SCHED_FLAG_UTIL_CLAMP_MIN (0x20):
    // Keep SCHED_OTHER (never realtime) while applying CFS nice = -5 and uclamp.min.
    SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        policy: 0,
        flags: 0x08 | 0x20,
        nice: RENDER_FENCE_NICE,
        priority: 0,
        runtime: 0,
        deadline: 0,
        period: 0,
        util_min: uclamp_min,
        util_max: 0,
    }
}

/// Gives `kgsl-svm-fence-render` (`is_render_lane == true`) CFS `SCHED_OTHER` priority `nice = -5` plus P-core fit
/// `uclamp.min` (never realtime, keeping the way back to One UI responsive), falling back to
/// [`super::boost_svm_thread_uclamp`] on `EPERM`/`EACCES`. Non-render lanes keep [`super::boost_svm_thread_uclamp`].
fn apply_fence_lane_priority(is_render_lane: bool) {
    if !is_render_lane {
        super::boost_svm_thread_uclamp();
        return;
    }
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        let attr = render_fence_sched_attr(super::pcore_fit_uclamp());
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
                super::boost_svm_thread_uclamp();
            }
            return;
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    super::boost_svm_thread_uclamp();
}

fn run(lane: Arc<Lane>, is_render_lane: bool) {
    apply_fence_lane_priority(is_render_lane);
    loop {
        let item = {
            let mut g = lock(&lane.state);
            loop {
                if g.stop {
                    return;
                }
                if let Some(item) = g.queue.pop_front() {
                    g.in_flight_ctx = Some(item.job.ctx_id);
                    break item;
                }
                g = wait_cv(&lane.work_cv, g);
            }
        };

        let WaitJob { ctx_id, ring_idx, virtio_fence, drawctxt_id, kgsl_ts, is_render: _, on_done } = item.job;
        let mut retired = true;
        if drawctxt_id != 0 {
            let t_gpu = now_us();
            if wait_retired(lane.dev.as_ref(), drawctxt_id, kgsl_ts).is_err() {
                retired = false;
                lane.figures.not_retired.fetch_add(1, Ordering::Relaxed);
            }
            lane.figures.gpu_us.fetch_add(now_us().saturating_sub(t_gpu), Ordering::Relaxed);
        }

        // Shadow readback / cache sync MUST complete before the guest observes the retired fence.
        on_done(retired);

        let took_us = now_us().saturating_sub(item.enqueued_us);
        lane.figures.retired.fetch_add(1, Ordering::Relaxed);
        lane.figures.sum_us.fetch_add(took_us, Ordering::Relaxed);
        lane.figures.max_us.fetch_max(took_us, Ordering::Relaxed);

        let retire = lock(&lane.retire).clone();
        if let Some(retire) = retire {
            retire(ctx_id, ring_idx, virtio_fence);
        }

        {
            let mut g = lock(&lane.state);
            g.in_flight_ctx = None;
        }
        lane.done_cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::super::uapi::{AllocResult, CmdIb, ProbeInfo};
    use super::*;
    type WaitGate = (Arc<(Mutex<bool>, Condvar)>, Option<u32>);

    struct FakeKgsl {
        waits: Mutex<Vec<(u32, u32, u32)>>,
        gate: Option<WaitGate>,
        /// Errnos the next waits return, in order (0 = retired); empty: every wait retires.
        script: Mutex<VecDeque<i32>>,
    }

    impl FakeKgsl {
        fn new() -> Self {
            Self { waits: Mutex::new(Vec::new()), gate: None, script: Mutex::new(VecDeque::new()) }
        }

        fn gated(gate: Arc<(Mutex<bool>, Condvar)>) -> Self {
            Self { waits: Mutex::new(Vec::new()), gate: Some((gate, None)), script: Mutex::new(VecDeque::new()) }
        }

        fn gated_for(gate: Arc<(Mutex<bool>, Condvar)>, drawctxt_id: u32) -> Self {
            Self {
                waits: Mutex::new(Vec::new()),
                gate: Some((gate, Some(drawctxt_id))),
                script: Mutex::new(VecDeque::new()),
            }
        }

        fn scripted(errnos: &[i32]) -> Self {
            let f = Self::new();
            lock(&f.script).extend(errnos.iter().copied());
            f
        }
    }

    impl KgslDev for FakeKgsl {
        fn probe(&self) -> Result<ProbeInfo, String> {
            Ok(ProbeInfo::default())
        }
        fn alloc_svm(&self, _size: u64, _flags: u32) -> Result<AllocResult, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn mmap_svm(&self, _id: u32, _iova: u64, _mmapsize: u64) -> Result<*mut u8, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn munmap_svm(&self, _ptr: *mut u8, _mmapsize: u64) {}
        fn gpuobj_gpuaddr(&self, _id: u32) -> Result<u64, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn free_id(&self, _id: u32) {}
        fn sync_cache(&self, _id: u32, _offset: u64, _length: u64, _op: u32) -> Result<(), Errno> {
            Ok(())
        }
        fn drawctxt_create(&self, _flags: u32) -> Result<u32, Errno> {
            Err(Errno(libc::ENOTSUP))
        }
        fn drawctxt_destroy(&self, _drawctxt_id: u32) {}
        fn set_l3_constraint(&self, _drawctxt_id: u32, _on: bool) -> Result<(), Errno> {
            Ok(())
        }
        fn gpu_command(&self, _drawctxt_id: u32, _timestamp: u32, _cmds: &[CmdIb]) -> Result<(), Errno> {
            Ok(())
        }
        fn wait_timestamp(&self, drawctxt_id: u32, timestamp: u32, timeout_ms: u32) -> Result<(), Errno> {
            if let Some((gate, target)) = &self.gate {
                if target.is_none_or(|id| id == drawctxt_id) {
                    let mut g = lock(&gate.0);
                    while !*g {
                        g = wait_cv(&gate.1, g);
                    }
                }
            }
            lock(&self.waits).push((drawctxt_id, timestamp, timeout_ms));
            match lock(&self.script).pop_front() {
                Some(e) if e != 0 => Err(Errno(e)),
                _ => Ok(()),
            }
        }
        fn reset_stat(&self, _drawctxt_id: u32) -> Result<u32, Errno> {
            Ok(0)
        }
    }

    #[test]
    fn fifo_order_and_on_done_before_retire() {
        let dev = Arc::new(FakeKgsl::new());
        let waiter = Waiter::new(dev.clone()).expect("spawn waiter");
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let ev_retire = events.clone();
        waiter.set_retire(Arc::new(move |ctx, ring, fence| {
            lock(&ev_retire).push(format!("retire:{ctx}:{ring}:{fence}"));
        }));

        for i in 1..=3u64 {
            let ev_done = events.clone();
            waiter.enqueue(WaitJob {
                ctx_id: 1,
                ring_idx: 1,
                virtio_fence: i,
                drawctxt_id: if i == 2 { 0 } else { 7 },
                kgsl_ts: i as u32,
                is_render: false,
                on_done: Box::new(move |_| {
                    lock(&ev_done).push(format!("done:{i}"));
                }),
            });
        }
        waiter.flush_all();

        assert_eq!(waiter.pending(), 0);
        assert_eq!(waiter.figures().retired.load(Ordering::Relaxed), 3);
        assert_eq!(*lock(&events), vec!["done:1", "retire:1:1:1", "done:2", "retire:1:1:2", "done:3", "retire:1:1:3"]);
        // drawctxt_id == 0 skips wait_timestamp.
        assert_eq!(*lock(&dev.waits), vec![(7, 1, WAIT_TIMEOUT_MS), (7, 3, WAIT_TIMEOUT_MS)]);
    }

    #[test]
    fn flush_context_waits_for_in_flight_and_queued() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = Arc::new(FakeKgsl::gated(gate.clone()));
        let waiter = Arc::new(Waiter::new(dev).expect("spawn waiter"));

        let ctx1_done = Arc::new(AtomicBool::new(false));
        let ctx2_done = Arc::new(AtomicBool::new(false));
        let retired = Arc::new(Mutex::new(Vec::<(u32, u64)>::new()));

        let ret = retired.clone();
        waiter.set_retire(Arc::new(move |ctx, _ring, fence| {
            lock(&ret).push((ctx, fence));
        }));

        let c1 = ctx1_done.clone();
        waiter.enqueue(WaitJob {
            ctx_id: 10,
            ring_idx: 1,
            virtio_fence: 1,
            drawctxt_id: 1,
            kgsl_ts: 1,
            is_render: false,
            on_done: Box::new(move |_| c1.store(true, Ordering::SeqCst)),
        });
        let c2 = ctx2_done.clone();
        waiter.enqueue(WaitJob {
            ctx_id: 20,
            ring_idx: 1,
            virtio_fence: 2,
            drawctxt_id: 2,
            kgsl_ts: 2,
            is_render: false,
            on_done: Box::new(move |_| c2.store(true, Ordering::SeqCst)),
        });

        // Flushing an unrelated context returns immediately even while ctx 10 and 20 are blocked.
        waiter.flush_context(99);
        assert!(!ctx1_done.load(Ordering::SeqCst));
        assert!(waiter.pending() >= 1);

        let w2 = waiter.clone();
        let flusher = std::thread::spawn(move || w2.flush_context(10));

        // Release the gate so ctx 10 and ctx 20 can complete.
        *lock(&gate.0) = true;
        gate.1.notify_all();

        flusher.join().expect("flush_context join");
        assert!(ctx1_done.load(Ordering::SeqCst));
        assert!(lock(&retired).contains(&(10, 1)));

        waiter.flush_all();
        assert!(ctx2_done.load(Ordering::SeqCst));
        assert_eq!(waiter.pending(), 0);
    }

    #[test]
    fn clean_drop_without_hanging() {
        let dev = Arc::new(FakeKgsl::new());
        let waiter = Waiter::new(dev).expect("spawn waiter");
        drop(waiter);
    }

    #[test]
    fn wait_retired_retries_timeouts_and_reports_the_rest() {
        // Two timeouts, then retired: Ok after three waits.
        let dev = FakeKgsl::scripted(&[libc::ETIMEDOUT, libc::ETIMEDOUT, 0]);
        assert!(wait_retired(&dev, 3, 9).is_ok());
        assert_eq!(lock(&dev.waits).len(), 3);

        // Every wait times out: not retired after WAIT_ATTEMPTS waits.
        let dev = FakeKgsl::scripted(&[libc::ETIMEDOUT; WAIT_ATTEMPTS as usize + 1]);
        assert_eq!(wait_retired(&dev, 3, 9), Err(Errno(libc::ETIMEDOUT)));
        assert_eq!(lock(&dev.waits).len(), WAIT_ATTEMPTS as usize);

        // Any other error (an invalidated context) is reported at once.
        let dev = FakeKgsl::scripted(&[libc::EDEADLK]);
        assert_eq!(wait_retired(&dev, 3, 9), Err(Errno(libc::EDEADLK)));
        assert_eq!(lock(&dev.waits).len(), 1);
    }

    #[test]
    fn a_job_that_never_retires_runs_on_done_false() {
        let dev = Arc::new(FakeKgsl::scripted(&[libc::EDEADLK]));
        let waiter = Waiter::new(dev).expect("spawn waiter");
        let seen = Arc::new(Mutex::new(Vec::new()));
        for (fence, ts) in [(1u64, 1u32), (2, 2)] {
            let s = seen.clone();
            waiter.enqueue(WaitJob {
                ctx_id: 1,
                ring_idx: 1,
                virtio_fence: fence,
                drawctxt_id: 4,
                kgsl_ts: ts,
                is_render: false,
                on_done: Box::new(move |retired| lock(&s).push((fence, retired))),
            });
        }
        waiter.flush_all();
        assert_eq!(*lock(&seen), vec![(1, false), (2, true)]);
        assert_eq!(waiter.figures().not_retired.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn render_lane_retires_without_blocking_behind_slow_app_lane() {
        assert_eq!(lane_index(1, true), 0);
        assert!(lane_index(2, false) >= 1 && lane_index(2, false) < LANE_COUNT);

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dev = Arc::new(FakeKgsl::gated_for(gate.clone(), 200));
        let waiter = Waiter::new(dev).expect("spawn waiter");
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        let ev_retire = events.clone();
        waiter.set_retire(Arc::new(move |ctx, ring, fence| {
            lock(&ev_retire).push(format!("retire:{ctx}:{ring}:{fence}"));
        }));

        // Enqueue two slow app jobs on ctx_id = 2 (gated on drawctxt_id = 200).
        for fence in 1..=2u64 {
            let ev_done = events.clone();
            waiter.enqueue(WaitJob {
                ctx_id: 2,
                ring_idx: 1,
                virtio_fence: fence,
                drawctxt_id: 200,
                kgsl_ts: fence as u32,
                is_render: false,
                on_done: Box::new(move |_| lock(&ev_done).push(format!("done:2:{fence}"))),
            });
        }

        // Enqueue two render jobs on ctx_id = 1 (dedicated lane 0, drawctxt_id = 100).
        for fence in 10..=11u64 {
            let ev_done = events.clone();
            waiter.enqueue(WaitJob {
                ctx_id: 1,
                ring_idx: 1,
                virtio_fence: fence,
                drawctxt_id: 100,
                kgsl_ts: (fence - 9) as u32,
                is_render: true,
                on_done: Box::new(move |_| lock(&ev_done).push(format!("done:1:{fence}"))),
            });
        }

        // Render lane must finish immediately without waiting for the gated app lane.
        waiter.flush_context(1);
        assert_eq!(
            *lock(&events),
            vec!["done:1:10", "retire:1:1:10", "done:1:11", "retire:1:1:11"]
        );
        assert_eq!(waiter.pending(), 2);

        // Release slow app lane and verify its two jobs also retire in strict FIFO order.
        *lock(&gate.0) = true;
        gate.1.notify_all();
        waiter.flush_context(2);
        assert_eq!(waiter.pending(), 0);
        assert_eq!(
            *lock(&events),
            vec![
                "done:1:10",
                "retire:1:1:10",
                "done:1:11",
                "retire:1:1:11",
                "done:2:1",
                "retire:2:1:1",
                "done:2:2",
                "retire:2:1:2",
            ]
        );
    }

    #[test]
    fn render_fence_sched_attr_and_lane_priority_keep_sched_other() {
        let attr = render_fence_sched_attr(624);
        assert_eq!(attr.size, std::mem::size_of::<SchedAttr>() as u32);
        assert_eq!(attr.policy, 0);
        assert_eq!(attr.flags, 0x28);
        assert_eq!(attr.nice, -5);
        assert_eq!(attr.priority, 0);
        assert_eq!(attr.runtime, 0);
        assert_eq!(attr.deadline, 0);
        assert_eq!(attr.period, 0);
        assert_eq!(attr.util_min, 624);
        assert_eq!(attr.util_max, 0);

        // Verify applying render and non-render lane priorities on ephemeral threads handles both CAP_SYS_NICE and
        // unprivileged fallback cleanly.
        std::thread::spawn(|| apply_fence_lane_priority(true)).join().unwrap();
        std::thread::spawn(|| apply_fence_lane_priority(false)).join().unwrap();
    }
}
