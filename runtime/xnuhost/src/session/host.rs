// SPDX-License-Identifier: MIT
//! main.c's host facts (the page size, the user address space, the counter, pointer authentication) and the selftest.

use xh_core::logi;
#[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
use xnuhost_abi::XH_FEATURE_PAC_KEYS_OFF;
use xnuhost_abi::{XH_ABI_VERSION, XH_FEATURE_PAC};

use crate::config::Config;
use crate::{cpu, hostcalls, mem, task};

#[cfg(target_arch = "aarch64")]
mod pac {
    use std::arch::asm;

    /// pacia1716: a NOP without PAC.
    pub fn sign(value: u64) -> u64 {
        let mut x17 = value;
        // SAFETY: hint #8 (pacia1716) only changes x17, from x17 and x16; no memory.
        unsafe { asm!("hint #8", inout("x17") x17, in("x16") 0x1234u64, options(nomem, nostack, preserves_flags)) };
        x17
    }

    const PROBE: u64 = 0x0000_0012_3456_7000;

    /// One key set for the kernel and every task: a pointer signed here must come out the same in a forked child (it
    /// would not after an exec, which is why nothing in the tree of xnuhost execs).
    pub fn shared_by_fork() -> bool {
        let mut fds = [0i32; 2];
        // SAFETY: pipe fills the two descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return false;
        }
        let mine = sign(PROBE);
        // SAFETY: the child does only async-signal-safe work (a signature, a write, _exit).
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            let v = sign(PROBE);
            // SAFETY: 8 bytes from v to the pipe, then the child ends without running anything of the parent's.
            unsafe {
                libc::write(fds[1], &v as *const u64 as *const libc::c_void, 8);
                libc::_exit(0);
            }
        }
        let mut theirs = 0u64;
        // SAFETY: closing our write end; reading 8 bytes into theirs; reaping the child.
        let ok = unsafe {
            libc::close(fds[1]);
            let ok =
                pid > 0 && libc::read(fds[0], &mut theirs as *mut u64 as *mut libc::c_void, 8) == 8 && theirs == mine;
            libc::close(fds[0]);
            if pid > 0 {
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            ok
        };
        // Signing must also do something. One signature can be all zero bits by chance (1 in 128 with the 7 signature
        // bits of a 47-bit address space), so several values are tried.
        let signs = (0..16u64).any(|i| sign(PROBE + (i << 12)) != PROBE + (i << 12));
        ok && signs
    }

    /// The same must hold for xnuhost's own threads: the kernel's code runs on the vCPU threads and signs pointers that
    /// every other vCPU and every task authenticates. Linux copies the keys to a new thread, but bionic's pthread start
    /// resets the thread's APIA key (prctl PR_PAC_RESET_KEYS) for programs whose target SDK is 31 or later, which a
    /// static binary is by default. The session lowers the target SDK first; this checks that it worked.
    pub fn shared_by_threads() -> bool {
        std::thread::spawn(|| sign(PROBE)).join().is_ok_and(|theirs| theirs == sign(PROBE))
    }
}

#[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
mod v95_probe {
    use std::arch::asm;
    use std::sync::atomic::{compiler_fence, AtomicBool, Ordering};

    #[repr(C)]
    struct ProbeStackT {
        ss_sp: *mut libc::c_void,
        ss_flags: i32,
        ss_size: usize,
    }

    #[repr(C, align(16))]
    struct ProbeSigContext {
        fault_address: u64,
        regs: [u64; 31],
        sp: u64,
        pc: u64,
        pstate: u64,
    }

    #[repr(C)]
    struct ProbeUContext {
        uc_flags: u64,
        uc_link: *mut ProbeUContext,
        uc_stack: ProbeStackT,
        uc_sigmask: u64,
        unused: [u8; 1024 / 8 - 8],
        uc_mcontext: ProbeSigContext,
    }

    const _: () = assert!(std::mem::offset_of!(ProbeUContext, uc_mcontext) == 176);
    const _: () = assert!(std::mem::offset_of!(ProbeSigContext, pc) == 264);

