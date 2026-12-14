// SPDX-License-Identifier: MIT
//! What xnuhost and the stub inside every iOS task process share (the C's `stub_abi.h`): the layout of the stub's
//! region of the task's address space and the pages both sides read and write. Both sides are Rust and use this
//! module, so there is no header to check it against: the asserts below check that the pages fit, its tests the
//! syndromes and the deferred queue's joins.

use crate::hostcall::{XhTrap, XhUserState, XH_PROT_EXEC, XH_PROT_READ, XH_PROT_WRITE};

// The region: 1 GiB at the top of what iOS may not use (xh_info.user_va_limit is its base).
pub const XS_REGION_SIZE: u64 = 0x4000_0000;
/// the stub's code, read + execute
pub const XS_TEXT_MAX: u64 = 0x10000;
/// struct xs_config, private
pub const XS_CONFIG_OFF: u64 = 0x10000;
/// the service thread's stack
pub const XS_BOOTSTACK_OFF: u64 = 0x20000;
pub const XS_BOOTSTACK_SIZE: u64 = 0x10000;
/// struct xs_service_page (a slot of the trap memfd)
pub const XS_SERVICE_OFF: u64 = 0x100000;
/// thread areas
pub const XS_THREADS_OFF: u64 = 0x200000;
/// per thread: trap page, guard, signal stack, guard
pub const XS_AREA_SIZE: u64 = 0x40000;
/// a slot of the trap memfd
pub const XS_SLOT_SIZE: u64 = 0x4000;
pub const XS_SIGSTACK_OFF: u64 = 0x8000;
pub const XS_SIGSTACK_SIZE: u64 = 0x34000;
pub const XS_MAX_THREADS: u64 = (XS_REGION_SIZE - XS_THREADS_OFF) / XS_AREA_SIZE;

pub const XS_FILTER_MAX: usize = 64;

/// `struct xs_filter_insn`: a classic BPF instruction (struct sock_filter).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XsFilterInsn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

/// `struct xs_config`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct XsConfig {
    /// of the region
    pub base: u64,
    pub ram_fd: i32,
    pub trap_fd: i32,
    /// separate sparse memfd for v95 CSSC trampoline/shadow pools when guest RAM uses dma-heap (-1 when shared with ram_fd)
    pub cssc_fd: i32,
    /// this task's service page in the trap memfd
    pub service_slot: u32,
    /// the signal xnuhost sends to force a trap
    pub kick_signal: u32,
    /// setresuid/setresgid target, -1 = keep
    pub uid: i32,
    /// 0 = no seccomp (hosts without it; svc is then not trapped)
    pub filter_length: u32,
    /// Virtual timebase scale (droidvm-timebase-hz / CNTFRQ_EL0, e.g. 5/4 for 24 MHz over 19.2 MHz).
    /// When timebase_num != timebase_den and timebase_den != 0, xs_handler fast-paths MACH_ARM_TRAP_ABSTIME (-3)
    /// and MACH_ARM_TRAP_CONTTIME (-4) directly from CNTVCT_EL0 without a vCPU round-trip.
    pub timebase_num: u32,
    pub timebase_den: u32,
    /// Non-zero when xnuhost runs in ARMv8.0 software PAC/LSE/RCpc emulation mode (`non-pac-emu`); enables the
    /// in-stub `SIGILL` fast path inside `xs_handler` (0 on hardware-PAC hosts such as Galaxy S24 Ultra).
    pub non_pac_emu: u32,
    /// Non-zero when the host lacks ARMv9.4 `FEAT_CSSC`; enables hot-site reporting and CMODX `B` I-cache guard in `xs_handler`.
    pub v95_cssc_patch: u32,
    /// Log2 byte size of each chunk fd when guest RAM spans contiguous dma-heap fds (`0` = single `ram_fd`, `22` = 4 MiB chunks).
    pub ram_chunk_shift: u32,
    /// Number of contiguous guest RAM file descriptors `[ram_fd, ram_fd + ram_chunk_count)` (`1` = single fd).
    pub ram_chunk_count: u32,
    pub filter: [XsFilterInsn; XS_FILTER_MAX],
}

/// `struct xs_op`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct XsOp {
    pub op: u32,
    pub prot: u32,
    pub va: u64,
    pub size: u64,
    pub offset: u64,
    /// 0 or a negative errno
    pub result: i64,
}

/// `struct xs_trap_page`: one per iOS thread, shared (trap memfd slot): the first page of the thread's area in the
/// task. The hand-off each way (docs/booter.md 2.6a): the side that waits spins on its word for a while (xnuhost:
/// spin-host; the stub: spin_ticks, which xnuhost sets), then says it sleeps (host_sleeping, task_sleeping) and waits
/// in a futex; the side that posts stores the word, then issues FUTEX_WAKE only if the other says it sleeps. Both use
/// a full barrier between their store and their load (store word / load flag; store flag / load word), so one of
/// them always sees the other's store.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct XsTrapPage {
    /// futex: xnuhost sets 1 to release the thread
    pub to_task: u32,
    /// futex: the stub sets XS_HOST_OPS_ACK when deferred maps finish, or XS_HOST_TRAPPED when the thread has trapped
    pub to_host: u32,
    /// Linux thread id; the kernel zeroes it when the thread exits
    pub tid: u32,
    /// XS_RUN or XS_EXIT, read by the stub when released
    pub command: u32,
    /// apply PR_PAC_SET_ENABLED_KEYS before running
    pub pac_set: u32,
    pub pac_enabled: u32,
    pub booted: u32,
    pub reserved: u32,
    /// xnuhost waits for to_host in a futex (else it spins or is not waiting)
    pub host_sleeping: u32,
    /// the stub waits for to_task in a futex
    pub task_sleeping: u32,
    /// the stub: its last wait for a release ended in a futex sleep
    pub slept: u32,
    /// xnuhost: maps the released thread carries out before it runs (XS_OPS_OFF)
    pub nops: u32,
    /// the stub: set when they are done (results in each op), then woken if ops_wake_host asks for it
    pub ops_done: u32,
    /// xnuhost: how the stub wakes waiters after setting ops_done (XS_OPS_WAKE_*)
    pub ops_wake_host: u32,
    /// xnuhost: counter ticks the stub spins for its release before it sleeps
    pub spin_ticks: u64,
    /// the stub: CNTVCT_EL0 when its handler began, when it saw its release, and when deferred ops finished
    pub t_enter: u64,
    pub t_woken: u64,
    pub t_ops_done: u64,
    /// the stub: non-zero recovery PC while an in-stub ARMv8.0 memory access is armed for nested SIGSEGV/SIGBUS
    pub emu_fault_pc: u64,
    /// the stub (`non_pac_emu != 0` only): in-stub `SIGILL` fast-path hit counters and last trapped `(pc, insn)` sample,
    /// read by `xnuhost` on the 60 s `non-pac-emu:` line and banked when the thread exits. Untouched when `non_pac_emu == 0`.
    pub emu_stub_pac: u64,
    pub emu_stub_lse: u64,
    pub emu_stub_rcpc: u64,
    pub emu_stub_fp16: u64,
    pub emu_stub_last_pc: u64,
    pub emu_stub_last_insn: u32,
    pub _pad_emu_stub: u32,
    /// the stub: in-process ARMv9.4/9.5 (`FEAT_PAuth_LR`, `FEAT_CPA`, `FEAT_CSSC`) `SIGILL` hit counters and last
    /// trapped `(pc, insn)` sample, read on the 60 s `v95:` line when `v95_guest_seen` is true.
    pub emu_stub_v95_pauth: u64,
    pub emu_stub_v95_cpa: u64,
    pub emu_stub_v95_cssc: u64,
    pub emu_stub_v95_last_pc: u64,
    pub emu_stub_v95_last_insn: u32,
    pub emu_stub_v95_cssc_req_cnt: u32,
    pub emu_stub_v95_cssc_streak: u32,
    pub emu_stub_v95_cssc_cooldown: u32,
    pub emu_stub_v95_cssc_req_pc: [u64; XS_V95_REQ_CAP],
    pub emu_stub_v95_cssc_req_insn: [u32; XS_V95_REQ_CAP],
    pub trap: XhTrap,
    pub state: XhUserState,
}
pub const XS_V95_REQ_CAP: usize = 4;
/// Stub <-> `task::run` internal trap kind to flush queued ARMv9.5 hot sites during tight CPU loops without waking XNU.
pub const XS_TRAP_V95_PATCH: u32 = 0x100;
pub const XS_RUN: u32 = 0;
pub const XS_EXIT: u32 = 1;
/// `XsTrapPage.to_host` futex values: publishing the deferred-map acknowledgement on `to_host` itself lets
/// `FUTEX_WAIT(to_host, event)` return `EAGAIN` if the stub finishes its maps before the host enters the wait
/// (YMGPwcca/OneiOS 9e5a9933: previously `ops_done = 1` + `FUTEX_WAKE(to_host)` while `to_host == 0` could lose
/// the wakeup and stall the host vCPU up to 200 ms holding the task lock).
pub const XS_HOST_PENDING: u32 = 0;
pub const XS_HOST_TRAPPED: u32 = 1;
pub const XS_HOST_OPS_ACK: u32 = 2;

