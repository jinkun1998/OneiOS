// SPDX-License-Identifier: MIT
//! Port of mem.c. Guest RAM: one memfd. xnuhost maps all of it once (the kernel's window, at the address the kernel
//! runs at); each iOS task maps the pages XNU's pmap gives it, at the addresses iOS expects, from the same memfd.
//! Shared memory between tasks is therefore two mappings of one offset.
//!
//! The state (`g_mem`) is set once at the start and read everywhere (signal handlers included): atomics, read with
//! [`state`].

use std::os::fd::IntoRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering::Relaxed};
use xh_core::sys::{errno, strerror};
use xh_core::{loge, logi};
use xnuhost_abi::{XH_PROT_EXEC, XH_PROT_READ, XH_PROT_WRITE};

/// The memfd's first byte is physical address fd_phys = phys - head, head = phys mod 2 MiB (fix-ram-hugepages,
/// 2026-11-15): file offsets and addresses are then congruent modulo 2 MiB, which a 2 MiB host page needs to be
/// mapped with one entry. The memfd is HEAD_ROOM longer than the RAM for it; the head is mapped, never guest RAM.
pub const HEAD_ROOM: u64 = 2 << 20;

/// Chunk size shift (`4 MiB`) when guest RAM is allocated in chunks from `/dev/dma_heap/system`.
pub const DMA_HEAP_CHUNK_SHIFT: u32 = 22;

/// A set-up step failed (the RAM, the apertures, the vCPUs, the task factory, the prefault's thread); what went wrong
/// is in the log already.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupFailed;

impl std::fmt::Display for SetupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("set-up failed (the log says why)")
    }
}

impl std::error::Error for SetupFailed {}

/// Fixed 2 MiB shared trampoline pool mapped immediately below `dyld_shared_cache` for user `v95` CSSC lowering
/// (`unslid 0x17fe00000..0x180000000`) when the host CPU lacks `FEAT_CSSC`.
pub const USER_CSSC_POOL_SIZE: u64 = 2 << 20;
/// Fixed 48 MiB (12,288 lazily-backed 4 KiB pages) copy-on-patch shadow code pool in `ram_fd` right after
/// [`USER_CSSC_POOL_SIZE`], keeping XNU's guest physical text pages untouched when lowering user `v95` CSSC sites.
pub const USER_CSSC_SHADOW_SIZE: u64 = 48 << 20;
/// Per-subcache `256 KiB` `v95` CSSC trampoline band pool size mapped immediately below 4 MiB-aligned split TEXT
/// subcaches (`[T - 0x40000, T)`).
pub const USER_CSSC_BAND_POOL_SIZE: u64 = 256 << 10;
/// Maximum number of per-subcache `256 KiB` trampoline band pools (`48 x 256 KiB = 12 MiB` sparse memfd).
pub const USER_CSSC_MAX_BAND_POOLS: usize = 48;
/// Total sparse memfd region reserved right after [`USER_CSSC_SHADOW_SIZE`] for per-subcache `v95` CSSC band pools.
pub const USER_CSSC_BAND_POOLS_SIZE: u64 = (USER_CSSC_MAX_BAND_POOLS as u64) * USER_CSSC_BAND_POOL_SIZE;
/// Fixed sparse size of the separate `cssc_fd` memfd when guest RAM uses `/dev/dma_heap/system`.
const USER_CSSC_SEPARATE_FD_SIZE: u64 = 68 << 20;

/// How the guest's physical RAM file descriptor was allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamBackingKind {
    Memfd,
    DmaHeap,
}

/// `xh_mem`, as one copy of its fields.
#[derive(Debug, Clone, Copy)]
pub struct Mem {
    /// memfd or first contiguous dma-buf fd of the RAM
    pub fd: i32,
    /// log2 of chunk size when backed by chunked dma-heap (`0` for a single fd)
    pub chunk_shift: u32,
    /// number of contiguous chunk fds `[fd, fd + chunk_count)` (`1` for a single fd)
    pub chunk_count: u32,
    /// separate sparse memfd for v95 CSSC trampoline/shadow/band pools when RAM is backed by dma-heap (-1 otherwise)
    pub cssc_fd: i32,
    /// true when `fd` was allocated from `/dev/dma_heap/system` (already pinned, non-swappable, non-growable)
    pub is_dma_heap: bool,
    /// where the window is mapped in xnuhost (= what the kernel sees)
    pub host: *mut u8,
    pub phys: u64,
    pub size: u64,
    /// PROT_NONE reservation for the board's devices
    pub io_host: *mut u8,
    pub io_phys: u64,
    pub io_size: u64,
    /// reservation for the kernel's own mappings
    pub kva: u64,
    pub kva_size: u64,
    pub fd_phys: u64,
    pub head: u64,
    /// the window is mapped with MADV_HUGEPAGE (huge_choose said shmem THP)
    pub huge: bool,
    /// shared RWX mapping in xnuhost of the 2 MiB pre-DSC `v95` CSSC trampoline pool (`null` when unused)
    pub user_cssc_pool_host: *mut u8,
    /// offset in `fd` of the 2 MiB `v95` CSSC trampoline pool (`0` when unused)
    pub user_cssc_pool_off: u64,
}

impl Mem {
    /// True when guest RAM spans multiple contiguous chunk descriptors.
    pub fn is_chunked(&self) -> bool {
        self.chunk_shift != 0 && self.chunk_count > 1
    }

    /// Size in bytes of each dma-heap chunk, or `0` when unchunked (`chunk_shift == 0`).
    pub fn chunk_size(&self) -> u64 {
        if self.chunk_shift != 0 && self.chunk_shift < 64 {
            1u64 << self.chunk_shift
        } else {
            0
        }
    }

    /// File descriptor for chunk `idx`, or `None` if out of range or `fd < 0`.
    pub fn chunk_fd(&self, idx: u32) -> Option<i32> {
        (idx < self.chunk_count && self.fd >= 0).then(|| self.fd + idx as i32)
    }
}