    static PROBE_TRAPPED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_sigill(_signo: i32, _info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        PROBE_TRAPPED.store(true, Ordering::Release);
        if !uctx.is_null() {
            // SAFETY: kernel delivers Linux AArch64 ucontext_t matching `ProbeUContext` offsets checked above.
            let uc = unsafe { &mut *(uctx as *mut ProbeUContext) };
            uc.uc_mcontext.pc = uc.uc_mcontext.pc.wrapping_add(4);
        }
    }

    /// Probes host ARMv9.4/9.5 ISA extensions (`FEAT_PAuth_LR`, `FEAT_CPA`, `FEAT_CSSC`) in a throwaway forked child.
    pub fn probe_v95_features() -> (bool, bool, bool) {
        let mut fds = [0i32; 2];
        // SAFETY: pipe creates two valid descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return (false, false, false);
        }
        // SAFETY: child only installs a local SIGILL handler, runs three 4-byte probes, writes 1 byte, and `_exit`s.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: forked child runs only async-signal-safe syscalls/asm probes, writes 1 byte, and calls `_exit`.
            unsafe {
                libc::close(fds[0]);
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = on_sigill as *const () as usize;
                sa.sa_flags = libc::SA_SIGINFO | libc::SA_NODEFER;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(libc::SIGILL, &sa, std::ptr::null_mut());

                PROBE_TRAPPED.store(false, Ordering::SeqCst);
                compiler_fence(Ordering::SeqCst);
                asm!(
                    "mov x9, x30",
                    ".inst 0xdac1a7fe", // pacibsppc
                    ".inst 0xf3a0003f", // autibsppc #1
                    "mov x30, x9",
                    out("x9") _,
                    options(nomem, nostack, preserves_flags)
                );
                compiler_fence(Ordering::SeqCst);
                let has_pauth_lr = !PROBE_TRAPPED.load(Ordering::Acquire);

                PROBE_TRAPPED.store(false, Ordering::SeqCst);
                compiler_fence(Ordering::SeqCst);
                asm!(
                    "mov x9, #0",
                    ".inst 0x9a1f2129", // addpt x9, x9, xzr
                    out("x9") _,
                    options(nomem, nostack, preserves_flags)
                );
                compiler_fence(Ordering::SeqCst);
                let has_cpa = !PROBE_TRAPPED.load(Ordering::Acquire);

                PROBE_TRAPPED.store(false, Ordering::SeqCst);
                compiler_fence(Ordering::SeqCst);
                asm!(
                    "mov w9, #0",
                    ".inst 0x1ac96129", // smax w9, w9, w9
                    out("w9") _,
                    options(nomem, nostack, preserves_flags)
                );
                compiler_fence(Ordering::SeqCst);
                let has_cssc = !PROBE_TRAPPED.load(Ordering::Acquire);

                let byte: u8 = u8::from(has_pauth_lr) | (u8::from(has_cpa) << 1) | (u8::from(has_cssc) << 2);
                libc::write(fds[1], &byte as *const u8 as *const libc::c_void, 1);
                libc::close(fds[1]);
                libc::_exit(0);
            }
        }
        let mut byte = 0u8;
        // SAFETY: reads 1 byte from pipe write end closed in parent and reaps the forked probe child.
        let ok = unsafe {
            libc::close(fds[1]);
            let n = pid > 0 && libc::read(fds[0], &mut byte as *mut u8 as *mut libc::c_void, 1) == 1;
            libc::close(fds[0]);
            if pid > 0 {
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
            n
        };
        if !ok {
            return (false, false, false);
        }
        ((byte & 1) != 0, (byte & 2) != 0, (byte & 4) != 0)
    }
}