/// `XsTrapPage.ops_wake_host` modes for deferred-op completion in `xs_handler`:
/// - `XS_OPS_WAKE_NONE`: map-only fast path; store `ops_done = 1` without preempting the pinned vCPU via `to_host`
/// - `XS_OPS_WAKE_TO_HOST`: synchronous path (unmaps present); publish `XS_HOST_OPS_ACK` on `to_host`
/// - `XS_OPS_WAKE_DONE`: contended path (`drain_map_inflight`); wake sleepers on `ops_done`
pub const XS_OPS_WAKE_NONE: u32 = 0;
pub const XS_OPS_WAKE_TO_HOST: u32 = 1;
pub const XS_OPS_WAKE_DONE: u32 = 2;

/// True when `to_host` shows the released thread has finished any deferred ops (either acknowledged or already trapped).
#[inline]
pub const fn xs_host_event_has_ack(event: u32) -> bool {
    event == XS_HOST_OPS_ACK || event == XS_HOST_TRAPPED
}
// Deferred maps and unmaps (XS_OP_MAP, XS_OP_UNMAP) after the trap page, in the same slot.
pub const XS_OPS_OFF: u64 = 0x1000;
pub const XS_THREAD_OPS: u32 = 256;
/// mmap(va, size, prot, MAP_SHARED|MAP_FIXED, ram_fd, offset)
pub const XS_OP_MAP: u32 = 1;
pub const XS_OP_UNMAP: u32 = 2;
pub const XS_OP_PROTECT: u32 = 3;
/// new thread: area index in va, trap memfd offset in offset
pub const XS_OP_CLONE: u32 = 4;
/// exit_group
pub const XS_OP_EXIT: u32 = 5;
/// the task's deferred maps and unmaps (up to 256) and the order itself
pub const XS_OPS_MAX: usize = 320;

/// A map is mmap(MAP_SHARED | MAP_FIXED | XS_MAP_POPULATE): the page tables are filled in the same call, so the
/// toucher's retried instruction does not take a second (Linux) fault on the page it was just given.
pub const XS_MAP_POPULATE: u32 = 0x8000;
/// Bit 3 in `XsOp.prot` (outside `XH_PROT_READ|WRITE|EXEC = 7`): map from `XsConfig.cssc_fd` when non-negative
/// rather than `XsConfig.ram_fd`. Included in `XsOp::queue_join`'s full `self.prot == op.prot` comparison so
/// CSSC maps never merge with guest RAM maps.
pub const XS_PROT_CSSC_FD: u32 = 1 << 3;

impl XsOp {
    /// `xs_queue_join`: the deferred queue (task.rs, map-defer) joins `op` to `self`, the entry before it, where one
    /// host call does what the two did, in the same order (host-overhead, 2026-11-15). Returns true and rewrites
    /// `self` when they join:
    /// - map + map: adjacent VA/file ranges with the same protection in either direction (ascending or descending): one
    ///   longer map; the same range again: the later map (MAP_FIXED replaces); a contained subset in either direction
    ///   with the same protection and backing offset: keep the larger map;
    /// - unmap + unmap: adjacent or overlapping ranges: one unmap of both;
    /// - unmap + map of the same range: the map alone (MAP_FIXED replaces the old mapping in one step);
    /// - map + unmap of the same range: the unmap alone (nothing ran between them that could use the map).
    ///
    /// Anything else (a protect, a clone, ranges that only overlap) stays as two entries.
    pub fn queue_join(&mut self, op: &XsOp) -> bool {
        let end = self.va.wrapping_add(self.size);
        let op_end = op.va.wrapping_add(op.size);
        let same = self.va == op.va && self.size == op.size;
        match (self.op, op.op) {
            (XS_OP_MAP, XS_OP_MAP) => {
                if same {
                    *self = *op;
                    true
                } else if self.prot == op.prot && op.va >= self.va && {
                    let delta = op.va - self.va;
                    delta <= self.size
                        && op.size <= self.size - delta
                        && self.offset.checked_add(delta) == Some(op.offset)
                } {
                    // Redundant subset of the immediately preceding pending map: no new coverage,
                    // no change to backing or protection; partial overlaps stay separate.
                    true
                } else if self.prot == op.prot && self.va >= op.va && {
                    let delta = self.va - op.va;
                    delta <= op.size
                        && self.size <= op.size - delta
                        && op.offset.checked_add(delta) == Some(self.offset)
                } {
                    // Later identical superset subsumes the immediately preceding pending map
                    // (YMGPwcca/OneiOS 5b764230); partial overlaps stay separate.
                    *self = *op;
                    true
                } else if self.prot == op.prot
                    && self.va.checked_add(self.size) == Some(op.va)
                    && self.offset.checked_add(self.size) == Some(op.offset)
                    && self.size.checked_add(op.size).is_some()
                {
                    self.size += op.size;
                    true
                } else if self.prot == op.prot
                    && op.va.checked_add(op.size) == Some(self.va)
                    && op.offset.checked_add(op.size) == Some(self.offset)
                    && self.size.checked_add(op.size).is_some()
                {
                    // Descending adjacent fills are contiguous too; never reorder across another entry.
                    self.va = op.va;
                    self.offset = op.offset;
                    self.size += op.size;
                    true
                } else {
                    false
                }
            }
            (XS_OP_UNMAP, XS_OP_UNMAP) => {
                if op.va > end || op_end < self.va {
                    return false;
                }
                let lo = op.va.min(self.va);
                self.size = op_end.max(end).wrapping_sub(lo);
                self.va = lo;
                true
            }
            (XS_OP_UNMAP, XS_OP_MAP) | (XS_OP_MAP, XS_OP_UNMAP) if same => {
                *self = *op;
                true
            }
            _ => false,
        }
    }
}

/// `struct xs_service_page`: one per task, shared: orders for the task's service thread (its first Linux thread).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct XsServicePage {
    /// futex: xnuhost sets 1 when ops are ready
    pub request: u32,
    /// futex: the stub sets 1 when they are done
    pub done: u32,
    /// futex: the stub sets 1 once the task process is set up
    pub ready: u32,
    pub count: u32,
    pub pid: i32,
    pub setup_error: i32,
    pub ops: [XsOp; XS_OPS_MAX],
}

// The access a SIGSEGV or SIGBUS of a task thread was, as XH_PROT_* (0: unknown), from the syndrome in the signal
// frame's esr_context (for a user address Linux passes the hardware's ESR whole: arch/arm64/mm/fault.c set_thread_esr
// sanitizes kernel addresses only) and, without one, from whether the fault is at pc.
// A data abort with ISS.CM = 1 is a cache maintenance instruction by address (dc cvau, dc cvac, dc civac, dc cvap,
// ic ivau: what JSC's sys_icache_invalidate runs on the read-execute alias of its JIT region). The hardware reports it
// with WnR = 1, but it needs read access only (Linux's is_write_abort and XNU's inspect_data_abort take it as a read):
// a write here made the kernel refuse the fill of the read-execute page and fail the fault (docs/booter.md 2.6).
pub const XS_ESR_EC_SHIFT: u32 = 26;
pub const XS_ESR_WNR: u64 = 1 << 6;
pub const XS_ESR_CM: u64 = 1 << 8;