struct MemCell {
    fd: AtomicI32,
    chunk_shift: AtomicU32,
    chunk_count: AtomicU32,
    cssc_fd: AtomicI32,
    is_dma_heap: AtomicBool,
    host: AtomicU64,
    phys: AtomicU64,
    size: AtomicU64,
    io_host: AtomicU64,
    io_phys: AtomicU64,
    io_size: AtomicU64,
    kva: AtomicU64,
    kva_size: AtomicU64,
    fd_phys: AtomicU64,
    head: AtomicU64,
    huge: AtomicBool,
    user_cssc_pool_host: AtomicU64,
    user_cssc_pool_off: AtomicU64,
}

static MEM: MemCell = MemCell {
    fd: AtomicI32::new(-1),
    chunk_shift: AtomicU32::new(0),
    chunk_count: AtomicU32::new(1),
    cssc_fd: AtomicI32::new(-1),
    is_dma_heap: AtomicBool::new(false),
    host: AtomicU64::new(0),
    phys: AtomicU64::new(0),
    size: AtomicU64::new(0),
    io_host: AtomicU64::new(0),
    io_phys: AtomicU64::new(0),
    io_size: AtomicU64::new(0),
    kva: AtomicU64::new(0),
    kva_size: AtomicU64::new(0),
    fd_phys: AtomicU64::new(0),
    head: AtomicU64::new(0),
    huge: AtomicBool::new(false),
    user_cssc_pool_host: AtomicU64::new(0),
    user_cssc_pool_off: AtomicU64::new(0),
};

/// The RAM and the apertures as they are now.
pub fn state() -> Mem {
    let m = &MEM;
    Mem {
        fd: m.fd.load(Relaxed),
        chunk_shift: m.chunk_shift.load(Relaxed),
        chunk_count: m.chunk_count.load(Relaxed),
        cssc_fd: m.cssc_fd.load(Relaxed),
        is_dma_heap: m.is_dma_heap.load(Relaxed),
        host: m.host.load(Relaxed) as usize as *mut u8,
        phys: m.phys.load(Relaxed),
        size: m.size.load(Relaxed),
        io_host: m.io_host.load(Relaxed) as usize as *mut u8,
        io_phys: m.io_phys.load(Relaxed),
        io_size: m.io_size.load(Relaxed),
        kva: m.kva.load(Relaxed),
        kva_size: m.kva_size.load(Relaxed),
        fd_phys: m.fd_phys.load(Relaxed),
        head: m.head.load(Relaxed),
        huge: m.huge.load(Relaxed),
        user_cssc_pool_host: m.user_cssc_pool_host.load(Relaxed) as usize as *mut u8,
        user_cssc_pool_off: m.user_cssc_pool_off.load(Relaxed),
    }
}

/// Host pointer for guest physical [pa, pa+len), None if not inside RAM (`xh_ram`; the devices' RAM hook).
#[inline]
pub fn ram(pa: u64, len: u64) -> Option<NonNull<u8>> {
    let (host, phys, size) = (MEM.host.load(Relaxed), MEM.phys.load(Relaxed), MEM.size.load(Relaxed));
    if host == 0 || pa < phys || pa - phys > size || len > size - (pa - phys) {
        return None;
    }
    NonNull::new((host + (pa - phys)) as usize as *mut u8)
}

// Where the window goes in xnuhost's address space. Below every address a 39-bit kernel hands out by itself
// (libraries and stacks sit near the top), above the iOS shared region's addresses so a kernel pointer never looks
// like a user one.
const RAM_HINT: u64 = 0x20_0000_0000; // 128 GiB
const IO_HINT: u64 = 0x1f_0000_0000;
/// The RAM window and the kernel's own range share 0x20_0000_0000 .. 0x3c_0000_0000.
const KVA_TOP: u64 = 0x3c_0000_0000;
/// Linux 4.17 (not in every libc crate target, Android's included).
pub(crate) const MAP_FIXED_NOREPLACE: i32 = 0x10_0000;

/// Raises `RLIMIT_NOFILE` soft limit up to `min_soft.max(16384)` (raising hard limit too if permitted, otherwise
/// clamping `rlim_cur` to `rlim_max`).
fn raise_nofile(min_soft: u64) {
    let want = min_soft.max(16384);
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: reads this process's RLIMIT_NOFILE into our stack struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 || lim.rlim_cur >= want {
        return;
    }
    let old_cur = lim.rlim_cur;
    let old_max = lim.rlim_max;
    if lim.rlim_max < want {
        let raised = libc::rlimit { rlim_cur: want, rlim_max: want };
        // SAFETY: updates RLIMIT_NOFILE for this process (succeeds when privileged).
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            logi!("memory: raised RLIMIT_NOFILE soft {} -> {}, hard {} -> {}", old_cur, want, old_max, want);
            return;
        }
    }
    let clamped = want.min(lim.rlim_max);
    if clamped > old_cur {
        let next = libc::rlimit { rlim_cur: clamped, rlim_max: lim.rlim_max };
        // SAFETY: raises RLIMIT_NOFILE soft limit within the current hard limit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &next) } == 0 {
            logi!("memory: raised RLIMIT_NOFILE soft {} -> {} (hard {})", old_cur, clamped, lim.rlim_max);
        }
    }
}

fn close_fds(base: i32, count: u32) {
    for j in 0..count {
        // SAFETY: closes descriptors `[base, base + count)` owned by us on failure rollback.
        unsafe { libc::close(base + j as i32) };
    }
}

