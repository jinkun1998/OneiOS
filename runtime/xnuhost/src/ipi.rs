// SPDX-License-Identifier: MIT
//! Per-target leading-edge coalesced delivery of IPIs to busy vCPUs.

use crate::{cpu, gic};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;

const MAX_TARGETS: u32 = 32;

#[derive(Default)]
struct Pending {
    targets: u32,
    seen: u32,
    timer_armed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    ImmediateStart,
    Immediate,
    Coalesce,
}

impl Pending {
    fn push(&mut self, target: u32) -> Action {
        let bit = 1u32 << target;
        if self.seen & bit == 0 {
            self.seen |= bit;
            if self.timer_armed {
                return Action::Immediate;
            }
            self.timer_armed = true;
            return Action::ImmediateStart;
        }
        self.targets |= bit;
        Action::Coalesce
    }

    fn take(&mut self) -> u32 {
        self.timer_armed = false;
        self.seen = 0;
        std::mem::take(&mut self.targets)
    }
}

static PENDING: Mutex<Pending> = Mutex::new(Pending { targets: 0, seen: 0, timer_armed: false });
static TIMER_FD: AtomicI32 = AtomicI32::new(-1);
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicU64 = AtomicU64::new(0);
static COALESCED: AtomicU64 = AtomicU64::new(0);
static IMMEDIATE: AtomicU64 = AtomicU64::new(0);
static TRAILING: AtomicU64 = AtomicU64::new(0);
static SENT: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);

/// Delivers the first IPI to a busy vCPU immediately and coalesces follow-ups in the same window.
/// Returns true when the IPI was delivered or queued by the coalescer.
pub fn send(target: u32, sgi: u32) -> bool {
    let delay_us = crate::session::config().map_or(0, |config| config.ipi_coalesce_us);
    if delay_us == 0 || target >= MAX_TARGETS || sgi != 0 || target as usize >= cpu::ncpu() {
        return false;
    }
    let vcpu = cpu::vcpu(target as usize);
    if !vcpu.started.load(Ordering::Acquire) || vcpu.idle.load(Ordering::Acquire) != 0 {
        return false;
    }

    REQUESTED.fetch_add(1, Ordering::Relaxed);
    let action = {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        pending.push(target)
    };
    if action == Action::Coalesce {
        COALESCED.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    gic::send_sgi(target as usize, 0);
    IMMEDIATE.fetch_add(1, Ordering::Relaxed);
    SENT.fetch_add(1, Ordering::Relaxed);
    if action == Action::ImmediateStart && (!start_worker() || !arm_timer(delay_us)) {
        FAILED.fetch_add(1, Ordering::Relaxed);
        deliver_pending();
    }
    true
}

/// Counts for the perf report.
pub fn stats() -> (u64, u64, u64, u64, u64, u64) {
    (
        REQUESTED.load(Ordering::Relaxed),
        COALESCED.load(Ordering::Relaxed),
        IMMEDIATE.load(Ordering::Relaxed),
        TRAILING.load(Ordering::Relaxed),
        SENT.load(Ordering::Relaxed),
        FAILED.load(Ordering::Relaxed),
    )
}

fn start_worker() -> bool {
    if WORKER_STARTED.swap(true, Ordering::AcqRel) {
        return true;
    }
    // SAFETY: valid clock id and flags for timerfd_create(2); return value is checked below.
    let fd = unsafe { libc::syscall(libc::SYS_timerfd_create, libc::CLOCK_MONOTONIC, libc::O_CLOEXEC) };
    if fd < 0 {
        WORKER_STARTED.store(false, Ordering::Release);
        return false;
    }
    let fd = fd as i32;
    TIMER_FD.store(fd, Ordering::Release);
    if xh_core::thread::spawn("xnuhost-ipi", move || worker(fd)).is_err() {
        TIMER_FD.store(-1, Ordering::Release);
        WORKER_STARTED.store(false, Ordering::Release);
        // SAFETY: fd was created above and is not owned by any worker thread after spawn failed.
        unsafe { libc::close(fd) };
        return false;
    }
    true
}

fn arm_timer(delay_us: u32) -> bool {
    let fd = TIMER_FD.load(Ordering::Acquire);
    if fd < 0 {
        return false;
    }
    let spec = libc::itimerspec {
        it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        it_value: libc::timespec { tv_sec: 0, tv_nsec: i64::from(delay_us) * 1_000 },
    };
    // SAFETY: fd is a valid timerfd, spec is a valid itimerspec pointer, and old_value is null.
    unsafe {
        libc::syscall(
            libc::SYS_timerfd_settime,
            fd,
            0,
            &spec as *const libc::itimerspec,
            std::ptr::null_mut::<libc::itimerspec>(),
        ) == 0
    }
}

fn worker(fd: i32) {
    let mut expirations = 0u64;
    loop {
        // SAFETY: fd is our owned timerfd and expirations is a valid 8-byte buffer.
        let read = unsafe { libc::read(fd, (&mut expirations as *mut u64).cast(), std::mem::size_of::<u64>()) };
        if read == std::mem::size_of::<u64>() as isize {
            deliver_pending();
        } else if read < 0 && xh_core::sys::errno() == libc::EINTR {
            continue;
        } else {
            FAILED.fetch_add(1, Ordering::Relaxed);
            deliver_pending();
            break;
        }
    }
    let _ = TIMER_FD.compare_exchange(fd, -1, Ordering::AcqRel, Ordering::Acquire);
    WORKER_STARTED.store(false, Ordering::Release);
    // SAFETY: fd is owned exclusively by this worker thread and TIMER_FD has been cleared.
    unsafe { libc::close(fd) };
}

fn deliver_pending() {
    let targets = {
        let mut pending = PENDING.lock().unwrap_or_else(|error| error.into_inner());
        pending.take()
    };
    for target in 0..MAX_TARGETS {
        if targets & (1u32 << target) != 0 {
            gic::send_sgi(target as usize, 0);
            TRAILING.fetch_add(1, Ordering::Relaxed);
            SENT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_ipi_per_target_is_immediate_and_repeats_coalesce() {
        let mut pending = Pending::default();
        assert_eq!(pending.push(3), Action::ImmediateStart);
        assert_eq!(pending.push(3), Action::Coalesce);
        assert_eq!(pending.push(3), Action::Coalesce);
        assert_eq!(pending.push(4), Action::Immediate);
        assert_eq!(pending.push(4), Action::Coalesce);
        assert_eq!(pending.take(), (1 << 3) | (1 << 4));
        assert_eq!(pending.take(), 0);
        assert_eq!(pending.push(3), Action::ImmediateStart);
    }
}