/// `xs_fault_access`: the access a task fault was (XH_PROT_*, 0 = unknown), from its syndrome or, without one, from
/// whether it is at pc.
pub const fn fault_access(esr: u64, far: u64, pc: u64) -> u32 {
    let ec = (esr >> XS_ESR_EC_SHIFT) & 0x3f;
    match ec {
        0x20 | 0x21 => XH_PROT_EXEC, // instruction abort (lower EL, same EL)
        0x24 | 0x25 if esr & XS_ESR_WNR != 0 && esr & XS_ESR_CM == 0 => XH_PROT_WRITE,
        0x24 | 0x25 => XH_PROT_READ,
        _ if far == pc => XH_PROT_EXEC,
        _ => 0,
    }
}

/// Freestanding, exact, non-overlapping signal-state copy (`YMGPwcca/OneiOS` `7a239ff7`): copies `n` bytes from `from`
/// to `to` without emitting a `memcpy` symbol, without touching NEON/SIMD registers (which carry guest state), and
/// without reading or writing outside `[0, n)`.
///
/// When both ends are 8-byte aligned (every register block of a trap: 248-byte `x0..x30`, 512-byte `v0..v31`, and the
/// 8-byte `esr`), 32-byte blocks use four scalar ARM64 registers (`ldp`/`stp`) followed by 8-byte, 4-byte, and byte
/// tails.
///
/// # Safety
/// `from` must be valid for reads of `n` bytes, `to` must be valid for writes of `n` bytes, and the two ranges must
/// not overlap.
#[inline]
pub unsafe fn copy_state(mut to: *mut u8, mut from: *const u8, mut n: usize) {
    if (to as usize | from as usize) & 7 == 0 {
        while n >= 32 {
            #[cfg(target_arch = "aarch64")]
            // SAFETY: `to` and `from` are 8-byte aligned and valid for at least 32 non-overlapping bytes; `out(reg)`
            // early-clobbers all four temporaries so none aliases `s` or `d`, and only scalar `ldp`/`stp` run.
            unsafe {
                core::arch::asm!(
                    "ldp {a}, {b}, [{s}]",
                    "ldp {c}, {e}, [{s}, #16]",
                    "stp {a}, {b}, [{d}]",
                    "stp {c}, {e}, [{d}, #16]",
                    a = out(reg) _,
                    b = out(reg) _,
                    c = out(reg) _,
                    e = out(reg) _,
                    s = in(reg) from,
                    d = in(reg) to,
                    options(nostack, preserves_flags),
                );
            }
            #[cfg(not(target_arch = "aarch64"))]
            for i in 0..4 {
                // SAFETY: `to` and `from` are 8-byte aligned and valid for at least 32 bytes.
                unsafe {
                    core::ptr::write_volatile(
                        (to as *mut u64).add(i),
                        core::ptr::read_volatile((from as *const u64).add(i)),
                    );
                }
            }
            // SAFETY: `n >= 32`, so advancing by 32 stays within or at the end of both allocations.
            unsafe {
                to = to.add(32);
                from = from.add(32);
            }
            n -= 32;
        }
        while n >= 8 {
            // SAFETY: `to` and `from` are 8-byte aligned and valid for at least 8 bytes.
            unsafe {
                core::ptr::write_volatile(to as *mut u64, core::ptr::read_volatile(from as *const u64));
                to = to.add(8);
                from = from.add(8);
            }
            n -= 8;
        }
    }
    if (to as usize | from as usize) & 3 == 0 {
        while n >= 4 {
            // SAFETY: `to` and `from` are 4-byte aligned and valid for at least 4 bytes.
            unsafe {
                core::ptr::write_volatile(to as *mut u32, core::ptr::read_volatile(from as *const u32));
                to = to.add(4);
                from = from.add(4);
            }
            n -= 4;
        }
    }
    while n != 0 {
        // SAFETY: `to` and `from` are valid for at least `n` bytes.
        unsafe {
            core::ptr::write_volatile(to, core::ptr::read_volatile(from));
            to = to.add(1);
            from = from.add(1);
        }
        n -= 1;
    }
}

pub const V95_NONE: u8 = 0;
pub const V95_PAUTH: u8 = 1;
pub const V95_CPA: u8 = 2;
pub const V95_CSSC: u8 = 3;

/// Emulates ARMv9.4/9.5 instructions unsupported on ARMv8/ARMv9.0 hosts (`FEAT_PAuth_LR`, `FEAT_CPA`, `FEAT_CSSC`)
/// cleanly with zero panic paths so the task stub can invoke it in-process on `SIGILL`. Returns `V95_*` class.
pub fn emulate_v95_kind(regs: &mut [u64; 31], sp: &mut u64, pc: &mut u64, w: u32) -> u8 {
    let get_r = |r: usize| -> u64 {
        if r < 31 {
            // SAFETY: `r < 31` and `regs` has length 31.
            unsafe { *regs.as_ptr().add(r) }
        } else {
            0
        }
    };
    let set_r = |regs: &mut [u64; 31], r: usize, val: u64| {
        if r < 31 {
            // SAFETY: `r < 31` and `regs` has length 31.
            unsafe { *regs.as_mut_ptr().add(r) = val };
        }
    };

    // 1. FEAT_PAuth_LR PAC/AUT instructions that act as NOPs when pointer authentication is inactive.
    if (w & 0xffff_fbff) == 0xdac1_a3fe      // paciasppc / pacibsppc
        || (w & 0xffff_fbff) == 0xdac1_83fe  // pacnbiasppc / pacnbibsppc
        || (w & 0xffff_fbff) == 0xdac1_8bfe  // pacia171615 / pacib171615
        || (w & 0xffff_fbff) == 0xdac1_bbfe  // autia171615 / autib171615
        || (w & 0xffff_f81f) == 0xdac1_901e  // autiasppcr Xm / autibsppcr Xm
        || (w & 0xffc0_001f) == 0xf380_001f
    // autiasppc #imm / autibsppc #imm
    {
        *pc = pc.wrapping_add(4);
        return V95_PAUTH;
    }

    // 2. FEAT_PAuth_LR authenticating returns -> branch to X30 (LR).
    //    Exclude Rm == 31 on the register form (0xd65f_0bff / 0xd65f_0fff are native ARMv8.3 retaa/retab).
    if (w & 0xffc0_001f) == 0x5500_001f || ((w & 0xffff_fbe0) == 0xd65f_0be0 && (w & 31) != 31) {
        *pc = get_r(30);
        return V95_PAUTH;
    }

    // 3. FEAT_CPA ADDPT / SUBPT (Rn/Rd = 31 refers to SP; Rm = 31 is XZR).
    if (w & 0xbfe0_e000) == 0x9a00_2000 {
        let is_sub = (w >> 30) & 1;
        let rm = ((w >> 16) & 31) as usize;
        let shift = (w >> 10) & 7;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let val_n = if rn == 31 { *sp } else { get_r(rn) };
        let val_m = get_r(rm);
        let shifted = val_m.wrapping_shl(shift);
        let res = if is_sub != 0 { val_n.wrapping_sub(shifted) } else { val_n.wrapping_add(shifted) };
        if rd == 31 {
            *sp = res;
        } else {
            set_r(regs, rd, res);
        }
        *pc = pc.wrapping_add(4);
        return V95_CPA;
    }

    // 4. FEAT_CPA MADDPT / MSUBPT (Rn/Rm/Ra/Rd = 31 refers to XZR).
    if (w & 0xffe0_0000) == 0x9b60_0000 {
        let rm = ((w >> 16) & 31) as usize;
        let is_sub = (w >> 15) & 1;
        let ra = ((w >> 10) & 31) as usize;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let prod = get_r(rn).wrapping_mul(get_r(rm));
        let val_a = get_r(ra);
        let res = if is_sub != 0 { val_a.wrapping_sub(prod) } else { val_a.wrapping_add(prod) };
        set_r(regs, rd, res);
        *pc = pc.wrapping_add(4);
        return V95_CPA;
    }

    // 5. FEAT_CSSC 2-source SMAX / UMAX / SMIN / UMIN.
    if (w & 0x7fe0_f000) == 0x1ac0_6000 {
        let sf = (w >> 31) & 1;
        let rm = ((w >> 16) & 31) as usize;
        let op = (w >> 10) & 3;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let mut val_n = get_r(rn);
        let mut val_m = get_r(rm);
        if sf == 0 {
            val_n &= 0xffff_ffff;
            val_m &= 0xffff_ffff;
        }
        let res = match op {
            0 => {
                if sf != 0 {
                    if (val_n as i64) >= (val_m as i64) {
                        val_n
                    } else {
                        val_m
                    }
                } else {
                    (if (val_n as i32) >= (val_m as i32) { val_n } else { val_m }) & 0xffff_ffff
                }
            }
            1 => {
                if val_n >= val_m {
                    val_n
                } else {
                    val_m
                }
            }
            2 => {
                if sf != 0 {
                    if (val_n as i64) <= (val_m as i64) {
                        val_n
                    } else {
                        val_m
                    }
                } else {
                    (if (val_n as i32) <= (val_m as i32) { val_n } else { val_m }) & 0xffff_ffff
                }
            }
            _ => {
                if val_n <= val_m {
                    val_n
                } else {
                    val_m
                }
            }
        };
        set_r(regs, rd, res);
        *pc = pc.wrapping_add(4);
        return V95_CSSC;
    }

    // 6. FEAT_CSSC immediate SMAX / UMAX / SMIN / UMIN (signed simm8 for SMAX/SMIN, unsigned uimm8 for UMAX/UMIN).
    if (w & 0x7ff0_0000) == 0x11c0_0000 {
        let sf = (w >> 31) & 1;
        let op = (w >> 18) & 3;
        let uimm8 = ((w >> 10) & 0xff) as u64;
        let simm8 = ((w >> 10) & 0xff) as u8 as i8;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let mut val_n = get_r(rn);
        if sf == 0 {
            val_n &= 0xffff_ffff;
        }
        let res = match op {
            0 => {
                if sf != 0 {
                    let imm = simm8 as i64;
                    (if (val_n as i64) >= imm { val_n as i64 } else { imm }) as u64
                } else {
                    let imm = simm8 as i32;
                    ((if (val_n as i32) >= imm { val_n as i32 } else { imm }) as u32) as u64
                }
            }
            1 => {
                if val_n >= uimm8 {
                    val_n
                } else {
                    uimm8
                }
            }
            2 => {
                if sf != 0 {
                    let imm = simm8 as i64;
                    (if (val_n as i64) <= imm { val_n as i64 } else { imm }) as u64
                } else {
                    let imm = simm8 as i32;
                    ((if (val_n as i32) <= imm { val_n as i32 } else { imm }) as u32) as u64
                }
            }
            _ => {
                if val_n <= uimm8 {
                    val_n
                } else {
                    uimm8
                }
            }
        };
        set_r(regs, rd, res);
        *pc = pc.wrapping_add(4);
        return V95_CSSC;
    }

    // 7. FEAT_CSSC 1-source CTZ / CNT / ABS.
    if (w & 0x7fff_fc00) == 0x5ac0_1800 || (w & 0x7fff_fc00) == 0x5ac0_1c00 || (w & 0x7fff_fc00) == 0x5ac0_2000 {
        let sf = (w >> 31) & 1;
        let op = (w >> 10) & 0x3f;
        let rn = ((w >> 5) & 31) as usize;
        let rd = (w & 31) as usize;
        let mut val_n = get_r(rn);
        if sf == 0 {
            val_n &= 0xffff_ffff;
        }
        let res = match op {
            6 => {
                if sf != 0 {
                    val_n.trailing_zeros() as u64
                } else {
                    (val_n as u32).trailing_zeros() as u64
                }
            }
            7 => val_n.count_ones() as u64,
            8 => {
                if sf != 0 {
                    (val_n as i64).wrapping_abs() as u64
                } else {
                    ((val_n as i32).wrapping_abs() as u32) as u64
                }
            }
            _ => 0,
        };
        set_r(regs, rd, res);
        *pc = pc.wrapping_add(4);
        return V95_CSSC;
    }

    V95_NONE
}