/// Allocates `total` bytes from `/dev/dma_heap/system` in `1 << chunk_shift` chunks installed into a contiguous fd
/// range `[base, base + chunk_count)` without `O_CLOEXEC` (so the task factory inherits them), and verifies shared
/// `PROT_READ | PROT_WRITE | PROT_EXEC` `mmap` works on the first chunk.
fn alloc_dma_heap_chunks(total: u64, chunk_shift: u32) -> Result<(i32, u32), String> {
    #[repr(C)]
    struct DmaHeapAllocationData {
        len: u64,
        fd: u32,
        fd_flags: u32,
        heap_flags: u64,
    }
    const DMA_HEAP_IOCTL_ALLOC: u32 = xh_core::ioctl::iowr(b'H', 0, std::mem::size_of::<DmaHeapAllocationData>());

    if chunk_shift == 0 || chunk_shift >= 63 {
        return Err(format!("invalid dma-heap chunk_shift {chunk_shift}"));
    }
    let chunk_size = 1u64 << chunk_shift;
    let count_u64 = total.div_ceil(chunk_size);
    if count_u64 == 0 || count_u64 > (i32::MAX - 16384) as u64 {
        return Err(format!("invalid dma-heap chunk count {count_u64} for {} MiB", total >> 20));
    }
    let chunk_count = count_u64 as u32;

    raise_nofile(u64::from(chunk_count) + 4096);

    let heap = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/dev/dma_heap/system")
        .map_err(|e| format!("/dev/dma_heap/system: {}", xh_core::sys::error_text(&e)))?;

    let base = (512i32..=16384)
        .step_by(256)
        .find(|&cand| {
            (cand..cand + chunk_count as i32).all(|fd| {
                // SAFETY: probes whether `fd` is currently unused via `F_GETFD`; no side effects.
                (unsafe { libc::fcntl(fd, libc::F_GETFD) }) == -1 && errno() == libc::EBADF
            })
        })
        .ok_or_else(|| format!("no contiguous block of {chunk_count} free fds in 512..=16384"))?;

    for i in 0..chunk_count {
        let mut alloc = DmaHeapAllocationData { len: chunk_size, fd: 0, fd_flags: libc::O_RDWR as u32, heap_flags: 0 };
        // SAFETY: `DMA_HEAP_IOCTL_ALLOC` writes `alloc.fd` on success for our open heap descriptor.
        if let Err(e) = unsafe {
            xh_core::ioctl::ioctl(std::os::fd::AsRawFd::as_raw_fd(&heap), DMA_HEAP_IOCTL_ALLOC, &mut alloc)
        } {
            close_fds(base, i);
            return Err(format!(
                "DMA_HEAP_IOCTL_ALLOC(chunk {i}/{chunk_count}, {} MiB): {}",
                chunk_size >> 20,
                xh_core::sys::error_text(&e)
            ));
        }
        let Ok(tmp_fd) = i32::try_from(alloc.fd) else {
            close_fds(base, i);
            return Err(format!("DMA_HEAP_IOCTL_ALLOC(chunk {i}/{chunk_count}) returned invalid fd {}", alloc.fd));
        };
        let target = base + i as i32;
        if tmp_fd != target {
            // SAFETY: `tmp_fd` is our newly allocated dma-buf fd and `target` was verified unused.
            let rc = unsafe { libc::dup2(tmp_fd, target) };
            let err = errno();
            // SAFETY: `tmp_fd` is always closed after installing (or failing to install) `target`.
            unsafe { libc::close(tmp_fd) };
            if rc < 0 {
                close_fds(base, i);
                return Err(format!(
                    "dup2({tmp_fd}, {target}) for dma-heap chunk {i}/{chunk_count}: {}",
                    strerror(err)
                ));
            }
        } else {
            // Ensure FD_CLOEXEC is cleared even if the dma-heap driver ignores `O_CLOEXEC == 0`.
            // SAFETY: `target` is a valid newly allocated file descriptor owned by us.
            let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(target) };
            if let Err(e) = xh_core::fd::set_cloexec(borrowed, false) {
                close_fds(base, i + 1);
                return Err(format!(
                    "set_cloexec({target}, false) for dma-heap chunk {i}/{chunk_count}: {}",
                    xh_core::sys::error_text(&e)
                ));
            }
        }
        if i == 0 {
            // Verify RWX shared mmap succeeds (required for XNU text and iOS guest pages).
            // SAFETY: maps 1 page of our new dma-buf fd and immediately unmaps it.
            let probe = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    4096,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_SHARED,
                    target,
                    0,
                )
            };
            if probe == libc::MAP_FAILED {
                let err = strerror(errno());
                close_fds(base, 1);
                return Err(format!("dma-heap mmap(RWX) failed: {err}"));
            }
            // SAFETY: `probe` was returned by the `mmap` right above.
            unsafe { libc::munmap(probe, 4096) };
        }
    }
    Ok((base, chunk_count))
}

/// Creates a dedicated sparse `68 MiB` `memfd` (`xnuhost-cssc`, no `CLOEXEC`) for `v95` CSSC pools when guest RAM
/// uses `/dev/dma_heap/system`.
fn create_cssc_memfd() -> Result<i32, String> {
    let cssc = xh_core::fd::memfd(c"xnuhost-cssc", libc::MFD_ALLOW_SEALING)
        .map_err(|e| format!("cssc memfd_create: {}", xh_core::sys::error_text(&e)))?;
    let fd = cssc.into_raw_fd();
    // SAFETY: `fd` is our newly created memfd descriptor.
    if unsafe { libc::ftruncate(fd, USER_CSSC_SEPARATE_FD_SIZE as libc::off_t) } != 0 {
        let err = xh_core::sys::strerror(errno());
        // SAFETY: `fd` is ours to close on failure.
        unsafe { libc::close(fd) };
        return Err(format!("cssc ftruncate: {err}"));
    }
    // SAFETY: `fd` stays open for the process lifetime and is inherited across fork.
    let _ = xh_core::fd::seal_shrink(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) });
    Ok(fd)
}

/// Creates the RAM memfd (before the task factory forks): size + HEAD_ROOM bytes.
pub fn create(size: u64) -> Result<(), SetupFailed> {
    create_with_backing(size, RamBackingKind::Memfd)
}