/// The top of the user address space: the largest of the usual sizes with a free page just below it.
#[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
fn user_va_bits() -> u32 {
    for bits in [52u32, 48, 47, 42, 39, 36] {
        let want = ((1u64 << bits) - 0x1000_0000) as *mut libc::c_void;
        // SAFETY: a PROT_NONE probe mapping that may not replace anything; unmapped at once.
        let p = unsafe {
            libc::mmap(
                want,
                4096,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | crate::mem::MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p != libc::MAP_FAILED {
            // SAFETY: the page just mapped.
            unsafe { libc::munmap(p, 4096) };
            if p == want {
                return bits;
            }
        }
    }
    0
}

/// main.c's host_facts: what the hosted kernel is told of this host (XhInfo), and its line.
pub fn host_facts() {
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    {
        const HWCAP_PACA: u64 = 1 << 30;
        const PR_PAC_SET_ENABLED_KEYS: i32 = 60;
        let va_bits = user_va_bits();
        // SAFETY: getauxval has no preconditions.
        let paca = unsafe { libc::getauxval(libc::AT_HWCAP) } & HWCAP_PACA != 0;
        let by_fork = paca && pac::shared_by_fork();
        let by_thread = paca && pac::shared_by_threads();
        // SAFETY: a no-op call (no keys named): it only asks whether per-thread key control exists.
        let keys_off = unsafe { libc::prctl(PR_PAC_SET_ENABLED_KEYS, 0, 0, 0, 0) } == 0;
        hostcalls::update_info(|i| {
            i.abi = XH_ABI_VERSION;
            i.host_page_size = xh_core::sys::page_size() as u32;
            i.user_va_bits = va_bits;
            i.timebase_hz = cpu::counter_hz();
            if by_fork && by_thread {
                i.features |= XH_FEATURE_PAC;
            }
            if keys_off {
                i.features |= XH_FEATURE_PAC_KEYS_OFF;
            }
        });
        let info = hostcalls::info();
        let pac = if !paca {
            "no"
        } else if info.features & XH_FEATURE_PAC != 0 {
            "yes, keys shared across fork and threads"
        } else if !by_fork {
            "present but keys differ after fork"
        } else {
            "present but keys differ between threads"
        };
        logi!(
            "host: page {}, user VA {} bits, counter {} Hz, PAC {}{}",
            info.host_page_size,
            info.user_va_bits,
            info.timebase_hz,
            pac,
            if keys_off { ", per-thread key control" } else { "" }
        );
        let (has_pauth_lr, has_cpa, has_cssc) = v95_probe::probe_v95_features();
        crate::arm64_emu::set_v95_host_features(has_pauth_lr, has_cpa, has_cssc);
        let yn = |b: bool| if b { "yes" } else { "no" };
        logi!("host: ARMv9.5 features: PAuth_LR {}, CPA {}, CSSC {}", yn(has_pauth_lr), yn(has_cpa), yn(has_cssc));
    }
    #[cfg(not(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android"))))]
    {
        hostcalls::update_info(|i| {
            i.abi = XH_ABI_VERSION;
            i.host_page_size = xh_core::sys::page_size() as u32;
            i.timebase_hz = cpu::counter_hz();
        });
        logi!("host: not AArch64 Linux: the kernel cannot be entered here");
    }
}

/// --selftest: what must hold on a phone before anything else is worth trying. The process's exit code: 0 or 1.
pub fn selftest(config: &Config) -> i32 {
    let info = hostcalls::info();
    let has_hw_pac = info.features & XH_FEATURE_PAC != 0;
    let pac_ok = has_hw_pac || crate::arm64_emu::resolve_active(config.non_pac_emu, has_hw_pac);
    if !has_hw_pac && pac_ok {
        logi!(
            "selftest: PAC: none in hardware; software SIGILL emulation active (non-pac-emu={})",
            config.non_pac_emu.as_str()
        );
    }
    let mut ok = info.host_page_size <= 16384 && info.user_va_bits >= 39 && pac_ok;
    let mapped = (|| -> std::io::Result<()> {
        let file = std::fs::File::from(xh_core::fd::memfd(c"xnuhost-selftest", 0)?);
        file.set_len(16384)?;
        // SAFETY: a new shared mapping of our memfd, kept to the exit.
        let x = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                16384,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        if x == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    let error = match &mapped {
        Ok(()) => "yes".to_owned(),
        Err(e) => xh_core::sys::error_text(e),
    };
    logi!("selftest: executable shared memfd mapping: {}", error);
    mem::map_limit();
    ok = ok && mapped.is_ok();
    if mem::create(64 << 20).is_ok() && task::init(config).is_ok() {
        logi!(
            "selftest: task factory: started; system-call trapping (seccomp): {}",
            if task::seccomp() { "yes" } else { "NO" }
        );
        ok = ok && task::seccomp();
        task::shutdown();
    } else {
        ok = false;
    }
    logi!(
        "selftest: {}",
        if ok { "this host can run xnuhost" } else { "this host lacks something xnuhost needs (see above)" }
    );
    if ok {
        0
    } else {
        1
    }
}