/// Emulates ARMv9.4/9.5 instructions unsupported on ARMv8/ARMv9.0 hosts (`FEAT_PAuth_LR`, `FEAT_CPA`, `FEAT_CSSC`)
/// cleanly with zero panic paths so the task stub can invoke it in-process on `SIGILL`.
pub fn emulate_v95(regs: &mut [u64; 31], sp: &mut u64, pc: &mut u64, w: u32) -> bool {
    emulate_v95_kind(regs, sp, pc, w) != V95_NONE
}

/// Encodes an unconditional ARM64 PC-relative branch `B to` from `from` (`None` if unaligned or outside +-128 MiB).
#[inline]
pub const fn enc_b_pc(from: u64, to: u64) -> Option<u32> {
    if (from & 3) != 0 || (to & 3) != 0 {
        return None;
    }
    let Some(delta) = (to as i64).checked_sub(from as i64) else {
        return None;
    };
    if delta < -(1i64 << 27) || delta >= (1i64 << 27) {
        return None;
    }
    Some(0x1400_0000u32 | (((delta >> 2) as u32) & 0x03ff_ffff))
}

/// Emits a self-contained ARMv8.0 stub at `stub_pc` returning to `ret_pc` for any user-space `FEAT_CSSC` instruction
/// (`SMAX`/`UMAX`/`SMIN`/`UMIN` reg and imm8, `CTZ`, `ABS`, `CNT`, plus `B ret_pc` for `Rd == XZR/WZR`). Preserves all
/// GPRs, `NZCV`, and Darwin's 128-byte leaf red zone (`sub sp, sp, #144`). Zero panic paths (`no_std` stub safe).
/// Returns the number of emitted 32-bit words (`0` if unsupported or `ret_pc` is outside +-128 MiB).
pub fn emit_v95_cssc_stub_user(insn: u32, stub_pc: u64, ret_pc: u64, out: &mut [u32; 24]) -> usize {
    if (stub_pc & 3) != 0 || (ret_pc & 3) != 0 {
        return 0;
    }
    let mut len = 0usize;
    let push = |out: &mut [u32; 24], len: &mut usize, w: u32| -> bool {
        if *len < 24 {
            // SAFETY: `*len < 24` and `out` has fixed length 24; pointer write avoids panic paths in the no_std stub.
            unsafe { *out.as_mut_ptr().add(*len) = w };
            *len += 1;
            true
        } else {
            false
        }
    };
    let finish = |out: &mut [u32; 24], len: &mut usize| -> usize {
        let here = stub_pc.wrapping_add((*len as u64) * 4);
        let Some(br) = enc_b_pc(here, ret_pc) else {
            return 0;
        };
        if push(out, len, br) {
            *len
        } else {
            0
        }
    };

    let rd = insn & 31;
    if rd == 31 {
        let is_cssc = (insn & 0x7fe0_f000) == 0x1ac0_6000
            || (insn & 0x7ff0_0000) == 0x11c0_0000
            || (insn & 0x7fff_fc00) == 0x5ac0_1800
            || (insn & 0x7fff_fc00) == 0x5ac0_1c00
            || (insn & 0x7fff_fc00) == 0x5ac0_2000;
        if !is_cssc {
            return 0;
        }
        return finish(out, &mut len);
    }

    // 1. CSSC CTZ -> RBIT + CLZ (zero spill, zero stack, zero NZCV touch).
    if (insn & 0x7fff_fc00) == 0x5ac0_1800 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let _ = push(out, &mut len, (if x { 0xdac0_0000 } else { 0x5ac0_0000 }) | (rn << 5) | rd);
        let _ = push(out, &mut len, (if x { 0xdac0_1000 } else { 0x5ac0_1000 }) | (rd << 5) | rd);
        return finish(out, &mut len);
    }

    let pick = |avoid: u32, need: usize| -> Option<[u32; 2]> {
        const PREF: [u32; 28] =
            [9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 6, 7, 8, 16, 17, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28];
        let mut sc = [0u32; 2];
        let mut k = 0usize;
        let mut i = 0usize;
        while i < PREF.len() && k < need {
            // SAFETY: `i < PREF.len()`.
            let r = unsafe { *PREF.as_ptr().add(i) };
            if (avoid & (1u32 << r)) == 0 {
                sc[k] = r;
                k += 1;
            }
            i += 1;
        }
        (k == need).then_some(sc)
    };
    let mask = |r: u32| -> u32 {
        if r < 31 {
            1u32 << r
        } else {
            0
        }
    };
    let avoid_base = mask(rd) | (1u32 << 18) | (1u32 << 29) | (1u32 << 30);
    let cond_for = |op: u32| -> u32 {
        match op {
            0 => 0xa, // GE (SMAX)
            1 => 0x2, // HS (UMAX)
            2 => 0xd, // LE (SMIN)
            _ => 0x9, // LS (UMIN)
        }
    };
    let save_regs = |out: &mut [u32; 24], len: &mut usize, r0: u32, r1: u32, pair: bool| {
        // Drop SP past Darwin's 128-byte leaf red zone before writing spilled scratch registers.
        let _ = push(out, len, 0xd102_43ff); // sub sp, sp, #144
        let _ = push(out, len, if pair { 0xa900_03e0 | (r1 << 10) | r0 } else { 0xf900_03e0 | r0 });
    };
    let restore_regs = |out: &mut [u32; 24], len: &mut usize, r0: u32, r1: u32, pair: bool| {
        let _ = push(out, len, if pair { 0xa940_03e0 | (r1 << 10) | r0 } else { 0xf940_03e0 | r0 });
        let _ = push(out, len, 0x9102_43ff); // add sp, sp, #144
    };
    let enc_cmp =
        |x: bool, rn: u32, rm: u32| -> u32 { (if x { 0xeb00_001f } else { 0x6b00_001f }) | (rm << 16) | (rn << 5) };
    let enc_csel = |x: bool, d: u32, n: u32, m: u32, cond: u32| -> u32 {
        (if x { 0x9a80_0000 } else { 0x1a80_0000 }) | (m << 16) | (cond << 12) | (n << 5) | d
    };
    let enc_mov = |x: bool, d: u32, m: u32| -> u32 { (if x { 0xaa00_03e0 } else { 0x2a00_03e0 }) | (m << 16) | d };

    // 2. CSSC 2-source SMAX / UMAX / SMIN / UMIN.
    if (insn & 0x7fe0_f000) == 0x1ac0_6000 {
        let x = (insn >> 31) != 0;
        let rm = (insn >> 16) & 31;
        let op = (insn >> 10) & 3;
        let rn = (insn >> 5) & 31;
        let Some(sc) = pick(avoid_base | mask(rn) | mask(rm), 1) else {
            return 0;
        };
        let nz = sc[0];
        save_regs(out, &mut len, nz, 0, false);
        let _ = push(out, &mut len, 0xd53b_4200 | nz); // mrs nz, nzcv
        let _ = push(out, &mut len, enc_cmp(x, rn, rm));
        let _ = push(out, &mut len, enc_csel(x, rd, rn, rm, cond_for(op)));
        let _ = push(out, &mut len, 0xd51b_4200 | nz); // msr nzcv, nz
        restore_regs(out, &mut len, nz, 0, false);
        return finish(out, &mut len);
    }

    // 3. CSSC immediate SMAX / UMAX / SMIN / UMIN.
    if (insn & 0x7ff0_0000) == 0x11c0_0000 {
        let x = (insn >> 31) != 0;
        let op = (insn >> 18) & 3;
        let uimm8 = (insn >> 10) & 0xff;
        let simm8 = uimm8 as u8 as i8;
        let rn = (insn >> 5) & 31;
        let Some(sc) = pick(avoid_base | mask(rn), 2) else {
            return 0;
        };
        let (nz, imm_r) = (sc[0], sc[1]);
        save_regs(out, &mut len, nz, imm_r, true);
        let _ = push(out, &mut len, 0xd53b_4200 | nz); // mrs nz, nzcv
        if (op == 0 || op == 2) && simm8 < 0 {
            let inv = (!(simm8 as i32) as u32) & 0xff;
            let _ = push(out, &mut len, (if x { 0x9280_0000 } else { 0x1280_0000 }) | (inv << 5) | imm_r);
        } else {
            let _ = push(out, &mut len, (if x { 0xd280_0000 } else { 0x5280_0000 }) | (uimm8 << 5) | imm_r);
        }
        let _ = push(out, &mut len, enc_cmp(x, rn, imm_r));
        let _ = push(out, &mut len, enc_csel(x, rd, rn, imm_r, cond_for(op)));
        let _ = push(out, &mut len, 0xd51b_4200 | nz); // msr nzcv, nz
        restore_regs(out, &mut len, nz, imm_r, true);
        return finish(out, &mut len);
    }

    // 4. CSSC ABS -> SUB neg, XZR, Rn; CMP Rn, XZR; CSEL Rd, neg, Rn, MI.
    if (insn & 0x7fff_fc00) == 0x5ac0_2000 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let Some(sc) = pick(avoid_base | mask(rn), 2) else {
            return 0;
        };
        let (nz, neg_r) = (sc[0], sc[1]);
        save_regs(out, &mut len, nz, neg_r, true);
        let _ = push(out, &mut len, 0xd53b_4200 | nz); // mrs nz, nzcv
        let _ = push(out, &mut len, (if x { 0xcb00_03e0 } else { 0x4b00_03e0 }) | (rn << 16) | neg_r);
        let _ = push(out, &mut len, enc_cmp(x, rn, 31));
        let _ = push(out, &mut len, enc_csel(x, rd, neg_r, rn, 0x4)); // MI
        let _ = push(out, &mut len, 0xd51b_4200 | nz); // msr nzcv, nz
        restore_regs(out, &mut len, nz, neg_r, true);
        return finish(out, &mut len);
    }

    // 5. CSSC CNT -> scalar Kernighan popcount loop (handles Rd == Rn and Rn == 31, preserves NZCV).
    if (insn & 0x7fff_fc00) == 0x5ac0_1c00 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let Some(sc) = pick(avoid_base | mask(rn), 2) else {
            return 0;
        };
        let (a, b) = (sc[0], sc[1]);
        save_regs(out, &mut len, a, b, true);
        let _ = push(out, &mut len, enc_mov(x, a, rn));
        let _ = push(out, &mut len, 0xd280_0000 | rd); // movz xd, #0
        let cbz_idx = len;
        let _ = push(out, &mut len, 0);
        let _ = push(out, &mut len, 0xd100_0400 | (a << 5) | b); // sub xb, xa, #1
        let _ = push(out, &mut len, 0x8a00_0000 | (b << 16) | (a << 5) | a); // and xa, xa, xb
        let _ = push(out, &mut len, 0x9100_0400 | (rd << 5) | rd); // add xd, xd, #1
        let back_delta = (cbz_idx as i32) - (len as i32);
        let _ = push(out, &mut len, 0x1400_0000u32 | ((back_delta as u32) & 0x03ff_ffff));
        let cbz_off = (len - cbz_idx) as u32;
        // SAFETY: `cbz_idx < len < 24`.
        unsafe { *out.as_mut_ptr().add(cbz_idx) = 0xb400_0000 | ((cbz_off & 0x7_ffff) << 5) | a };
        restore_regs(out, &mut len, a, b, true);
        return finish(out, &mut len);
    }

    0
}