/// Creates guest RAM (and, when needed on `dma-heap` + non-CSSC hosts, a separate sparse `cssc_fd` memfd)
/// before the task factory forks: `size + HEAD_ROOM` bytes. Falls back cleanly to `memfd` if `dma-heap` fails.
pub fn create_with_backing(size: u64, backing: RamBackingKind) -> Result<(), SetupFailed> {
    if backing == RamBackingKind::DmaHeap {
        if let Some(total) = size.checked_add(HEAD_ROOM) {
            match alloc_dma_heap_chunks(total, DMA_HEAP_CHUNK_SHIFT) {
                Ok((fd_base, chunk_count)) => {
                    let cssc_fd = if !crate::arm64_emu::v95_host_has_cssc() {
                        match create_cssc_memfd() {
                            Ok(cfd) => cfd,
                            Err(why) => {
                                loge!("memory: {why}; falling back to memfd guest RAM");
                                close_fds(fd_base, chunk_count);
                                -1
                            }
                        }
                    } else {
                        -2 // sentinel: CSSC not needed on this host
                    };
                    if cssc_fd != -1 {
                        MEM.fd.store(fd_base, Relaxed);
                        MEM.chunk_shift.store(DMA_HEAP_CHUNK_SHIFT, Relaxed);
                        MEM.chunk_count.store(chunk_count, Relaxed);
                        MEM.cssc_fd.store(if cssc_fd >= 0 { cssc_fd } else { -1 }, Relaxed);
                        MEM.is_dma_heap.store(true, Relaxed);
                        MEM.size.store(size, Relaxed);
                        logi!(
                            "memory: guest RAM backed by /dev/dma_heap/system ({} MiB + 2 MiB head in {chunk_count} x {} MiB chunks, fds {fd_base}..{}, RWX verified{})",
                            size >> 20,
                            (1u64 << DMA_HEAP_CHUNK_SHIFT) >> 20,
                            fd_base + chunk_count as i32,
                            if cssc_fd >= 0 { "; separate 68 MiB cssc_fd" } else { "" }
                        );
                        return Ok(());
                    }
                }
                Err(why) => {
                    logi!("memory: dma-heap guest RAM unavailable ({why}); falling back to memfd");
                }
            }
        }
    }

    // Inherited by the task factory: no CLOEXEC. Sealable, and sealed against shrinking once it has its size: udmabuf,
    // which turns the guest's pages into the dma-bufs the GPU imports (gpu3d), takes no other memfd. HEAD_ROOM more
    // than the RAM: the window starts `head` bytes into the file (map); the rest of that room is never touched.
    let fd = match xh_core::fd::memfd(c"xnuhost-ram", libc::MFD_ALLOW_SEALING) {
        Ok(fd) => fd.into_raw_fd(),
        Err(e) => {
            loge!("memfd_create: {}", xh_core::sys::error_text(&e));
            return Err(SetupFailed);
        }
    };
    // SAFETY: our new descriptor.
    if unsafe { libc::ftruncate(fd, (size + HEAD_ROOM) as libc::off_t) } != 0 {
        loge!("RAM of {} MiB: {}", size >> 20, strerror(errno()));
        // SAFETY: as above.
        unsafe { libc::close(fd) };
        return Err(SetupFailed);
    }
    // SAFETY: our new descriptor, kept raw for the process's life.
    if xh_core::fd::seal_shrink(unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }).is_err() {
        loge!("RAM: no shrink seal ({}): the GPU cannot import guest pages", strerror(errno()));
    }
    MEM.fd.store(fd, Relaxed);
    MEM.chunk_shift.store(0, Relaxed);
    MEM.chunk_count.store(1, Relaxed);
    MEM.cssc_fd.store(-1, Relaxed);
    MEM.is_dma_heap.store(false, Relaxed);
    MEM.size.store(size, Relaxed);
    Ok(())
}

/// Grows the RAM memfd before [`map`] (e.g. when `ram=auto` refreshes after `display::init` once Android finishes
/// stopping). Never shrinks: `F_SEAL_SHRINK` is set at [`create`], and Linux permits growing a shrink-sealed memfd
/// via `ftruncate`.
pub fn grow(new_size: u64) -> Result<(), SetupFailed> {
    if MEM.is_dma_heap.load(Relaxed) {
        logi!(
            "memory: dma-heap RAM stays at {} MiB (dma-buf cannot grow via ftruncate; keeping initial size)",
            MEM.size.load(Relaxed) >> 20
        );
        return Err(SetupFailed);
    }
    if MEM.host.load(Relaxed) != 0 {
        loge!("RAM: cannot grow after mem::map");
        return Err(SetupFailed);
    }
    let fd = MEM.fd.load(Relaxed);
    if fd < 0 {
        loge!("RAM: cannot grow before mem::create");
        return Err(SetupFailed);
    }
    let current = MEM.size.load(Relaxed);
    if new_size <= current {
        return Ok(());
    }
    let Some(total) = new_size.checked_add(HEAD_ROOM).and_then(|v| libc::off_t::try_from(v).ok()) else {
        loge!("RAM grow to {} MiB: size overflow", new_size >> 20);
        return Err(SetupFailed);
    };
    // SAFETY: our RAM memfd descriptor, sealed with F_SEAL_SHRINK only (growing via ftruncate is permitted).
    if unsafe { libc::ftruncate(fd, total) } != 0 {
        loge!("RAM grow to {} MiB: {}", new_size >> 20, strerror(errno()));
        return Err(SetupFailed);
    }
    MEM.size.store(new_size, Relaxed);
    Ok(())
}

/// Maps the window at an address congruent to `low21` modulo 2 MiB; that address is also its physical address
/// (phys == host). The file from offset 0 is mapped at the 2 MiB boundary below it. huge: madvise(MADV_HUGEPAGE) on
/// that mapping (shmem THP, ramfix::huge_choose). Installs the devices' RAM hook.
///
/// The window's physical address IS its address in xnuhost: one number names a byte of RAM for the kernel's pointers,
/// its "physical" addresses (page tables it may still write, DMA addresses in virtqueues, boot_args.physBase) and the
/// offsets tasks map (address - fd_phys). Code that runs before the kernel's MMU switch and computes physical
/// addresses therefore still touches the right bytes. The file is mapped from offset 0 at the 2 MiB boundary below
/// the window (fix-ram-hugepages, 2026-11-15). Before, offset 0 was the window's first byte, at 0x...4000 (the
/// kernel's link base modulo 2 MiB), so no 2 MiB host page could be mapped with one entry anywhere; now address and
/// offset agree modulo 2 MiB and, where shmem THP is on, Linux maps the window in 2 MiB entries.
fn try_window(length: usize, mut try_at: impl FnMut(u64) -> *mut libc::c_void) -> *mut libc::c_void {
    let mut want = RAM_HINT;
    for _ in 0..16 {
        let p = try_at(want);
        if p != libc::MAP_FAILED && p as u64 != want {
            // SAFETY: our mapping or reservation, at the wrong place (an old kernel that ignores MAP_FIXED_NOREPLACE).
            unsafe { libc::munmap(p, length) };
        } else if p != libc::MAP_FAILED {
            return p;
        }
        want += 0x4_0000_0000;
    }
    libc::MAP_FAILED
}