const _: () = assert!(core::mem::size_of::<XsTrapPage>() as u64 <= XS_OPS_OFF, "the trap page is one 4 KiB page");
const _: () = assert!(
    XS_OPS_OFF + XS_THREAD_OPS as u64 * core::mem::size_of::<XsOp>() as u64 <= XS_SLOT_SIZE,
    "a thread's deferred maps fit its slot"
);
const _: () = assert!(core::mem::size_of::<XsServicePage>() as u64 <= XS_SLOT_SIZE, "the service page fits a slot");
const _: () = assert!(core::mem::size_of::<XsConfig>() <= 0x1000, "the config fits a page");

#[cfg(test)]
mod tests {
    use super::*;

    // The syndromes are the hardware's, as Linux passes them on in esr_context for a user address: EC 0x24 (data
    // abort from a lower EL) with IL, ISS.CM (bit 8), ISS.WnR (bit 6) and the fault status code.
    #[test]
    fn fault_access_of_syndromes() {
        let (pc, far) = (0x1a0004000, 0xc998c0000);
        assert_eq!(fault_access(0x92000047, far, pc), XH_PROT_WRITE); // str: WnR, translation fault level 3
        assert_eq!(fault_access(0x9200004f, far, pc), XH_PROT_WRITE); // str: WnR, permission fault level 3
        assert_eq!(fault_access(0x92000007, far, pc), XH_PROT_READ); // ldr: translation fault level 3
                                                                     // dc cvau / ic ivau / dc civac on a page the host has not mapped: CM and WnR, translation fault (levels 0-3);
                                                                     // on a mapped page it may not read: CM and WnR, permission fault. A read either way (WebKit's
                                                                     // sys_icache_invalidate on the read-execute alias of a JIT page, phone 2026-11-14: it was taken as a write).
        for fsc in 4..=7 {
            assert_eq!(fault_access(0x92000140 | fsc, far, pc), XH_PROT_READ);
        }
        assert_eq!(fault_access(0x9200014f, far, pc), XH_PROT_READ);
        assert_eq!(fault_access(0x9200010b, far, pc), XH_PROT_READ); // CM without WnR (access flag fault)
        assert_eq!(fault_access(0x96000147, far, pc), XH_PROT_READ); // same EL (EC 0x25), CM and WnR
        assert_eq!(fault_access(0x82000007, far, pc), XH_PROT_EXEC); // instruction abort
        assert_eq!(fault_access(0x82000147, far, pc), XH_PROT_EXEC); // instruction abort: bits 6 and 8 mean nothing
        assert_eq!(fault_access(0, pc, pc), XH_PROT_EXEC); // no syndrome, at pc
        assert_eq!(fault_access(0, far, pc), 0); // no syndrome: unknown
    }