pub fn map(low21: u64, huge: bool, lock_pools: bool) -> Result<(), SetupFailed> {
    let m = state();
    let size = m.size;
    let head = low21 & 0x1f_ffff;
    let length = (head + size) as usize;
    let p = if !m.is_chunked() {
        let p = try_window(length, |want| {
            // SAFETY: a new shared mapping of the RAM memfd where nothing is mapped (MAP_FIXED_NOREPLACE).
            unsafe {
                libc::mmap(
                    want as usize as *mut _,
                    length,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_SHARED | crate::mem::MAP_FIXED_NOREPLACE,
                    m.fd,
                    0,
                )
            }
        });
        if p == libc::MAP_FAILED {
            loge!("cannot map {} MiB of RAM executable: {}", size >> 20, strerror(errno()));
            return Err(SetupFailed);
        }
        p
    } else {
        let p = try_window(length, |want| reserve(want, length as u64, true));
        if p == libc::MAP_FAILED {
            loge!("cannot reserve {} MiB of RAM window: {}", size >> 20, strerror(errno()));
            return Err(SetupFailed);
        }
        let chunk_size = m.chunk_size();
        for i in 0..m.chunk_count {
            let off = (i as u64) << m.chunk_shift;
            if off >= length as u64 {
                break;
            }
            let len = chunk_size.min(length as u64 - off) as usize;
            let Some(fd) = m.chunk_fd(i) else {
                // SAFETY: `p..p+length` is our reservation and any chunks mapped into it so far.
                unsafe { libc::munmap(p, length) };
                loge!("cannot map dma-heap chunk {i}/{}: invalid fd", m.chunk_count);
                return Err(SetupFailed);
            };
            // SAFETY: `p` is our reserved `[want, want + length)` window; `MAP_FIXED` installs chunk `i` over
            // `[off, off + len)` inside that reservation without overlapping unrelated mappings.
            let seg = unsafe {
                libc::mmap(
                    (p as u64 + off) as usize as *mut _,
                    len,
                    libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                    libc::MAP_SHARED | libc::MAP_FIXED,
                    fd,
                    0,
                )
            };
            if seg == libc::MAP_FAILED {
                let err = strerror(errno());
                // SAFETY: `p..p+length` is our reservation and any chunks mapped into it so far.
                unsafe { libc::munmap(p, length) };
                loge!("cannot map dma-heap chunk {i}/{} ({} MiB) executable: {err}", m.chunk_count, len >> 20);
                return Err(SetupFailed);
            }
        }
        p
    };
    let host = p as u64 + head;
    MEM.host.store(host, Relaxed);
    MEM.phys.store(host, Relaxed);
    MEM.head.store(head, Relaxed);
    MEM.fd_phys.store(host - head, Relaxed);
    // SAFETY: advice on our own mapping.
    unsafe { libc::madvise(p, length, libc::MADV_DONTDUMP) };
    // Before the first touch: shmem gives a 2 MiB folio to the first fault in a 2 MiB range through a mapping with
    // VM_HUGEPAGE (shmem_enabled "advise"), and 4 KiB pages to a range first touched through another mapping (a task's).
    // A process with PR_SET_THP_DISABLE (MMF_DISABLE_THP, inherited across fork and exec from whoever started xnuhost)
    // gets no shmem THP at all, though the madvise below still succeeds: the phone's sessions of 2026-11-23 said
    // `2 MiB host pages: yes` and then `xnuhost maps 0 of 5632 MiB ... with 2 MiB entries`, the prefault taking one
    // minor fault per 4 KiB (+1448977 for 5632 MiB). The flag is this process's own (and its children's): cleared
    // here, nothing global is written. huge_report says what /proc/self/status and the THP counters show.
    let is_dma_heap = MEM.is_dma_heap.load(Relaxed);
    if !is_dma_heap && huge && crate::ramfix::thp_disabled_self() == Some(true) {
        // SAFETY: a prctl on this process's own flag.
        let r = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 0, 0, 0, 0) };
        logi!(
            "memory: this process had transparent huge pages turned off (THP_enabled 0, PR_SET_THP_DISABLE from its parent): {}",
            if r == 0 { "turned on again for xnuhost (prctl)".to_owned() } else { format!("prctl failed: {}", strerror(errno())) }
        );
    }
    // SAFETY: as above.
    let huge_ok = !is_dma_heap && huge && unsafe { libc::madvise(p, length, libc::MADV_HUGEPAGE) } == 0;
    MEM.huge.store(huge_ok, Relaxed);
    if !is_dma_heap && huge && !huge_ok {
        loge!("memory: madvise(MADV_HUGEPAGE) on the RAM: {}: 4 KiB host pages", strerror(errno()));
    }
    xh_core::hooks::install_ram(ram);
    if !crate::arm64_emu::v95_host_has_cssc() {
        let separate_cssc = MEM.cssc_fd.load(Relaxed);
        let (fd, pool_off, need_truncate, label) = if separate_cssc >= 0 {
            (separate_cssc, 0x20_0000u64, false, "cssc_fd")
        } else {
            (MEM.fd.load(Relaxed), (head + size + 0x1f_ffff) & !0x1f_ffff, true, "ram_fd")
        };
        let pool_size = USER_CSSC_POOL_SIZE;
        let shadow_off = pool_off.checked_add(pool_size);
        let shadow_size = USER_CSSC_SHADOW_SIZE;
        let bands_off = shadow_off.and_then(|o| o.checked_add(shadow_size));
        let bands_size = USER_CSSC_BAND_POOLS_SIZE;
        let new_len = bands_off.and_then(|o| o.checked_add(bands_size)).and_then(|v| libc::off_t::try_from(v).ok());
        match (shadow_off, bands_off, new_len) {
            (Some(shadow_off), Some(bands_off), Some(total)) if fd >= 0 => {
                // SAFETY: when sharing `ram_fd`, extend past `bands_off + bands_size`; `cssc_fd` is pre-sized to 68 MiB.
                let grow_ok = !need_truncate || unsafe { libc::ftruncate(fd, total) } == 0;
                if !grow_ok {
                    loge!(
                        "v95: user CSSC pool/shadow/bands ftruncate ({label} +0x{pool_off:x}) failed: {}",
                        strerror(errno())
                    );
                } else {
                    let lock_pool = |ptr: *mut libc::c_void, len: u64| {
                        if lock_pools && crate::ramfix::lock_on_fault(ptr as *const u8, len as usize).is_ok() {
                            ", locked on fault"
                        } else {
                            ""
                        }
                    };
                    // SAFETY: `fd` spans past `pool_off + pool_size`; RWX shared view so `flush_icache_range` (`ic ivau`) in xnuhost never faults on Android.
                    let pool_ptr = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            pool_size as usize,
                            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                            libc::MAP_SHARED,
                            fd,
                            pool_off as libc::off_t,
                        )
                    };
                    if pool_ptr == libc::MAP_FAILED {
                        loge!(
                            "v95: user CSSC trampoline pool mmap ({label} +0x{pool_off:x}) failed: {}",
                            strerror(errno())
                        );
                    } else {
                        // SAFETY: advice on our own valid pool mapping.
                        unsafe { libc::madvise(pool_ptr, pool_size as usize, libc::MADV_DONTDUMP) };
                        let locked = lock_pool(pool_ptr, pool_size);
                        MEM.user_cssc_pool_host.store(pool_ptr as u64, Relaxed);
                        MEM.user_cssc_pool_off.store(pool_off, Relaxed);
                        crate::arm64_emu::init_user_cssc_pool(pool_ptr as u64, pool_size, pool_off);
                        logi!(
                            "v95: user CSSC trampoline pool 2 MiB ({label} +0x{pool_off:x}, unslid 0x17fe00000..0x180000000{locked})"
                        );
                    }
                    // SAFETY: `fd` spans past `shadow_off + shadow_size`; RWX shared view for copy-on-patch shadow code pages (`MADV_DONTDUMP`).
                    let shadow_ptr = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            shadow_size as usize,
                            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                            libc::MAP_SHARED,
                            fd,
                            shadow_off as libc::off_t,
                        )
                    };
                    if shadow_ptr == libc::MAP_FAILED {
                        loge!(
                            "v95: user CSSC shadow pool mmap ({label} +0x{shadow_off:x}) failed: {}",
                            strerror(errno())
                        );
                    } else {
                        // SAFETY: advice on our own valid shadow pool mapping.
                        unsafe { libc::madvise(shadow_ptr, shadow_size as usize, libc::MADV_DONTDUMP) };
                        let locked = lock_pool(shadow_ptr, shadow_size);
                        crate::arm64_emu::init_user_cssc_shadow(shadow_ptr as u64, shadow_size, shadow_off);
                        logi!(
                            "v95: user CSSC shadow pool {} MiB ({label} +0x{shadow_off:x}, {} pages{locked})",
                            shadow_size >> 20,
                            shadow_size / 4096
                        );
                    }
                    // SAFETY: `fd` spans past `bands_off + bands_size`; RWX shared view for per-subcache direct CSSC trampoline band pools (`MADV_DONTDUMP`).
                    let bands_ptr = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            bands_size as usize,
                            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                            libc::MAP_SHARED,
                            fd,
                            bands_off as libc::off_t,
                        )
                    };
                    if bands_ptr == libc::MAP_FAILED {
                        loge!(
                            "v95: user CSSC subcache band pools mmap ({label} +0x{bands_off:x}) failed: {}",
                            strerror(errno())
                        );
                    } else {
                        // SAFETY: advice on our own valid band pools mapping.
                        unsafe { libc::madvise(bands_ptr, bands_size as usize, libc::MADV_DONTDUMP) };
                        let locked = lock_pool(bands_ptr, bands_size);
                        crate::arm64_emu::init_user_cssc_band_pools(bands_ptr as u64, bands_size, bands_off);
                        logi!(
                            "v95: user CSSC subcache band pools {} MiB ({} x {} KiB, {label} +0x{bands_off:x}{locked})",
                            bands_size >> 20,
                            USER_CSSC_MAX_BAND_POOLS,
                            USER_CSSC_BAND_POOL_SIZE >> 10
                        );
                    }
                }
            }
            _ => {
                loge!("v95: user CSSC pools skipped: invalid memfd or size overflow");
            }
        }
    }
    Ok(())
}

fn reserve(at: u64, size: u64, fixed: bool) -> *mut libc::c_void {
    let flags = libc::MAP_PRIVATE
        | libc::MAP_ANONYMOUS
        | libc::MAP_NORESERVE
        | if fixed { crate::mem::MAP_FIXED_NOREPLACE } else { 0 };
    // SAFETY: a new inaccessible reservation; with MAP_FIXED_NOREPLACE never over another mapping.
    unsafe { libc::mmap(at as usize as *mut _, size as usize, libc::PROT_NONE, flags, -1, 0) }
}

/// Reserves the PROT_NONE aperture the board's device windows live in: at their physical addresses when those are
/// free in this process (so a device's physical address is also its pointer), else elsewhere; the io_map host call
/// and xh_info.io_virt say where.
pub fn io(phys: u64, size: u64) -> Result<(), SetupFailed> {
    let mut p = reserve(phys, size, true);
    if p != libc::MAP_FAILED && p as u64 != phys {
        // SAFETY: our reservation, at the wrong place.
        unsafe { libc::munmap(p, size as usize) };
        p = libc::MAP_FAILED;
    }
    if p == libc::MAP_FAILED {
        p = reserve(IO_HINT, size, false);
    }
    if p == libc::MAP_FAILED {
        loge!("cannot reserve the I/O aperture: {}", strerror(errno()));
        return Err(SetupFailed);
    }
    MEM.io_host.store(p as u64, Relaxed);
    MEM.io_phys.store(phys, Relaxed);
    MEM.io_size.store(size, Relaxed);
    Ok(())
}

/// The kernel's own address space outside the window (hostcall.h, kernel_map): reserved, no access.
pub fn kva() -> Result<(), SetupFailed> {
    let base = (MEM.host.load(Relaxed) + MEM.size.load(Relaxed) + 0x3fff_ffff) & !0x3fff_ffff;
    if base >= KVA_TOP {
        loge!("no room for the kernel's address space below 0x{:x}", KVA_TOP);
        return Err(SetupFailed);
    }
    let p = reserve(base, KVA_TOP - base, true);
    if p == libc::MAP_FAILED || p as u64 != base {
        let e = errno();
        if p != libc::MAP_FAILED {
            // SAFETY: our reservation, at the wrong place.
            unsafe { libc::munmap(p, (KVA_TOP - base) as usize) };
        }
        loge!("cannot reserve the kernel's address space at 0x{:x}: {}", base, strerror(e));
        return Err(SetupFailed);
    }
    MEM.kva.store(base, Relaxed);
    MEM.kva_size.store(KVA_TOP - base, Relaxed);
    Ok(())
}

fn page_mask() -> u64 {
    xh_core::sys::page_size() - 1
}

fn in_kva(m: &Mem, va: u64, size: u64) -> bool {
    size != 0 && va >= m.kva && va - m.kva <= m.kva_size && size <= m.kva_size - (va - m.kva)
}

/// kernel_map: RAM pages at kernel virtual addresses inside the reservation. 0 or -errno.
pub fn kernel_map(va: u64, size: u64, prot: u32, phys: u64) -> i64 {
    let m = state();
    if (va | size | phys) & page_mask() != 0 || !in_kva(&m, va, size) || ram(phys, size).is_none() {
        return -(libc::EINVAL as i64);
    }
    let p = [(XH_PROT_READ, libc::PROT_READ), (XH_PROT_WRITE, libc::PROT_WRITE), (XH_PROT_EXEC, libc::PROT_EXEC)]
        .iter()
        .filter(|(x, _)| prot & x != 0)
        .fold(0, |p, (_, l)| p | l);
    if !m.is_chunked() {
        // Populated in the same call: the kernel touches what it maps (a stack, a zone page), and each first touch was a
        // Linux fault of its own on the vCPU (host-overhead, 2026-11-15).
        // SAFETY: replaces pages inside the kernel's own reservation (checked above) with the RAM memfd's.
        let at = unsafe {
            libc::mmap(
                va as usize as *mut _,
                size as usize,
                p,
                libc::MAP_SHARED | libc::MAP_FIXED | libc::MAP_POPULATE,
                m.fd,
                (phys - m.fd_phys) as libc::off_t,
            )
        };
        return if at == libc::MAP_FAILED { -(errno() as i64) } else { 0 };
    }
    let shift = m.chunk_shift;
    let chunk_size = m.chunk_size();
    let mask = chunk_size - 1;
    let mut cur_va = va;
    let mut cur_off = phys - m.fd_phys;
    let mut rem = size;
    while rem > 0 {
        let idx = (cur_off >> shift) as u32;
        let Some(fd) = m.chunk_fd(idx) else {
            if cur_va > va {
                let _ = kernel_unmap(va, cur_va - va);
            }
            return -(libc::EINVAL as i64);
        };
        let in_chunk = cur_off & mask;
        let take = (chunk_size - in_chunk).min(rem);
        // dma-buf mmap (`remap_pfn_range`) populates PTEs immediately, so `MAP_POPULATE` is unnecessary.
        // SAFETY: replaces pages inside `[va, va + size)` (verified inside `kva` and `ram`) chunk-by-chunk.
        let at = unsafe {
            libc::mmap(
                cur_va as usize as *mut _,
                take as usize,
                p,
                libc::MAP_SHARED | libc::MAP_FIXED,
                fd,
                in_chunk as libc::off_t,
            )
        };
        if at == libc::MAP_FAILED {
            let err = -(errno() as i64);
            if cur_va > va {
                let _ = kernel_unmap(va, cur_va - va);
            }
            return err;
        }
        cur_va += take;
        cur_off += take;
        rem -= take;
    }
    0
}