    fn qop(op: u32, va: u64, size: u64, prot: u32, offset: u64) -> XsOp {
        XsOp { op, prot, va, size, offset, result: 0 }
    }

    // The deferred queue's joins (host-overhead 2026-11-15).
    #[test]
    fn queue_joins() {
        const P: u64 = 0x4000;
        let mut last = qop(XS_OP_MAP, 0x100000, P, 3, 0x8000);
        // the next page of the same file range, same protection: one map of two pages
        assert!(last.queue_join(&qop(XS_OP_MAP, 0x100000 + P, P, 3, 0x8000 + P)));
        assert_eq!(last, qop(XS_OP_MAP, 0x100000, 2 * P, 3, 0x8000));
        // the next page with another protection, or another file page, or a gap: two entries
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000 + 2 * P, P, 1, 0x8000 + 2 * P)) && last.size == 2 * P);
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000 + 2 * P, P, 3, 0x40000)));
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000 + 3 * P, P, 3, 0x8000 + 3 * P)));
        // descending adjacent ranges, including a third page; wrong prot/offset, gap, or overlap stays separate
        last = qop(XS_OP_MAP, 0x100000 + 2 * P, P, 3, 0x8000 + 2 * P);
        assert!(last.queue_join(&qop(XS_OP_MAP, 0x100000 + P, P, 3, 0x8000 + P)));
        assert_eq!(last, qop(XS_OP_MAP, 0x100000 + P, 2 * P, 3, 0x8000 + P));
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000, P, 1, 0x8000)) && last.size == 2 * P);
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000, P, 3, 0x40000)));
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000 - P, P, 3, 0x8000 - P)));
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000, 2 * P, 3, 0x8000)));
        assert!(last.queue_join(&qop(XS_OP_MAP, 0x100000, P, 3, 0x8000)));
        assert_eq!(last, qop(XS_OP_MAP, 0x100000, 3 * P, 3, 0x8000));
        // later identical superset subsumes the earlier queued map; prot or offset mismatch stays separate
        let sup = qop(XS_OP_MAP, 0x100000, 3 * P, 3, 0x8000);
        last = qop(XS_OP_MAP, 0x100000 + P, P, 3, 0x8000 + P);
        assert!(last.queue_join(&sup));
        assert_eq!(last, sup);
        last = qop(XS_OP_MAP, 0x100000 + P, P, 1, 0x8000 + P);
        assert!(!last.queue_join(&sup) && last.size == P);
        last = qop(XS_OP_MAP, 0x100000 + P, P, 3, 0x40000);
        assert!(!last.queue_join(&sup) && last.offset == 0x40000);
        // overflow boundaries never coalesce
        last = qop(XS_OP_MAP, u64::MAX - P + 1, P, 3, u64::MAX - P + 1);
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0, P, 3, 0)));
        last = qop(XS_OP_MAP, 0, P, 3, 0);
        assert!(!last.queue_join(&qop(XS_OP_MAP, u64::MAX - P + 1, P, 3, u64::MAX - P + 1)));
        // superset offset overflow never coalesces
        last = qop(XS_OP_MAP, 0x100000 + P, P, 3, 0);
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x100000, 3 * P, 3, u64::MAX - P + 1)));
        // the same range mapped again: the later map
        last = qop(XS_OP_MAP, 0x200000, P, 1, 0x1000 * 4);
        assert!(last.queue_join(&qop(XS_OP_MAP, 0x200000, P, 3, 0x40000)));
        assert!(last.prot == 3 && last.offset == 0x40000 && last.size == P);
        // unmaps: adjacent below and above, overlapping, apart
        last = qop(XS_OP_UNMAP, 0x300000, P, 0, 0);
        assert!(last.queue_join(&qop(XS_OP_UNMAP, 0x300000 + P, P, 0, 0)) && last.va == 0x300000 && last.size == 2 * P);
        assert!(last.queue_join(&qop(XS_OP_UNMAP, 0x300000 - P, P, 0, 0)));
        assert!(last.va == 0x300000 - P && last.size == 3 * P);
        assert!(last.queue_join(&qop(XS_OP_UNMAP, 0x300000, 4 * P, 0, 0)));
        assert!(last.va == 0x300000 - P && last.size == 5 * P);
        assert!(!last.queue_join(&qop(XS_OP_UNMAP, 0x300000 + 6 * P, P, 0, 0)) && last.size == 5 * P);
        // unmap then map of the same page (a fault that changed the entry): the map alone, which replaces the old page
        last = qop(XS_OP_UNMAP, 0x400000, P, 0, 0);
        assert!(last.queue_join(&qop(XS_OP_MAP, 0x400000, P, 3, 0x10000)));
        assert!(last.op == XS_OP_MAP && last.offset == 0x10000 && last.prot == 3);
        // map then unmap of the same page: the unmap alone; of another size: both
        assert!(last.queue_join(&qop(XS_OP_UNMAP, 0x400000, P, 0, 0)));
        assert!(last.op == XS_OP_UNMAP && last.va == 0x400000 && last.size == P);
        last = qop(XS_OP_MAP, 0x400000, P, 3, 0x10000);
        assert!(!last.queue_join(&qop(XS_OP_UNMAP, 0x400000, 2 * P, 0, 0)) && last.op == XS_OP_MAP);
        // unmap then map of a part of it: both (the rest must still go)
        last = qop(XS_OP_UNMAP, 0x500000, 2 * P, 0, 0);
        assert!(!last.queue_join(&qop(XS_OP_MAP, 0x500000, P, 3, 0)));
        assert!(last.op == XS_OP_UNMAP && last.size == 2 * P);
        // a protect or a clone never joins
        last = qop(XS_OP_PROTECT, 0x600000, P, 1, 0);
        assert!(!last.queue_join(&qop(XS_OP_PROTECT, 0x600000 + P, P, 1, 0)));
        assert!(!last.queue_join(&qop(XS_OP_UNMAP, 0x600000, P, 0, 0)));
        // XS_PROT_CSSC_FD maps never merge with normal ram_fd maps, and do merge with adjacent CSSC maps
        let mut cssc = qop(XS_OP_MAP, 0x700000, P, XH_PROT_READ | XH_PROT_EXEC | XS_PROT_CSSC_FD, 0);
        assert!(!cssc.queue_join(&qop(XS_OP_MAP, 0x700000 + P, P, XH_PROT_READ | XH_PROT_EXEC, P)));
        assert_eq!(cssc.size, P);
        assert!(cssc.queue_join(&qop(XS_OP_MAP, 0x700000 + P, P, XH_PROT_READ | XH_PROT_EXEC | XS_PROT_CSSC_FD, P)));
        assert_eq!(cssc.size, 2 * P);
    }

    #[test]
    fn queue_join_contained_map_exhaustive() {
        const PAGE: u64 = 4096;
        for start in 0u64..8 {
            for size in 1u64..=8 {
                for offset in 0u64..16 {
                    for prot in 1u32..=3 {
                        let large = qop(XS_OP_MAP, 0x100000, 8 * PAGE, 3, 8 * PAGE);
                        let small = qop(XS_OP_MAP, large.va + start * PAGE, size * PAGE, prot, offset * PAGE);
                        let same = start == 0 && size == 8;
                        let contained = start + size <= 8 && offset == 8 + start && prot == 3;
                        // Earlier superset + later subset (`op ⊆ self`): keep `large` (unless exact same range).
                        let mut a = large;
                        let merged = a.queue_join(&small);
                        assert_eq!(
                            merged,
                            same || contained,
                            "large+small start={start} size={size} offset={offset} prot={prot}"
                        );
                        if same {
                            assert_eq!(a, small);
                        } else {
                            assert_eq!(a, large);
                        }
                        // Symmetric: earlier subset + later superset (`self ⊆ op`): replace with `large`.
                        let mut b = small;
                        let merged_rev = b.queue_join(&large);
                        assert_eq!(
                            merged_rev,
                            same || contained,
                            "small+large start={start} size={size} offset={offset} prot={prot}"
                        );
                        if merged_rev {
                            assert_eq!(b, large);
                        } else {
                            assert_eq!(b, small);
                        }
                    }
                }
            }
        }
    }

    const COPY_SIZES: &[usize] = &[
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29,
        30, 31, 32, 33, 47, 48, 49, 63, 64, 65, 95, 96, 97, 127, 128, 129, 239, 240, 241, 247, 248, 249, 255, 256, 257,
        479, 480, 481, 511, 512, 513, 519, 520, 521,
    ];

    /// Boundary sizes and every 16-byte alignment offset pair (`YMGPwcca/OneiOS` `e6457490`).
    #[test]
    fn copy_state_boundaries_and_alignments() {
        #[repr(C, align(16))]
        struct Buf([u8; 640]);
        let mut src = Buf([0u8; 640]);
        for (i, b) in src.0.iter_mut().enumerate() {
            *b = ((i * 29) + (i / 7)) as u8;
        }
        let saved = src.0;
        let mut dst = Buf([0u8; 640]);
        let mut want = Buf([0u8; 640]);
        for a in 0..16usize {
            for b in 0..16usize {
                for &n in COPY_SIZES {
                    dst.0.fill(0xa5);
                    want.0.fill(0xa5);
                    want.0[b..b + n].copy_from_slice(&src.0[a..a + n]);
                    // SAFETY: `a + n <= 640` and `b + n <= 640` in distinct stack buffers.
                    unsafe { copy_state(dst.0.as_mut_ptr().add(b), src.0.as_ptr().add(a), n) };
                    assert_eq!(dst.0, want.0, "a={a} b={b} n={n}");
                    assert_eq!(src.0, saved, "src mutated a={a} b={b} n={n}");
                }
            }
        }
    }

    /// `PROT_NONE` guard pages right after and right before each buffer catch any single-byte over-read or over-write
    /// (`YMGPwcca/OneiOS` `e6457490`).
    #[cfg(unix)]
    #[test]
    fn copy_state_guard_pages() {
        use core::ffi::{c_int, c_void};

        const PROT_NONE: c_int = 0;
        const PROT_READ: c_int = 1;
        const PROT_WRITE: c_int = 2;
        const MAP_PRIVATE: c_int = 0x02;
        #[cfg(target_os = "macos")]
        const MAP_ANONYMOUS: c_int = 0x1000;
        #[cfg(not(target_os = "macos"))]
        const MAP_ANONYMOUS: c_int = 0x20;
        const MAP_FAILED: *mut c_void = usize::MAX as *mut c_void;

        extern "C" {
            fn getpagesize() -> c_int;
            fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, offset: isize) -> *mut c_void;
            fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
            fn munmap(addr: *mut c_void, len: usize) -> c_int;
        }

        // SAFETY: `getpagesize` takes no arguments and returns the host page size.
        let page = unsafe { getpagesize() } as usize;
        assert!(page >= 1024);

        let mut src = [0u8; 640];
        for (i, b) in src.iter_mut().enumerate() {
            *b = ((i * 29) + (i / 7)) as u8;
        }

        // Guard page immediately AFTER the accessible page (exact end).
        // SAFETY: anonymous private 2-page mappings with the second page protected PROT_NONE.
        let (a, b) = unsafe {
            let a = mmap(core::ptr::null_mut(), 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            let b = mmap(core::ptr::null_mut(), 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            assert_ne!(a, MAP_FAILED);
            assert_ne!(b, MAP_FAILED);
            assert_eq!(mprotect((a as *mut u8).add(page) as *mut c_void, page, PROT_NONE), 0);
            assert_eq!(mprotect((b as *mut u8).add(page) as *mut c_void, page, PROT_NONE), 0);
            (a as *mut u8, b as *mut u8)
        };
        for &n in COPY_SIZES {
            // SAFETY: `[0, page)` is read-write in both `a` and `b`; `n <= 521 < page`.
            unsafe {
                let a_slice = core::slice::from_raw_parts_mut(a, page);
                let b_slice = core::slice::from_raw_parts_mut(b, page);
                a_slice[page - n..page].copy_from_slice(&src[..n]);
                b_slice.fill(0xa5);
                copy_state(b.add(page - n), a.add(page - n), n);
                assert_eq!(&b_slice[page - n..page], &src[..n], "end guard n={n}");
                assert_eq!(b_slice[page - n - 1], 0xa5, "sentinel before copy n={n}");
            }
        }
        // Guard page immediately BEFORE the accessible page (exact start).
        // SAFETY: re-protect page 0 as PROT_NONE and page 1 as read-write in both mappings.
        unsafe {
            assert_eq!(mprotect(a.add(page) as *mut c_void, page, PROT_READ | PROT_WRITE), 0);
            assert_eq!(mprotect(b.add(page) as *mut c_void, page, PROT_READ | PROT_WRITE), 0);
            assert_eq!(mprotect(a as *mut c_void, page, PROT_NONE), 0);
            assert_eq!(mprotect(b as *mut c_void, page, PROT_NONE), 0);
        }
        for &n in COPY_SIZES {
            // SAFETY: `[page, 2 * page)` is read-write in both `a` and `b`; `n <= 521 < page`.
            unsafe {
                let a_slice = core::slice::from_raw_parts_mut(a.add(page), page);
                let b_slice = core::slice::from_raw_parts_mut(b.add(page), page);
                a_slice[..n].copy_from_slice(&src[..n]);
                b_slice.fill(0xa5);
                copy_state(b.add(page), a.add(page), n);
                assert_eq!(&b_slice[..n], &src[..n], "start guard n={n}");
                assert_eq!(b_slice[n], 0xa5, "sentinel after copy n={n}");
            }
        }
        // SAFETY: unmap the two 2-page test mappings allocated above.
        unsafe {
            assert_eq!(munmap(a as *mut c_void, 2 * page), 0);
            assert_eq!(munmap(b as *mut c_void, 2 * page), 0);
        }
    }

    #[test]
    fn host_event_states() {
        assert!(!xs_host_event_has_ack(XS_HOST_PENDING));
        assert!(xs_host_event_has_ack(XS_HOST_OPS_ACK));
        assert!(xs_host_event_has_ack(XS_HOST_TRAPPED));
        // Distinct non-zero values so FUTEX_WAIT(to_host, XS_HOST_PENDING) wakes on OPS_ACK,
        // and FUTEX_WAIT(to_host, XS_HOST_OPS_ACK) wakes on TRAPPED.
        assert_ne!(XS_HOST_PENDING, XS_HOST_OPS_ACK);
        assert_ne!(XS_HOST_OPS_ACK, XS_HOST_TRAPPED);
        assert_ne!(XS_HOST_PENDING, XS_HOST_TRAPPED);
        assert_eq!(XS_OPS_WAKE_NONE, 0);
        assert_ne!(XS_OPS_WAKE_NONE, XS_OPS_WAKE_TO_HOST);
        assert_ne!(XS_OPS_WAKE_TO_HOST, XS_OPS_WAKE_DONE);
        assert_ne!(XS_OPS_WAKE_NONE, XS_OPS_WAKE_DONE);
    }

    #[test]
    fn emulate_v95_insns() {
        let mut regs = [0u64; 31];
        let mut sp = 0x1_0000_1000u64;
        let mut pc = 0x1_8000_0000u64;

        // PAuth_LR NOPs
        for insn in [0xdac1_a7fe, 0xdac1_a3fe, 0xdac1_83fe, 0xdac1_8bfe, 0xdac1_bbfe, 0xdac1_961e, 0xf3a0_045f] {
            let prev = pc;
            assert!(emulate_v95(&mut regs, &mut sp, &mut pc, insn));
            assert_eq!(pc, prev + 4);
        }

        // PAuth_LR returns
        regs[30] = 0x2_0000_1234;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x5520_04df)); // retabsppc
        assert_eq!(pc, 0x2_0000_1234);
        regs[30] = 0x2_0000_5678;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0xd65f_0ff0)); // retabsppcr x16
        assert_eq!(pc, 0x2_0000_5678);

        // CPA ADDPT / SUBPT (including SP and shift)
        regs[24] = 0x1000_0000;
        regs[8] = 5;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9a08_2f1a)); // addpt x26, x24, x8, lsl #3
        assert_eq!(regs[26], 0x1000_0028);
        assert_eq!(pc, 0x2_0000_567c);

        sp = 0x1_0000_1000;
        regs[8] = 0x40;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9a08_23ff)); // addpt sp, sp, x8
        assert_eq!(sp, 0x1_0000_1040);

        regs[1] = 8;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0xda01_2fe0)); // subpt x0, sp, x1, lsl #3
        assert_eq!(regs[0], 0x1_0000_1000);

        // CPA MADDPT / MSUBPT
        regs[7] = 6;
        regs[8] = 7;
        regs[9] = 10;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9b68_24e6)); // maddpt x6, x7, x8, x9
        assert_eq!(regs[6], 52);
        regs[11] = 3;
        regs[12] = 4;
        regs[13] = 20;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9b6c_b56a)); // msubpt x10, x11, x12, x13
        assert_eq!(regs[10], 8);

        // CSSC 2-source SMAX / UMAX / SMIN / UMIN (including real Fold4 umin 0x9ad3_6d08)
        regs[8] = 100;
        regs[19] = 50;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9ad3_6d08)); // umin x8, x8, x19
        assert_eq!(regs[8], 50);
        regs[1] = (-5i64) as u64;
        regs[2] = 3;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9ac2_6020)); // smax x0, x1, x2
        assert_eq!(regs[0], 3);
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9ac2_6420)); // umax x0, x1, x2
        assert_eq!(regs[0], (-5i64) as u64);
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x9ac2_6820)); // smin x0, x1, x2
        assert_eq!(regs[0], (-5i64) as u64);
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x1ac2_6020)); // smax w0, w1, w2
        assert_eq!(regs[0], 3);

        // CSSC immediate (signed simm8 for SMAX/SMIN, unsigned uimm8 for UMAX/UMIN)
        regs[1] = (-10i64) as u64;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x91c3_fc20)); // smax x0, x1, #-1
        assert_eq!(regs[0], (-1i64) as u64);
        regs[1] = 10;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x91cb_fc20)); // smin x0, x1, #-1
        assert_eq!(regs[0], (-1i64) as u64);
        regs[1] = 0xffff_ff00u64;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x11c2_0020)); // smax w0, w1, #-128
        assert_eq!(regs[0], ((-128i32) as u32) as u64);
        regs[8] = 1;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x11c4_0908)); // umax w8, w8, #2
        assert_eq!(regs[8], 2);

        // CSSC 1-source CTZ / CNT / ABS (wrapping_abs on MIN)
        regs[1] = 0x1_0000_0000;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x5ac0_1820)); // ctz w0, w1
        assert_eq!(regs[0], 32);
        regs[1] = 0;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0xdac0_1820)); // ctz x0, x1
        assert_eq!(regs[0], 64);
        regs[1] = 0x1_0000_000f;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x5ac0_1c20)); // cnt w0, w1
        assert_eq!(regs[0], 4);
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0xdac0_1c20)); // cnt x0, x1
        assert_eq!(regs[0], 5);
        regs[1] = 0x8000_0000;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0x5ac0_2020)); // abs w0, w1 (i32::MIN)
        assert_eq!(regs[0], 0x8000_0000);
        regs[1] = i64::MIN as u64;
        assert!(emulate_v95(&mut regs, &mut sp, &mut pc, 0xdac0_2020)); // abs x0, x1 (i64::MIN)
        assert_eq!(regs[0], i64::MIN as u64);

        // EL0 sysregs, native ARMv8.3 retaa/retab, and ordinary instructions are not swallowed.
        for insn in [0xd538_e100, 0xd518_e100, 0xd65f_0bff, 0xd65f_0fff, 0xd503_201f, 0x8b00_0000] {
            assert!(!emulate_v95(&mut regs, &mut sp, &mut pc, insn), "insn {insn:#010x} must not match");
            assert_eq!(emulate_v95_kind(&mut regs, &mut sp, &mut pc, insn), V95_NONE);
        }
        assert_eq!(emulate_v95_kind(&mut regs, &mut sp, &mut pc, 0xdac1_a7fe), V95_PAUTH);
        assert_eq!(emulate_v95_kind(&mut regs, &mut sp, &mut pc, 0x9a08_2f1a), V95_CPA);
        assert_eq!(emulate_v95_kind(&mut regs, &mut sp, &mut pc, 0x9ad3_6d08), V95_CSSC);
    }

    #[test]
    fn emit_v95_cssc_stub_user_covers_all_forms_redzone_and_range() {
        let stub_pc = 0x1_c3d8_0000u64;
        let ret_pc = 0x1_c3d9_0004u64;
        let mut out = [0u32; 24];

        // 1. All 5 CSSC forms emit non-zero length <= 24 ending with B ret_pc.
        for insn in [
            0x9ad3_6d08u32, // umin x8, x8, x19
            0x1ac2_6020u32, // smax w0, w1, w2
            0x91c3_fc20u32, // smax x0, x1, #-1
            0x11c4_0908u32, // umax w8, w8, #2
            0x5ac0_1820u32, // ctz w0, w1
            0xdac0_1820u32, // ctz x0, x1
            0x5ac0_2020u32, // abs w0, w1
            0xdac0_23e0u32, // abs x0, xzr
            0x5ac0_1c21u32, // cnt w1, w1
            0xdac0_1c20u32, // cnt x0, x1
        ] {
            let n = emit_v95_cssc_stub_user(insn, stub_pc, ret_pc, &mut out);
            assert!((3..=24).contains(&n), "len={n} for {insn:#010x}");
            let tail_pc = stub_pc + ((n as u64) - 1) * 4;
            assert_eq!(out[n - 1], enc_b_pc(tail_pc, ret_pc).unwrap());
        }

        // 2. Non-CTZ stubs drop SP by 144 (past 128-byte Darwin red zone) and restore by 144 before B ret_pc.
        let n_umin = emit_v95_cssc_stub_user(0x9ad3_6d08, stub_pc, ret_pc, &mut out);
        assert_eq!(out[0], 0xd102_43ff); // sub sp, sp, #144
        assert_eq!(out[n_umin - 2], 0x9102_43ff); // add sp, sp, #144

        // 3. Negative immediate uses MOVN; positive uses MOVZ.
        let n_neg = emit_v95_cssc_stub_user(0x11c2_0020, stub_pc, ret_pc, &mut out);
        assert!(out[..n_neg].iter().any(|&w| (w & 0x7f80_0000) == 0x1280_0000));
        let n_pos = emit_v95_cssc_stub_user(0x11c4_0908, stub_pc, ret_pc, &mut out);
        assert!(out[..n_pos].iter().any(|&w| (w & 0x7f80_0000) == 0x5280_0000));

        // 4. CTZ uses 3 words (rbit, clz, b) with no stack adjustment.
        let n_ctz = emit_v95_cssc_stub_user(0x5ac0_1820, stub_pc, ret_pc, &mut out);
        assert_eq!(n_ctz, 3);
        assert_eq!(out[0], 0x5ac0_0020);
        assert_eq!(out[1], 0x5ac0_1000);

        // 5. Rd == 31 (XZR/WZR) emits 1-word B ret_pc; rd == rn CNT works cleanly.
        assert_eq!(emit_v95_cssc_stub_user(0x9ad3_6d1f, stub_pc, ret_pc, &mut out), 1);
        assert_eq!(out[0], enc_b_pc(stub_pc, ret_pc).unwrap());
        let n_cnt = emit_v95_cssc_stub_user(0xdac0_1d29, stub_pc, ret_pc, &mut out); // cnt x9, x9
        assert!(n_cnt > 8);

        // 6. Out-of-range ret_pc (> +-128 MiB) and non-CSSC insns return 0.
        assert_eq!(emit_v95_cssc_stub_user(0x9ad3_6d08, stub_pc, stub_pc + (130 << 20), &mut out), 0);
        assert_eq!(emit_v95_cssc_stub_user(0xd503_201f, stub_pc, ret_pc, &mut out), 0);
    }
}