/// kernel_unmap: the range faults again. 0 or -errno.
pub fn kernel_unmap(va: u64, size: u64) -> i64 {
    let m = state();
    if (va | size) & page_mask() != 0 || !in_kva(&m, va, size) {
        return -(libc::EINVAL as i64);
    }
    // SAFETY: replaces pages inside the kernel's own reservation (checked above) with an inaccessible reservation.
    let at = unsafe {
        libc::mmap(
            va as usize as *mut _,
            size as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if at == libc::MAP_FAILED {
        -(errno() as i64)
    } else {
        0
    }
}

/// The kernel's heap and every task's map are page-granular mappings of one memfd: far more areas than Linux's
/// default limit of 65530 per process. Root may raise it.
pub fn map_limit() {
    const PATH: &str = "/proc/sys/vm/max_map_count";
    const WANT: i64 = 1_048_576;
    let have = std::fs::read_to_string(PATH).ok().and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0);
    if have < WANT && std::fs::write(PATH, format!("{WANT}\n")).is_ok() {
        logi!("memory: vm.max_map_count raised from {} to {}", have, WANT);
        return;
    }
    if have < WANT {
        loge!(
            "memory: vm.max_map_count is {} and could not be raised to {} (not root?): the kernel's mappings may run out",
            have,
            WANT
        );
    } else {
        logi!("memory: vm.max_map_count is {}", have);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Puts a test buffer in as the RAM window (host, phys, size) until the guard goes.
    pub(crate) struct Window;

    pub(crate) fn window(host: *mut u8, phys: u64, size: u64) -> Window {
        MEM.host.store(host as u64, Relaxed);
        MEM.phys.store(phys, Relaxed);
        MEM.size.store(size, Relaxed);
        Window
    }

    impl Drop for Window {
        fn drop(&mut self) {
            MEM.host.store(0, Relaxed);
            MEM.phys.store(0, Relaxed);
            MEM.size.store(0, Relaxed);
        }
    }

    #[test]
    fn ram_bounds() {
        let _m = crate::cpu::tests::machine();
        let mut buf = vec![0u8; 0x4000];
        let _w = window(buf.as_mut_ptr(), 0x8000_0000, 0x4000);
        assert_eq!(ram(0x8000_0000, 0x4000).map(|p| p.as_ptr()), Some(buf.as_mut_ptr()));
        assert!(ram(0x8000_3fff, 1).is_some() && ram(0x8000_3fff, 2).is_none());
        assert!(ram(0x7fff_ffff, 1).is_none() && ram(0x8000_4000, 0).is_some() && ram(0x8000_4001, 0).is_none());
    }

    #[test]
    fn grow_sealed_memfd() {
        let _m = crate::cpu::tests::machine();
        let initial = 4 << 20;
        let larger = 8 << 20;
        assert!(create(initial).is_ok());
        let fd = state().fd;
        assert!(fd >= 0 && state().size == initial);
        let file_size = |fd: i32| -> u64 {
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: valid fd and writable stat buffer.
            assert_eq!(unsafe { libc::fstat(fd, st.as_mut_ptr()) }, 0);
            // SAFETY: fstat succeeded.
            unsafe { st.assume_init() }.st_size as u64
        };
        assert_eq!(file_size(fd), initial + HEAD_ROOM);
        // Growing under F_SEAL_SHRINK succeeds and updates both memfd length and MEM.size.
        assert!(grow(larger).is_ok());
        assert_eq!(state().size, larger);
        assert_eq!(file_size(fd), larger + HEAD_ROOM);
        // Never shrinks: smaller or equal target is a no-op.
        assert!(grow(initial).is_ok());
        assert_eq!(state().size, larger);
        assert_eq!(file_size(fd), larger + HEAD_ROOM);
        // Clean up global MEM state for subsequent tests.
        MEM.fd.store(-1, Relaxed);
        MEM.chunk_shift.store(0, Relaxed);
        MEM.chunk_count.store(1, Relaxed);
        MEM.size.store(0, Relaxed);
        // SAFETY: closing our test memfd.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn chunk_helpers_and_state_defaults() {
        let _m = crate::cpu::tests::machine();
        let def = state();
        assert_eq!(def.fd, -1);
        assert_eq!(def.chunk_shift, 0);
        assert_eq!(def.chunk_count, 1);
        assert!(!def.is_chunked());
        assert_eq!(def.chunk_size(), 0);
        assert_eq!(def.chunk_fd(0), None);

        let single_dma = Mem { fd: 512, chunk_shift: DMA_HEAP_CHUNK_SHIFT, chunk_count: 1, ..def };
        assert!(!single_dma.is_chunked());
        assert_eq!(single_dma.chunk_size(), 4 << 20);
        assert_eq!(single_dma.chunk_fd(0), Some(512));
        assert_eq!(single_dma.chunk_fd(1), None);

        let no_fd = Mem { fd: -1, chunk_shift: DMA_HEAP_CHUNK_SHIFT, chunk_count: 4, ..def };
        assert!(no_fd.is_chunked());
        assert_eq!(no_fd.chunk_fd(0), None);

        let chunked = Mem { fd: 512, chunk_shift: DMA_HEAP_CHUNK_SHIFT, chunk_count: 3, ..def };
        assert!(chunked.is_chunked());
        assert_eq!(chunked.chunk_size(), 4 << 20);
        assert_eq!(chunked.chunk_fd(0), Some(512));
        assert_eq!(chunked.chunk_fd(2), Some(514));
        assert_eq!(chunked.chunk_fd(3), None);

        let shift = chunked.chunk_shift;
        let chunk_size = chunked.chunk_size();
        let mask = chunk_size - 1;
        let mut cur_off = 2u64 << 20;
        let mut rem = 8u64 << 20;
        let mut pieces = Vec::new();
        while rem > 0 {
            let idx = (cur_off >> shift) as u32;
            let in_chunk = cur_off & mask;
            let take = (chunk_size - in_chunk).min(rem);
            pieces.push((chunked.chunk_fd(idx), in_chunk, take));
            cur_off += take;
            rem -= take;
        }
        assert_eq!(pieces, vec![(Some(512), 2 << 20, 2 << 20), (Some(513), 0, 4 << 20), (Some(514), 0, 2 << 20)]);
    }
}
