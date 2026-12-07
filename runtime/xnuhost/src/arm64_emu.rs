// SPDX-License-Identifier: MIT
//! ARMv8.0 software `SIGILL` emulation for non-PAC hosts (ARMv8.3 Pointer Authentication in software-no-PAC mode,
//! ARMv8.1 LSE atomics, and ARMv8.3 RCpc `LDAPR`).
//!
//! Inactive (`is_active() == false`) on hosts that provide hardware Pointer Authentication (`XH_FEATURE_PAC`, e.g.
//! Galaxy S24 Ultra / SM8650) under the default `non-pac-emu=auto`, adding zero overhead to the hot path.
//!
//! Instruction encodings follow the Arm Architecture Reference Manual for A-profile (C4.1, C6.2) and the MIT-licensed
//! decoders/semantics in `external/iOSPlus10` (`tools/op10tool/src/a64.rs` and `2960-laurel-lse-emulation.patch`):
//! - PAC stripping uses a canonical 48-bit VA layout (bit 55 = 0 zero-extends bits 63:48; bit 55 = 1 sign-extends
//!   bits 63:48).
//! - EL0 LSE and `LDAPR` apply TBI0 (top-byte ignore, bits 63:56 cleared while preserving bit 55 so upper-half
//!   addresses remain out of bounds), check natural alignment before accessing memory, and leave all registers and PC
//!   untouched on fault.

#[path = "arm64_emu_a13.rs"]
pub mod a13;
#[path = "arm64_emu_table.rs"]
pub mod table;

use crate::config::NonPacEmu;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static PAC_COUNT: AtomicU64 = AtomicU64::new(0);
static LSE_COUNT: AtomicU64 = AtomicU64::new(0);
static RCPC_COUNT: AtomicU64 = AtomicU64::new(0);
static FAULT_COUNT: AtomicU64 = AtomicU64::new(0);
/// User `XH_TRAP_ILLEGAL` words neither the stub nor [`emulate_user`] knows: iOS gets them as an undefined instruction
/// (the process dies of `EXC_BAD_INSTRUCTION` with no line of ours otherwise). A lasting tool: the 60 s line counts them
/// and each new word is named once ([`note_unhandled`]).
static UNHANDLED_COUNT: AtomicU64 = AtomicU64::new(0);
/// Standalone Mach-O header pages that kept Apple's PAC/LSE/RCpc words (`insn::is_macho_header_page` without
/// `MH_DYLIB_IN_CACHE`: exec hashes that page again from RAM and refuses the binary with `EBADEXEC` if a word changed).
static HEADER_PAGES_KEPT: AtomicU64 = AtomicU64::new(0);
/// Dyld shared-cache dylib header pages (`MH_DYLIB_IN_CACHE`) whose executable words past `32 + sizeofcmds` were
/// lowered in `user_text_fixup` (e.g. `libobjc.A.dylib`/`libobjcMsgSend*.dylib` `objc_msgSend`, `libsystem_kernel`).
static DSC_HEADER_PAGES_LOWERED: AtomicU64 = AtomicU64::new(0);
/// Banked in-stub `SIGILL` fast-path hits from exited threads (summed with live threads on the 60 s `non-pac-emu:` line).
static STUB_PAC_BANKED: AtomicU64 = AtomicU64::new(0);
static STUB_LSE_BANKED: AtomicU64 = AtomicU64::new(0);
static STUB_RCPC_BANKED: AtomicU64 = AtomicU64::new(0);
static STUB_FP16_BANKED: AtomicU64 = AtomicU64::new(0);
static STUB_SAMPLE_PC: AtomicU64 = AtomicU64::new(0);
static STUB_SAMPLE_INSN: AtomicU32 = AtomicU32::new(0);
/// In-stub traps split by where the trapping thread last trapped (`StubFastStats::by_pc`, [`StubPcRegion`]).
static STUB_BY_PC: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Pages after a Mach-O header page, inside the header's signed range (`insn::macho_signed_header_bytes`: the load
/// commands and the rest of their 16 KiB signing page), given Apple's words back when mapped and kept unrewritten from
/// then on: exec hashes that range from RAM at every exec (2026-11-30, the Mi A3: usermanagerd and keybagd refused after
/// their first run). A lasting count on the 60 s line.
static SIGNED_RUN_PAGES: AtomicU64 = AtomicU64::new(0);
/// User FEAT_FP16 scalar/AdvSIMD words emulated (`emulate_fp16` and `a13::emulate`).
static FP16_COUNT: AtomicU64 = AtomicU64::new(0);
/// User ARMv8.1–v8.4 (A13) extended words emulated (`a13::emulate`: JSCVT, FCMA, FHM, DotProd, RDM, SHA3/512, RCpc2/LOR, DIT/SB).
static A13_EXT_COUNT: AtomicU64 = AtomicU64::new(0);
/// User code pages lowered via the runtime `A64T` patch table (`user_text_fixup`).
static TABLE_PAGES_LOWERED: AtomicU64 = AtomicU64::new(0);
/// Zero-slack trampoline pages filled via the runtime `A64T` patch table (`on_user_task_map`).
static TABLE_ZERO_PAGES: AtomicU64 = AtomicU64::new(0);
/// Total 32-bit instruction words written from the runtime `A64T` patch table (hash edits + zero-slack words).
static TABLE_WORDS_LOWERED: AtomicU64 = AtomicU64::new(0);

/// Fast-path atomic guard so hot paths pay zero lock overhead when no runtime `A64T` table is loaded.
static HAS_PATCH_TABLE: AtomicBool = AtomicBool::new(false);
static PATCH_TABLE: std::sync::RwLock<Option<std::sync::Arc<table::PatchTable>>> = std::sync::RwLock::new(None);
/// Detected dyld shared cache slide (`u64::MAX` while unknown).
static DSC_SLIDE: AtomicU64 = AtomicU64::new(u64::MAX);
/// Fast-path guard indicating `UserFipsState::pa_to_unslid` holds candidate pages awaiting slide detection.
static PA_TO_UNSLID_NONEMPTY: AtomicBool = AtomicBool::new(false);
/// Serializes rare first-fault population of zero-slack trampoline pages.
static ZERO_PAGE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static ZERO_WARNED: AtomicBool = AtomicBool::new(false);
const MAX_PA_TO_UNSLID: usize = 8192;
/// At most this many header pages are remembered (by their address in a task); the table starts again when full.
const MAX_SIGNED_HEADS: usize = 8192;
/// The distinct unhandled words named so far (a word is named once; at most this many are named).
const MAX_UNHANDLED_NAMED: usize = 64;
static UNHANDLED_NAMED: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
static PATCHED_ONE_WORD: AtomicU64 = AtomicU64::new(0);
static PATCHED_LSE_STUBS: AtomicU64 = AtomicU64::new(0);
static V95_HOST_PAUTH_LR: AtomicBool = AtomicBool::new(true);
static V95_HOST_CPA: AtomicBool = AtomicBool::new(true);
static V95_HOST_CSSC: AtomicBool = AtomicBool::new(true);
static V95_GUEST_SEEN: AtomicBool = AtomicBool::new(false);
static V95_KERNEL_EMU: AtomicU64 = AtomicU64::new(0);
static V95_KERNEL_ONE_WORD: AtomicU64 = AtomicU64::new(0);
static V95_KERNEL_CSSC_STUBS: AtomicU64 = AtomicU64::new(0);
static V95_USER_PAGES: AtomicU64 = AtomicU64::new(0);
static V95_USER_WORDS: AtomicU64 = AtomicU64::new(0);
static V95_STUB_PAUTH_BANKED: AtomicU64 = AtomicU64::new(0);
static V95_STUB_CPA_BANKED: AtomicU64 = AtomicU64::new(0);
static V95_STUB_CSSC_BANKED: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_PATCHED: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_SLACK_PAGES: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_DEFERRED: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_RETRAP: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_POOL_READY: AtomicBool = AtomicBool::new(false);
static V95_USER_CSSC_POOL_STUBS: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_RELAY_STUBS: AtomicU64 = AtomicU64::new(0);
static V95_USER_CSSC_SHADOW_PAGES: AtomicU64 = AtomicU64::new(0);
static V95_USER_BAND_POOLS_ACTIVE: AtomicBool = AtomicBool::new(false);
static V95_MAIN_DSC_SUBCACHE_PENDING: AtomicBool = AtomicBool::new(false);
static V95_BAND_PATH_B_LOGGED: AtomicU64 = AtomicU64::new(0);
static V95_BAND_OVERLAP_LOGGED: AtomicU64 = AtomicU64::new(0);
static V95_CSSC_SHADOW_FULL_LOGGED: AtomicBool = AtomicBool::new(false);
static PROTECTED_PA_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SIGNED_HEADS_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static NON_PAC_ORIG_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static V95_STUB_SAMPLE_PC: AtomicU64 = AtomicU64::new(0);
static V95_STUB_SAMPLE_INSN: AtomicU32 = AtomicU32::new(0);
/// Adjacent RWX stub pool for in-place kernel LSE `B stub` patching (`±128 MiB` from guest RAM).
/// Zero-initialized (disabled) on hardware-PAC hosts such as Galaxy S24 Ultra.
const KERNEL_STUB_POOL_SIZE: u64 = 4 * 1024 * 1024;
static STUB_POOL_BASE: AtomicU64 = AtomicU64::new(0);
static STUB_POOL_END: AtomicU64 = AtomicU64::new(0);
static STUB_POOL_CURSOR: AtomicU64 = AtomicU64::new(0);
static STUB_PATCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Up to 4 `[lo, hi)` host VA ranges inside guest RAM that must not be modified in-place by kernel SIGILL patching
/// (e.g. `com.apple.kec.corecrypto`'s `__TEXT_EXEC`, which verifies its own bytes via FIPS HMAC during boot POST).
const MAX_PATCH_EXCLUDES: usize = 4;
static PATCH_EXCL_LO: [AtomicU64; MAX_PATCH_EXCLUDES] = [const { AtomicU64::new(0) }; MAX_PATCH_EXCLUDES];
static PATCH_EXCL_HI: [AtomicU64; MAX_PATCH_EXCLUDES] = [const { AtomicU64::new(0) }; MAX_PATCH_EXCLUDES];

// ---- Userland FIPS __TEXT preservation (libcorecrypto.dylib) ------------------------------------------------------
// On non-PAC hosts, `text_fixup` rewrites userland PAC/LDAPR instructions 1:1 in-place for speed. Apple's boot task
// `cc_fips_test` computes an HMAC-SHA256 over `libcorecrypto.dylib`'s `__TEXT,__text` section (verified against
// `__TEXT,__fips_hmacs`) and panics with exit -2074 if any byte changed. We detect any Mach-O header containing
// `__TEXT,__fips_hmacs` on `task_map`, record its slid `[lo, hi)` range, restore any already-patched words on those
// physical pages back to Apple's exact original bytes (also preserving XNU's `0025-text-fixup-once` CS validation),
// and keep those pages unpatched so `cc_fips_test` passes while 99.9% of the shared cache stays 1:1 patched.
const MAX_USER_FIPS: usize = 32;
const MAX_EARLY_MAPPED: usize = 16384;
/// Cap on `UserFipsState::non_pac_originals` (matching `MAX_SIGNED_HEADS` / `MAX_PA_TO_UNSLID`) so long non-PAC
/// sessions cannot grow unboundedly.
const MAX_NON_PAC_ORIGINALS: usize = 8192;
static USER_FIPS_COUNT: AtomicU64 = AtomicU64::new(0);
/// Set by [`user_fips_release`]: the userland FIPS POST has passed its integrity HMAC, nothing hashes libcorecrypto's
/// `__TEXT` again, so its pages are lowered like every other shared-cache page.
static USER_FIPS_RELEASED: AtomicBool = AtomicBool::new(false);
/// Atomic mirror of `UserFipsState::early_mapped.len()` so `on_user_task_map` skips `USER_FIPS` once capped.
static EARLY_MAPPED_LEN: AtomicUsize = AtomicUsize::new(0);
static USER_FIPS_LO: [AtomicU64; MAX_USER_FIPS] = [const { AtomicU64::new(0) }; MAX_USER_FIPS];
static USER_FIPS_HI: [AtomicU64; MAX_USER_FIPS] = [const { AtomicU64::new(0) }; MAX_USER_FIPS];

#[inline]
fn va_in_user_fips(va: u64) -> bool {
    let n = (USER_FIPS_COUNT.load(Ordering::Acquire) as usize).min(MAX_USER_FIPS);
    for i in 0..n {
        let lo = USER_FIPS_LO[i].load(Ordering::Relaxed);
        let hi = USER_FIPS_HI[i].load(Ordering::Relaxed);
        if va >= lo && va < hi {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct UserFipsState {
    /// Physical page address -> list of `(word_index, original_word)` changed by `non_pac_one_word` or table edits.
    non_pac_originals: std::collections::HashMap<u64, Vec<(u16, u32)>>,
    /// Insertion order for bounded FIFO eviction of `non_pac_originals` at [`MAX_NON_PAC_ORIGINALS`].
    non_pac_originals_order: std::collections::VecDeque<u64>,
    /// Pages mapped before the FIPS Mach-O header was seen: `(page_va, page_pa)` for modified pages only.
    early_mapped: Vec<(u64, u64)>,
    /// Physical pages belonging to FIPS `__TEXT,__text` or a standalone executable's signed header run that must stay
    /// unpatched by `non_pac_one_word` / `A64T`. Maps `aligned_pa -> page_fingerprint(original_words)` so that if XNU
    /// frees and recycles a physical page frame for a different page (e.g. a dyld shared-cache trampoline page),
    /// `user_text_fixup` detects the content mismatch and automatically evicts the stale protection.
    protected_pas: std::collections::HashMap<u64, u64>,
    /// Mach-O header pages seen mapped: `(task_handle, header_va)` -> end of its signed header range
    /// (`insn::macho_signed_header_bytes`). Keyed per task so one process's ASLR header address never poisons another
    /// process's mappings at the same VA.
    signed_heads: std::collections::HashMap<(u64, u64), u64>,
    /// Every standalone Mach-O header seen mapped, `(task_handle, header_va)` -> end of its hashed range, also when
    /// that range is page 0 alone. Telemetry only: [`stub_pc_region`] names a trapping `pc` in a kept header range.
    exec_heads: std::collections::HashMap<(u64, u64), u64>,
    /// Physical page address -> unique dyld shared cache unslid VA (from `FLAG_UNIQUE_DSC_VA` table matches), used as
    /// Method 2 fallback for DSC slide detection and cleared once `DSC_SLIDE` is found.
    pa_to_unslid: std::collections::HashMap<u64, u64>,
    /// Physical pages kept unpatched because they lie in a userland FIPS `__TEXT` range (a subset of `protected_pas`),
    /// lowered again by [`user_fips_release`] once the FIPS POST has hashed them.
    fips_pas: std::collections::HashSet<u64>,
    /// Non-DSC executable `(page_va, page_pa)` pages modified in-place (`non_pac_originals`) before their
    /// standalone Mach-O header page was mapped in `task_handle`, so `note_signed_header_run` can restore them if
    /// they fall inside `macho_signed_header_bytes`.
    early_standalone_exec: std::collections::HashMap<u64, Vec<(u64, u64)>>,
}

impl UserFipsState {
    #[inline]
    fn sync_counts(&self) {
        PROTECTED_PA_COUNT.store(self.protected_pas.len(), Ordering::Release);
        NON_PAC_ORIG_COUNT.store(self.non_pac_originals.len(), Ordering::Release);
    }
}

impl UserFipsState {
    /// Inserts or replaces saved original words for `aligned_pa`, evicting the oldest entries FIFO when the table
    /// reaches [`MAX_NON_PAC_ORIGINALS`] so long non-PAC sessions cannot leak memory unboundedly.
    fn insert_non_pac_original(&mut self, aligned_pa: u64, saved: Vec<(u16, u32)>) {
        if !self.non_pac_originals.contains_key(&aligned_pa) {
            while self.non_pac_originals.len() >= MAX_NON_PAC_ORIGINALS {
                let Some(oldest) = self.non_pac_originals_order.pop_front() else { break };
                self.non_pac_originals.remove(&oldest);
            }
            if self.non_pac_originals_order.len() > MAX_NON_PAC_ORIGINALS * 2 {
                self.non_pac_originals_order.retain(|pa| self.non_pac_originals.contains_key(pa));
            }
            self.non_pac_originals_order.push_back(aligned_pa);
        }
        self.non_pac_originals.insert(aligned_pa, saved);
    }
}

static USER_FIPS: std::sync::OnceLock<std::sync::Mutex<UserFipsState>> = std::sync::OnceLock::new();

fn user_fips_state() -> &'static std::sync::Mutex<UserFipsState> {
    USER_FIPS.get_or_init(|| std::sync::Mutex::new(UserFipsState::default()))
}

/// Loads an `A64T` v1 runtime patch table from `path` via read-only `mmap` and installs it for `user_text_fixup` and
/// `on_user_task_map`. Only called when [`is_active`] is true.
pub fn load_patch_table(path: impl AsRef<std::path::Path>) -> Result<table::TableSummary, String> {
    let tbl = table::PatchTable::open(path)?;
    Ok(install_patch_table(tbl))
}

/// Installs a pre-validated [`table::PatchTable`] globally (also used by host unit tests).
pub fn install_patch_table(tbl: table::PatchTable) -> table::TableSummary {
    let summary = tbl.summary();
    DSC_SLIDE.store(u64::MAX, Ordering::Release);
    ZERO_WARNED.store(false, Ordering::Relaxed);
    {
        let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        st.pa_to_unslid.clear();
    }
    PA_TO_UNSLID_NONEMPTY.store(false, Ordering::Release);
    {
        let mut slot = PATCH_TABLE.write().unwrap_or_else(|e| e.into_inner());
        *slot = Some(std::sync::Arc::new(tbl));
    }
    HAS_PATCH_TABLE.store(true, Ordering::Release);
    summary
}

/// Removes any installed runtime patch table and resets DSC slide detection state (unit tests).
#[cfg(test)]
pub(crate) fn clear_patch_table() {
    HAS_PATCH_TABLE.store(false, Ordering::Release);
    {
        let mut slot = PATCH_TABLE.write().unwrap_or_else(|e| e.into_inner());
        *slot = None;
    }
    DSC_SLIDE.store(u64::MAX, Ordering::Release);
    ZERO_WARNED.store(false, Ordering::Relaxed);
    {
        let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        st.pa_to_unslid.clear();
    }
    PA_TO_UNSLID_NONEMPTY.store(false, Ordering::Release);
}

#[inline]
fn current_patch_table() -> Option<std::sync::Arc<table::PatchTable>> {
    if !HAS_PATCH_TABLE.load(Ordering::Acquire) {
        return None;
    }
    PATCH_TABLE.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Returns the detected dyld shared cache slide, or `None` if not yet observed.
pub fn dsc_slide() -> Option<u64> {
    let slide = DSC_SLIDE.load(Ordering::Acquire);
    (slide != u64::MAX).then_some(slide)
}

/// Parses a 64-bit Mach-O header page (4 KiB) and returns `(text_sect_offset_from_hdr, text_sect_size)` if the
/// `__TEXT` segment contains both `__text` and a 32-byte `__fips_hmacs` section (i.e. `libcorecrypto.dylib`).
pub fn find_macho_fips_text(page: &[u8]) -> Option<(u64, u64)> {
    if page.len() < 32 {
        return None;
    }
    if u32::from_le_bytes(page[0..4].try_into().ok()?) != 0xfeed_facf {
        return None;
    }
    let ncmds = u32::from_le_bytes(page[16..20].try_into().ok()?) as usize;
    let sizeofcmds = u32::from_le_bytes(page[20..24].try_into().ok()?) as usize;
    let limit = page.len().min(32usize.saturating_add(sizeofcmds));
    let mut at = 32usize;
    let mut text_seg: Option<(u64, u64)> = None;
    let mut text_sect: Option<(u64, u64)> = None;
    let mut has_fips_hmacs = false;

    for _ in 0..ncmds {
        if at + 8 > limit {
            break;
        }
        let cmd = u32::from_le_bytes(page[at..at + 4].try_into().ok()?);
        let cmdsize = u32::from_le_bytes(page[at + 4..at + 8].try_into().ok()?) as usize;
        if cmdsize < 8 || at + cmdsize > limit {
            break;
        }
        if cmd == 0x19 && cmdsize >= 72 {
            let segname = &page[at + 8..at + 24];
            if segname.starts_with(b"__TEXT") {
                let seg_vmaddr = u64::from_le_bytes(page[at + 24..at + 32].try_into().ok()?);
                let seg_vmsize = u64::from_le_bytes(page[at + 32..at + 40].try_into().ok()?);
                if text_seg.is_none() {
                    text_seg = Some((seg_vmaddr, seg_vmsize));
                }
                let nsects = u32::from_le_bytes(page[at + 64..at + 68].try_into().ok()?) as usize;
                let max_sects = (cmdsize - 72) / 80;
                for k in 0..nsects.min(max_sects) {
                    let s = at + 72 + k * 80;
                    let sectname = &page[s..s + 16];
                    let s_segname = &page[s + 16..s + 32];
                    let addr = u64::from_le_bytes(page[s + 32..s + 40].try_into().ok()?);
                    let size = u64::from_le_bytes(page[s + 40..s + 48].try_into().ok()?);
                    let is_text_seg = s_segname.starts_with(b"__TEXT\0") || s_segname.starts_with(b"__TEXT_EXEC\0");
                    if sectname.starts_with(b"__text\0") && is_text_seg {
                        text_sect = Some((addr, size));
                    } else if sectname.starts_with(b"__fips_hmacs\0")
                        && s_segname.starts_with(b"__TEXT\0")
                        && size == 32
                    {
                        has_fips_hmacs = true;
                    }
                }
            }
        }
        at += cmdsize;
    }
    if has_fips_hmacs {
        let (seg_vm, seg_size) = text_seg?;
        let (sect_vm, sect_size) = text_sect?;
        let rel = sect_vm.checked_sub(seg_vm)?;
        // Protect the entire __TEXT segment (both __text and __const crypto/KAT tables) when its size is sane.
        if seg_size >= rel.saturating_add(sect_size) && seg_size <= 32 * 1024 * 1024 {
            return Some((0, seg_size));
        }
        if sect_size > 0 && sect_size <= 32 * 1024 * 1024 {
            return Some((rel, sect_size));
        }
    }
    None
}

#[inline]
fn page_fingerprint(words: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &w in words {
        h ^= u64::from(w);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Computes `page_fingerprint` directly from a read-only 4 KiB guest physical RAM page (`mem.in_ram(page_pa, 4096)`).
#[inline]
fn page_fingerprint_guest_ro(page_pa: u64) -> u64 {
    // SAFETY: `page_pa` is a 4 KiB-aligned verified guest RAM page (`[0; 1024]`), never mutated by copy-on-patch.
    let words = unsafe { std::slice::from_raw_parts(page_pa as usize as *const u32, 1024) };
    page_fingerprint(words)
}

fn restore_fips_page_locked(st: &mut UserFipsState, pa: u64, fallback_words: Option<&[u32]>) -> bool {
    let page_pa = pa & !0xfff;
    let orig = st.non_pac_originals.remove(&page_pa);
    let mem = KernelMem::current();
    if mem.in_ram(page_pa, 4096) {
        // SAFETY: `page_pa` is a 4 KiB-aligned page verified inside the mapped RWX guest RAM window.
        let words = unsafe { std::slice::from_raw_parts_mut(page_pa as usize as *mut u32, 1024) };
        let restored = if let Some(orig) = orig {
            for (idx, w) in orig {
                if (idx as usize) < words.len() {
                    words[idx as usize] = w;
                }
            }
            flush_icache_range(page_pa, 4096);
            true
        } else {
            false
        };
        st.protected_pas.insert(page_pa, page_fingerprint(words));
        st.sync_counts();
        return restored;
    }
    if let Some(words) = fallback_words {
        st.protected_pas.insert(page_pa, page_fingerprint(words));
    }
    st.sync_counts();
    false
}

#[inline]
const fn imm19_signed(w: u32) -> i32 {
    (((w >> 5) & 0x7_ffff) as i32) << 13 >> 13
}

/// Fallback P0-3 detector for `libobjc.A.dylib`'s `objc_msgSend` bucket-race sequence when not already covered by an
/// `A64T` table edit: `b.ne next; eor x10, x10, x1; eor x10, x10, x16; brab/autib x17, x10` with `next: cbz x9, miss`.
/// On hardware PAC a zero bucket IMP fails `autib`/`brab` and jumps to miss; without PAC `br x17` would jump to PC 0.
/// Rewrites `eor; eor` to `cbz x17, miss; nop` (exact match to `oneios-a64`'s `objc_bucket_race`).
/// Scans only words at or above `min_word_idx` so Mach-O header and load-command bytes are never matched.
fn find_objc_bucket_race_edits(
    orig_words: &[u32],
    covered_mask: &[u64; 16],
    min_word_idx: usize,
) -> Vec<(usize, u32, u32)> {
    let mut out = Vec::new();
    let len = orig_words.len();
    if len < 4 {
        return out;
    }
    let start = min_word_idx.max(1);
    if start + 2 >= len {
        return out;
    }
    for i in start..len - 2 {
        if orig_words[i] != 0xca01_014a || orig_words[i + 1] != 0xca10_014a {
            continue;
        }
        if orig_words[i + 2] != 0xd71f_0e2a && orig_words[i + 2] != 0xdac1_1551 {
            continue;
        }
        if i < 1024 && (covered_mask[i >> 6] & (1u64 << (i & 63))) != 0 {
            continue;
        }
        if i + 1 < 1024 && (covered_mask[(i + 1) >> 6] & (1u64 << ((i + 1) & 63))) != 0 {
            continue;
        }
        let bne = orig_words[i - 1];
        if (bne & 0xff00_001f) != 0x5400_0001 {
            continue;
        }
        let next = (i - 1) as i64 + i64::from(imm19_signed(bne));
        if next < 0 || next as usize >= len {
            continue;
        }
        let cbz = orig_words[next as usize];
        if (cbz & 0xff00_001f) != 0xb400_0009 {
            continue;
        }
        let off = next + i64::from(imm19_signed(cbz)) - i as i64;
        if !(-(1i64 << 18)..(1i64 << 18)).contains(&off) {
            continue;
        }
        let cbz_x17 = 0xb400_0000u32 | (((off as u32) & 0x7_ffff) << 5) | 17;
        out.push((i, cbz_x17, 0xd503_201f));
    }
    out
}

#[inline]
fn is_dyld_cache_header_bytes(page: &[u8]) -> bool {
    page.len() >= 16 && page.starts_with(b"dyld_v1") && matches!(page[7], b' ' | b'a')
}

#[inline]
fn is_dyld_cache_header(words: &[u32]) -> bool {
    words.len() >= 4
        && words[0] == u32::from_le_bytes(*b"dyld")
        && (words[1] == u32::from_le_bytes(*b"_v1 ") || words[1] == u32::from_le_bytes(*b"_v1a"))
}

fn is_protected_user_page(aligned_pa: u64, cur_fp: u64) -> bool {
    if PROTECTED_PA_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    match st.protected_pas.get(&aligned_pa).copied() {
        Some(fp) if fp == cur_fp => true,
        Some(_) => {
            // Physical frame was freed and recycled by XNU for a different page: drop stale protection.
            st.protected_pas.remove(&aligned_pa);
            st.non_pac_originals.remove(&aligned_pa);
            st.fips_pas.remove(&aligned_pa);
            st.sync_counts();
            false
        }
        None => false,
    }
}

fn is_protected_user_page_lazy_inner(aligned_pa: u64, fips_only: bool) -> bool {
    if (fips_only && USER_FIPS_RELEASED.load(Ordering::Acquire)) || PROTECTED_PA_COUNT.load(Ordering::Acquire) == 0 {
        return false;
    }
    let aligned_pa = aligned_pa & !0xfff;
    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    if fips_only && !st.fips_pas.contains(&aligned_pa) {
        return false;
    }
    match st.protected_pas.get(&aligned_pa).copied() {
        Some(fp) => {
            let cur_fp = page_fingerprint(&read_page_words_atomic(aligned_pa));
            if cur_fp == fp {
                true
            } else {
                st.protected_pas.remove(&aligned_pa);
                st.non_pac_originals.remove(&aligned_pa);
                st.fips_pas.remove(&aligned_pa);
                st.sync_counts();
                false
            }
        }
        None => false,
    }
}

/// Checks `protected_pas` without reading 4 KiB unless `PROTECTED_PA_COUNT > 0` and `aligned_pa` is registered.
fn is_protected_user_page_lazy(aligned_pa: u64) -> bool {
    is_protected_user_page_lazy_inner(aligned_pa, false)
}

/// Checks whether `aligned_pa` is actively FIPS-protected (`fips_pas` + matching `protected_pas` fingerprint) while
/// `USER_FIPS_RELEASED` is false, allowing copy-on-patch shadow lowering on non-FIPS signed-header-run pages.
fn is_fips_protected_user_page_lazy(aligned_pa: u64) -> bool {
    is_protected_user_page_lazy_inner(aligned_pa, true)
}

/// Applies `xh_core::insn::text_fixup` (plus any matching `A64T` runtime patch table edits and the `objc_msgSend`
/// bucket-race rewrite) on a user text page while recording non-TSD/non-svc edits so any page belonging to
/// `libcorecrypto.dylib`'s FIPS `__TEXT,__text` or a signed Mach-O header run can be restored cleanly.
pub fn user_text_fixup(page_pa: u64, words: &mut [u32]) -> u32 {
    let aligned_pa = page_pa & !0xfff;
    let cur_fp = page_fingerprint(words);
    let is_protected = is_protected_user_page(aligned_pa, cur_fp);
    let svc = xh_core::insn::TEXT_FIXUP_SVC.load(Ordering::Relaxed);
    let dsc_dylib_start = xh_core::insn::dsc_dylib_header_end_word(words);
    let standalone_header = xh_core::insn::is_macho_header_page(words) && dsc_dylib_start.is_none();
    // Dyld shared-cache header pages (`dyld_v1  arm64e\0`, etc.) are compared byte-for-byte against
    // `pread` during dyld's preflight `mmap` check and hold no executable code; never modify them.
    if is_dyld_cache_header(words) {
        return 0;
    }
    if is_protected || standalone_header {
        // FIPS-protected pages and standalone Mach-O header pages keep their original non-PAC words (any traps on them
        // are emulated by the stub); TSD (and svc) fixups still apply.
        if standalone_header && !is_protected {
            HEADER_PAGES_KEPT.fetch_add(1, Ordering::Relaxed);
        }
        return xh_core::insn::text_fixup_with(words, false);
    }
    // Dyld shared-cache dylib header pages (`MH_DYLIB_IN_CACHE`) are never re-hashed by `exec`, and hot code such as
    // `objc_msgSend` (`libobjc.A.dylib` / `libobjcMsgSend*.dylib` at +0x800) and `libsystem_kernel` syscall stubs
    // reside on page 0 right after `32 + sizeofcmds`. Preserve the Mach-O header + load commands (`0..min_word_idx`)
    // verbatim, skip FIPS dylibs (`libcorecrypto.dylib`), and lower executable code at `min_word_idx..`.
    let min_word_idx = if let Some(code_start) = dsc_dylib_start {
        // SAFETY: `words` is a valid slice of `u32`s on little-endian.
        let hdr_bytes = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 4) };
        if find_macho_fips_text(hdr_bytes).is_some() {
            HEADER_PAGES_KEPT.fetch_add(1, Ordering::Relaxed);
            return xh_core::insn::text_fixup_with(words, false);
        }
        if code_start >= words.len() {
            return 0;
        }
        code_start
    } else {
        0
    };

    // Lookup the original unmodified 4 KiB page in the runtime A64T patch table (if loaded).
    let tbl_arc = if words.len() == 1024 { current_patch_table() } else { None };
    let mut edit_mask = [0u64; 16];
    let mut table_edits: &[table::WordEdit] = &[];
    if let Some(tbl) = tbl_arc.as_deref() {
        // SAFETY: `words` is a valid slice of 1024 `u32`s (4096 bytes) on little-endian.
        let page_bytes = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, 4096) };
        let hash = table::sha256(page_bytes);
        if let Some((meta, edits)) = tbl.lookup_hash(&hash) {
            // Verify EVERY expected_old and header boundary before applying any table edit so a mismatch never
            // partially corrupts a page or touches Mach-O header/load-command metadata.
            let all_match = edits.iter().all(|e| {
                let idx = e.word_idx as usize;
                idx >= min_word_idx && idx < words.len() && words[idx] == e.expected_old
            });
            if all_match {
                if (meta.page_flags & table::FLAG_UNIQUE_DSC_VA) != 0
                    && meta.unslid_va != 0
                    && DSC_SLIDE.load(Ordering::Acquire) == u64::MAX
                {
                    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
                    if st.pa_to_unslid.len() < MAX_PA_TO_UNSLID {
                        st.pa_to_unslid.insert(aligned_pa, meta.unslid_va);
                        PA_TO_UNSLID_NONEMPTY.store(true, Ordering::Release);
                    }
                }
                for e in edits {
                    let idx = e.word_idx as usize;
                    edit_mask[idx >> 6] |= 1u64 << (idx & 63);
                }
                table_edits = edits;
            }
        }
    }

    // Detect the 4-word objc_msgSend bucket-race sequence against the original words (before fixup_word rewrites
    // brab/autib), skipping any indices already covered by table_edits or inside Mach-O load commands.
    let bucket_race_edits = find_objc_bucket_race_edits(words, &edit_mask, min_word_idx);

    let mut n = 0u32;
    let mut saved: Vec<(u16, u32)> = Vec::new();
    for (i, w) in words.iter_mut().enumerate() {
        if i < min_word_idx {
            continue;
        }
        if i < 1024 && (edit_mask[i >> 6] & (1u64 << (i & 63))) != 0 {
            continue;
        }
        let v = *w;
        let Some(r) = xh_core::insn::fixup_word(v, svc, true) else { continue };
        if i < 1024 && xh_core::insn::fixup_word(v, svc, false).is_none() {
            saved.push((i as u16, v));
        }
        *w = r;
        n += 1;
    }

    let mut table_edits_applied = 0u64;
    for e in table_edits {
        let idx = e.word_idx as usize;
        let orig = words[idx];
        if e.new_word != orig {
            if xh_core::insn::fixup_word(orig, svc, false).is_none() {
                saved.push((e.word_idx, orig));
            }
            words[idx] = e.new_word;
            n += 1;
            table_edits_applied += 1;
        }
    }

    for (idx, cbz_x17, nop) in bucket_race_edits {
        if idx < 1024 {
            saved.push((idx as u16, words[idx]));
        }
        if idx + 1 < 1024 {
            saved.push(((idx + 1) as u16, words[idx + 1]));
        }
        words[idx] = cbz_x17;
        words[idx + 1] = nop;
        n += 2;
    }

    if v95_user_lowering_needed() && (v95_guest_seen() || xh_core::insn::page_has_pauth_lr_anchor(words)) {
        V95_GUEST_SEEN.store(true, Ordering::Release);
        let (v95_cnt, v95_saved) =
            xh_core::insn::text_fixup_v95(words, min_word_idx, !v95_host_has_pauth_lr(), !v95_host_has_cpa());
        if v95_cnt > 0 {
            n += v95_cnt;
            V95_USER_PAGES.fetch_add(1, Ordering::Relaxed);
            V95_USER_WORDS.fetch_add(u64::from(v95_cnt), Ordering::Relaxed);
        }
        saved.extend(v95_saved);
    }

    if !saved.is_empty() && words.len() == 1024 {
        let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        if st.protected_pas.get(&aligned_pa).copied() == Some(cur_fp) {
            for (idx, orig) in saved.into_iter().rev() {
                words[idx as usize] = orig;
            }
            return 0;
        }
        st.insert_non_pac_original(aligned_pa, saved);
        st.sync_counts();
    }
    if table_edits_applied > 0 {
        TABLE_PAGES_LOWERED.fetch_add(1, Ordering::Relaxed);
        TABLE_WORDS_LOWERED.fetch_add(table_edits_applied, Ordering::Relaxed);
    }
    if dsc_dylib_start.is_some() && n > 0 {
        DSC_HEADER_PAGES_LOWERED.fetch_add(1, Ordering::Relaxed);
    }
    n
}

/// Lowers ARMv9.4/9.5 instructions (`FEAT_PAuth_LR`, `FEAT_CPA`) on a hardware-PAC host when those extensions are
/// missing in hardware (e.g. Fold4 SM8475 running iOS 27.2.1), leaving earlier iOS images (`24A446`) untouched.
pub fn user_text_fixup_v95(page_pa: u64, words: &mut [u32]) -> u32 {
    let cur_fp = page_fingerprint(words);
    if is_dyld_cache_header(words) {
        return 0;
    }
    if !v95_guest_seen() {
        if !xh_core::insn::page_has_pauth_lr_anchor(words) {
            return xh_core::insn::text_fixup_with(words, false);
        }
        V95_GUEST_SEEN.store(true, Ordering::Release);
    }
    let aligned_pa = page_pa & !0xfff;
    if is_protected_user_page(aligned_pa, cur_fp) {
        return xh_core::insn::text_fixup_with(words, false);
    }
    let dsc_dylib_start = xh_core::insn::non_exec_macho_header_end_word(words);
    let standalone_header = xh_core::insn::is_macho_header_page(words) && dsc_dylib_start.is_none();
    if standalone_header {
        HEADER_PAGES_KEPT.fetch_add(1, Ordering::Relaxed);
        return xh_core::insn::text_fixup_with(words, false);
    }
    let min_word_idx = if let Some(code_start) = dsc_dylib_start {
        // SAFETY: `words` is a valid slice of `u32`s on little-endian.
        let hdr_bytes = unsafe { std::slice::from_raw_parts(words.as_ptr() as *const u8, words.len() * 4) };
        if !USER_FIPS_RELEASED.load(Ordering::Acquire) && find_macho_fips_text(hdr_bytes).is_some() {
            HEADER_PAGES_KEPT.fetch_add(1, Ordering::Relaxed);
            return xh_core::insn::text_fixup_with(words, false);
        }
        if code_start >= words.len() {
            return 0;
        }
        code_start
    } else {
        0
    };
    let base = xh_core::insn::text_fixup_with(words, false);
    let (v95_cnt, v95_saved) =
        xh_core::insn::text_fixup_v95(words, min_word_idx, !v95_host_has_pauth_lr(), !v95_host_has_cpa());
    if !v95_saved.is_empty() && words.len() == 1024 {
        let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        if st.protected_pas.get(&aligned_pa).copied() == Some(cur_fp) {
            for (idx, orig) in v95_saved {
                words[idx as usize] = orig;
            }
            return base;
        }
        st.non_pac_originals.insert(aligned_pa, v95_saved);
        st.sync_counts();
    }
    if v95_cnt > 0 {
        V95_USER_PAGES.fetch_add(1, Ordering::Relaxed);
        V95_USER_WORDS.fetch_add(u64::from(v95_cnt), Ordering::Relaxed);
    }
    base + v95_cnt
}

fn publish_dsc_slide(slide: u64, p_va: u64, unslid: u64) -> bool {
    if DSC_SLIDE.compare_exchange(u64::MAX, slide, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        {
            let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
            st.pa_to_unslid.clear();
            st.pa_to_unslid.shrink_to_fit();
        }
        PA_TO_UNSLID_NONEMPTY.store(false, Ordering::Release);
        xh_core::logi!("non-pac-emu: dyld shared cache slide {:#x} (va {:#x} -> unslid {:#x})", slide, p_va, unslid);
        return true;
    }
    false
}

/// Attempts to determine the dyld shared cache ASLR slide from a mapped 4 KiB page using:
/// 1. The `dyld_v1  arm64e\0` shared-cache header's first mapping `address` (unslid VA), or
/// 2. A previously recorded unique DSC page physical address (`FLAG_UNIQUE_DSC_VA` in `user_text_fixup`).
fn try_detect_dsc_slide(tbl: &table::PatchTable, p_va: u64, p_pa: u64, page: &[u8]) -> Option<u64> {
    if DSC_SLIDE.load(Ordering::Acquire) != u64::MAX {
        return Some(DSC_SLIDE.load(Ordering::Acquire));
    }
    let max_slide = tbl.max_slide().max(0x4000_0000);
    // Method 1: dyld shared cache header page (`dyld_v1  arm64e\0`, `dyld_v1arm64ex1\0`, etc.).
    if page.len() == 4096 && is_dyld_cache_header_bytes(page) {
        let map_off = u32::from_le_bytes([page[0x10], page[0x11], page[0x12], page[0x13]]) as usize;
        if map_off >= 0x40 && map_off + 8 <= 4096 {
            let unslid = u64::from_le_bytes([
                page[map_off],
                page[map_off + 1],
                page[map_off + 2],
                page[map_off + 3],
                page[map_off + 4],
                page[map_off + 5],
                page[map_off + 6],
                page[map_off + 7],
            ]);
            let sr_start = tbl.shared_region_start();
            let sr_end = sr_start.saturating_add(tbl.shared_region_size());
            if unslid >= sr_start && unslid < sr_end && p_va >= unslid {
                let slide = p_va - unslid;
                if (slide & 0xfff) == 0 && slide <= max_slide {
                    let _ = publish_dsc_slide(slide, p_va, unslid);
                    return dsc_slide();
                }
            }
        }
    }
    // Method 2: fallback via unique DSC page physical address captured in `user_text_fixup`.
    if PA_TO_UNSLID_NONEMPTY.load(Ordering::Acquire) {
        let maybe_unslid = {
            let st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
            st.pa_to_unslid.get(&(p_pa & !0xfff)).copied()
        };
        if let Some(unslid) = maybe_unslid {
            let slide = p_va.wrapping_sub(unslid);
            if (slide & 0xfff) == 0 && slide <= max_slide {
                let _ = publish_dsc_slide(slide, p_va, unslid);
                return dsc_slide();
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZeroPageOutcome {
    Patched(usize),
    AlreadyPatched,
    NotZero,
}

/// Writes `zero_words` into a 4 KiB page if it is all-zero, returning `AlreadyPatched` if all target words already
/// hold their expected instructions, or `NotZero` without mutating the page if unexpected non-zero bytes are present.
fn apply_zero_page_words(words: &mut [u32], zero_words: &[table::ZeroWord]) -> ZeroPageOutcome {
    if words.len() != 1024 || zero_words.is_empty() {
        return ZeroPageOutcome::NotZero;
    }
    if zero_words.iter().all(|w| words[w.word_idx as usize] == w.new_word) {
        return ZeroPageOutcome::AlreadyPatched;
    }
    if !words.iter().all(|&w| w == 0) {
        return ZeroPageOutcome::NotZero;
    }
    for w in zero_words {
        words[w.word_idx as usize] = w.new_word;
    }
    ZeroPageOutcome::Patched(zero_words.len())
}

/// Called from `task::map` when `arm64_emu::is_active()`: detects `libcorecrypto.dylib`'s Mach-O header
/// (`__TEXT,__fips_hmacs`) and restores/protects all pages in its `__TEXT,__text` range.
/// The signed header range of a Mach-O (`insn::macho_signed_header_bytes`) is hashed from RAM at every exec, but only
/// its first 4 KiB page is recognisable when the kernel asks for the page's fixup (`user_text_fixup`). So: a header page
/// mapped at `va` is remembered with the end of its range; a page mapped later inside that range (the second to fourth
/// 4 KiB pages of a small daemon, where its `__text` begins) gets Apple's words back from the originals
/// `user_text_fixup` kept, and its physical page is kept unrewritten from then on (`protected_pas`; its PAC/LSE words
/// trap and the stub emulates them). Pure bookkeeping for a page outside such a range.
fn note_signed_header_run(task_handle: u64, va: u64, pa: u64, page: &[u8], exec_map: bool, in_dsc: bool) {
    if in_dsc {
        return;
    }
    // SAFETY: `page` is 4096 bytes of guest RAM, 4-aligned (a page).
    let words = unsafe { std::slice::from_raw_parts(page.as_ptr() as *const u32, page.len() / 4) };
    if let Some(bytes) = xh_core::insn::macho_signed_header_bytes(words) {
        // Dyld shared-cache dylibs (`MH_DYLIB_IN_CACHE` = 0x8000_0000 in `mach_header_64.flags`, `words[6]`) are never
        // re-hashed by `exec`, and trailing zero slack after their load commands can host `A64T` trampolines.
        if words.len() >= 7 && (words[6] & 0x8000_0000) != 0 {
            return;
        }
        let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        if bytes > 4096 {
            if st.signed_heads.len() >= MAX_SIGNED_HEADS {
                st.signed_heads.clear();
            }
            let head_end = va.wrapping_add(bytes);
            st.signed_heads.insert((task_handle, va), head_end);
            SIGNED_HEADS_COUNT.store(st.signed_heads.len(), Ordering::Release);
            if let Some(early) = st.early_standalone_exec.remove(&task_handle) {
                let mut kept = Vec::new();
                for (eva, epa) in early {
                    if eva > va && eva < head_end {
                        if !st.protected_pas.contains_key(&(epa & !0xfff)) {
                            restore_fips_page_locked(&mut st, epa, None);
                            SIGNED_RUN_PAGES.fetch_add(1, Ordering::Relaxed);
                        }
                    } else {
                        kept.push((eva, epa));
                    }
                }
                if !kept.is_empty() {
                    st.early_standalone_exec.insert(task_handle, kept);
                }
            }
        }
        // Telemetry only (`stub_pc_region`): where every standalone header's kept range is.
        if st.exec_heads.len() >= MAX_SIGNED_HEADS {
            st.exec_heads.clear();
        }
        st.exec_heads.insert((task_handle, va), va.wrapping_add(bytes));
        return;
    }
    if !exec_map
        || (SIGNED_HEADS_COUNT.load(Ordering::Acquire) == 0 && NON_PAC_ORIG_COUNT.load(Ordering::Acquire) == 0)
    {
        return;
    }
    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    let in_run = !st.signed_heads.is_empty()
        && (1..xh_core::insn::MAX_SIGNED_HEADER_PAGES).any(|k| {
            va.checked_sub(k * 4096).and_then(|head| st.signed_heads.get(&(task_handle, head))).is_some_and(|&end| va < end)
        });
    let aligned_pa = pa & !0xfff;
    if in_run {
        if !st.protected_pas.contains_key(&aligned_pa) {
            restore_fips_page_locked(&mut st, pa, Some(words));
            SIGNED_RUN_PAGES.fetch_add(1, Ordering::Relaxed);
        }
    } else if st.non_pac_originals.contains_key(&aligned_pa) && !st.protected_pas.contains_key(&aligned_pa) {
        let list = st.early_standalone_exec.entry(task_handle).or_default();
        if let Some(slot) = list.iter_mut().find(|(xva, _)| *xva == va) {
            slot.1 = pa;
        } else if list.len() < 256 {
            list.push((va, pa));
        }
    }
}

/// Whether a guest console line is the userland FIPS POST's pass of its integrity check (`fipspost_post_integrity`,
/// the only step that hashes libcorecrypto's `__TEXT,__text`; everything after it is known-answer tests).
pub fn is_user_fips_integrity_pass(line: &[u8]) -> bool {
    let has = |needle: &[u8]| line.windows(needle.len()).any(|w| w == needle);
    has(b"FIPSPOST_USER") && has(b"PASSED:") && has(b"fipspost_post_integrity")
}

/// Console hook (`hostcalls::console_write`): releases the userland FIPS protection when the integrity pass is seen.
pub fn on_guest_console_text(text: &[u8]) {
    if USER_FIPS_RELEASED.load(Ordering::Relaxed) || !(!is_active() && v95_user_lowering_active()) {
        return;
    }
    // The console writes a line in one piece or in several: collect up to a newline (a line is at most 255 bytes).
    static LINE: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
    let mut line = LINE.lock().unwrap_or_else(|e| e.into_inner());
    let mut hit = false;
    for &c in text {
        if c == b'\n' {
            hit |= is_user_fips_integrity_pass(&line);
            line.clear();
        } else if c != b'\r' {
            if line.len() >= 255 {
                line.clear();
            }
            line.push(c);
        }
    }
    // A line that ends without a newline in this write is complete as well when it is the pass line.
    hit |= !line.is_empty() && is_user_fips_integrity_pass(&line);
    drop(line);
    if hit {
        user_fips_release();
    }
}

/// The userland FIPS POST has hashed libcorecrypto's `__TEXT,__text` and passed (`cc_fips_test` runs it once per
/// boot): nothing reads those bytes again, so stop keeping them unpatched. The ranges are forgotten, the pages kept
/// back so far are lowered now (their words as they are in RAM, only where the page is still the one that was
/// protected), and later mappings are lowered like any shared-cache page. Before this the known-answer tests that
/// followed ran 52 s on the Fold4 with every PAC and CPA instruction trapping, and the trap storm went on at 6 million
/// a minute for the rest of the session.
pub fn user_fips_release() {
    if USER_FIPS_RELEASED.swap(true, Ordering::AcqRel) {
        return;
    }
    let n = (USER_FIPS_COUNT.swap(0, Ordering::AcqRel) as usize).min(MAX_USER_FIPS);
    for i in 0..n {
        USER_FIPS_LO[i].store(0, Ordering::Relaxed);
        USER_FIPS_HI[i].store(0, Ordering::Relaxed);
    }
    let (mut pages, mut words_lowered) = (0u32, 0u32);
    let mem = KernelMem::current();
    let lower_pauth_lr = !v95_host_has_pauth_lr();
    let lower_cpa = !v95_host_has_cpa();
    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    for pa in std::mem::take(&mut st.fips_pas) {
        let Some(&fp) = st.protected_pas.get(&pa) else { continue };
        st.protected_pas.remove(&pa);
        st.non_pac_originals.remove(&pa);
        if !mem.in_ram(pa, 4096) {
            continue;
        }
        let cur = read_page_words_atomic(pa);
        if page_fingerprint(&cur) != fp || is_dyld_cache_header(&cur) {
            continue; // recycled for another page
        }
        let code_start = xh_core::insn::non_exec_macho_header_end_word(&cur).unwrap_or(0);
        let mut words = cur;
        let (cnt, _) = xh_core::insn::text_fixup_v95(&mut words, code_start, lower_pauth_lr, lower_cpa);
        if cnt == 0 {
            continue;
        }
        for (i, (&old, &new)) in cur.iter().zip(words.iter()).enumerate() {
            if old != new {
                write_atomic_u32(pa, i, new);
            }
        }
        flush_icache_range(pa, 4096);
        pages += 1;
        words_lowered += cnt;
    }
    st.sync_counts();
    drop(st);
    if let Some(cssc) = V95_USER_CSSC.get() {
        cssc.write().unwrap_or_else(|e| e.into_inner()).fips_unslid_ranges.clear();
    }
    xh_core::logi!(
        "non-pac-emu: userland FIPS integrity POST passed: libcorecrypto __TEXT released ({} range(s), {} pages lowered, {} words)",
        n,
        pages,
        words_lowered
    );
}

fn forget_task_cssc(cst: &mut V95UserCsscState, task_handle: u64) {
    cst.task_slides.remove(&task_handle);
    cst.pending_exec_pages.remove(&task_handle);
    if let Some(segs) = cst.task_exec_segs.remove(&task_handle) {
        for seg in segs {
            for entry in seg.shadow_pages.into_values() {
                cst.shadow_pool.free_slots.push(entry.slot_idx);
            }
        }
    }
    if let Some(tramps) = cst.task_tramp_pages.remove(&task_handle) {
        for tp in tramps {
            cst.shadow_pool.free_slots.push(tp.slot_idx);
        }
    }
}

/// A task handle is given to a new iOS process (`task::create`): forget the header ranges the handle's previous process
/// left in `signed_heads`. Task handles are slot indices and are reused; a stale `(handle, header_va)` range would make
/// [`note_signed_header_run`] give Apple's words back to (and protect for every process, `protected_pas` is keyed by
/// physical page) ordinary code pages the new process maps at those addresses, which then trap on every PAC/LSE word
/// forever. Only called when [`is_active`].
pub fn forget_task(task_handle: u64) {
    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.signed_heads.is_empty() {
        st.signed_heads.retain(|&(t, _), _| t != task_handle);
        SIGNED_HEADS_COUNT.store(st.signed_heads.len(), Ordering::Release);
    }
    if !st.exec_heads.is_empty() {
        st.exec_heads.retain(|&(t, _), _| t != task_handle);
    }
    st.early_standalone_exec.remove(&task_handle);
    drop(st);
    if let Some(cssc) = V95_USER_CSSC.get() {
        let mut cst = cssc.write().unwrap_or_else(|e| e.into_inner());
        forget_task_cssc(&mut cst, task_handle);
    }
}

/// Where a `pc` the task stub answered a trap at lies, for the 60 s line's `by last pc` split (index into
/// [`StubFastStats::by_pc`]): what is kept unrewritten on purpose (libcorecrypto's FIPS `__TEXT`, a standalone image's
/// header range that exec hashes) or what should have been lowered (the shared cache, other image code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StubPcRegion {
    /// libcorecrypto's FIPS `__TEXT` (kept for `cc_fips_test`'s HMAC).
    Fips = 0,
    /// The dyld shared cache, past its FIPS range.
    SharedCache = 1,
    /// A standalone image's header range that exec hashes (`insn::macho_signed_header_bytes`), kept unrewritten.
    ExecHeader = 2,
    /// Any other code: a standalone image past its header range, JIT, or the shared cache before its slide is known.
    Other = 3,
}

/// Names the region of a trapping user `pc` in task `task_handle` (see [`StubPcRegion`]). Takes the FIPS state lock;
/// called once a minute per live thread.
pub fn stub_pc_region(task_handle: u64, pc: u64) -> StubPcRegion {
    let pc = strip_pac(pc);
    if va_in_user_fips(pc) {
        return StubPcRegion::Fips;
    }
    if let (Some(tbl), Some(slide)) = (current_patch_table(), dsc_slide()) {
        let lo = tbl.shared_region_start().wrapping_add(slide);
        if pc >= lo && pc < lo.saturating_add(tbl.shared_region_size()) {
            return StubPcRegion::SharedCache;
        }
    }
    let page = pc & !0xfff;
    let st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
    let kept = (0..xh_core::insn::MAX_SIGNED_HEADER_PAGES).any(|k| {
        page.checked_sub(k * 4096).and_then(|head| st.exec_heads.get(&(task_handle, head))).is_some_and(|&end| pc < end)
    });
    if kept {
        StubPcRegion::ExecHeader
    } else {
        StubPcRegion::Other
    }
}

/// Adds `hits` in-stub traps of one thread, last seen at `pc` in task `task_handle`, to the `by last pc` split.
pub fn note_stub_hits_at(task_handle: u64, pc: u64, hits: u64) {
    if hits == 0 || pc == 0 {
        return;
    }
    STUB_BY_PC[stub_pc_region(task_handle, pc) as usize].fetch_add(hits, Ordering::Relaxed);
}

pub fn on_user_task_map(task_handle: u64, va: u64, phys: u64, size: u64, prot: u32) {
    let _ = on_user_task_map_ex(task_handle, va, phys, size, prot);
}

/// Inspects a task map event for userland `non-pac-emu` and `v95` CSSC copy-on-patch lowering.
/// When an executable 4 KiB code page (`prot == XH_PROT_READ | XH_PROT_EXEC`) already has a verified copy-on-patch
/// shadow slot matching its unmodified guest fingerprint, returns `Some(shadow_fd_off)` so the caller maps the shadow
/// page directly without modifying XNU's guest physical page.
pub fn on_user_task_map_ex(task_handle: u64, va: u64, phys: u64, size: u64, prot: u32) -> Option<u64> {
    let mem = KernelMem::current();
    let tbl_arc = current_patch_table();
    let exec_map = (prot & xnuhost_abi::XH_PROT_EXEC) != 0;
    let mut shadow_off: Option<u64> = None;
    let mut off = 0u64;
    while off + 4096 <= size {
        let p_va = va.wrapping_add(off);
        let p_pa = phys.wrapping_add(off);
        off += 4096;
        if !mem.in_ram(p_pa, 4096) {
            continue;
        }
        let in_dsc = (v95_user_lowering_active() && (SLID_DSC_LO..SLID_DSC_HI).contains(&p_va))
            || tbl_arc.as_deref().is_some_and(|tbl| {
                let slide = DSC_SLIDE.load(Ordering::Acquire);
                if slide == u64::MAX {
                    return false;
                }
                let sr_lo = tbl.shared_region_start().wrapping_add(slide);
                let sr_hi = sr_lo.saturating_add(tbl.shared_region_size());
                p_va >= sr_lo && p_va < sr_hi
            });
        // Read-only page inspection scope (kept separate from mutable zero-slack patching below).
        {
            // SAFETY: `p_pa` is verified inside the mapped guest RAM window (4096 bytes).
            let page = unsafe { std::slice::from_raw_parts(p_pa as usize as *const u8, 4096) };
            note_signed_header_run(task_handle, p_va, p_pa, page, exec_map, in_dsc);
            // Fast check: 4-byte Mach-O 64-bit magic check (only inspect pages starting with MH_MAGIC_64).
            if u32::from_le_bytes([page[0], page[1], page[2], page[3]]) == 0xfeed_facf
                && !USER_FIPS_RELEASED.load(Ordering::Acquire)
            {
                if let Some((rel, text_size)) = find_macho_fips_text(page) {
                    let lo = p_va.wrapping_add(rel) & !0xfff;
                    let hi = p_va.wrapping_add(rel).wrapping_add(text_size).wrapping_add(0xfff) & !0xfff;
                    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
                    let cur_n = (USER_FIPS_COUNT.load(Ordering::Relaxed) as usize).min(MAX_USER_FIPS);
                    let mut exists = false;
                    for i in 0..cur_n {
                        if USER_FIPS_LO[i].load(Ordering::Relaxed) == lo
                            && USER_FIPS_HI[i].load(Ordering::Relaxed) == hi
                        {
                            exists = true;
                            break;
                        }
                    }
                    if !exists && cur_n < MAX_USER_FIPS {
                        USER_FIPS_LO[cur_n].store(lo, Ordering::Relaxed);
                        USER_FIPS_HI[cur_n].store(hi, Ordering::Relaxed);
                        USER_FIPS_COUNT.store((cur_n + 1) as u64, Ordering::Release);
                        let mut restored = 0u32;
                        let mut kept = Vec::new();
                        for (eva, epa) in std::mem::take(&mut st.early_mapped) {
                            if eva >= lo && eva < hi {
                                if restore_fips_page_locked(&mut st, epa, None) {
                                    restored += 1;
                                }
                                st.fips_pas.insert(epa & !0xfff);
                            } else {
                                kept.push((eva, epa));
                            }
                        }
                        st.early_mapped = kept;
                        EARLY_MAPPED_LEN.store(st.early_mapped.len(), Ordering::Relaxed);
                        if p_va >= lo && p_va < hi {
                            if restore_fips_page_locked(&mut st, p_pa, None) {
                                restored += 1;
                            }
                            st.fips_pas.insert(p_pa & !0xfff);
                        }
                        xh_core::logi!(
                            "non-pac-emu: preserving userland FIPS __TEXT {:#x}..{:#x} ({} pages, {} restored)",
                            lo,
                            hi,
                            (hi - lo) >> 12,
                            restored
                        );
                    }
                }
            }
            if let Some(tbl) = tbl_arc.as_deref() {
                if DSC_SLIDE.load(Ordering::Acquire) == u64::MAX {
                    let _ = try_detect_dsc_slide(tbl, p_va, p_pa, page);
                }
            }
        }
        if va_in_user_fips(p_va) {
            let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
            restore_fips_page_locked(&mut st, p_pa, None);
            st.fips_pas.insert(p_pa & !0xfff);
        } else {
            if !USER_FIPS_RELEASED.load(Ordering::Acquire)
                && exec_map
                && EARLY_MAPPED_LEN.load(Ordering::Relaxed) < MAX_EARLY_MAPPED
                && USER_FIPS_COUNT.load(Ordering::Acquire) < MAX_USER_FIPS as u64
            {
                let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
                if st.non_pac_originals.contains_key(&(p_pa & !0xfff)) && st.early_mapped.len() < MAX_EARLY_MAPPED {
                    st.early_mapped.push((p_va, p_pa));
                    EARLY_MAPPED_LEN.store(st.early_mapped.len(), Ordering::Relaxed);
                }
            }
            // Zero-slack trampoline page population for executable shared-cache mappings.
            if exec_map {
                if let Some(tbl) = tbl_arc.as_deref() {
                    let slide = DSC_SLIDE.load(Ordering::Acquire);
                    if slide != u64::MAX {
                        let unslid_va = p_va.wrapping_sub(slide);
                        if let Some(zero_words) = tbl.lookup_zero(unslid_va) {
                            if !zero_words.is_empty() {
                                let _guard = ZERO_PAGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                                // SAFETY: `p_pa` is a 4 KiB-aligned page verified inside the mapped RWX guest RAM
                                // window, with no overlapping borrows and serialized under `ZERO_PAGE_LOCK`.
                                let words = unsafe { std::slice::from_raw_parts_mut(p_pa as usize as *mut u32, 1024) };
                                match apply_zero_page_words(words, zero_words) {
                                    ZeroPageOutcome::Patched(written) => {
                                        flush_icache_range(p_pa, 4096);
                                        TABLE_ZERO_PAGES.fetch_add(1, Ordering::Relaxed);
                                        TABLE_WORDS_LOWERED.fetch_add(written as u64, Ordering::Relaxed);
                                    }
                                    ZeroPageOutcome::AlreadyPatched => {}
                                    ZeroPageOutcome::NotZero => {
                                        if !ZERO_WARNED.swap(true, Ordering::Relaxed) {
                                            xh_core::loge!(
                                                "non-pac-emu: refusing to overwrite non-zero trampoline page at va \
                                                 {:#x} (unslid {:#x})",
                                                p_va,
                                                unslid_va
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if size == 4096
            && v95_user_lowering_active()
            && !v95_host_has_cssc()
            && (prot & (xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC)) != 0
            && (prot & xnuhost_abi::XH_PROT_WRITE) == 0
            && (STANDALONE_EXEC_LO..SLID_DSC_HI).contains(&p_va)
        {
            // SAFETY: `p_pa` is a 4 KiB-aligned page verified inside the mapped guest RAM window.
            let page = unsafe { std::slice::from_raw_parts(p_pa as usize as *const u8, 4096) };
            // Avoid locking V95_USER_CSSC on read-only non-header data mappings (`MH_MAGIC_64`, `"dyld"`, or main DSC subcache table).
            let inspect = exec_map
                || matches!(read_le_u32(page, 0), Some(0xfeed_facf | 0x646c_7964))
                || (p_va >= SLID_DSC_LO && V95_MAIN_DSC_SUBCACHE_PENDING.load(Ordering::Acquire));
            if inspect {
                if let Some(off_out) = on_user_task_map_v95_cssc(task_handle, p_va, p_pa, page, exec_map, prot) {
                    shadow_off = Some(off_out);
                }
            }
        }
    }
    shadow_off
}

// ---- User FEAT_CSSC shared-cache & standalone zero-slack JIT patcher (ARMv9.4+ guest on older PAC host) -----

const STANDALONE_TRAMP_LO: u64 = 0x0000_ffe0_0000;
const STANDALONE_TRAMP_HI: u64 = 0x1_0000_0000;
const STANDALONE_TRAMP_MAX_PAGES_PER_TASK: usize = 32;
const STANDALONE_EXEC_LO: u64 = 0x1_0000_0000;
const SLID_DSC_LO: u64 = 0x1_8000_0000;
const SLID_DSC_HI: u64 = 0x10_0000_0000;
const UNSLID_DSC_LO: u64 = 0x1_8000_0000;
const UNSLID_DSC_HI: u64 = 0x3_8000_0000;
const USER_CSSC_POOL_UNSLID_BASE: u64 = UNSLID_DSC_LO - crate::mem::USER_CSSC_POOL_SIZE;
const MAX_DSC_SLIDE: u64 = 0x8_0000_0000;
const V95_CSSC_DEFERRED_CAP: usize = 16_384;
const V95_CSSC_BRANCH_REACH: u64 = 0x07fc_0000;
const V95_PA_TO_UNSLID_CAP: usize = 262_144;
const V95_PENDING_EXEC_CAP: usize = 4096;
const V95_RESERVE_TAIL_CAP: usize = 32_768;
const V95_ACTIVE_SLACK_CAP: usize = 16_384;
const V95_SLACK_MIN_FREE: u16 = 8;
const V95_MAX_STANDALONE_SEGS_PER_TASK: usize = 64;
const V95_PA_SHADOW_CACHE_CAP: usize = 512;

static V95_CSSC_DEFER_LOGGED: AtomicU64 = AtomicU64::new(0);
static V95_CSSC_SKIP_LOGGED: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];

fn v95_cssc_skip_slot(reason: &str) -> usize {
    match reason {
        "fips" => 0,
        "no_slide" => 1,
        "unslid_fips" => 2,
        "unmapped_va" => 3,
        "protected_pa" => 4,
        "dsc_header" => 5,
        "macho_header" => 6,
        "unencodable" => 7,
        "inconsistent" => 8,
        _ => 9,
    }
}

fn log_v95_cssc_skip(reason: &str, pc: u64, insn: u32) {
    let slot = v95_cssc_skip_slot(reason);
    if V95_CSSC_SKIP_LOGGED[slot].fetch_add(1, Ordering::Relaxed) < 4 {
        xh_core::logi!("v95: cssc skip {reason} pc {pc:#x} insn {insn:#010x}");
    }
}

#[inline]
fn read_le_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

#[inline]
fn read_le_u64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

#[inline]
fn read_atomic_u32(page_pa: u64, word_idx: usize) -> u32 {
    // SAFETY: `page_pa` is a verified 4 KiB guest RAM page and `word_idx < 1024`.
    unsafe { (&*((page_pa as usize as *const AtomicU32).add(word_idx))).load(Ordering::Acquire) }
}

#[inline]
fn write_atomic_u32(page_pa: u64, word_idx: usize, val: u32) {
    // SAFETY: `page_pa` is a verified 4 KiB RWX guest RAM page and `word_idx < 1024`.
    unsafe { (&*((page_pa as usize as *const AtomicU32).add(word_idx))).store(val, Ordering::Release) }
}

#[inline]
fn write_pool_u32(pool_base: u64, pool_size: u64, byte_off: u64, val: u32) {
    debug_assert!((byte_off & 3) == 0 && byte_off.saturating_add(4) <= pool_size);
    // SAFETY: `pool_base..pool_base + pool_size` is our RWX trampoline pool mapping and `byte_off` is 4-byte aligned in bounds.
    unsafe { (&*(pool_base.wrapping_add(byte_off) as usize as *const AtomicU32)).store(val, Ordering::Release) }
}

#[inline]
fn read_page_words_atomic(page_pa: u64) -> [u32; 1024] {
    let mut words = [0u32; 1024];
    for (i, w) in words.iter_mut().enumerate() {
        *w = read_atomic_u32(page_pa, i);
    }
    words
}

struct DscDylibHeaderInfo {
    unslid_vmaddr: u64,
    is_fips: bool,
    fips_unslid_range: Option<(u64, u64)>,
    slack: Vec<(u64, u16, u16)>,
}

struct DyldCacheHeaderInfo {
    unslid_base: u64,
    mapping0_size: u64,
    mapping0_max_prot: u32,
    subcache_off: u32,
    subcache_cnt: u32,
}

fn parse_dyld_cache_header_info(page: &[u8]) -> Option<DyldCacheHeaderInfo> {
    if page.len() < 24 || !is_dyld_cache_header_bytes(page) {
        return None;
    }
    let mapping_off = read_le_u32(page, 16)? as usize;
    let mapping_cnt = read_le_u32(page, 20)?;
    if mapping_cnt == 0 || mapping_off.checked_add(32).is_none_or(|end| end > page.len()) {
        return None;
    }
    let unslid_base = read_le_u64(page, mapping_off)?;
    if (unslid_base & 0xfff) != 0 || !(UNSLID_DSC_LO..UNSLID_DSC_HI).contains(&unslid_base) {
        return None;
    }
    let mapping0_size = read_le_u64(page, mapping_off + 8)?;
    let mapping0_max_prot = read_le_u32(page, mapping_off + 24)?;
    let (subcache_off, subcache_cnt) = if mapping_off >= 0x190 && page.len() >= 0x190 {
        (read_le_u32(page, 0x188)?, read_le_u32(page, 0x18c)?)
    } else {
        (0, 0)
    };
    Some(DyldCacheHeaderInfo { unslid_base, mapping0_size, mapping0_max_prot, subcache_off, subcache_cnt })
}

struct MachoTextLayout {
    filetype: u32,
    flags: u32,
    cmds_end: usize,
    seg_vmaddr: u64,
    seg_vmsize: u64,
    is_fips: bool,
    raw_sects: Vec<(u64, u64)>,
}

fn parse_macho_text_layout(page: &[u8]) -> Option<MachoTextLayout> {
    if page.len() < 4096 {
        return None;
    }
    let (magic, cputype, filetype, ncmds, sizeofcmds, flags) = (
        read_le_u32(page, 0)?,
        read_le_u32(page, 4)?,
        read_le_u32(page, 12)?,
        read_le_u32(page, 16)?,
        read_le_u32(page, 20)?,
        read_le_u32(page, 24)?,
    );
    if magic != 0xfeed_facf || cputype != 0x0100_000c || ncmds == 0 || sizeofcmds == 0 {
        return None;
    }
    let cmds_end = 32usize.checked_add(sizeofcmds as usize)?;
    if cmds_end > 64 * 1024 {
        return None;
    }
    let limit = page.len().min(cmds_end);

    let mut at = 32usize;
    let mut text_seg: Option<(u64, u64)> = None;
    let mut raw_sects: Vec<(u64, u64)> = Vec::new();
    let mut has_text_section = false;
    let mut is_fips = false;

    for _ in 0..ncmds {
        if at + 8 > limit {
            break;
        }
        let (cmd, cmdsize) = (read_le_u32(page, at)?, read_le_u32(page, at + 4)?);
        let cmdsize = cmdsize as usize;
        let next_at = at.checked_add(cmdsize)?;
        if cmdsize < 8 || next_at > cmds_end {
            return None;
        }
        if next_at > limit {
            break;
        }
        if cmd == 0x19 {
            if cmdsize < 72 {
                return None;
            }
            let nsects = read_le_u32(page, at + 64)? as usize;
            let sects_bytes = nsects.checked_mul(80)?;
            if 72usize.checked_add(sects_bytes).is_none_or(|need| need > cmdsize) {
                return None;
            }
            let is_text = page.get(at + 8..at + 24).is_some_and(|s| s.starts_with(b"__TEXT\0"));
            if is_text {
                let (vmaddr, vmsize) = (read_le_u64(page, at + 24)?, read_le_u64(page, at + 32)?);
                if !(4096..=256 * 1024 * 1024).contains(&vmsize) || (vmaddr & 0xfff) != 0 {
                    return None;
                }
                text_seg = Some((vmaddr, vmsize));
                has_text_section = nsects > 0;
            }
            for k in 0..nsects {
                let s = at + 72 + k * 80;
                if page.get(s..s + 16).is_some_and(|nm| nm.starts_with(b"__fips_hmacs\0")) {
                    is_fips = true;
                }
                if is_text {
                    let (addr, size) = (read_le_u64(page, s + 32)?, read_le_u64(page, s + 40)?);
                    if size > 0 {
                        raw_sects.push((addr, size));
                    }
                }
            }
        }
        at = next_at;
    }

    let (seg_vmaddr, seg_vmsize) = text_seg?;
    if !has_text_section {
        return None;
    }
    Some(MachoTextLayout { filetype, flags, cmds_end, seg_vmaddr, seg_vmsize, is_fips, raw_sects })
}

fn collect_text_slack_gaps(
    seg_vmaddr: u64,
    seg_vmsize: u64,
    reserved_prefix_end: u64,
    raw_sects: &[(u64, u64)],
) -> Option<Vec<(u64, u16, u16)>> {
    let seg_end = seg_vmaddr.checked_add(seg_vmsize)?;
    let mut taken: Vec<(u64, u64)> = Vec::with_capacity(raw_sects.len() + 1);
    let prefix_hi = seg_vmaddr.saturating_add(reserved_prefix_end).min(seg_end);
    if prefix_hi > seg_vmaddr {
        taken.push((seg_vmaddr, prefix_hi));
    }
    for &(addr, size) in raw_sects {
        let lo = addr.max(seg_vmaddr);
        let hi = addr.saturating_add(size).min(seg_end);
        if lo < hi {
            taken.push((lo, hi));
        }
    }
    taken.sort_unstable();

    let mut slack = Vec::new();
    let mut push_gap = |prev_end: u64, next_start: u64| {
        let gap_lo = prev_end.saturating_add(31) & !15;
        let gap_hi = next_start & !3;
        let mut va = gap_lo;
        while va < gap_hi {
            let page_base = va & !0xfff;
            let page_next = page_base.saturating_add(4096).min(gap_hi);
            let off_lo = (va - page_base) as usize;
            let off_hi = (page_next - page_base) as usize;
            if off_hi.saturating_sub(off_lo) >= 32 {
                slack.push((page_base, off_lo as u16, off_hi as u16));
            }
            va = page_next;
        }
    };

    let mut cursor = seg_vmaddr;
    for (t_lo, t_hi) in taken {
        if t_lo > cursor {
            push_gap(cursor, t_lo);
        }
        cursor = cursor.max(t_hi);
    }
    if seg_end > cursor {
        push_gap(cursor, seg_end);
    }
    Some(slack)
}

fn parse_dsc_dylib_header(page: &[u8]) -> Option<DscDylibHeaderInfo> {
    let layout = parse_macho_text_layout(page)?;
    if layout.filetype != xh_core::insn::MH_DYLIB
        || (layout.flags & 0x8000_0000) == 0
        || !(UNSLID_DSC_LO..UNSLID_DSC_HI).contains(&layout.seg_vmaddr)
    {
        return None;
    }
    if layout.is_fips {
        let fips_unslid_range = find_macho_fips_text(page).map(|(rel, sz)| {
            (
                layout.seg_vmaddr.wrapping_add(rel) & !0xfff,
                layout.seg_vmaddr.wrapping_add(rel).wrapping_add(sz).wrapping_add(0xfff) & !0xfff,
            )
        });
        return Some(DscDylibHeaderInfo {
            unslid_vmaddr: layout.seg_vmaddr,
            is_fips: true,
            fips_unslid_range,
            slack: Vec::new(),
        });
    }
    let slack =
        collect_text_slack_gaps(layout.seg_vmaddr, layout.seg_vmsize, layout.cmds_end as u64, &layout.raw_sects)?;
    Some(DscDylibHeaderInfo { unslid_vmaddr: layout.seg_vmaddr, is_fips: false, fips_unslid_range: None, slack })
}

/// Parses a standalone ARM64 Mach-O header page (`MH_EXECUTE`, `MH_DYLIB`, `MH_DYLINKER`, or `MH_BUNDLE`, without
/// `MH_DYLIB_IN_CACHE`) and returns `(header_end_off, safe_off, seg_vmsize, slack_gaps)`, where `header_end_off` is
/// `(32 + sizeofcmds)` rounded up to 4 bytes and `safe_off` is `macho_signed_header_bytes`, skipping `__fips_hmacs`
/// images. Each gap is `(page_offset_from_seg_vmaddr, off_lo, off_hi)` strictly past `safe_off`.
#[allow(clippy::type_complexity)]
fn parse_standalone_exec_header(page: &[u8]) -> Option<(u64, u64, u64, Vec<(u64, u16, u16)>)> {
    let layout = parse_macho_text_layout(page)?;
    if (layout.flags & 0x8000_0000) != 0
        || !matches!(
            layout.filetype,
            2 | xh_core::insn::MH_DYLIB | xh_core::insn::MH_DYLINKER | xh_core::insn::MH_BUNDLE
        )
        || layout.is_fips
        || find_macho_fips_text(page).is_some()
    {
        return None;
    }
    let mut hdr_words = [0u32; 8];
    for (i, w) in hdr_words.iter_mut().enumerate() {
        *w = read_le_u32(page, i * 4)?;
    }
    let signed_hdr_bytes = xh_core::insn::macho_signed_header_bytes(&hdr_words)?;
    let safe_off = (signed_hdr_bytes + 4095) & !4095;
    let header_end_off = (32u64.saturating_add(u64::from(hdr_words[5]))).div_ceil(4).saturating_mul(4).min(safe_off);
    let slack = collect_text_slack_gaps(layout.seg_vmaddr, layout.seg_vmsize, safe_off, &layout.raw_sects)?
        .into_iter()
        .map(|(page_va, off_lo, off_hi)| (page_va - layout.seg_vmaddr, off_lo, off_hi))
        .collect();
    Some((header_end_off, safe_off, layout.seg_vmsize, slack))
}

#[inline]
fn is_terminal_exec_tail_insn(w: u32) -> bool {
    w == 0xd65f_03c0 // RET
        || w == 0xd65f_0bff // RETAA
        || w == 0xd65f_0fff // RETAB
        || (w & 0xffc0_001f) == 0x5500_001f // RETAASPPC / RETABSPPC #imm
        || (w & 0xffff_fbe0) == 0xd65f_0be0 // RETAASPPCR / RETABSPPCR Xm
        || (w & 0xffe0_001f) == 0xd420_0000 // BRK #imm
        || w == 0xd440_0000 // HLT #0
        || (w & 0xfc00_0000) == 0x1400_0000 // B #imm26 (not BL 0x9400_0000)
        || (w & 0xffff_fc1f) == 0xd61f_0000 // BR Xn
        || (w & 0xffff_fc1f) == 0xd61f_081f // BRAAZ Xn
        || (w & 0xffff_fc1f) == 0xd61f_0c1f // BRABZ Xn
        || (w & 0xffff_fc00) == 0xd71f_0800 // BRAA Xn, Xm
        || (w & 0xffff_fc00) == 0xd71f_0c00 // BRAB Xn, Xm
}

/// Inspects an executable 4 KiB code page for trailing zero padding (`>= 48 B`) after a terminal ARM64 instruction
/// (`RET`/`RETAA`/`RETAB`/`BRK #imm`/`HLT #0`/`B`/`BR*`) on a proven executable code page (`last_nz >= 16`
/// and [`xh_core::insn::is_proven_v95_code_page`]) when no header-gap slot is near.
/// Enforces a 16-byte safety buffer after `last_nz`, 16-byte start alignment, and >= 32 usable trailing bytes.
pub fn find_exec_page_trailing_zero_slack(words: &[u32]) -> Option<(u16, u16)> {
    if words.len() != 1024 || is_dyld_cache_header(words) || xh_core::insn::is_macho_header_page(words) {
        return None;
    }
    let tz = words.iter().rev().take_while(|&&w| w == 0).count();
    if tz < 12 || tz >= words.len() {
        return None;
    }
    let last_nz = words.len() - 1 - tz;
    if last_nz < 16 || !is_terminal_exec_tail_insn(words[last_nz]) {
        return None;
    }
    if !xh_core::insn::is_proven_v95_code_page(words, last_nz + 1) {
        return None;
    }
    let off_lo = ((last_nz + 1) * 4 + 16 + 15) & !15;
    if 4096usize.saturating_sub(off_lo) < 32 {
        return None;
    }
    Some((off_lo as u16, 4096))
}

/// Inspects page 0 (`hdr_va`) of a dyld shared-cache dylib (`MH_DYLIB_IN_CACHE`) and returns unowned zero-slack
/// `(slid_page_va, off_lo, off_hi)` intervals inside its `__TEXT` segment past `cmds_end` and between sections
/// (skipping FIPS `__fips_hmacs` images and section payloads, with a >=16-byte safety buffer + 16-byte start alignment
/// and >=32-byte chunk minimum; `pick_slack_slot` still prefers non-header tail pages `prefix_off == 0` first).
pub fn find_dsc_dylib_text_slack_candidates(hdr_va: u64, page: &[u8]) -> Vec<(u64, u16, u16)> {
    if (hdr_va & 0xfff) != 0 {
        return Vec::new();
    }
    let Some(info) = parse_dsc_dylib_header(page) else {
        return Vec::new();
    };
    if info.is_fips {
        return Vec::new();
    }
    let slide = hdr_va.wrapping_sub(info.unslid_vmaddr);
    info.slack.into_iter().map(|(u_va, lo, hi)| (slide.wrapping_add(u_va), lo, hi)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct V95SlackSlot {
    unslid_va: u64,
    prefix_off: u16,
    cur_off: u16,
    end_off: u16,
    prefix_fp: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskSlide {
    Known(u64),
    Inconsistent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShadowPatchOp {
    pub va: u64,
    pub offset: u64,
    pub size: u64,
    pub band_idx: Option<u8>,
}

/// Up to 8 `(guest_va, ram_fd_off, size, band_idx)` mappings to install in the trapping task after patching a site
/// (trampoline/band pool first, caller page last).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShadowPatchOps {
    pub ops: [ShadowPatchOp; 8],
    pub len: usize,
}

impl ShadowPatchOps {
    #[inline]
    pub fn push_dedup(&mut self, va: u64, fd_off: u64) {
        self.push_dedup_sized(va, fd_off, 4096, None);
    }

    #[inline]
    pub fn push_dedup_sized(&mut self, va: u64, fd_off: u64, size: u64, band_idx: Option<u8>) {
        if va == 0 {
            return;
        }
        if self.ops[..self.len].iter().any(|o| o.va == va && o.offset == fd_off && o.size == size) {
            return;
        }
        if self.len < self.ops.len() {
            self.ops[self.len] = ShadowPatchOp { va, offset: fd_off, size, band_idx };
            self.len += 1;
        }
    }
}

#[derive(Default)]
struct UserCsscShadowPool {
    host_base: u64,
    size: u64,
    fd_off: u64,
    next_slot: u32,
    max_slots: u32,
    free_slots: Vec<u32>,
}

impl UserCsscShadowPool {
    #[inline]
    fn slot_host_va(&self, slot_idx: u32) -> Option<u64> {
        if self.host_base == 0 || slot_idx >= self.max_slots {
            return None;
        }
        let off = u64::from(slot_idx) * 4096;
        if off.saturating_add(4096) > self.size {
            return None;
        }
        Some(self.host_base.wrapping_add(off))
    }

    #[inline]
    fn slot_fd_off(&self, slot_idx: u32) -> u64 {
        self.fd_off.wrapping_add(u64::from(slot_idx) * 4096)
    }

    fn alloc_slot(&mut self) -> Option<(u32, u64, u64)> {
        if self.host_base == 0 {
            return None;
        }
        let slot_idx = if let Some(recycled) = self.free_slots.pop() {
            recycled
        } else if self.next_slot < self.max_slots {
            let s = self.next_slot;
            self.next_slot += 1;
            s
        } else {
            if !V95_CSSC_SHADOW_FULL_LOGGED.swap(true, Ordering::Relaxed) {
                xh_core::loge!("v95: user CSSC shadow pool full ({} pages)", self.max_slots);
            }
            return None;
        };
        let Some(host_va) = self.slot_host_va(slot_idx) else {
            self.free_slots.push(slot_idx);
            return None;
        };
        let fd_off = self.slot_fd_off(slot_idx);
        Some((slot_idx, host_va, fd_off))
    }
}

/// Per-task 4 KiB CSSC trampoline page allocated in top of `__PAGEZERO` (`0x0ffe0_0000..0x1_0000_0000`).
#[derive(Clone, Copy, Debug)]
struct StandaloneTrampPage {
    va: u64,
    slot_idx: u32,
    cursor: u16,
}

#[derive(Clone, Copy, Debug)]
struct ShadowPageEntry {
    slot_idx: u32,
    orig_fp: u64,
    has_tramp: bool,
    has_caller: bool,
}

struct StandaloneExecSeg {
    hdr_va: u64,
    hdr_fp: u64,
    code_lo: u64,
    safe_lo: u64,
    seg_end: u64,
    exec_pages: std::collections::HashMap<u64, u64>,
    candidate_slack: std::collections::HashMap<u64, Vec<(u16, u16)>>,
    promoted_keys: std::collections::HashSet<(u64, u16)>,
    active_slack: Vec<V95SlackSlot>,
    reserve_tail_pages: std::collections::BTreeSet<u64>,
    slack_prefix_fps: std::collections::HashMap<u64, Vec<(u16, u64)>>,
    fp_mismatch_strikes: std::collections::HashSet<(u64, u16)>,
    shadow_pages: std::collections::HashMap<u64, ShadowPageEntry>,
    patched_pcs: std::collections::HashSet<u64>,
    unpatchable_pcs: std::collections::HashSet<u64>,
    deferred_sites: Vec<(u64, u32)>,
    promoted_log: Vec<u64>,
    retrying: bool,
}

#[derive(Default)]
struct UserCsscPool {
    host_base: u64,
    size: u64,
    fd_off: u64,
    cursor: u64,
    disabled: bool,
}

#[derive(Clone, Copy, Debug)]
struct UserCsscBandPool {
    idx: u8,
    unslid_base: u64,
    slice_off: u64,
    cursor: u64,
    disabled: bool,
}

#[derive(Default)]
struct UserCsscBandPools {
    host_base: u64,
    size: u64,
    fd_off: u64,
    bands: Vec<UserCsscBandPool>,
}

impl UserCsscBandPools {
    fn band_for_unslid_va(&self, unslid_va: u64) -> Option<UserCsscBandPool> {
        self.bands
            .iter()
            .find(|b| {
                !b.disabled
                    && (b.unslid_base..b.unslid_base.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE))
                        .contains(&unslid_va)
            })
            .copied()
    }
}

struct MainDscSubcacheReader {
    main_base: u64,
    main_end: u64,
    array_off: u32,
    array_cnt: u32,
    pages: std::collections::HashMap<u64, [u8; 4096]>,
}

impl MainDscSubcacheReader {
    fn page_range(&self) -> (u64, u64) {
        let start = u64::from(self.array_off);
        let end = start.saturating_add(u64::from(self.array_cnt) * 56);
        let first = self.main_base.wrapping_add(start & !0xfff);
        let last = self.main_base.wrapping_add(end.saturating_sub(1) & !0xfff);
        (first, last)
    }

    fn wants_page(&self, unslid_va: u64) -> bool {
        let (first, last) = self.page_range();
        (first..=last).contains(&unslid_va) && !self.pages.contains_key(&unslid_va)
    }

    fn feed_page(&mut self, unslid_va: u64, bytes: &[u8]) {
        if bytes.len() == 4096 && self.wants_page(unslid_va) {
            let mut copy = [0u8; 4096];
            copy.copy_from_slice(bytes);
            self.pages.insert(unslid_va, copy);
        }
    }

    fn is_complete(&self) -> bool {
        let (first, last) = self.page_range();
        let mut p = first;
        while p <= last {
            if !self.pages.contains_key(&p) {
                return false;
            }
            p = p.wrapping_add(4096);
        }
        true
    }

    fn extract_band_bases(&self) -> Vec<u64> {
        let (first, last) = self.page_range();
        let mut buf = Vec::with_capacity(((last - first) / 4096 + 1) as usize * 4096);
        let mut p = first;
        while p <= last {
            let Some(pg) = self.pages.get(&p) else { return Vec::new() };
            buf.extend_from_slice(pg);
            p = p.wrapping_add(4096);
        }
        let rel_start = (u64::from(self.array_off) & 0xfff) as usize;
        let cnt = self.array_cnt as usize;
        let Some(arr) = buf.get(rel_start..rel_start + cnt * 56) else { return Vec::new() };
        if cnt == 0 || arr[24] != b'.' {
            return Vec::new();
        }
        let mut prev_vm_off = 0u64;
        let mut prev_is_data = false;
        let mut out = Vec::new();
        for i in 0..cnt {
            let ent = &arr[i * 56..(i + 1) * 56];
            let Some(vm_off) = read_le_u64(ent, 16) else { break };
            let sfx_raw = &ent[24..56];
            let sfx_end = sfx_raw.iter().position(|&b| b == 0).unwrap_or(32);
            let sfx = &sfx_raw[..sfx_end];
            let is_special = sfx.ends_with(b".dylddata")
                || sfx.ends_with(b".dyldreadonly")
                || sfx.ends_with(b".dyldlinkedit")
                || sfx.ends_with(b".symbols");
            let t_va = self.main_base.saturating_add(vm_off);
            let gap_ok = if i == 0 {
                t_va.saturating_sub(self.main_end) >= 0x0010_0000
            } else {
                !prev_is_data && vm_off.saturating_sub(prev_vm_off) >= 0x0010_0000
            };
            if !is_special && vm_off >= 0x40_0000 && (vm_off & 0x003f_ffff) == 0 && gap_ok {
                out.push(t_va.wrapping_sub(crate::mem::USER_CSSC_BAND_POOL_SIZE));
            }
            prev_vm_off = vm_off;
            prev_is_data = sfx.ends_with(b".dyldreadonly") || sfx.ends_with(b".dylddata");
        }
        out
    }
}

#[derive(Default)]
struct V95UserCsscState {
    task_slides: std::collections::HashMap<u64, TaskSlide>,
    seen_slides: std::collections::HashSet<u64>,
    hdr_fps: std::collections::HashMap<u64, u64>,
    fips_unslid_ranges: Vec<(u64, u64)>,
    exec_pages: std::collections::HashMap<u64, u64>,
    pa_to_unslid: std::collections::HashMap<u64, u64>,
    pending_exec_pages: std::collections::HashMap<u64, Vec<(u64, u64)>>,
    scanned_hdrs: std::collections::HashSet<u64>,
    candidate_slack: std::collections::HashMap<u64, Vec<(u16, u16)>>,
    promoted_keys: std::collections::HashSet<(u64, u16)>,
    active_slack: Vec<V95SlackSlot>,
    reserve_tail_pages: std::collections::BTreeSet<u64>,
    slack_prefix_fps: std::collections::HashMap<u64, Vec<(u16, u64)>>,
    fp_mismatch_strikes: std::collections::HashSet<(u64, u16)>,
    shadow_pages: std::collections::HashMap<u64, ShadowPageEntry>,
    patched_pcs: std::collections::HashSet<u64>,
    unpatchable_pcs: std::collections::HashSet<u64>,
    deferred_sites: Vec<(u64, u32)>,
    /// Unslid pages whose slack or nearby band was promoted since the last [`V95UserCsscState::retry_deferred_near`].
    promoted_log: Vec<u64>,
    /// True while deferred sites are retried (a re-deferral is not a new deferral).
    retrying: bool,
    task_exec_segs: std::collections::HashMap<u64, Vec<StandaloneExecSeg>>,
    task_tramp_pages: std::collections::HashMap<u64, Vec<StandaloneTrampPage>>,
    user_pool: UserCsscPool,
    band_pools: UserCsscBandPools,
    blocked_band_bases: std::collections::HashSet<u64>,
    main_dsc_subcache: Option<MainDscSubcacheReader>,
    main_subcache_done: bool,
    shadow_pool: UserCsscShadowPool,
    /// Shared PA-keyed standalone shadow pages (`aligned_pa -> (slot_idx, orig_fp)`), lowered for 1-word
    /// `PAuth_LR`/`CPA` only (never VA-dependent CSSC `B` patches) and kept globally across task exits.
    pa_v95_shadows: std::collections::HashMap<u64, (u32, u64)>,
}

/// First 32-bit word index safe to patch/lower on `page_va`, preserving Mach-O header and load commands up to
/// `va_lo` (`code_lo`) and `32 + sizeofcmds`.
#[inline]
fn macho_shadow_code_start(page_va: u64, va_lo: u64, words: &[u32]) -> usize {
    let n = words.len() as u64;
    let seg_code_start = if page_va < va_lo { (va_lo - page_va).div_ceil(4).min(n) as usize } else { 0 };
    let hdr_code_start = if xh_core::insn::is_macho_header_page(words) && words.len() >= 6 {
        (32u64.saturating_add(u64::from(words[5]))).div_ceil(4).min(n) as usize
    } else {
        0
    };
    seg_code_start.max(hdr_code_start)
}

static V95_USER_CSSC: std::sync::OnceLock<std::sync::RwLock<V95UserCsscState>> = std::sync::OnceLock::new();

fn v95_user_cssc_state() -> &'static std::sync::RwLock<V95UserCsscState> {
    V95_USER_CSSC.get_or_init(|| std::sync::RwLock::new(V95UserCsscState::default()))
}

enum SlackCheck {
    Ok((usize, u64, [u32; 24], usize, u32)),
    Skip,
    Dead,
}

enum SlackRelayCheck {
    Ok((usize, u64, [u32; 24], usize, u32, u32, u32)),
    Skip,
    Dead,
}

/// Shared mutable view over either the unslid DSC slack domain or a task's standalone executable `__TEXT` segment.
struct CsscSlackMut<'a> {
    va_lo: u64,
    va_hi: u64,
    safe_lo: u64,
    fips_ranges: &'a [(u64, u64)],
    check_global_fips: bool,
    exec_pages: &'a mut std::collections::HashMap<u64, u64>,
    candidate_slack: &'a mut std::collections::HashMap<u64, Vec<(u16, u16)>>,
    promoted_keys: &'a mut std::collections::HashSet<(u64, u16)>,
    active_slack: &'a mut Vec<V95SlackSlot>,
    reserve_tail_pages: &'a mut std::collections::BTreeSet<u64>,
    slack_prefix_fps: &'a mut std::collections::HashMap<u64, Vec<(u16, u64)>>,
    fp_mismatch_strikes: &'a mut std::collections::HashSet<(u64, u16)>,
    shadow_pool: &'a mut UserCsscShadowPool,
    shadow_pages: &'a mut std::collections::HashMap<u64, ShadowPageEntry>,
    patched_pcs: &'a mut std::collections::HashSet<u64>,
    unpatchable_pcs: &'a mut std::collections::HashSet<u64>,
    deferred_sites: &'a mut Vec<(u64, u32)>,
    promoted_log: &'a mut Vec<u64>,
    retrying: &'a mut bool,
    user_pool: Option<&'a mut UserCsscPool>,
    band_pools: Option<&'a mut UserCsscBandPools>,
    standalone_tramp: Option<&'a mut Vec<StandaloneTrampPage>>,
}

impl<'a> CsscSlackMut<'a> {
    #[inline]
    fn is_excluded(&self, va: u64) -> bool {
        (self.check_global_fips && va_in_user_fips(va)) || self.fips_ranges.iter().any(|&(lo, hi)| va >= lo && va < hi)
    }

    fn ensure_shadow_page(
        &mut self,
        page_va: u64,
        guest_pa: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
    ) -> Option<(u32, u64, u64)> {
        if let Some(&entry) = self.shadow_pages.get(&page_va) {
            let host_va = self.shadow_pool.slot_host_va(entry.slot_idx)?;
            let fd_off = self.shadow_pool.slot_fd_off(entry.slot_idx);
            return Some((entry.slot_idx, host_va, fd_off));
        }
        if self.shadow_pool.host_base == 0 || !is_valid_pa(guest_pa) || self.is_excluded(page_va) {
            return None;
        }
        let (slot_idx, host_va, fd_off) = self.shadow_pool.alloc_slot()?;
        let words = read_page_words_atomic(guest_pa);
        if is_dyld_cache_header(&words) {
            self.shadow_pool.free_slots.push(slot_idx);
            return None;
        }
        let orig_fp = page_fingerprint(&words);
        let mut sh_words = words;
        if self.standalone_tramp.is_some() {
            let code_start = macho_shadow_code_start(page_va, self.va_lo, &sh_words);
            let (cnt, _) =
                xh_core::insn::text_fixup_v95(&mut sh_words, code_start, !v95_host_has_pauth_lr(), !v95_host_has_cpa());
            if cnt > 0 {
                V95_USER_PAGES.fetch_add(1, Ordering::Relaxed);
                V95_USER_WORDS.fetch_add(u64::from(cnt), Ordering::Relaxed);
            }
        }
        for (i, &w) in sh_words.iter().enumerate() {
            write_atomic_u32(host_va, i, w);
        }
        flush_icache(host_va, 4096);
        self.shadow_pages.insert(page_va, ShadowPageEntry { slot_idx, orig_fp, has_tramp: false, has_caller: false });
        V95_USER_CSSC_SHADOW_PAGES.fetch_add(1, Ordering::Relaxed);
        Some((slot_idx, host_va, fd_off))
    }

    fn promote_page_range(
        &mut self,
        page_va: u64,
        page_pa: u64,
        off_lo: u16,
        off_hi: u16,
        is_valid_pa: &impl Fn(u64) -> bool,
        slack_counter: &AtomicU64,
    ) -> bool {
        if (off_lo & 3) != 0 || (off_hi & 3) != 0 || off_lo >= off_hi || usize::from(off_hi) > 4096 {
            return false;
        }
        if self.promoted_keys.contains(&(page_va, off_lo)) || !is_valid_pa(page_pa) || self.is_excluded(page_va) {
            return false;
        }
        let words = read_page_words_atomic(page_pa);
        if is_dyld_cache_header(&words) {
            return false;
        }
        let w_lo = usize::from(off_lo / 4);
        let w_hi = usize::from(off_hi / 4);
        if words[w_lo..w_hi].iter().any(|&w| w != 0) {
            return false;
        }
        let prefix_fp = page_fingerprint(&words[..w_lo]);
        self.promoted_keys.insert((page_va, off_lo));
        if off_lo > 0 {
            let fps = self.slack_prefix_fps.entry(page_va).or_default();
            if !fps.iter().any(|&(off, _)| off == off_lo) {
                fps.push((off_lo, prefix_fp));
            }
        }
        self.reserve_tail_pages.remove(&page_va);
        if self.promoted_log.len() < 4096 {
            self.promoted_log.push(page_va);
        }
        let slot = V95SlackSlot { unslid_va: page_va, prefix_off: off_lo, cur_off: off_lo, end_off: off_hi, prefix_fp };
        let pos = self.active_slack.partition_point(|s| (s.unslid_va, s.prefix_off) < (page_va, off_lo));
        self.active_slack.insert(pos, slot);
        slack_counter.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn register_exec_page(
        &mut self,
        page_va: u64,
        page_pa: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        _flush_icache: &impl Fn(u64, usize),
        slack_counter: &AtomicU64,
        mut pa_to_unslid: Option<&mut std::collections::HashMap<u64, u64>>,
    ) -> bool {
        if !(self.va_lo & !0xfff..self.va_hi).contains(&page_va) {
            return false;
        }
        if self.exec_pages.get(&page_va).copied() == Some(page_pa) && !self.candidate_slack.contains_key(&page_va) {
            return false;
        }
        let old_pa = self.exec_pages.insert(page_va, page_pa);
        if old_pa != Some(page_pa) && !self.fp_mismatch_strikes.is_empty() {
            self.fp_mismatch_strikes.retain(|&(va, _)| va != page_va);
        }
        if let Some(ref mut p2u) = pa_to_unslid {
            if let Some(prev) = old_pa {
                if prev != page_pa && p2u.get(&prev) == Some(&page_va) {
                    p2u.remove(&prev);
                }
            }
            if p2u.len() < V95_PA_TO_UNSLID_CAP || p2u.contains_key(&page_pa) {
                p2u.insert(page_pa, page_va);
            }
        }

        let mut promoted_any = false;
        if let Some(cands) = self.candidate_slack.remove(&page_va) {
            let mut remaining = Vec::new();
            for (off_lo, off_hi) in cands {
                if self.promoted_keys.contains(&(page_va, off_lo)) {
                    continue;
                }
                if self.promote_page_range(page_va, page_pa, off_lo, off_hi, is_valid_pa, slack_counter) {
                    promoted_any = true;
                } else {
                    remaining.push((off_lo, off_hi));
                }
            }
            if !remaining.is_empty() {
                self.candidate_slack.insert(page_va, remaining);
            }
        }

        if !promoted_any
            && page_va >= self.safe_lo
            && !self.is_excluded(page_va)
            && is_valid_pa(page_pa)
            && !self.slack_prefix_fps.contains_key(&page_va)
        {
            let active_idx = self.active_slack.partition_point(|s| s.unslid_va < page_va);
            let has_active = self.active_slack.get(active_idx).is_some_and(|s| s.unslid_va == page_va);
            if !has_active && read_atomic_u32(page_pa, 1023) == 0 && read_atomic_u32(page_pa, 1012) == 0 {
                let near_lo = page_va.saturating_sub(0x0010_0000);
                let near_hi = page_va.saturating_add(0x0010_0000);
                let s_lo = self.active_slack.partition_point(|s| s.unslid_va < near_lo);
                let s_hi = self.active_slack.partition_point(|s| s.unslid_va <= near_hi);
                let has_nearby_room =
                    self.active_slack[s_lo..s_hi].iter().any(|s| s.end_off.saturating_sub(s.cur_off) >= 128);
                if !has_nearby_room && self.active_slack.len() < V95_ACTIVE_SLACK_CAP {
                    let words = read_page_words_atomic(page_pa);
                    if let Some((off_lo, off_hi)) = find_exec_page_trailing_zero_slack(&words) {
                        if self.promote_page_range(page_va, page_pa, off_lo, off_hi, is_valid_pa, slack_counter) {
                            promoted_any = true;
                        }
                    }
                } else if self.reserve_tail_pages.len() < V95_RESERVE_TAIL_CAP {
                    self.reserve_tail_pages.insert(page_va);
                }
            }
        }

        promoted_any
    }

    fn harvest_reserve_slack_near(
        &mut self,
        pc: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        slack_counter: &AtomicU64,
    ) -> usize {
        if self.reserve_tail_pages.is_empty() || self.active_slack.len() >= V95_ACTIVE_SLACK_CAP {
            return 0;
        }
        let reach = V95_CSSC_BRANCH_REACH.saturating_sub(0x1000);
        let lo = pc.saturating_sub(reach);
        let hi = pc.saturating_add(reach);
        let mut cands = Vec::with_capacity(512.min(self.reserve_tail_pages.len()));
        {
            let mut bwd = self.reserve_tail_pages.range(lo..=pc).rev();
            let mut fwd = if pc < hi { Some(self.reserve_tail_pages.range(pc + 1..=hi)) } else { None };
            while cands.len() < 512 {
                let b = bwd.next().copied();
                let f = fwd.as_mut().and_then(|it| it.next().copied());
                match (b, f) {
                    (None, None) => break,
                    (Some(x), Some(y)) => {
                        cands.push(x);
                        if cands.len() < 512 {
                            cands.push(y);
                        }
                    }
                    (Some(x), None) | (None, Some(x)) => cands.push(x),
                }
            }
        }
        let mut promoted = 0usize;
        for cand in cands {
            if self.active_slack.len() >= V95_ACTIVE_SLACK_CAP || promoted >= 128 {
                break;
            }
            self.reserve_tail_pages.remove(&cand);
            if cand < self.safe_lo || self.is_excluded(cand) || self.slack_prefix_fps.contains_key(&cand) {
                continue;
            }
            let Some(&pa) = self.exec_pages.get(&cand) else {
                continue;
            };
            if !is_valid_pa(pa) {
                continue;
            }
            let words = read_page_words_atomic(pa);
            if let Some((off_lo, off_hi)) = find_exec_page_trailing_zero_slack(&words) {
                if self.promote_page_range(cand, pa, off_lo, off_hi, is_valid_pa, slack_counter) {
                    promoted += 1;
                }
            }
        }
        promoted
    }

    #[allow(clippy::result_large_err)]
    fn validate_slot_prefix(
        &mut self,
        idx: usize,
        min_bytes: u16,
        is_valid_pa: &impl Fn(u64) -> bool,
    ) -> Result<(u64, [u32; 1024]), SlackCheck> {
        let slot = self.active_slack[idx];
        if self.is_excluded(slot.unslid_va) {
            return Err(SlackCheck::Dead);
        }
        // Once a slack page has a copy-on-patch shadow page, validate from the immutable shadow host VA
        // so XNU guest page eviction never kills active >128 MiB slack slots.
        let (slot_words, slot_src_pa, has_caller_on_slot) =
            if let Some(sh) = self.shadow_pages.get(&slot.unslid_va).copied() {
                let Some(sh_host) = self.shadow_pool.slot_host_va(sh.slot_idx) else {
                    return Err(SlackCheck::Dead);
                };
                (read_page_words_atomic(sh_host), sh_host, sh.has_caller || self.standalone_tramp.is_some())
            } else {
                let Some(&slot_pa) = self.exec_pages.get(&slot.unslid_va) else {
                    return Err(SlackCheck::Dead);
                };
                if !is_valid_pa(slot_pa) {
                    return Err(SlackCheck::Dead);
                }
                (read_page_words_atomic(slot_pa), slot_pa, false)
            };
        if slot.prefix_off > 0
            && !has_caller_on_slot
            && page_fingerprint(&slot_words[..usize::from(slot.prefix_off / 4)]) != slot.prefix_fp
        {
            if self.fp_mismatch_strikes.insert((slot.unslid_va, slot.prefix_off)) {
                return Err(SlackCheck::Skip);
            }
            return Err(SlackCheck::Dead);
        }
        self.fp_mismatch_strikes.remove(&(slot.unslid_va, slot.prefix_off));
        if slot.end_off.saturating_sub(slot.cur_off) < min_bytes {
            return Err(SlackCheck::Skip);
        }
        let start_w = usize::from(slot.cur_off / 4);
        let need_w = usize::from(min_bytes / 4);
        if start_w + need_w > 1024 || slot_words[start_w..start_w + need_w].iter().any(|&w| w != 0) {
            return Err(SlackCheck::Dead);
        }
        Ok((slot_src_pa, slot_words))
    }

    fn prune_dead_slack_slots(&mut self, dead: &mut Vec<usize>, selected_idx: Option<&mut usize>) {
        if dead.is_empty() {
            return;
        }
        dead.sort_unstable();
        dead.dedup();
        if let Some(sel_idx) = selected_idx {
            let shift = dead.partition_point(|&d| d < *sel_idx);
            *sel_idx -= shift;
        }
        for &d in dead.iter().rev() {
            let removed = self.active_slack.remove(d);
            self.fp_mismatch_strikes.remove(&(removed.unslid_va, removed.prefix_off));
        }
    }

    fn validate_slack_idx(&mut self, idx: usize, pc: u64, insn: u32, is_valid_pa: &impl Fn(u64) -> bool) -> SlackCheck {
        let slot = self.active_slack[idx];
        let avail_words = usize::from(slot.end_off.saturating_sub(slot.cur_off) / 4);
        let stub_va = slot.unslid_va.wrapping_add(u64::from(slot.cur_off));
        let mut buf = [0u32; 24];
        let n = xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, stub_va, pc.wrapping_add(4), &mut buf);
        if n == 0 || n > avail_words {
            return SlackCheck::Skip;
        }
        let Some(b_insn) = xnuhost_abi::stub::enc_b_pc(pc, stub_va) else {
            return SlackCheck::Skip;
        };
        let slot_src_pa = match self.validate_slot_prefix(idx, (n * 4) as u16, is_valid_pa) {
            Ok((pa, _)) => pa,
            Err(res) => return res,
        };
        SlackCheck::Ok((idx, slot_src_pa, buf, n, b_insn))
    }

    fn validate_relay_slack_idx(
        &mut self,
        idx: usize,
        pc: u64,
        insn: u32,
        pool_stub_va: u64,
        need_n: usize,
        is_valid_pa: &impl Fn(u64) -> bool,
    ) -> SlackRelayCheck {
        let slot = self.active_slack[idx];
        if slot.end_off.saturating_sub(slot.cur_off) < 8 {
            return SlackRelayCheck::Skip;
        }
        let relay_in_va = slot.unslid_va.wrapping_add(u64::from(slot.cur_off));
        let relay_out_va = relay_in_va.wrapping_add(4);
        let ret_pc = pc.wrapping_add(4);
        if pc.abs_diff(relay_in_va) >= V95_CSSC_BRANCH_REACH
            || relay_in_va.abs_diff(pool_stub_va) >= V95_CSSC_BRANCH_REACH
            || relay_out_va.abs_diff(ret_pc) >= V95_CSSC_BRANCH_REACH
        {
            return SlackRelayCheck::Skip;
        }
        let (Some(b_caller), Some(b_to_pool), Some(b_to_ret)) = (
            xnuhost_abi::stub::enc_b_pc(pc, relay_in_va),
            xnuhost_abi::stub::enc_b_pc(relay_in_va, pool_stub_va),
            xnuhost_abi::stub::enc_b_pc(relay_out_va, ret_pc),
        ) else {
            return SlackRelayCheck::Skip;
        };
        let mut buf = [0u32; 24];
        if xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, pool_stub_va, relay_out_va, &mut buf) != need_n {
            return SlackRelayCheck::Skip;
        }
        let slot_src_pa = match self.validate_slot_prefix(idx, 8, is_valid_pa) {
            Ok((pa, _)) => pa,
            Err(SlackCheck::Dead) => return SlackRelayCheck::Dead,
            Err(_) => return SlackRelayCheck::Skip,
        };
        SlackRelayCheck::Ok((idx, slot_src_pa, buf, need_n, b_caller, b_to_pool, b_to_ret))
    }

    fn pick_slack_slot(
        &mut self,
        pc: u64,
        insn: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
    ) -> Option<(usize, u64, [u32; 24], usize, u32)> {
        let mut probe = [0u32; 24];
        let need_n = xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, pc, pc.wrapping_add(4), &mut probe);
        if need_n == 0 {
            return None;
        }
        let need_bytes = (need_n * 4) as u16;
        let range_lo = pc.saturating_sub(V95_CSSC_BRANCH_REACH + 4096);
        let range_hi = pc.saturating_add(V95_CSSC_BRANCH_REACH);
        let lo_idx = self.active_slack.partition_point(|s| s.unslid_va < range_lo);
        let hi_idx = self.active_slack.partition_point(|s| s.unslid_va <= range_hi);

        let mut dead: Vec<usize> = Vec::new();
        let mut selected: Option<(usize, u64, [u32; 24], usize, u32)> = None;

        'outer: for want_prefix in [false, true] {
            let mut top4: [(u64, usize); 4] = [(u64::MAX, usize::MAX); 4];
            for idx in lo_idx..hi_idx {
                let slot = self.active_slack[idx];
                if (slot.prefix_off > 0) != want_prefix {
                    continue;
                }
                if self.is_excluded(slot.unslid_va)
                    || (!self.shadow_pages.contains_key(&slot.unslid_va)
                        && !self.exec_pages.contains_key(&slot.unslid_va))
                {
                    dead.push(idx);
                    continue;
                }
                if slot.end_off.saturating_sub(slot.cur_off) < need_bytes {
                    continue;
                }
                let stub_va = slot.unslid_va.wrapping_add(u64::from(slot.cur_off));
                let dist = pc.abs_diff(stub_va);
                if dist >= V95_CSSC_BRANCH_REACH {
                    continue;
                }
                if dist < top4[3].0 {
                    top4[3] = (dist, idx);
                    let mut k = 3;
                    while k > 0 && top4[k].0 < top4[k - 1].0 {
                        top4.swap(k, k - 1);
                        k -= 1;
                    }
                }
            }
            for &(dist, idx) in &top4 {
                if dist == u64::MAX {
                    break;
                }
                match self.validate_slack_idx(idx, pc, insn, is_valid_pa) {
                    SlackCheck::Ok(hit) => {
                        selected = Some(hit);
                        break 'outer;
                    }
                    SlackCheck::Dead => dead.push(idx),
                    SlackCheck::Skip => {}
                }
            }
            for idx in lo_idx..hi_idx {
                if top4.iter().any(|&(_, ti)| ti == idx) || dead.contains(&idx) {
                    continue;
                }
                let slot = self.active_slack[idx];
                if (slot.prefix_off > 0) != want_prefix || slot.end_off.saturating_sub(slot.cur_off) < need_bytes {
                    continue;
                }
                let stub_va = slot.unslid_va.wrapping_add(u64::from(slot.cur_off));
                if pc.abs_diff(stub_va) >= V95_CSSC_BRANCH_REACH {
                    continue;
                }
                match self.validate_slack_idx(idx, pc, insn, is_valid_pa) {
                    SlackCheck::Ok(hit) => {
                        selected = Some(hit);
                        break 'outer;
                    }
                    SlackCheck::Dead => dead.push(idx),
                    SlackCheck::Skip => {}
                }
            }
        }

        let sel_idx = selected.as_mut().map(|hit| &mut hit.0);
        self.prune_dead_slack_slots(&mut dead, sel_idx);
        selected
    }

    #[allow(clippy::type_complexity)]
    fn pick_relay_slack_slot(
        &mut self,
        pc: u64,
        insn: u32,
        pool_stub_va: u64,
        need_n: usize,
        is_valid_pa: &impl Fn(u64) -> bool,
    ) -> Option<(usize, u64, [u32; 24], usize, u32, u32, u32)> {
        let reach = V95_CSSC_BRANCH_REACH;
        let inter_lo = pc.saturating_sub(reach).max(pool_stub_va.saturating_sub(reach)).saturating_sub(4096);
        let inter_hi = pc.saturating_add(reach).min(pool_stub_va.saturating_add(reach));
        if inter_lo > inter_hi {
            return None;
        }
        let lo_idx = self.active_slack.partition_point(|s| s.unslid_va < inter_lo);
        let hi_idx = self.active_slack.partition_point(|s| s.unslid_va <= inter_hi);

        let mut dead: Vec<usize> = Vec::new();
        #[allow(clippy::type_complexity)]
        let mut selected: Option<(usize, u64, [u32; 24], usize, u32, u32, u32)> = None;

        'outer: for want_prefix in [false, true] {
            for idx in lo_idx..hi_idx {
                if dead.contains(&idx) {
                    continue;
                }
                let slot = self.active_slack[idx];
                if (slot.prefix_off > 0) != want_prefix {
                    continue;
                }
                if self.is_excluded(slot.unslid_va)
                    || (!self.shadow_pages.contains_key(&slot.unslid_va)
                        && !self.exec_pages.contains_key(&slot.unslid_va))
                {
                    dead.push(idx);
                    continue;
                }
                match self.validate_relay_slack_idx(idx, pc, insn, pool_stub_va, need_n, is_valid_pa) {
                    SlackRelayCheck::Ok(hit) => {
                        selected = Some(hit);
                        break 'outer;
                    }
                    SlackRelayCheck::Dead => dead.push(idx),
                    SlackRelayCheck::Skip => {}
                }
            }
        }

        let sel_idx = selected.as_mut().map(|hit| &mut hit.0);
        self.prune_dead_slack_slots(&mut dead, sel_idx);
        selected
    }

    #[inline]
    fn pc_in_direct_pool_reach(&self, pc: u64) -> bool {
        if self.standalone_tramp.is_some()
            && self.shadow_pool.host_base != 0
            && pc >= STANDALONE_TRAMP_HI
            && pc.abs_diff(STANDALONE_TRAMP_HI - 4096) < V95_CSSC_BRANCH_REACH
        {
            return true;
        }
        if self.user_pool.as_ref().is_some_and(|p| {
            p.host_base != 0
                && !p.disabled
                && p.size != 0
                && p.cursor >= 96
                && pc.abs_diff(USER_CSSC_POOL_UNSLID_BASE) < V95_CSSC_BRANCH_REACH
        }) {
            return true;
        }
        self.band_pools.as_ref().is_some_and(|bp| {
            bp.host_base != 0
                && bp
                    .bands
                    .iter()
                    .any(|b| !b.disabled && b.cursor >= 96 && pc.abs_diff(b.unslid_base) < V95_CSSC_BRANCH_REACH)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn patch_single_site(
        &mut self,
        pc: u64,
        insn: u32,
        caller_page: u64,
        caller_pa: u64,
        word_idx: usize,
        allow_defer: bool,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> Option<(Option<ShadowPatchOp>, (u64, u64))> {
        if let Some(rep) = xh_core::insn::v95_one_word(insn) {
            let (_, caller_sh_host, caller_sh_off) =
                self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;
            write_atomic_u32(caller_sh_host, word_idx, rep);
            flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
            if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
                e.has_caller = true;
            }
            self.patched_pcs.insert(pc);
            patched_counter.fetch_add(1, Ordering::Relaxed);
            return Some((None, (caller_page, caller_sh_off)));
        }

        let mut unencodable = false;
        let mut pool_candidate: Option<(u64, u64, u64, u32, [u32; 24], usize)> = None;
        #[allow(clippy::type_complexity)]
        let mut band_candidate: Option<(usize, u64, u64, u64, u32, [u32; 24], usize)> = None;
        #[allow(clippy::type_complexity)]
        let mut standalone_tramp_candidate: Option<(Option<usize>, u64, u64, u64, u16, u32, [u32; 24], usize)> = None;
        let mut relay_info: Option<(u64, u64, u64, u64, usize)> = None;
        let need_pool_probe = self.user_pool.as_ref().is_some_and(|p| p.host_base != 0 && !p.disabled && p.size != 0)
            || self.band_pools.as_ref().is_some_and(|bp| bp.host_base != 0 && !bp.bands.is_empty())
            || (self.standalone_tramp.is_some() && self.shadow_pool.host_base != 0);
        let mut probed_need_n = 0usize;
        if need_pool_probe {
            let mut probe = [0u32; 24];
            probed_need_n = xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, pc, pc.wrapping_add(4), &mut probe);
            if probed_need_n == 0 {
                unencodable = true;
            }
        }
        if !unencodable && probed_need_n != 0 {
            let need_n = probed_need_n;
            let need_bytes = (need_n * 4) as u64;
            if let Some(pool) = self.user_pool.as_deref() {
                if pool.host_base != 0 && !pool.disabled && pool.size != 0 && pool.cursor >= need_bytes {
                    let new_cursor = pool.cursor - need_bytes;
                    let stub_unslid_va = USER_CSSC_POOL_UNSLID_BASE.wrapping_add(new_cursor);
                    let dist = pc.abs_diff(stub_unslid_va);
                    if dist < V95_CSSC_BRANCH_REACH {
                        if let Some(b_insn) = xnuhost_abi::stub::enc_b_pc(pc, stub_unslid_va) {
                            let mut buf = [0u32; 24];
                            if xnuhost_abi::stub::emit_v95_cssc_stub_user(
                                insn,
                                stub_unslid_va,
                                pc.wrapping_add(4),
                                &mut buf,
                            ) == need_n
                            {
                                pool_candidate = Some((pool.host_base, pool.size, new_cursor, b_insn, buf, need_n));
                            }
                        }
                    } else if dist < V95_CSSC_BRANCH_REACH.saturating_mul(2) {
                        relay_info = Some((pool.host_base, pool.size, new_cursor, stub_unslid_va, need_n));
                    }
                }
            }
            if pool_candidate.is_none() {
                if let Some(bp) = self.band_pools.as_deref() {
                    if bp.host_base != 0 && !bp.bands.is_empty() {
                        let mut best_dist = u64::MAX;
                        for (bi, b) in bp.bands.iter().enumerate() {
                            if b.disabled
                                || b.cursor < need_bytes
                                || b.slice_off.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE) > bp.size
                            {
                                continue;
                            }
                            let new_cursor = b.cursor - need_bytes;
                            let stub_unslid_va = b.unslid_base.wrapping_add(new_cursor);
                            let dist = pc.abs_diff(stub_unslid_va);
                            if dist >= V95_CSSC_BRANCH_REACH || dist >= best_dist {
                                continue;
                            }
                            if let Some(b_insn) = xnuhost_abi::stub::enc_b_pc(pc, stub_unslid_va) {
                                let mut buf = [0u32; 24];
                                if xnuhost_abi::stub::emit_v95_cssc_stub_user(
                                    insn,
                                    stub_unslid_va,
                                    pc.wrapping_add(4),
                                    &mut buf,
                                ) == need_n
                                {
                                    best_dist = dist;
                                    band_candidate = Some((bi, bp.host_base, bp.size, new_cursor, b_insn, buf, need_n));
                                }
                            }
                        }
                    }
                }
            }
            if pool_candidate.is_none() && band_candidate.is_none() && self.shadow_pool.host_base != 0 {
                if let (Some(tramps), Some(need_bytes16)) =
                    (self.standalone_tramp.as_deref(), u16::try_from(need_bytes).ok().filter(|&b| b <= 4096))
                {
                    for (ti, tp) in tramps.iter().enumerate() {
                        if tp.cursor < need_bytes16 {
                            continue;
                        }
                        let cand_cursor = tp.cursor - need_bytes16;
                        let stub_va = tp.va.wrapping_add(u64::from(cand_cursor));
                        if pc.abs_diff(stub_va) >= V95_CSSC_BRANCH_REACH {
                            continue;
                        }
                        let Some(b_insn) = xnuhost_abi::stub::enc_b_pc(pc, stub_va) else {
                            continue;
                        };
                        let mut buf = [0u32; 24];
                        if xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, stub_va, pc.wrapping_add(4), &mut buf)
                            != need_n
                        {
                            continue;
                        }
                        let Some(tramp_host) = self.shadow_pool.slot_host_va(tp.slot_idx) else {
                            continue;
                        };
                        let tramp_off = self.shadow_pool.slot_fd_off(tp.slot_idx);
                        standalone_tramp_candidate =
                            Some((Some(ti), tp.va, tramp_off, tramp_host, cand_cursor, b_insn, buf, need_n));
                        break;
                    }
                    if standalone_tramp_candidate.is_none() && tramps.len() < STANDALONE_TRAMP_MAX_PAGES_PER_TASK {
                        let new_va = STANDALONE_TRAMP_HI.wrapping_sub(((tramps.len() as u64) + 1) << 12);
                        let cand_cursor = 4096u16 - need_bytes16;
                        let stub_va = new_va.wrapping_add(u64::from(cand_cursor));
                        if new_va >= STANDALONE_TRAMP_LO && pc.abs_diff(stub_va) < V95_CSSC_BRANCH_REACH {
                            if let Some(b_insn) = xnuhost_abi::stub::enc_b_pc(pc, stub_va) {
                                let mut buf = [0u32; 24];
                                if xnuhost_abi::stub::emit_v95_cssc_stub_user(
                                    insn,
                                    stub_va,
                                    pc.wrapping_add(4),
                                    &mut buf,
                                ) == need_n
                                {
                                    standalone_tramp_candidate =
                                        Some((None, new_va, 0, 0, cand_cursor, b_insn, buf, need_n));
                                }
                            }
                        }
                    }
                }
            }
        }
        if unencodable {
            if allow_defer {
                log_v95_cssc_skip("unencodable", pc, insn);
                self.unpatchable_pcs.insert(pc);
            }
            return None;
        }
        if let Some((pool_host, pool_size, new_cursor, b_insn, buf, need_n)) = pool_candidate {
            let (_, caller_sh_host, caller_sh_off) =
                self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;
            for (k, &w) in buf[..need_n].iter().enumerate() {
                write_pool_u32(pool_host, pool_size, new_cursor + (k * 4) as u64, w);
            }
            flush_icache(pool_host.wrapping_add(new_cursor), need_n * 4);
            if let Some(pool) = self.user_pool.as_deref_mut() {
                pool.cursor = new_cursor;
            }
            V95_USER_CSSC_POOL_STUBS.fetch_add(1, Ordering::Relaxed);
            write_atomic_u32(caller_sh_host, word_idx, b_insn);
            flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
            if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
                e.has_caller = true;
            }
            self.patched_pcs.insert(pc);
            patched_counter.fetch_add(1, Ordering::Relaxed);
            return Some((None, (caller_page, caller_sh_off)));
        }
        if let Some((bi, bp_host, bp_size, new_cursor, b_insn, buf, need_n)) = band_candidate {
            let (_, caller_sh_host, caller_sh_off) =
                self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;
            let (band_unslid_base, band_slice_off, band_fd_off, band_idx) = {
                let bp = self.band_pools.as_deref_mut()?;
                let b = &mut bp.bands[bi];
                let write_off = b.slice_off.wrapping_add(new_cursor);
                for (k, &w) in buf[..need_n].iter().enumerate() {
                    write_pool_u32(bp_host, bp_size, write_off + (k * 4) as u64, w);
                }
                flush_icache(bp_host.wrapping_add(write_off), need_n * 4);
                b.cursor = new_cursor;
                (b.unslid_base, b.slice_off, bp.fd_off, b.idx)
            };
            V95_USER_CSSC_POOL_STUBS.fetch_add(1, Ordering::Relaxed);
            write_atomic_u32(caller_sh_host, word_idx, b_insn);
            flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
            if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
                e.has_caller = true;
            }
            self.patched_pcs.insert(pc);
            patched_counter.fetch_add(1, Ordering::Relaxed);
            return Some((
                Some(ShadowPatchOp {
                    va: band_unslid_base,
                    offset: band_fd_off.wrapping_add(band_slice_off),
                    size: crate::mem::USER_CSSC_BAND_POOL_SIZE,
                    band_idx: Some(band_idx),
                }),
                (caller_page, caller_sh_off),
            ));
        }
        if let Some((existing_idx, tramp_va, mut tramp_off, mut tramp_host, new_cursor, b_insn, buf, need_n)) =
            standalone_tramp_candidate
        {
            let (_, caller_sh_host, caller_sh_off) =
                self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;
            let tp_idx = match existing_idx {
                Some(ti) => ti,
                None => {
                    let (slot_idx, host_va, fd_off) = self.shadow_pool.alloc_slot()?;
                    // SAFETY: `host_va` is a valid 4096-byte RWX slot in `shadow_pool`.
                    unsafe { std::ptr::write_bytes(host_va as usize as *mut u8, 0, 4096) };
                    flush_icache(host_va, 4096);
                    tramp_host = host_va;
                    tramp_off = fd_off;
                    let tramps = self.standalone_tramp.as_deref_mut()?;
                    tramps.push(StandaloneTrampPage { va: tramp_va, slot_idx, cursor: 4096 });
                    tramps.len() - 1
                }
            };
            let start_w = usize::from(new_cursor / 4);
            for (k, &w) in buf[..need_n].iter().enumerate() {
                write_atomic_u32(tramp_host, start_w + k, w);
            }
            flush_icache(tramp_host.wrapping_add(u64::from(new_cursor)), need_n * 4);
            if let Some(tramps) = self.standalone_tramp.as_deref_mut() {
                tramps[tp_idx].cursor = new_cursor;
            }
            V95_USER_CSSC_POOL_STUBS.fetch_add(1, Ordering::Relaxed);
            write_atomic_u32(caller_sh_host, word_idx, b_insn);
            flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
            if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
                e.has_caller = true;
            }
            self.patched_pcs.insert(pc);
            patched_counter.fetch_add(1, Ordering::Relaxed);
            return Some((
                Some(ShadowPatchOp { va: tramp_va, offset: tramp_off, size: 4096, band_idx: None }),
                (caller_page, caller_sh_off),
            ));
        }
        if let Some((pool_host, pool_size, new_cursor, pool_stub_va, need_n)) = relay_info {
            let mut picked_relay = self.pick_relay_slack_slot(pc, insn, pool_stub_va, need_n, is_valid_pa);
            if picked_relay.is_none() {
                let midpoint = (pc / 2).saturating_add(pool_stub_va / 2);
                if self.harvest_reserve_slack_near(midpoint, is_valid_pa, slack_counter) > 0 {
                    picked_relay = self.pick_relay_slack_slot(pc, insn, pool_stub_va, need_n, is_valid_pa);
                }
            }
            if let Some((slot_idx, slot_src_pa, buf, n, b_caller, b_pool, b_ret)) = picked_relay {
                let cur_off = self.active_slack[slot_idx].cur_off;
                let slot_va = self.active_slack[slot_idx].unslid_va;
                let (_, slot_sh_host, slot_sh_off) =
                    self.ensure_shadow_page(slot_va, slot_src_pa, is_valid_pa, flush_icache)?;
                let (_, caller_sh_host, caller_sh_off) =
                    self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;

                for (k, &w) in buf[..n].iter().enumerate() {
                    write_pool_u32(pool_host, pool_size, new_cursor + (k * 4) as u64, w);
                }
                flush_icache(pool_host.wrapping_add(new_cursor), n * 4);
                if let Some(pool) = self.user_pool.as_deref_mut() {
                    pool.cursor = new_cursor;
                }
                V95_USER_CSSC_POOL_STUBS.fetch_add(1, Ordering::Relaxed);
                V95_USER_CSSC_RELAY_STUBS.fetch_add(1, Ordering::Relaxed);

                let start_w = usize::from(cur_off / 4);
                write_atomic_u32(slot_sh_host, start_w, b_pool);
                write_atomic_u32(slot_sh_host, start_w + 1, b_ret);
                flush_icache(slot_sh_host.wrapping_add(u64::from(cur_off)), 8);
                if let Some(e) = self.shadow_pages.get_mut(&slot_va) {
                    e.has_tramp = true;
                }
                let new_cur = cur_off.wrapping_add(8);
                self.active_slack[slot_idx].cur_off = new_cur;
                if self.active_slack[slot_idx].end_off.saturating_sub(new_cur) < V95_SLACK_MIN_FREE {
                    self.active_slack.remove(slot_idx);
                }

                write_atomic_u32(caller_sh_host, word_idx, b_caller);
                flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
                if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
                    e.has_caller = true;
                }
                self.patched_pcs.insert(pc);
                patched_counter.fetch_add(1, Ordering::Relaxed);
                return Some((
                    Some(ShadowPatchOp { va: slot_va, offset: slot_sh_off, size: 4096, band_idx: None }),
                    (caller_page, caller_sh_off),
                ));
            }
        }

        let mut picked = self.pick_slack_slot(pc, insn, is_valid_pa);
        let mut need_bytes = 0usize;
        if picked.is_none() {
            let mut probe = [0u32; 24];
            let probe_n = xnuhost_abi::stub::emit_v95_cssc_stub_user(insn, pc, pc.wrapping_add(4), &mut probe);
            if probe_n == 0 {
                if allow_defer {
                    log_v95_cssc_skip("unencodable", pc, insn);
                    self.unpatchable_pcs.insert(pc);
                }
                return None;
            }
            need_bytes = probe_n * 4;
            if self.harvest_reserve_slack_near(pc, is_valid_pa, slack_counter) > 0 {
                picked = self.pick_slack_slot(pc, insn, is_valid_pa);
            }
        }

        let Some((slot_idx, slot_src_pa, buf, n, b_insn)) = picked else {
            if allow_defer
                && self.deferred_sites.len() < V95_CSSC_DEFERRED_CAP
                && !self.deferred_sites.iter().any(|&(p, _)| p == pc)
            {
                self.deferred_sites.push((pc, insn));
                if !*self.retrying {
                    V95_USER_CSSC_DEFERRED.fetch_add(1, Ordering::Relaxed);
                }
                if !*self.retrying && V95_CSSC_DEFER_LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
                    let mut active_slots = 0usize;
                    let mut free = 0usize;
                    let mut nearest_dist = u64::MAX;
                    for slot in self.active_slack.iter() {
                        let avail = usize::from(slot.end_off.saturating_sub(slot.cur_off));
                        if avail >= need_bytes {
                            active_slots += 1;
                            free += avail;
                            let stub_va = slot.unslid_va.wrapping_add(u64::from(slot.cur_off));
                            nearest_dist = nearest_dist.min(pc.abs_diff(stub_va));
                        }
                    }
                    xh_core::logi!(
                        "v95: cssc deferred pc {pc:#x} insn {insn:#010x} (active_slots={active_slots}, \
                         free={free} B, nearest_dist={nearest_dist:#x})"
                    );
                }
            }
            return None;
        };

        let cur_off = self.active_slack[slot_idx].cur_off;
        let slot_va = self.active_slack[slot_idx].unslid_va;
        let (_, slot_sh_host, slot_sh_off) =
            self.ensure_shadow_page(slot_va, slot_src_pa, is_valid_pa, flush_icache)?;
        let (_, caller_sh_host, caller_sh_off) =
            self.ensure_shadow_page(caller_page, caller_pa, is_valid_pa, flush_icache)?;

        let start_w = usize::from(cur_off / 4);
        for (k, &w) in buf[..n].iter().enumerate() {
            write_atomic_u32(slot_sh_host, start_w + k, w);
        }
        flush_icache(slot_sh_host.wrapping_add(u64::from(cur_off)), n * 4);
        if let Some(e) = self.shadow_pages.get_mut(&slot_va) {
            e.has_tramp = true;
        }
        let new_cur = cur_off.wrapping_add((n * 4) as u16);
        self.active_slack[slot_idx].cur_off = new_cur;
        if self.active_slack[slot_idx].end_off.saturating_sub(new_cur) < V95_SLACK_MIN_FREE {
            self.active_slack.remove(slot_idx);
        }

        write_atomic_u32(caller_sh_host, word_idx, b_insn);
        flush_icache(caller_sh_host.wrapping_add((word_idx * 4) as u64), 4);
        if let Some(e) = self.shadow_pages.get_mut(&caller_page) {
            e.has_caller = true;
        }
        self.patched_pcs.insert(pc);
        patched_counter.fetch_add(1, Ordering::Relaxed);
        Some((
            Some(ShadowPatchOp { va: slot_va, offset: slot_sh_off, size: 4096, band_idx: None }),
            (caller_page, caller_sh_off),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_patch_site(
        &mut self,
        va_slide: u64,
        pc: u64,
        insn: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> ShadowPatchOps {
        let mut ops = ShadowPatchOps::default();
        if (pc & 3) != 0 || !(self.va_lo..self.va_hi).contains(&pc) {
            return ops;
        }
        if self.is_excluded(pc) {
            log_v95_cssc_skip(if self.check_global_fips { "fips" } else { "unslid_fips" }, pc, insn);
            return ops;
        }
        if self.unpatchable_pcs.contains(&pc) {
            return ops;
        }
        let caller_page = pc & !0xfff;
        let word_idx = ((pc & 0xfff) >> 2) as usize;
        if self.patched_pcs.contains(&pc) {
            let Some(&caller_sh) = self.shadow_pages.get(&caller_page) else {
                return ops;
            };
            let Some(caller_sh_host) = self.shadow_pool.slot_host_va(caller_sh.slot_idx) else {
                return ops;
            };
            let caller_sh_off = self.shadow_pool.slot_fd_off(caller_sh.slot_idx);
            let w = read_atomic_u32(caller_sh_host, word_idx);
            if (w & 0xfc00_0000) == 0x1400_0000 {
                let imm26 = (((w & 0x03ff_ffff) as i32) << 6) >> 6;
                let target_va = pc.wrapping_add_signed(i64::from(imm26) * 4);
                let target_page = target_va & !0xfff;
                if (STANDALONE_TRAMP_LO..STANDALONE_TRAMP_HI).contains(&target_page) {
                    if let Some(tp) = self
                        .standalone_tramp
                        .as_deref()
                        .and_then(|tramps| tramps.iter().find(|tp| tp.va == target_page))
                    {
                        ops.push_dedup(tp.va, self.shadow_pool.slot_fd_off(tp.slot_idx));
                    }
                } else if let Some(&slot_sh) = self.shadow_pages.get(&target_page) {
                    if slot_sh.has_tramp {
                        ops.push_dedup(
                            target_page.wrapping_add(va_slide),
                            self.shadow_pool.slot_fd_off(slot_sh.slot_idx),
                        );
                    }
                } else if let Some(bp) = self.band_pools.as_deref() {
                    if let Some(b) = bp.band_for_unslid_va(target_va) {
                        ops.push_dedup_sized(
                            b.unslid_base.wrapping_add(va_slide),
                            bp.fd_off.wrapping_add(b.slice_off),
                            crate::mem::USER_CSSC_BAND_POOL_SIZE,
                            Some(b.idx),
                        );
                    }
                }
            }
            ops.push_dedup(caller_page.wrapping_add(va_slide), caller_sh_off);
            V95_USER_CSSC_RETRAP.fetch_add(1, Ordering::Relaxed);
            return ops;
        }
        let Some(&caller_pa) = self.exec_pages.get(&caller_page) else {
            log_v95_cssc_skip("unmapped_va", pc, insn);
            return ops;
        };
        if !is_valid_pa(caller_pa) {
            log_v95_cssc_skip("protected_pa", pc, insn);
            return ops;
        }
        let caller_words = read_page_words_atomic(caller_pa);
        if is_dyld_cache_header(&caller_words) {
            log_v95_cssc_skip("dsc_header", pc, insn);
            self.unpatchable_pcs.insert(pc);
            return ops;
        }
        let code_start = macho_shadow_code_start(caller_page, self.va_lo, &caller_words);
        if word_idx < code_start {
            log_v95_cssc_skip("macho_header", pc, insn);
            self.unpatchable_pcs.insert(pc);
            return ops;
        }
        if caller_words[word_idx] != insn {
            return ops;
        }

        let Some((first_slot, (caller_u, caller_off))) = self.patch_single_site(
            pc,
            insn,
            caller_page,
            caller_pa,
            word_idx,
            true,
            is_valid_pa,
            flush_icache,
            patched_counter,
            slack_counter,
        ) else {
            return ops;
        };
        if let Some(tramp) = first_slot {
            ops.push_dedup_sized(tramp.va.wrapping_add(va_slide), tramp.offset, tramp.size, tramp.band_idx);
        }

        // Same-page CSSC sibling pass: keep 1-word lowering everywhere, and only speculate multi-word stubs on
        // standalone segments or DSC pages within direct pool/band reach (preserving unpooled >128 MiB slack).
        let skip_cold_multiword_siblings = (self.user_pool.is_some()
            || self.band_pools.is_some()
            || self.standalone_tramp.is_some())
            && !self.pc_in_direct_pool_reach(caller_page);
        if code_start < caller_words.len()
            && xh_core::insn::is_proven_v95_code_page(&caller_words[code_start..], caller_words.len() - code_start)
        {
            for j in code_start..1024 {
                if j == word_idx || ops.len + 1 >= ops.ops.len() {
                    continue;
                }
                let sib_pc = caller_page.wrapping_add((j * 4) as u64);
                let sib_insn = caller_words[j];
                if (skip_cold_multiword_siblings && xh_core::insn::v95_one_word(sib_insn).is_none())
                    || self.patched_pcs.contains(&sib_pc)
                    || self.unpatchable_pcs.contains(&sib_pc)
                    || self.is_excluded(sib_pc)
                    || !xh_core::insn::is_v95_cssc_code_word(&caller_words, code_start, j)
                {
                    continue;
                }
                if read_atomic_u32(caller_pa, j) != sib_insn {
                    continue;
                }
                if let Some((Some(tramp), _)) = self.patch_single_site(
                    sib_pc,
                    sib_insn,
                    caller_page,
                    caller_pa,
                    j,
                    false,
                    is_valid_pa,
                    flush_icache,
                    patched_counter,
                    slack_counter,
                ) {
                    ops.push_dedup_sized(tramp.va.wrapping_add(va_slide), tramp.offset, tramp.size, tramp.band_idx);
                }
            }
        }
        ops.push_dedup(caller_u.wrapping_add(va_slide), caller_off);
        ops
    }

    fn retry_deferred_near(
        &mut self,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) {
        let promoted = std::mem::take(self.promoted_log);
        if promoted.is_empty() || self.deferred_sites.is_empty() {
            return;
        }
        let all = std::mem::take(self.deferred_sites);
        let (near, far): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|&(pc, _)| promoted.iter().any(|&va| pc.abs_diff(va) < V95_CSSC_BRANCH_REACH));
        *self.deferred_sites = far;
        *self.retrying = true;
        for (pc, insn) in near {
            let _ = self.try_patch_site(0, pc, insn, is_valid_pa, flush_icache, patched_counter, slack_counter);
        }
        *self.retrying = false;
    }
}

impl StandaloneExecSeg {
    #[inline]
    fn slack_mut<'a>(
        &'a mut self,
        shadow_pool: &'a mut UserCsscShadowPool,
        standalone_tramp: Option<&'a mut Vec<StandaloneTrampPage>>,
    ) -> CsscSlackMut<'a> {
        CsscSlackMut {
            va_lo: self.code_lo,
            va_hi: self.seg_end.min(SLID_DSC_LO),
            safe_lo: self.safe_lo,
            fips_ranges: &[],
            check_global_fips: true,
            exec_pages: &mut self.exec_pages,
            candidate_slack: &mut self.candidate_slack,
            promoted_keys: &mut self.promoted_keys,
            active_slack: &mut self.active_slack,
            reserve_tail_pages: &mut self.reserve_tail_pages,
            slack_prefix_fps: &mut self.slack_prefix_fps,
            fp_mismatch_strikes: &mut self.fp_mismatch_strikes,
            shadow_pool,
            shadow_pages: &mut self.shadow_pages,
            patched_pcs: &mut self.patched_pcs,
            unpatchable_pcs: &mut self.unpatchable_pcs,
            deferred_sites: &mut self.deferred_sites,
            promoted_log: &mut self.promoted_log,
            retrying: &mut self.retrying,
            user_pool: None,
            band_pools: None,
            standalone_tramp,
        }
    }
}

impl V95UserCsscState {
    #[inline]
    fn dsc_slack_mut(&mut self) -> CsscSlackMut<'_> {
        CsscSlackMut {
            va_lo: UNSLID_DSC_LO,
            va_hi: UNSLID_DSC_HI,
            safe_lo: 0,
            fips_ranges: &self.fips_unslid_ranges,
            check_global_fips: false,
            exec_pages: &mut self.exec_pages,
            candidate_slack: &mut self.candidate_slack,
            promoted_keys: &mut self.promoted_keys,
            active_slack: &mut self.active_slack,
            reserve_tail_pages: &mut self.reserve_tail_pages,
            slack_prefix_fps: &mut self.slack_prefix_fps,
            fp_mismatch_strikes: &mut self.fp_mismatch_strikes,
            shadow_pool: &mut self.shadow_pool,
            shadow_pages: &mut self.shadow_pages,
            patched_pcs: &mut self.patched_pcs,
            unpatchable_pcs: &mut self.unpatchable_pcs,
            deferred_sites: &mut self.deferred_sites,
            promoted_log: &mut self.promoted_log,
            retrying: &mut self.retrying,
            user_pool: Some(&mut self.user_pool),
            band_pools: Some(&mut self.band_pools),
            standalone_tramp: None,
        }
    }

    fn disable_band_containing(&mut self, unslid_va: u64) {
        for b in &mut self.band_pools.bands {
            if !b.disabled
                && (b.unslid_base..b.unslid_base.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE))
                    .contains(&unslid_va)
            {
                b.disabled = true;
                self.blocked_band_bases.insert(b.unslid_base);
                if V95_BAND_OVERLAP_LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
                    xh_core::logi!(
                        "v95: disabling subcache band pool [{:#x}, +{:#x}) after guest page map at {unslid_va:#x}",
                        b.unslid_base,
                        crate::mem::USER_CSSC_BAND_POOL_SIZE
                    );
                }
            }
        }
    }

    fn register_band_pool(&mut self, band_base: u64) -> bool {
        if self.band_pools.host_base == 0
            || (band_base & 0xfff) != 0
            || !(UNSLID_DSC_LO..UNSLID_DSC_HI).contains(&band_base)
            || self.blocked_band_bases.contains(&band_base)
            || self.band_pools.bands.iter().any(|b| b.unslid_base == band_base)
        {
            return false;
        }
        let band_end = band_base.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE);
        let mut pg = band_base;
        while pg < band_end {
            if self.exec_pages.contains_key(&pg) {
                self.blocked_band_bases.insert(band_base);
                return false;
            }
            pg = pg.wrapping_add(4096);
        }
        let idx_usize = self.band_pools.bands.len();
        if idx_usize >= crate::mem::USER_CSSC_MAX_BAND_POOLS || idx_usize >= 64 {
            return false;
        }
        let slice_off = (idx_usize as u64).wrapping_mul(crate::mem::USER_CSSC_BAND_POOL_SIZE);
        if slice_off.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE) > self.band_pools.size {
            return false;
        }
        self.band_pools.bands.push(UserCsscBandPool {
            idx: idx_usize as u8,
            unslid_base: band_base,
            slice_off,
            cursor: crate::mem::USER_CSSC_BAND_POOL_SIZE,
            disabled: false,
        });
        V95_USER_BAND_POOLS_ACTIVE.store(true, Ordering::Release);
        for edge in [band_base, band_base.wrapping_add(crate::mem::USER_CSSC_BAND_POOL_SIZE - 4)] {
            if !self.promoted_log.contains(&edge) {
                self.promoted_log.push(edge);
            }
        }
        true
    }

    fn record_task_slide(&mut self, task_handle: u64, slide: u64) -> Option<u64> {
        if (slide & 0xfff) != 0 || slide > MAX_DSC_SLIDE {
            return None;
        }
        match self.task_slides.get(&task_handle).copied() {
            None => {
                self.task_slides.insert(task_handle, TaskSlide::Known(slide));
                if self.seen_slides.insert(slide) && self.seen_slides.len() <= 16 {
                    xh_core::logi!("v95: cssc observed DSC slide {slide:#x} (task {task_handle})");
                }
                Some(slide)
            }
            Some(TaskSlide::Known(prev)) if prev == slide => Some(slide),
            Some(TaskSlide::Known(prev)) => {
                self.task_slides.insert(task_handle, TaskSlide::Inconsistent);
                self.pending_exec_pages.remove(&task_handle);
                if V95_CSSC_SKIP_LOGGED[v95_cssc_skip_slot("inconsistent")].fetch_add(1, Ordering::Relaxed) < 4 {
                    xh_core::logi!("v95: cssc inconsistent slide for task {task_handle}: prev {prev:#x} vs {slide:#x}");
                }
                None
            }
            Some(TaskSlide::Inconsistent) => None,
        }
    }

    fn promote_page_range(
        &mut self,
        unslid_va: u64,
        page_pa: u64,
        off_lo: u16,
        off_hi: u16,
        is_valid_pa: &impl Fn(u64) -> bool,
        slack_counter: &AtomicU64,
    ) -> bool {
        self.dsc_slack_mut().promote_page_range(unslid_va, page_pa, off_lo, off_hi, is_valid_pa, slack_counter)
    }

    fn finish_main_dsc_subcache_reader(&mut self, reader: MainDscSubcacheReader) -> bool {
        let bases = reader.extract_band_bases();
        let entry_cnt = reader.array_cnt;
        self.main_subcache_done = true;
        V95_MAIN_DSC_SUBCACHE_PENDING.store(false, Ordering::Release);
        let mut added = 0usize;
        for base in bases {
            if self.register_band_pool(base) {
                added += 1;
            }
        }
        let active = self.band_pools.bands.iter().filter(|b| !b.disabled).count();
        xh_core::logi!(
            "v95: user CSSC registered {} subcache band pools (main DSC subCacheArray, {} entries, {} active)",
            added,
            entry_cnt,
            active
        );
        added > 0
    }

    fn register_exec_page(
        &mut self,
        unslid_va: u64,
        page_pa: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        slack_counter: &AtomicU64,
    ) -> bool {
        if !self.band_pools.bands.is_empty() {
            self.disable_band_containing(unslid_va);
        }
        let mut pool = CsscSlackMut {
            va_lo: UNSLID_DSC_LO,
            va_hi: UNSLID_DSC_HI,
            safe_lo: 0,
            fips_ranges: &self.fips_unslid_ranges,
            check_global_fips: false,
            exec_pages: &mut self.exec_pages,
            candidate_slack: &mut self.candidate_slack,
            promoted_keys: &mut self.promoted_keys,
            active_slack: &mut self.active_slack,
            reserve_tail_pages: &mut self.reserve_tail_pages,
            slack_prefix_fps: &mut self.slack_prefix_fps,
            fp_mismatch_strikes: &mut self.fp_mismatch_strikes,
            shadow_pool: &mut self.shadow_pool,
            shadow_pages: &mut self.shadow_pages,
            patched_pcs: &mut self.patched_pcs,
            unpatchable_pcs: &mut self.unpatchable_pcs,
            deferred_sites: &mut self.deferred_sites,
            promoted_log: &mut self.promoted_log,
            retrying: &mut self.retrying,
            user_pool: None,
            band_pools: None,
            standalone_tramp: None,
        };
        pool.register_exec_page(
            unslid_va,
            page_pa,
            is_valid_pa,
            flush_icache,
            slack_counter,
            Some(&mut self.pa_to_unslid),
        )
    }

    #[allow(dead_code)]
    fn harvest_reserve_slack_near(
        &mut self,
        unslid_pc: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        slack_counter: &AtomicU64,
    ) -> usize {
        self.dsc_slack_mut().harvest_reserve_slack_near(unslid_pc, is_valid_pa, slack_counter)
    }

    fn drain_pending_exec_pages(
        &mut self,
        task_handle: u64,
        slide: u64,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        slack_counter: &AtomicU64,
    ) -> bool {
        let Some(pending) = self.pending_exec_pages.remove(&task_handle) else {
            return false;
        };
        let mut promoted_any = false;
        for (p_va, p_pa) in pending {
            if let Some(unslid_va) = p_va.checked_sub(slide) {
                if self.register_exec_page(unslid_va, p_pa, is_valid_pa, flush_icache, slack_counter) {
                    promoted_any = true;
                }
            }
        }
        promoted_any
    }

    #[allow(clippy::too_many_arguments)]
    fn on_standalone_page_mapped(
        &mut self,
        task_handle: u64,
        page_va: u64,
        page_pa: u64,
        page_bytes: &[u8],
        exec_map: bool,
        prot: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> Option<(u64, u64)> {
        if read_le_u32(page_bytes, 0) == Some(0xfeed_facf) {
            if let Some((header_end_off, safe_off, seg_vmsize, slack_offsets)) =
                parse_standalone_exec_header(page_bytes)
            {
                let mut hdr8 = [0u32; 8];
                for (i, w) in hdr8.iter_mut().enumerate() {
                    let val = read_le_u32(page_bytes, i * 4)?;
                    *w = val;
                }
                let hdr_fp = page_fingerprint(&hdr8);
                let code_lo = page_va.saturating_add(header_end_off);
                let safe_lo = page_va.saturating_add(safe_off);
                let seg_end = page_va.saturating_add(seg_vmsize);
                let shadow_pool = &mut self.shadow_pool;
                let segs = self.task_exec_segs.entry(task_handle).or_default();
                let already_exists = segs.iter().any(|s| {
                    s.hdr_va == page_va
                        && s.hdr_fp == hdr_fp
                        && s.code_lo == code_lo
                        && s.safe_lo == safe_lo
                        && s.seg_end == seg_end
                });
                if !already_exists {
                    let mut kept = Vec::with_capacity(segs.len());
                    for seg in std::mem::take(segs) {
                        if seg.seg_end <= page_va || seg.hdr_va >= seg_end {
                            kept.push(seg);
                        } else {
                            for entry in seg.shadow_pages.into_values() {
                                shadow_pool.free_slots.push(entry.slot_idx);
                            }
                        }
                    }
                    *segs = kept;
                    if code_lo < seg_end && segs.len() < V95_MAX_STANDALONE_SEGS_PER_TASK {
                        let mut seg = StandaloneExecSeg {
                            hdr_va: page_va,
                            hdr_fp,
                            code_lo,
                            safe_lo,
                            seg_end,
                            exec_pages: std::collections::HashMap::new(),
                            candidate_slack: std::collections::HashMap::new(),
                            promoted_keys: std::collections::HashSet::new(),
                            active_slack: Vec::new(),
                            reserve_tail_pages: std::collections::BTreeSet::new(),
                            slack_prefix_fps: std::collections::HashMap::new(),
                            fp_mismatch_strikes: std::collections::HashSet::new(),
                            shadow_pages: std::collections::HashMap::new(),
                            patched_pcs: std::collections::HashSet::new(),
                            unpatchable_pcs: std::collections::HashSet::new(),
                            deferred_sites: Vec::new(),
                            promoted_log: Vec::new(),
                            retrying: false,
                        };
                        let seg_hi = seg_end.min(SLID_DSC_LO);
                        for (page_off, off_lo, off_hi) in slack_offsets {
                            let cand_va = page_va.wrapping_add(page_off);
                            if cand_va >= safe_lo && cand_va < seg_hi {
                                let list = seg.candidate_slack.entry(cand_va).or_default();
                                if !list.contains(&(off_lo, off_hi)) {
                                    list.push((off_lo, off_hi));
                                }
                            }
                        }
                        segs.push(seg);
                    }
                }
                if !exec_map {
                    return None;
                }
            }
        }
        if !exec_map {
            return None;
        }
        let V95UserCsscState { shadow_pool, task_exec_segs, task_tramp_pages, pa_v95_shadows, .. } = self;
        let seg_bounds = if let Some(segs) = task_exec_segs.get_mut(&task_handle) {
            if let Some(seg) = segs.iter_mut().find(|s| page_va >= s.hdr_va && page_va < s.seg_end.min(SLID_DSC_LO)) {
                let tramps = task_tramp_pages.entry(task_handle).or_default();
                {
                    let mut pool = seg.slack_mut(shadow_pool, Some(tramps));
                    if pool.register_exec_page(page_va, page_pa, is_valid_pa, flush_icache, slack_counter, None) {
                        pool.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
                    }
                }
                if prot == (xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC) {
                    if let Some(&entry) = seg.shadow_pages.get(&page_va) {
                        return Some((shadow_pool.slot_fd_off(entry.slot_idx), entry.orig_fp));
                    }
                }
                Some((seg.code_lo, seg.safe_lo))
            } else {
                None
            }
        } else {
            None
        };
        if prot != (xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC)
            || shadow_pool.host_base == 0
            || !is_valid_pa(page_pa)
            || is_fips_protected_user_page_lazy(page_pa)
            || page_bytes.len() != 4096
        {
            return None;
        }
        let aligned_pa = page_pa & !0xfff;
        let mut words = [0u32; 1024];
        for (dst, chunk) in words.iter_mut().zip(page_bytes.chunks_exact(4)) {
            *dst = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        let orig_fp = page_fingerprint(&words);
        match pa_v95_shadows.get(&aligned_pa).copied() {
            Some((slot_idx, cached_fp)) if cached_fp == orig_fp => {
                return Some((shadow_pool.slot_fd_off(slot_idx), orig_fp));
            }
            Some((old_slot, _)) => {
                pa_v95_shadows.remove(&aligned_pa);
                shadow_pool.free_slots.push(old_slot);
            }
            None => {}
        }
        let (seg_code_lo, seg_safe_lo) = seg_bounds?;
        if pa_v95_shadows.len() < V95_PA_SHADOW_CACHE_CAP
            && (page_va < seg_safe_lo
                || is_protected_user_page_lazy(page_pa)
                || xh_core::insn::page_has_pauth_lr_anchor(&words))
        {
            let code_start = macho_shadow_code_start(page_va, seg_code_lo, &words);
            let mut sh_words = words;
            let (cnt, _) =
                xh_core::insn::text_fixup_v95(&mut sh_words, code_start, !v95_host_has_pauth_lr(), !v95_host_has_cpa());
            if cnt > 0 {
                if let Some((slot_idx, host_va, fd_off)) = shadow_pool.alloc_slot() {
                    for (i, &w) in sh_words.iter().enumerate() {
                        write_atomic_u32(host_va, i, w);
                    }
                    flush_icache(host_va, 4096);
                    pa_v95_shadows.insert(aligned_pa, (slot_idx, orig_fp));
                    V95_USER_PAGES.fetch_add(1, Ordering::Relaxed);
                    V95_USER_WORDS.fetch_add(u64::from(cnt), Ordering::Relaxed);
                    V95_USER_CSSC_SHADOW_PAGES.fetch_add(1, Ordering::Relaxed);
                    return Some((fd_off, orig_fp));
                }
            }
        }
        None
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn on_task_page_mapped(
        &mut self,
        task_handle: u64,
        page_va: u64,
        page_pa: u64,
        page_bytes: &[u8],
        exec_map: bool,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) {
        let prot =
            if exec_map { xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC } else { xnuhost_abi::XH_PROT_READ };
        let _ = self.on_task_page_mapped_ex(
            task_handle,
            page_va,
            page_pa,
            page_bytes,
            exec_map,
            prot,
            is_valid_pa,
            flush_icache,
            patched_counter,
            slack_counter,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn on_task_page_mapped_ex(
        &mut self,
        task_handle: u64,
        page_va: u64,
        page_pa: u64,
        page_bytes: &[u8],
        exec_map: bool,
        prot: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> Option<(u64, u64)> {
        if (page_va & 0xfff) != 0 {
            return None;
        }
        if (STANDALONE_EXEC_LO..SLID_DSC_LO).contains(&page_va) {
            return self.on_standalone_page_mapped(
                task_handle,
                page_va,
                page_pa,
                page_bytes,
                exec_map,
                prot,
                is_valid_pa,
                flush_icache,
                patched_counter,
                slack_counter,
            );
        }
        if !(SLID_DSC_LO..SLID_DSC_HI).contains(&page_va) {
            return None;
        }
        let mut promoted_any = false;
        if is_dyld_cache_header_bytes(page_bytes) {
            if let Some(info) = parse_dyld_cache_header_info(page_bytes) {
                if let Some(slide) = page_va.checked_sub(info.unslid_base) {
                    if let Some(known_slide) = self.record_task_slide(task_handle, slide) {
                        if self.drain_pending_exec_pages(
                            task_handle,
                            known_slide,
                            is_valid_pa,
                            flush_icache,
                            slack_counter,
                        ) {
                            promoted_any = true;
                        }
                    }
                }
                if self.band_pools.host_base != 0 {
                    if !self.main_subcache_done
                        && self.main_dsc_subcache.is_none()
                        && info.unslid_base == UNSLID_DSC_LO
                        && info.subcache_cnt > 0
                        && info.subcache_cnt <= 256
                        && info.subcache_off >= 0x190
                        && u64::from(info.subcache_off).saturating_add(u64::from(info.subcache_cnt) * 56)
                            <= info.mapping0_size
                    {
                        let mut reader = MainDscSubcacheReader {
                            main_base: info.unslid_base,
                            main_end: info.unslid_base.saturating_add(info.mapping0_size),
                            array_off: info.subcache_off,
                            array_cnt: info.subcache_cnt,
                            pages: std::collections::HashMap::new(),
                        };
                        if reader.wants_page(info.unslid_base) {
                            reader.feed_page(info.unslid_base, page_bytes);
                        }
                        let (first, last) = reader.page_range();
                        let mut p = first;
                        while p <= last {
                            if reader.wants_page(p) {
                                if let Some(&pa) = self.exec_pages.get(&p) {
                                    if is_valid_pa(pa) {
                                        // SAFETY: `pa` is a verified 4 KiB guest RAM page.
                                        let pg = unsafe { std::slice::from_raw_parts(pa as usize as *const u8, 4096) };
                                        reader.feed_page(p, pg);
                                    }
                                }
                            }
                            p = p.wrapping_add(4096);
                        }
                        if reader.is_complete() {
                            if self.finish_main_dsc_subcache_reader(reader) {
                                promoted_any = true;
                            }
                        } else {
                            self.main_dsc_subcache = Some(reader);
                            V95_MAIN_DSC_SUBCACHE_PENDING.store(true, Ordering::Release);
                        }
                    } else if !self.main_subcache_done
                        && self.main_dsc_subcache.is_none()
                        && info.unslid_base >= UNSLID_DSC_LO + 0x40_0000
                        && (info.unslid_base & 0x003f_ffff) == 0
                        && (info.mapping0_max_prot & 4) != 0
                    {
                        let band_base = info.unslid_base.wrapping_sub(crate::mem::USER_CSSC_BAND_POOL_SIZE);
                        if self.register_band_pool(band_base) {
                            promoted_any = true;
                            if V95_BAND_PATH_B_LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
                                xh_core::logi!(
                                    "v95: user CSSC registered split TEXT subcache band [{band_base:#x}, {:#x}) (Path B)",
                                    info.unslid_base
                                );
                            }
                        }
                    }
                }
            }
            if promoted_any {
                self.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
            }
            return None;
        }

        let mut parsed_hdr: Option<DscDylibHeaderInfo> = None;
        if read_le_u32(page_bytes, 0) == Some(0xfeed_facf) {
            if let Some(info) = parse_dsc_dylib_header(page_bytes) {
                let mut hdr8 = [0u32; 8];
                for (i, w) in hdr8.iter_mut().enumerate() {
                    let val = read_le_u32(page_bytes, i * 4)?;
                    *w = val;
                }
                let hdr8_fp = page_fingerprint(&hdr8);
                if self.hdr_fps.get(&info.unslid_vmaddr).is_some_and(|&prev| prev != hdr8_fp) {
                    self.task_slides.insert(task_handle, TaskSlide::Inconsistent);
                    self.pending_exec_pages.remove(&task_handle);
                    return None;
                }
                let slide = page_va.checked_sub(info.unslid_vmaddr)?;
                self.hdr_fps.entry(info.unslid_vmaddr).or_insert(hdr8_fp);
                self.record_task_slide(task_handle, slide)?;
                if let Some(r) = info.fips_unslid_range.filter(|_| !USER_FIPS_RELEASED.load(Ordering::Acquire)) {
                    if !self.fips_unslid_ranges.contains(&r) {
                        self.fips_unslid_ranges.push(r);
                    }
                }
                parsed_hdr = Some(info);
            }
        }

        if let Some(info) = parsed_hdr {
            if !info.is_fips && self.scanned_hdrs.insert(info.unslid_vmaddr) {
                for (cand_unslid, off_lo, off_hi) in info.slack {
                    if self.promoted_keys.contains(&(cand_unslid, off_lo)) {
                        continue;
                    }
                    if cand_unslid == info.unslid_vmaddr && is_valid_pa(page_pa) {
                        self.exec_pages.entry(cand_unslid).or_insert(page_pa);
                        if self.promote_page_range(cand_unslid, page_pa, off_lo, off_hi, is_valid_pa, slack_counter) {
                            promoted_any = true;
                            continue;
                        }
                    }
                    if let Some(&cand_pa) = self.exec_pages.get(&cand_unslid) {
                        if self.promote_page_range(cand_unslid, cand_pa, off_lo, off_hi, is_valid_pa, slack_counter) {
                            promoted_any = true;
                            continue;
                        }
                    }
                    let list = self.candidate_slack.entry(cand_unslid).or_default();
                    if !list.contains(&(off_lo, off_hi)) {
                        list.push((off_lo, off_hi));
                    }
                }
            }
        }

        if let Some(TaskSlide::Known(known_slide)) = self.task_slides.get(&task_handle).copied() {
            if let Some(mut reader) = self.main_dsc_subcache.take() {
                if let Some(unslid_va) = page_va.checked_sub(known_slide) {
                    if reader.wants_page(unslid_va) {
                        reader.feed_page(unslid_va, page_bytes);
                    }
                }
                if reader.is_complete() {
                    if self.finish_main_dsc_subcache_reader(reader) {
                        promoted_any = true;
                    }
                } else {
                    self.main_dsc_subcache = Some(reader);
                }
            }
            if self.drain_pending_exec_pages(task_handle, known_slide, is_valid_pa, flush_icache, slack_counter) {
                promoted_any = true;
            }
        }

        if !exec_map {
            if promoted_any {
                self.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
            }
            return None;
        }

        let slide = match self.task_slides.get(&task_handle).copied() {
            Some(TaskSlide::Known(s)) => s,
            Some(TaskSlide::Inconsistent) => {
                self.pending_exec_pages.remove(&task_handle);
                if promoted_any {
                    self.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
                }
                return None;
            }
            None => {
                let learned = self
                    .pa_to_unslid
                    .get(&page_pa)
                    .copied()
                    .filter(|known_unslid| self.exec_pages.get(known_unslid) == Some(&page_pa))
                    .and_then(|known_unslid| {
                        page_va.checked_sub(known_unslid).and_then(|s| self.record_task_slide(task_handle, s))
                    });
                if let Some(s) = learned {
                    if self.drain_pending_exec_pages(task_handle, s, is_valid_pa, flush_icache, slack_counter) {
                        promoted_any = true;
                    }
                    s
                } else {
                    let list = self.pending_exec_pages.entry(task_handle).or_default();
                    if list.len() < V95_PENDING_EXEC_CAP && !list.contains(&(page_va, page_pa)) {
                        list.push((page_va, page_pa));
                    }
                    if promoted_any {
                        self.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
                    }
                    return None;
                }
            }
        };

        let unslid_va = page_va.checked_sub(slide)?;
        if self.register_exec_page(unslid_va, page_pa, is_valid_pa, flush_icache, slack_counter) {
            promoted_any = true;
        }

        if promoted_any {
            self.retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
        }
        if prot == (xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC) {
            if let Some(&entry) = self.shadow_pages.get(&unslid_va) {
                return Some((self.shadow_pool.slot_fd_off(entry.slot_idx), entry.orig_fp));
            }
        }
        None
    }

    /// Retries only the deferred sites a newly promoted slack page can reach by a `B` (the rest cannot succeed),
    /// instead of every deferred site per promotion (was 2.58M scans under the global lock in one boot).
    fn retry_deferred_near(
        &mut self,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) {
        self.dsc_slack_mut().retry_deferred_near(is_valid_pa, flush_icache, patched_counter, slack_counter);
    }

    #[allow(clippy::too_many_arguments)]
    fn try_patch_task_site(
        &mut self,
        task_handle: u64,
        pc: u64,
        insn: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> ShadowPatchOps {
        if (pc & 3) != 0 || !(STANDALONE_EXEC_LO..SLID_DSC_HI).contains(&pc) {
            return ShadowPatchOps::default();
        }
        if va_in_user_fips(pc) {
            log_v95_cssc_skip("fips", pc, insn);
            return ShadowPatchOps::default();
        }
        if (STANDALONE_EXEC_LO..SLID_DSC_LO).contains(&pc) {
            let V95UserCsscState { shadow_pool, task_exec_segs, task_tramp_pages, .. } = self;
            let Some(segs) = task_exec_segs.get_mut(&task_handle) else {
                return ShadowPatchOps::default();
            };
            let Some(seg) = segs.iter_mut().find(|s| pc >= s.code_lo && pc < s.seg_end.min(SLID_DSC_LO)) else {
                if segs.iter().any(|s| pc >= s.hdr_va && pc < s.code_lo) {
                    log_v95_cssc_skip("macho_header", pc, insn);
                }
                return ShadowPatchOps::default();
            };
            let tramps = task_tramp_pages.entry(task_handle).or_default();
            return seg.slack_mut(shadow_pool, Some(tramps)).try_patch_site(
                0,
                pc,
                insn,
                is_valid_pa,
                flush_icache,
                patched_counter,
                slack_counter,
            );
        }
        let slide = match self.task_slides.get(&task_handle).copied() {
            Some(TaskSlide::Known(s)) => s,
            Some(TaskSlide::Inconsistent) => {
                log_v95_cssc_skip("inconsistent", pc, insn);
                return ShadowPatchOps::default();
            }
            None => {
                log_v95_cssc_skip("no_slide", pc, insn);
                return ShadowPatchOps::default();
            }
        };
        let Some(unslid_pc) = pc.checked_sub(slide) else {
            return ShadowPatchOps::default();
        };
        self.try_patch_unslid_site(slide, unslid_pc, insn, is_valid_pa, flush_icache, patched_counter, slack_counter)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_patch_unslid_site(
        &mut self,
        va_slide: u64,
        unslid_pc: u64,
        insn: u32,
        is_valid_pa: &impl Fn(u64) -> bool,
        flush_icache: &impl Fn(u64, usize),
        patched_counter: &AtomicU64,
        slack_counter: &AtomicU64,
    ) -> ShadowPatchOps {
        self.dsc_slack_mut().try_patch_site(
            va_slide,
            unslid_pc,
            insn,
            is_valid_pa,
            flush_icache,
            patched_counter,
            slack_counter,
        )
    }
}

fn lookup_dsc_shadow_fast(
    lock: &std::sync::RwLock<V95UserCsscState>,
    task_handle: u64,
    page_va: u64,
    page_pa: u64,
    page_bytes: &[u8],
    exec_map: bool,
    prot: u32,
) -> Option<Option<u64>> {
    if !exec_map
        || !(SLID_DSC_LO..SLID_DSC_HI).contains(&page_va)
        || V95_MAIN_DSC_SUBCACHE_PENDING.load(Ordering::Acquire)
    {
        return None;
    }
    let mut hit = None;
    let fast_handled = {
        let st = lock.read().unwrap_or_else(|e| e.into_inner());
        if let Some(TaskSlide::Known(slide)) = st.task_slides.get(&task_handle).copied() {
            if let Some(unslid_va) = page_va.checked_sub(slide) {
                let already_tracked = st.exec_pages.get(&unslid_va) == Some(&page_pa)
                    && !st.candidate_slack.contains_key(&unslid_va)
                    && (read_le_u32(page_bytes, 0) != Some(0xfeed_facf) || st.scanned_hdrs.contains(&unslid_va));
                if already_tracked {
                    if prot == (xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC) {
                        hit = st
                            .shadow_pages
                            .get(&unslid_va)
                            .map(|entry| (st.shadow_pool.slot_fd_off(entry.slot_idx), entry.orig_fp));
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    };
    if fast_handled {
        Some(hit.and_then(|(fd_off, orig_fp)| (page_fingerprint_guest_ro(page_pa) == orig_fp).then_some(fd_off)))
    } else {
        None
    }
}

fn on_user_task_map_v95_cssc(
    task_handle: u64,
    page_va: u64,
    page_pa: u64,
    page_bytes: &[u8],
    exec_map: bool,
    prot: u32,
) -> Option<u64> {
    let mem = KernelMem::current();
    if !mem.in_ram(page_pa, 4096) {
        return None;
    }
    if let Some(fast) =
        lookup_dsc_shadow_fast(v95_user_cssc_state(), task_handle, page_va, page_pa, page_bytes, exec_map, prot)
    {
        return fast;
    }

    let skip_prot = page_va >= SLID_DSC_LO && USER_FIPS_RELEASED.load(Ordering::Acquire);
    let is_valid_pa = |pa: u64| mem.in_ram(pa, 4096) && (skip_prot || !is_fips_protected_user_page_lazy(pa));
    let shadow_candidate = {
        let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
        st.on_task_page_mapped_ex(
            task_handle,
            page_va,
            page_pa,
            page_bytes,
            exec_map,
            prot,
            &is_valid_pa,
            &flush_icache_range,
            &V95_USER_CSSC_PATCHED,
            &V95_USER_CSSC_SLACK_PAGES,
        )
    };
    shadow_candidate.and_then(|(fd_off, orig_fp)| (page_fingerprint_guest_ro(page_pa) == orig_fp).then_some(fd_off))
}

/// Patches a hot userland `FEAT_CSSC` site inside the shared dyld cache (`[0x180000000, 0x1000000000)`) or a
/// standalone executable binary (`[0x100000000, 0x180000000)` strictly past `32 + sizeofcmds`) into copy-on-patch
/// shadow pages (and the shared 2 MiB pre-DSC pool or per-task `__PAGEZERO` trampolines at `[0x0ffe00000, 0x100000000)`),
/// keeping XNU's guest physical pages untouched.
/// Returns the slid `(guest_va, shadow_fd_off)` mappings to install in `task_handle`.
pub fn try_patch_user_cssc_site(task_handle: u64, pc: u64, insn: u32) -> ShadowPatchOps {
    if !v95_user_lowering_active() || v95_host_has_cssc() {
        return ShadowPatchOps::default();
    }
    let mem = KernelMem::current();
    let skip_prot = pc >= SLID_DSC_LO && USER_FIPS_RELEASED.load(Ordering::Acquire);
    let is_valid_pa = |pa: u64| mem.in_ram(pa, 4096) && (skip_prot || !is_fips_protected_user_page_lazy(pa));
    let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
    st.try_patch_task_site(
        task_handle,
        pc,
        insn,
        &is_valid_pa,
        &flush_icache_range,
        &V95_USER_CSSC_PATCHED,
        &V95_USER_CSSC_SLACK_PAGES,
    )
}

/// Registers the shared 32 MiB RWX copy-on-patch shadow code pool (`8,192` 4 KiB slots) backed by `ram_fd` at `fd_off`.
pub fn init_user_cssc_shadow(host_base: u64, size: u64, fd_off: u64) {
    let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
    let max_slots = if host_base != 0 { (size / 4096) as u32 } else { 0 };
    st.shadow_pool = UserCsscShadowPool { host_base, size, fd_off, next_slot: 0, max_slots, free_slots: Vec::new() };
    st.pa_v95_shadows.clear();
}

/// Registers the shared 2 MiB RWX pre-DSC `v95` CSSC trampoline pool backed by the RAM memfd at `fd_off`.
pub fn init_user_cssc_pool(host_base: u64, size: u64, fd_off: u64) {
    let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
    st.user_pool = UserCsscPool { host_base, size, fd_off, cursor: size, disabled: false };
    V95_USER_CSSC_POOL_READY.store(host_base != 0 && size == crate::mem::USER_CSSC_POOL_SIZE, Ordering::Release);
}

/// Registers the shared per-subcache direct CSSC trampoline band pool backing memory (`48 x 256 KiB`).
pub fn init_user_cssc_band_pools(host_base: u64, size: u64, fd_off: u64) {
    let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
    st.band_pools = UserCsscBandPools { host_base, size, fd_off, bands: Vec::new() };
    st.blocked_band_bases.clear();
    st.main_dsc_subcache = None;
    st.main_subcache_done = false;
    V95_USER_BAND_POOLS_ACTIVE.store(false, Ordering::Release);
    V95_MAIN_DSC_SUBCACHE_PENDING.store(false, Ordering::Release);
}

#[inline]
pub fn v95_user_band_pools_active() -> bool {
    V95_USER_BAND_POOLS_ACTIVE.load(Ordering::Acquire)
}

/// Disables any split-subcache CSSC band pool whose `[unslid_base, unslid_base + 256 KiB)` VA window overlaps a
/// guest mapping `[va, va + size)` in `task_handle`.
pub fn v95_check_guest_map_band_overlap(task_handle: u64, va: u64, size: u64) {
    if !v95_user_band_pools_active() || size == 0 {
        return;
    }
    let has_overlap = {
        let st = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
        if let Some(&TaskSlide::Known(slide)) = st.task_slides.get(&task_handle) {
            if let Some(unslid_lo) = va.checked_sub(slide) {
                let unslid_hi = unslid_lo.saturating_add(size);
                st.band_pools.bands.iter().any(|b| {
                    let b_end = b.unslid_base.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE);
                    !b.disabled && unslid_lo < b_end && b.unslid_base < unslid_hi
                })
            } else {
                false
            }
        } else {
            false
        }
    };
    if !has_overlap {
        return;
    }
    let mut st = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
    let Some(&TaskSlide::Known(slide)) = st.task_slides.get(&task_handle) else {
        return;
    };
    let Some(unslid_lo) = va.checked_sub(slide) else {
        return;
    };
    let unslid_hi = unslid_lo.saturating_add(size);
    let mut disabled_bases = Vec::new();
    for b in &mut st.band_pools.bands {
        let b_end = b.unslid_base.saturating_add(crate::mem::USER_CSSC_BAND_POOL_SIZE);
        if !b.disabled && unslid_lo < b_end && b.unslid_base < unslid_hi {
            b.disabled = true;
            disabled_bases.push(b.unslid_base);
        }
    }
    for base in disabled_bases {
        st.blocked_band_bases.insert(base);
        if V95_BAND_OVERLAP_LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
            xh_core::logi!(
                "v95: task {task_handle} guest map [{va:#x}, +{size:#x}) overlaps subcache band pool [{base:#x}, +{:#x}); disabling band",
                crate::mem::USER_CSSC_BAND_POOL_SIZE
            );
        }
    }
}

#[inline]
pub fn v95_user_pool_ready() -> bool {
    V95_USER_CSSC_POOL_READY.load(Ordering::Acquire)
}

/// Returns `(pool_va, memfd_off, pool_size)` for `task_handle` once the shared 2 MiB pool is ready and the task's
/// dyld shared cache slide is known (all valid `slide <= MAX_DSC_SLIDE` are supported; `0x17fe00000 + slide` lies
/// in XNU's unmapped band above `USRSTACK64 = 0x16fe00000` and strictly below the slid shared cache).
pub fn v95_user_pool_mapping_for_task(task_handle: u64) -> Option<(u64, u64, u64)> {
    if !v95_user_pool_ready() {
        return None;
    }
    let st = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
    if st.user_pool.disabled || st.user_pool.host_base == 0 {
        return None;
    }
    let Some(&TaskSlide::Known(slide)) = st.task_slides.get(&task_handle) else {
        return None;
    };
    let pool_va = USER_CSSC_POOL_UNSLID_BASE.checked_add(slide)?;
    Some((pool_va, st.user_pool.fd_off, st.user_pool.size))
}

/// Layer 2 lazy fault helper: returns `(pool_va, memfd_off, pool_size)` iff `far == pc` lies inside `task_handle`'s
/// slid `[0x17fe00000 + slide, 0x180000000 + slide)` CSSC trampoline pool.
pub fn v95_user_pool_fault_mapping(task_handle: u64, far: u64, pc: u64) -> Option<(u64, u64, u64)> {
    if far != pc {
        return None;
    }
    let (pool_va, fd_off, size) = v95_user_pool_mapping_for_task(task_handle)?;
    if (pool_va..pool_va.saturating_add(size)).contains(&far) {
        Some((pool_va, fd_off, size))
    } else {
        None
    }
}

/// Returns `(slot_page_va, shadow_fd_off)` when `pc & !0xfff` is an already-populated `has_tramp` copy-on-patch
/// shadow trampoline page in `task_handle` (DSC, standalone `__TEXT` slack, or standalone `__PAGEZERO` trampolines at
/// `[0x0ffe00000, 0x100000000)`), used to upgrade `UDF #0` / page faults on unmapped trampoline pages.
pub fn v95_user_shadow_trampoline_for_pc(task_handle: u64, pc: u64) -> Option<(u64, u64)> {
    let page_va = pc & !0xfff;
    let in_standalone_tramp = (STANDALONE_TRAMP_LO..STANDALONE_TRAMP_HI).contains(&page_va);
    if !in_standalone_tramp && !(STANDALONE_EXEC_LO..SLID_DSC_HI).contains(&page_va) {
        return None;
    }
    let st = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
    if st.shadow_pool.host_base == 0 {
        return None;
    }
    if in_standalone_tramp {
        let tramps = st.task_tramp_pages.get(&task_handle)?;
        let tp = tramps.iter().find(|tp| tp.va == page_va)?;
        return Some((page_va, st.shadow_pool.slot_fd_off(tp.slot_idx)));
    }
    if (STANDALONE_EXEC_LO..SLID_DSC_LO).contains(&page_va) {
        let segs = st.task_exec_segs.get(&task_handle)?;
        let entry = segs.iter().find_map(|s| s.shadow_pages.get(&page_va).filter(|e| e.has_tramp))?;
        return Some((page_va, st.shadow_pool.slot_fd_off(entry.slot_idx)));
    }
    let Some(&TaskSlide::Known(slide)) = st.task_slides.get(&task_handle) else {
        return None;
    };
    let unslid_page = page_va.checked_sub(slide)?;
    let entry = st.shadow_pages.get(&unslid_page).filter(|e| e.has_tramp)?;
    Some((page_va, st.shadow_pool.slot_fd_off(entry.slot_idx)))
}

/// Layer 2 lazy fault helper for the 2 MiB pre-DSC `user_pool`, 256 KiB per-subcache band pools, and 4 KiB
/// copy-on-patch shadow trampoline pages (`far == pc`).
pub fn v95_user_trampoline_fault_op(task_handle: u64, far: u64, pc: u64) -> Option<ShadowPatchOp> {
    if far != pc {
        return None;
    }
    if let Some((va, offset, size)) = v95_user_pool_fault_mapping(task_handle, far, pc) {
        return Some(ShadowPatchOp { va, offset, size, band_idx: None });
    }
    if v95_user_band_pools_active() {
        let st = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
        if st.band_pools.host_base != 0 {
            if let Some(&TaskSlide::Known(slide)) = st.task_slides.get(&task_handle) {
                if let Some(unslid_pc) = pc.checked_sub(slide) {
                    if let Some(b) = st.band_pools.band_for_unslid_va(unslid_pc) {
                        if let Some(band_va) = b.unslid_base.checked_add(slide) {
                            return Some(ShadowPatchOp {
                                va: band_va,
                                offset: st.band_pools.fd_off.wrapping_add(b.slice_off),
                                size: crate::mem::USER_CSSC_BAND_POOL_SIZE,
                                band_idx: Some(b.idx),
                            });
                        }
                    }
                }
            }
        }
    }
    let (slot_va, shadow_off) = v95_user_shadow_trampoline_for_pc(task_handle, pc)?;
    Some(ShadowPatchOp { va: slot_va, offset: shadow_off, size: 4096, band_idx: None })
}

/// Layer 2 lazy fault helper for both the 2 MiB pre-DSC `user_pool` and 4 KiB copy-on-patch shadow trampoline pages
/// (returns `(map_va, ram_fd_off, map_size)` iff `far == pc`).
pub fn v95_user_trampoline_fault_mapping(task_handle: u64, far: u64, pc: u64) -> Option<(u64, u64, u64)> {
    v95_user_trampoline_fault_op(task_handle, far, pc).map(|o| (o.va, o.offset, o.size))
}

/// Registers up to 4 `[lo, hi)` host VA ranges inside guest RAM to leave unpatched (still emulated cleanly).
pub fn set_kernel_patch_excludes(ranges: &[(u64, u64)]) {
    for i in 0..MAX_PATCH_EXCLUDES {
        let (lo, hi) = ranges.get(i).copied().unwrap_or((0, 0));
        PATCH_EXCL_LO[i].store(lo, Ordering::Relaxed);
        PATCH_EXCL_HI[i].store(hi, Ordering::Release);
    }
}

#[inline]
fn is_kernel_patch_excluded(pc: u64) -> bool {
    for i in 0..MAX_PATCH_EXCLUDES {
        let hi = PATCH_EXCL_HI[i].load(Ordering::Acquire);
        if hi != 0 {
            let lo = PATCH_EXCL_LO[i].load(Ordering::Relaxed);
            if pc >= lo && pc < hi {
                return true;
            }
        }
    }
    false
}

/// Returns whether non-PAC ARMv8.0 software `SIGILL` emulation is active for this session.
#[inline]
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Sets whether non-PAC ARMv8.0 software `SIGILL` emulation is active.
pub fn set_active(active: bool) {
    ACTIVE.store(active, Ordering::Relaxed);
}

/// Resolves whether software emulation should be active given the `non-pac-emu` switch and hardware PAC support.
#[inline]
pub const fn resolve_active(mode: NonPacEmu, has_hw_pac: bool) -> bool {
    match mode {
        NonPacEmu::Auto => !has_hw_pac,
        NonPacEmu::Off => false,
        NonPacEmu::On => true,
    }
}

/// Records the host CPU's ARMv9.4/9.5 ISA feature probe results (`PAuth_LR`, `CPA`, `CSSC`).
pub fn set_v95_host_features(pauth_lr: bool, cpa: bool, cssc: bool) {
    V95_HOST_PAUTH_LR.store(pauth_lr, Ordering::Relaxed);
    V95_HOST_CPA.store(cpa, Ordering::Relaxed);
    V95_HOST_CSSC.store(cssc, Ordering::Release);
}

#[inline]
pub fn v95_host_has_pauth_lr() -> bool {
    V95_HOST_PAUTH_LR.load(Ordering::Relaxed)
}

#[inline]
pub fn v95_host_has_cpa() -> bool {
    V95_HOST_CPA.load(Ordering::Relaxed)
}

#[inline]
pub fn v95_host_has_cssc() -> bool {
    V95_HOST_CSSC.load(Ordering::Acquire)
}

#[inline]
pub fn v95_kernel_patching_needed() -> bool {
    !v95_host_has_pauth_lr() || !v95_host_has_cpa() || !v95_host_has_cssc()
}

#[inline]
pub fn v95_user_lowering_needed() -> bool {
    !v95_host_has_pauth_lr() || !v95_host_has_cpa() || !v95_host_has_cssc()
}

#[inline]
pub fn v95_guest_seen() -> bool {
    V95_GUEST_SEEN.load(Ordering::Acquire)
}

#[inline]
pub fn v95_user_lowering_active() -> bool {
    v95_user_lowering_needed() && v95_guest_seen()
}

/// Per-thread or aggregate counts of user `SIGILL` traps handled directly inside the task stub's `xs_handler` fast
/// path (`emulate_in_stub`), plus one recent `(pc, insn)` sample for rapid root-cause diagnosis if a hot site stops
/// getting lowered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StubFastStats {
    pub pac: u64,
    pub lse: u64,
    pub rcpc: u64,
    pub fp16: u64,
    pub sample_pc: u64,
    pub sample_insn: u32,
    /// In-stub traps by the region of the trapping thread's last `pc` ([`StubPcRegion`]: fips, shared cache, exec header,
    /// other), cumulative; filled once a minute from the live threads' per-minute counts (`note_stub_hits_at`).
    pub by_pc: [u64; 4],
}

impl StubFastStats {
    pub const ZERO: StubFastStats =
        StubFastStats { pac: 0, lse: 0, rcpc: 0, fp16: 0, sample_pc: 0, sample_insn: 0, by_pc: [0; 4] };

    #[inline]
    pub const fn total(self) -> u64 {
        self.pac.saturating_add(self.lse).saturating_add(self.rcpc).saturating_add(self.fp16)
    }
}

/// Banks an exiting thread's in-stub `SIGILL` fast-path counters into the session totals before its trap slot is reused.
pub fn bank_stub_stats(s: StubFastStats) {
    if s.pac != 0 {
        STUB_PAC_BANKED.fetch_add(s.pac, Ordering::Relaxed);
    }
    if s.lse != 0 {
        STUB_LSE_BANKED.fetch_add(s.lse, Ordering::Relaxed);
    }
    if s.rcpc != 0 {
        STUB_RCPC_BANKED.fetch_add(s.rcpc, Ordering::Relaxed);
    }
    if s.fp16 != 0 {
        STUB_FP16_BANKED.fetch_add(s.fp16, Ordering::Relaxed);
    }
    if s.sample_pc != 0 {
        STUB_SAMPLE_PC.store(s.sample_pc, Ordering::Relaxed);
        STUB_SAMPLE_INSN.store(s.sample_insn, Ordering::Relaxed);
    }
}

/// Cumulative counts of emulated traps and emulation-side memory faults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub pac: u64,
    pub lse: u64,
    pub rcpc: u64,
    pub faults: u64,
    /// User words not emulated: sent to iOS as an undefined instruction.
    pub unhandled: u64,
    /// Standalone Mach-O header pages that kept Apple's words (no non-PAC rewrite).
    pub header_pages: u64,
    /// Dyld shared-cache dylib header pages (`MH_DYLIB_IN_CACHE`) lowered past `32 + sizeofcmds`.
    pub dsc_header_pages: u64,
    /// Pages inside a header's signed range given Apple's words back (`note_signed_header_run`).
    pub signed_pages: u64,
    /// User FEAT_FP16 scalar/AdvSIMD words emulated.
    pub fp16: u64,
    /// User ARMv8.1–v8.4 (A13) extended words emulated (`a13::emulate`).
    pub a13_ext: u64,
    /// User code pages lowered via the runtime `A64T` patch table (`user_text_fixup`).
    pub table_pages: u64,
    /// Zero-slack trampoline pages filled via the runtime `A64T` patch table (`on_user_task_map`).
    pub table_zero_pages: u64,
    /// Total 32-bit instruction words written from the runtime `A64T` patch table (hash edits + zero-slack words).
    pub table_words: u64,
    /// User `SIGILL` traps handled directly inside the task stub fast path (banked + live threads).
    pub stub_fast: StubFastStats,
}

impl Stats {
    /// All zero (a `const` for statics).
    pub const ZERO: Stats = Stats {
        pac: 0,
        lse: 0,
        rcpc: 0,
        faults: 0,
        unhandled: 0,
        header_pages: 0,
        dsc_header_pages: 0,
        signed_pages: 0,
        fp16: 0,
        a13_ext: 0,
        table_pages: 0,
        table_zero_pages: 0,
        table_words: 0,
        stub_fast: StubFastStats::ZERO,
    };

    #[inline]
    pub const fn total_emulated(self) -> u64 {
        self.pac + self.lse + self.rcpc
    }

    #[inline]
    pub const fn any(self) -> bool {
        self.pac != 0
            || self.lse != 0
            || self.rcpc != 0
            || self.faults != 0
            || self.unhandled != 0
            || self.dsc_header_pages != 0
            || self.fp16 != 0
            || self.a13_ext != 0
            || self.table_pages != 0
            || self.table_zero_pages != 0
            || self.table_words != 0
            || self.stub_fast.total() != 0
    }
}

/// Reads the current cumulative emulation counters (banked stub counters plus `live_stub` from active task threads).
pub fn stats_with_live_stub(live_stub: StubFastStats) -> Stats {
    let sample_pc = if live_stub.sample_pc != 0 { live_stub.sample_pc } else { STUB_SAMPLE_PC.load(Ordering::Relaxed) };
    let sample_insn =
        if live_stub.sample_pc != 0 { live_stub.sample_insn } else { STUB_SAMPLE_INSN.load(Ordering::Relaxed) };
    Stats {
        pac: PAC_COUNT.load(Ordering::Relaxed),
        lse: LSE_COUNT.load(Ordering::Relaxed),
        rcpc: RCPC_COUNT.load(Ordering::Relaxed),
        faults: FAULT_COUNT.load(Ordering::Relaxed),
        unhandled: UNHANDLED_COUNT.load(Ordering::Relaxed),
        header_pages: HEADER_PAGES_KEPT.load(Ordering::Relaxed),
        dsc_header_pages: DSC_HEADER_PAGES_LOWERED.load(Ordering::Relaxed),
        signed_pages: SIGNED_RUN_PAGES.load(Ordering::Relaxed),
        fp16: FP16_COUNT.load(Ordering::Relaxed),
        a13_ext: A13_EXT_COUNT.load(Ordering::Relaxed),
        table_pages: TABLE_PAGES_LOWERED.load(Ordering::Relaxed),
        table_zero_pages: TABLE_ZERO_PAGES.load(Ordering::Relaxed),
        table_words: TABLE_WORDS_LOWERED.load(Ordering::Relaxed),
        stub_fast: StubFastStats {
            pac: STUB_PAC_BANKED.load(Ordering::Relaxed).saturating_add(live_stub.pac),
            lse: STUB_LSE_BANKED.load(Ordering::Relaxed).saturating_add(live_stub.lse),
            rcpc: STUB_RCPC_BANKED.load(Ordering::Relaxed).saturating_add(live_stub.rcpc),
            fp16: STUB_FP16_BANKED.load(Ordering::Relaxed).saturating_add(live_stub.fp16),
            sample_pc,
            sample_insn,
            by_pc: [0, 1, 2, 3].map(|i| STUB_BY_PC[i].load(Ordering::Relaxed)),
        },
    }
}

/// Reads the current cumulative emulation counters.
pub fn stats() -> Stats {
    stats_with_live_stub(StubFastStats::ZERO)
}

/// The tail of the lines below for the counts that are not zero: fp16, A13 extensions, runtime patch table stats,
/// in-stub fast-path `SIGILL` counts, what iOS got as undefined, and header pages kept/lowered.
#[allow(clippy::too_many_arguments)]
fn extra_counts(
    unhandled: u64,
    header_pages: u64,
    dsc_header_pages: u64,
    signed_pages: u64,
    fp16: u64,
    a13_ext: u64,
    table_pages: u64,
    table_words: u64,
    table_zero_pages: u64,
    stub_fast: StubFastStats,
    sign: &str,
) -> String {
    let mut s = String::new();
    let stub_total = stub_fast.total();
    if stub_total != 0 {
        s.push_str(&format!(
            ", {sign}{stub_total} stub-fast ({sign}{} pac, {sign}{} lse, {sign}{} rcpc, {sign}{} fp16",
            stub_fast.pac, stub_fast.lse, stub_fast.rcpc, stub_fast.fp16
        ));
        if stub_fast.sample_pc != 0 {
            s.push_str(&format!("; sample pc {:#x} insn {:#010x}", stub_fast.sample_pc, stub_fast.sample_insn));
        }
        let [fips, dsc, exec_header, other] = stub_fast.by_pc;
        if fips | dsc | exec_header | other != 0 {
            s.push_str(&format!(
                "; by last pc {sign}{fips} fips, {sign}{dsc} dsc, {sign}{exec_header} exec header, {sign}{other} other"
            ));
        }
        s.push(')');
    }
    if fp16 != 0 {
        s.push_str(&format!(", {sign}{fp16} fp16"));
    }
    if a13_ext != 0 {
        s.push_str(&format!(", {sign}{a13_ext} a13-ext"));
    }
    if table_pages != 0 || table_words != 0 || table_zero_pages != 0 {
        s.push_str(&format!(
            ", {sign}{table_pages} pages lowered from table ({sign}{table_words} words, {sign}{table_zero_pages} zero-slack pages)"
        ));
    }
    if dsc_header_pages != 0 {
        s.push_str(&format!(", {sign}{dsc_header_pages} dsc-header pages lowered"));
    }
    if unhandled != 0 {
        s.push_str(&format!(", {sign}{unhandled} not emulated (iOS got an undefined instruction)"));
    }
    if header_pages != 0 {
        s.push_str(&format!(", {sign}{header_pages} Mach-O header pages kept as signed"));
    }
    if signed_pages != 0 {
        s.push_str(&format!(", {sign}{signed_pages} pages of signed headers given Apple's words back"));
    }
    s
}

/// Formats a concise lasting summary line for `s`, or `None` when nothing has been emulated or faulted.
pub fn format_summary_for(s: Stats) -> Option<String> {
    if !s.any() {
        return None;
    }
    Some(format!(
        "non-pac-emu: emulated {} traps (pac {}, lse {}, rcpc {}, faults {}){}",
        s.total_emulated(),
        s.pac,
        s.lse,
        s.rcpc,
        s.faults,
        extra_counts(
            s.unhandled,
            s.header_pages,
            s.dsc_header_pages,
            s.signed_pages,
            s.fp16,
            s.a13_ext,
            s.table_pages,
            s.table_words,
            s.table_zero_pages,
            s.stub_fast,
            ""
        )
    ))
}

/// Formats the cumulative summary line from the global atomic counters, or `None` when no trap was emulated.
pub fn format_summary() -> Option<String> {
    format_summary_for(stats())
}

/// Formats a periodic delta summary line over `seconds`, or `None` if no counter moved.
pub fn format_delta(now: Stats, before: Stats, seconds: u64) -> Option<String> {
    let pac = now.pac.saturating_sub(before.pac);
    let lse = now.lse.saturating_sub(before.lse);
    let rcpc = now.rcpc.saturating_sub(before.rcpc);
    let faults = now.faults.saturating_sub(before.faults);
    let unhandled = now.unhandled.saturating_sub(before.unhandled);
    let header_pages = now.header_pages.saturating_sub(before.header_pages);
    let dsc_header_pages = now.dsc_header_pages.saturating_sub(before.dsc_header_pages);
    let signed_pages = now.signed_pages.saturating_sub(before.signed_pages);
    let fp16 = now.fp16.saturating_sub(before.fp16);
    let a13_ext = now.a13_ext.saturating_sub(before.a13_ext);
    let table_pages = now.table_pages.saturating_sub(before.table_pages);
    let table_zero_pages = now.table_zero_pages.saturating_sub(before.table_zero_pages);
    let table_words = now.table_words.saturating_sub(before.table_words);
    let stub_fast = StubFastStats {
        pac: now.stub_fast.pac.saturating_sub(before.stub_fast.pac),
        lse: now.stub_fast.lse.saturating_sub(before.stub_fast.lse),
        rcpc: now.stub_fast.rcpc.saturating_sub(before.stub_fast.rcpc),
        fp16: now.stub_fast.fp16.saturating_sub(before.stub_fast.fp16),
        sample_pc: now.stub_fast.sample_pc,
        sample_insn: now.stub_fast.sample_insn,
        by_pc: [0, 1, 2, 3].map(|i| now.stub_fast.by_pc[i].saturating_sub(before.stub_fast.by_pc[i])),
    };
    if pac == 0
        && lse == 0
        && rcpc == 0
        && faults == 0
        && unhandled == 0
        && header_pages == 0
        && dsc_header_pages == 0
        && signed_pages == 0
        && fp16 == 0
        && a13_ext == 0
        && table_pages == 0
        && table_zero_pages == 0
        && table_words == 0
        && stub_fast.total() == 0
    {
        return None;
    }
    Some(format!(
        "non-pac-emu: {seconds} s: +{} emulated (+{pac} pac, +{lse} lse, +{rcpc} rcpc, +{faults} faults; total {}){}",
        pac + lse + rcpc,
        now.total_emulated(),
        extra_counts(
            unhandled,
            header_pages,
            dsc_header_pages,
            signed_pages,
            fp16,
            a13_ext,
            table_pages,
            table_words,
            table_zero_pages,
            stub_fast,
            "+"
        )
    ))
}

/// Per-thread or aggregate counts of user `SIGILL` traps handled by the ARMv9.4/9.5 in-stub fast path (`emulate_v95_kind`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V95StubStats {
    pub pauth: u64,
    pub cpa: u64,
    pub cssc: u64,
    pub cssc_patched: u64,
    pub cssc_deferred: u64,
    pub cssc_retrap: u64,
    pub sample_pc: u64,
    pub sample_insn: u32,
}

impl V95StubStats {
    pub const ZERO: V95StubStats = V95StubStats {
        pauth: 0,
        cpa: 0,
        cssc: 0,
        cssc_patched: 0,
        cssc_deferred: 0,
        cssc_retrap: 0,
        sample_pc: 0,
        sample_insn: 0,
    };

    #[inline]
    pub const fn total(self) -> u64 {
        self.pauth.saturating_add(self.cpa).saturating_add(self.cssc)
    }
}

/// Cumulative counts of ARMv9.4/9.5 emulation/patching across kernel, user lowering, and in-stub traps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V95Stats {
    pub kernel_emu: u64,
    pub kernel_one_word: u64,
    pub kernel_cssc_stubs: u64,
    pub user_pages: u64,
    pub user_words: u64,
    pub user_cssc_slack_pages: u64,
    pub user_cssc_pool_stubs: u64,
    pub user_cssc_relay_stubs: u64,
    pub user_cssc_shadow_pages: u64,
    pub stub_fast: V95StubStats,
}

impl V95Stats {
    pub const ZERO: V95Stats = V95Stats {
        kernel_emu: 0,
        kernel_one_word: 0,
        kernel_cssc_stubs: 0,
        user_pages: 0,
        user_words: 0,
        user_cssc_slack_pages: 0,
        user_cssc_pool_stubs: 0,
        user_cssc_relay_stubs: 0,
        user_cssc_shadow_pages: 0,
        stub_fast: V95StubStats::ZERO,
    };

    #[inline]
    pub const fn any(self) -> bool {
        self.kernel_emu != 0
            || self.kernel_one_word != 0
            || self.kernel_cssc_stubs != 0
            || self.user_pages != 0
            || self.user_words != 0
            || self.user_cssc_slack_pages != 0
            || self.user_cssc_pool_stubs != 0
            || self.user_cssc_relay_stubs != 0
            || self.user_cssc_shadow_pages != 0
            || self.stub_fast.total() != 0
            || self.stub_fast.cssc_patched != 0
            || self.stub_fast.cssc_deferred != 0
            || self.stub_fast.cssc_retrap != 0
    }
}

/// Banks an exiting thread's in-stub v9.5 fast-path counters into the session totals before slot reuse.
pub fn bank_v95_stub_stats(s: V95StubStats) {
    if s.pauth != 0 {
        V95_STUB_PAUTH_BANKED.fetch_add(s.pauth, Ordering::Relaxed);
    }
    if s.cpa != 0 {
        V95_STUB_CPA_BANKED.fetch_add(s.cpa, Ordering::Relaxed);
    }
    if s.cssc != 0 {
        V95_STUB_CSSC_BANKED.fetch_add(s.cssc, Ordering::Relaxed);
    }
    if s.sample_pc != 0 {
        V95_STUB_SAMPLE_PC.store(s.sample_pc, Ordering::Relaxed);
        V95_STUB_SAMPLE_INSN.store(s.sample_insn, Ordering::Relaxed);
    }
}

/// Reads cumulative v9.5 stats combined with live per-thread stub counts.
pub fn v95_stats_with_live_stub(live: V95StubStats) -> V95Stats {
    let sample_pc = if live.sample_pc != 0 { live.sample_pc } else { V95_STUB_SAMPLE_PC.load(Ordering::Relaxed) };
    let sample_insn = if live.sample_pc != 0 { live.sample_insn } else { V95_STUB_SAMPLE_INSN.load(Ordering::Relaxed) };
    V95Stats {
        kernel_emu: V95_KERNEL_EMU.load(Ordering::Relaxed),
        kernel_one_word: V95_KERNEL_ONE_WORD.load(Ordering::Relaxed),
        kernel_cssc_stubs: V95_KERNEL_CSSC_STUBS.load(Ordering::Relaxed),
        user_pages: V95_USER_PAGES.load(Ordering::Relaxed),
        user_words: V95_USER_WORDS.load(Ordering::Relaxed),
        user_cssc_slack_pages: V95_USER_CSSC_SLACK_PAGES.load(Ordering::Relaxed),
        user_cssc_pool_stubs: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
        user_cssc_relay_stubs: V95_USER_CSSC_RELAY_STUBS.load(Ordering::Relaxed),
        user_cssc_shadow_pages: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
        stub_fast: V95StubStats {
            pauth: V95_STUB_PAUTH_BANKED.load(Ordering::Relaxed).saturating_add(live.pauth),
            cpa: V95_STUB_CPA_BANKED.load(Ordering::Relaxed).saturating_add(live.cpa),
            cssc: V95_STUB_CSSC_BANKED.load(Ordering::Relaxed).saturating_add(live.cssc),
            cssc_patched: V95_USER_CSSC_PATCHED.load(Ordering::Relaxed),
            cssc_deferred: V95_USER_CSSC_DEFERRED.load(Ordering::Relaxed),
            cssc_retrap: V95_USER_CSSC_RETRAP.load(Ordering::Relaxed),
            sample_pc,
            sample_insn,
        },
    }
}

fn format_v95_stub_tail(
    stub: V95StubStats,
    slack_pages: u64,
    pool_stubs: u64,
    relay_stubs: u64,
    shadow_pages: u64,
    sign: &str,
) -> String {
    let total = stub.total();
    if total == 0
        && stub.cssc_patched == 0
        && slack_pages == 0
        && pool_stubs == 0
        && relay_stubs == 0
        && shadow_pages == 0
        && stub.cssc_deferred == 0
        && stub.cssc_retrap == 0
    {
        return String::new();
    }
    let mut s = format!(
        ", {sign}{total} stub-fast ({sign}{} pauth, {sign}{} cpa, {sign}{} cssc",
        stub.pauth, stub.cpa, stub.cssc
    );
    if stub.cssc_patched != 0
        || slack_pages != 0
        || pool_stubs != 0
        || relay_stubs != 0
        || shadow_pages != 0
        || stub.cssc_deferred != 0
        || stub.cssc_retrap != 0
    {
        s.push_str(&format!(", {sign}{} cssc patched ({sign}{slack_pages} slack", stub.cssc_patched));
        if pool_stubs != 0 {
            s.push_str(&format!(", {sign}{pool_stubs} pool"));
        }
        if relay_stubs != 0 {
            s.push_str(&format!(", {sign}{relay_stubs} relay"));
        }
        if shadow_pages != 0 {
            s.push_str(&format!(", {sign}{shadow_pages} shadow"));
        }
        if stub.cssc_deferred != 0 {
            s.push_str(&format!(", {sign}{} deferred", stub.cssc_deferred));
        }
        if stub.cssc_retrap != 0 {
            s.push_str(&format!(", {sign}{} retrap", stub.cssc_retrap));
        }
        s.push(')');
    }
    if stub.sample_pc != 0 {
        s.push_str(&format!("; sample pc {:#x} insn {:#010x}", stub.sample_pc, stub.sample_insn));
    }
    s.push(')');
    s
}

/// Formats a cumulative v9.5 summary line at stop/SIGQUIT, or `None` when nothing ran.
pub fn format_v95_summary() -> Option<String> {
    let s = v95_stats_with_live_stub(V95StubStats::ZERO);
    if !s.any() {
        return None;
    }
    Some(format!(
        "v95: kernel {} emulated ({} 1-word, {} cssc stubs), user {} pages lowered ({} words){}",
        s.kernel_emu,
        s.kernel_one_word,
        s.kernel_cssc_stubs,
        s.user_pages,
        s.user_words,
        format_v95_stub_tail(
            s.stub_fast,
            s.user_cssc_slack_pages,
            s.user_cssc_pool_stubs,
            s.user_cssc_relay_stubs,
            s.user_cssc_shadow_pages,
            "",
        )
    ))
}

/// Formats a 60 s v9.5 delta line, or `None` when no counter moved (zero log impact on S24 Ultra `24A446`).
pub fn format_v95_delta(now: V95Stats, before: V95Stats, seconds: u64) -> Option<String> {
    let kernel_emu = now.kernel_emu.saturating_sub(before.kernel_emu);
    let kernel_one = now.kernel_one_word.saturating_sub(before.kernel_one_word);
    let kernel_cssc = now.kernel_cssc_stubs.saturating_sub(before.kernel_cssc_stubs);
    let user_pages = now.user_pages.saturating_sub(before.user_pages);
    let user_words = now.user_words.saturating_sub(before.user_words);
    let user_cssc_slack_pages = now.user_cssc_slack_pages.saturating_sub(before.user_cssc_slack_pages);
    let user_cssc_pool_stubs = now.user_cssc_pool_stubs.saturating_sub(before.user_cssc_pool_stubs);
    let user_cssc_relay_stubs = now.user_cssc_relay_stubs.saturating_sub(before.user_cssc_relay_stubs);
    let user_cssc_shadow_pages = now.user_cssc_shadow_pages.saturating_sub(before.user_cssc_shadow_pages);
    let stub = V95StubStats {
        pauth: now.stub_fast.pauth.saturating_sub(before.stub_fast.pauth),
        cpa: now.stub_fast.cpa.saturating_sub(before.stub_fast.cpa),
        cssc: now.stub_fast.cssc.saturating_sub(before.stub_fast.cssc),
        cssc_patched: now.stub_fast.cssc_patched.saturating_sub(before.stub_fast.cssc_patched),
        cssc_deferred: now.stub_fast.cssc_deferred.saturating_sub(before.stub_fast.cssc_deferred),
        cssc_retrap: now.stub_fast.cssc_retrap.saturating_sub(before.stub_fast.cssc_retrap),
        sample_pc: now.stub_fast.sample_pc,
        sample_insn: now.stub_fast.sample_insn,
    };
    if kernel_emu == 0
        && kernel_one == 0
        && kernel_cssc == 0
        && user_pages == 0
        && user_words == 0
        && user_cssc_slack_pages == 0
        && user_cssc_pool_stubs == 0
        && user_cssc_relay_stubs == 0
        && user_cssc_shadow_pages == 0
        && stub.total() == 0
        && stub.cssc_patched == 0
        && stub.cssc_deferred == 0
        && stub.cssc_retrap == 0
    {
        return None;
    }
    Some(format!(
        "v95: {seconds} s: +{kernel_emu} kernel emulated (+{kernel_one} 1-word, +{kernel_cssc} cssc stubs), \
         +{user_pages} user pages lowered (+{user_words} words){}",
        format_v95_stub_tail(
            stub,
            user_cssc_slack_pages,
            user_cssc_pool_stubs,
            user_cssc_relay_stubs,
            user_cssc_shadow_pages,
            "+"
        )
    ))
}

/// Counts a user word nothing emulates and names it once (pid, pc, the word), at most [`MAX_UNHANDLED_NAMED`] words:
/// the feature it needs (FP16 arithmetic, DotProd, JSCVT, ...) is the next thing to emulate.
fn note_unhandled(pid: i32, pc: u64, insn: u32) {
    UNHANDLED_COUNT.fetch_add(1, Ordering::Relaxed);
    let mut named = UNHANDLED_NAMED.lock().unwrap_or_else(|e| e.into_inner());
    if named.len() >= MAX_UNHANDLED_NAMED || named.contains(&insn) {
        return;
    }
    named.push(insn);
    xh_core::loge!(
        "non-pac-emu: word {:#010x} at pc {:#x} (task process {}) is not emulated: iOS gets an undefined instruction \
         ({} of at most {} words named)",
        insn,
        pc,
        pid,
        named.len(),
        MAX_UNHANDLED_NAMED
    );
}

/// Register view shared by kernel (`xh_core::regs::Regs`) and user (`xnuhost_abi::XhUserState`) trap frames.
pub struct TrapRegs<'a> {
    pub x: &'a mut [u64; 31],
    pub sp: &'a mut u64,
    pub pc: &'a mut u64,
}

impl<'a> TrapRegs<'a> {
    #[inline]
    pub fn from_kernel(r: &'a mut xh_core::regs::Regs) -> Self {
        Self { x: &mut r.x, sp: &mut r.sp, pc: &mut r.pc }
    }

    #[inline]
    pub fn from_user(s: &'a mut xnuhost_abi::XhUserState) -> Self {
        Self { x: &mut s.x, sp: &mut s.sp, pc: &mut s.pc }
    }

    /// Register `n` where 31 is `XZR` (reads 0).
    #[inline]
    pub fn get_zr(&self, n: u32) -> u64 {
        self.x.get(n as usize).copied().unwrap_or(0)
    }

    /// Sets register `n` where 31 is `XZR` (writes are ignored).
    #[inline]
    pub fn set_zr(&mut self, n: u32, val: u64) {
        if let Some(slot) = self.x.get_mut(n as usize) {
            *slot = val;
        }
    }

    /// Register `n` where 31 is `SP`.
    #[inline]
    pub fn get_sp(&self, n: u32) -> u64 {
        if n == 31 {
            *self.sp
        } else {
            self.x.get(n as usize).copied().unwrap_or(0)
        }
    }

    /// Sets register `n` where 31 is `SP`.
    #[inline]
    pub fn set_sp(&mut self, n: u32, val: u64) {
        if n == 31 {
            *self.sp = val;
        } else if let Some(slot) = self.x.get_mut(n as usize) {
            *slot = val;
        }
    }
}

/// Why an emulated memory access failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemFaultKind {
    /// Address did not satisfy natural alignment for LSE / `LDAPR`.
    Align,
    /// Address was unmapped, unwritable, or outside the allowed address space.
    Fault,
}

/// Fault returned by [`MemoryOps`] or pre-access checks; all guest registers and PC remain unmodified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFault {
    pub kind: MemFaultKind,
    pub va: u64,
    /// True for LSE read-modify-write / compare-and-swap instructions (require writable mapping in XNU `vm_fault`);
    /// false for pure loads (`LDRAA`/`LDRAB`, `LDAPR`).
    pub write: bool,
}

/// Instruction family handled by [`emulate_insn`] or [`a13::emulate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmuClass {
    Pac,
    Lse,
    Rcpc,
    /// FEAT_FP16 scalar/AdvSIMD (`emulate_fp16` / `a13::emulate`): user traps only, counted in `FP16_COUNT`.
    Fp16,
    /// ARMv8.1–v8.4 A13 extended user traps (`a13::emulate`): JSCVT, FCMA, FHM, DotProd, RDM, SHA3/512, RCpc2/LOR, DIT/SB.
    A13Ext,
}

/// Outcome of emulating a single AArch64 instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmuResult {
    Handled(EmuClass),
    Fault(MemFault),
    Unhandled,
}

/// Address-space rules for TBI0 and bounds checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddrMode {
    /// Kernel context inside `xnuhost`.
    Kernel,
    /// User iOS task process (`va_limit` = stub region base; 0 disables upper bound check in unit tests).
    User { va_limit: u64 },
}

/// Memory abstraction allowing 100% of instruction decode and execution to be unit-tested on the host.
pub trait MemoryOps {
    fn read_u8(&mut self, addr: u64) -> Result<u8, MemFault>;
    fn read_u16(&mut self, addr: u64) -> Result<u16, MemFault>;
    fn read_u32(&mut self, addr: u64) -> Result<u32, MemFault>;
    fn read_u64(&mut self, addr: u64) -> Result<u64, MemFault>;
    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault>;
    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault>;
    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault>;
    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault>;

    fn cas_u8(&mut self, addr: u64, expected: u8, new: u8) -> Result<u8, MemFault> {
        let old = self.read_u8(addr)?;
        if old == expected {
            self.write_u8(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u16(&mut self, addr: u64, expected: u16, new: u16) -> Result<u16, MemFault> {
        let old = self.read_u16(addr)?;
        if old == expected {
            self.write_u16(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u32(&mut self, addr: u64, expected: u32, new: u32) -> Result<u32, MemFault> {
        let old = self.read_u32(addr)?;
        if old == expected {
            self.write_u32(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u64(&mut self, addr: u64, expected: u64, new: u64) -> Result<u64, MemFault> {
        let old = self.read_u64(addr)?;
        if old == expected {
            self.write_u64(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u128(&mut self, addr: u64, exp0: u64, exp1: u64, new0: u64, new1: u64) -> Result<(u64, u64), MemFault> {
        let old0 = self.read_u64(addr)?;
        let old1 = self.read_u64(addr + 8)?;
        if old0 == exp0 && old1 == exp1 {
            self.write_u64(addr, new0)?;
            self.write_u64(addr + 8, new1)?;
        }
        Ok((old0, old1))
    }

    fn rmw_u8(&mut self, addr: u64, op: impl Fn(u8) -> u8) -> Result<u8, MemFault> {
        loop {
            let old = self.read_u8(addr)?;
            let new = op(old);
            if self.cas_u8(addr, old, new)? == old {
                return Ok(old);
            }
        }
    }

    fn rmw_u16(&mut self, addr: u64, op: impl Fn(u16) -> u16) -> Result<u16, MemFault> {
        loop {
            let old = self.read_u16(addr)?;
            let new = op(old);
            if self.cas_u16(addr, old, new)? == old {
                return Ok(old);
            }
        }
    }

    fn rmw_u32(&mut self, addr: u64, op: impl Fn(u32) -> u32) -> Result<u32, MemFault> {
        loop {
            let old = self.read_u32(addr)?;
            let new = op(old);
            if self.cas_u32(addr, old, new)? == old {
                return Ok(old);
            }
        }
    }

    fn rmw_u64(&mut self, addr: u64, op: impl Fn(u64) -> u64) -> Result<u64, MemFault> {
        loop {
            let old = self.read_u64(addr)?;
            let new = op(old);
            if self.cas_u64(addr, old, new)? == old {
                return Ok(old);
            }
        }
    }
}

/// Strips ARMv8.3 PAC signature bits using canonical 48-bit VA extension from bit 55:
/// bit 55 == 0 (lower/user VA) clears bits 63:48; bit 55 == 1 (upper/kernel VA) sets bits 63:48.
#[inline]
pub const fn strip_pac(va: u64) -> u64 {
    if (va & (1u64 << 55)) != 0 {
        va | 0xffff_0000_0000_0000
    } else {
        va & 0x0000_ffff_ffff_ffff
    }
}

/// Applies ARMv8.0 EL0 TBI0 (top-byte ignore): clears bits 63:56 while leaving bit 55 intact so upper-half addresses
/// stay out of bounds for EL0.
#[inline]
pub const fn strip_tbi0(va: u64) -> u64 {
    va & 0x00ff_ffff_ffff_ffff
}

/// Resolves an effective address for a memory access of `bytes` width.
/// If `require_align` is true, natural alignment is checked BEFORE any bounds check or memory access.
fn prepare_addr(va: u64, bytes: u64, require_align: bool, write: bool, mode: AddrMode) -> Result<u64, MemFault> {
    let addr = match mode {
        AddrMode::User { .. } => strip_tbi0(va),
        AddrMode::Kernel => va,
    };
    if require_align && (addr & (bytes - 1)) != 0 {
        return Err(MemFault { kind: MemFaultKind::Align, va, write });
    }
    if let AddrMode::User { va_limit } = mode {
        if (addr & (1u64 << 55)) != 0 {
            return Err(MemFault { kind: MemFaultKind::Fault, va, write });
        }
        if va_limit != 0 && (addr >= va_limit || addr.checked_add(bytes).is_none_or(|end| end > va_limit)) {
            return Err(MemFault { kind: MemFaultKind::Fault, va, write });
        }
    }
    Ok(addr)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtomicAluOp {
    Add,
    Clr,
    Eor,
    Set,
    Smax,
    Smin,
    Umax,
    Umin,
    Swp,
}

#[inline]
fn alu_u8(op: AtomicAluOp, old: u8, arg: u8) -> u8 {
    match op {
        AtomicAluOp::Add => old.wrapping_add(arg),
        AtomicAluOp::Clr => old & !arg,
        AtomicAluOp::Eor => old ^ arg,
        AtomicAluOp::Set => old | arg,
        AtomicAluOp::Smax => (old as i8).max(arg as i8) as u8,
        AtomicAluOp::Smin => (old as i8).min(arg as i8) as u8,
        AtomicAluOp::Umax => old.max(arg),
        AtomicAluOp::Umin => old.min(arg),
        AtomicAluOp::Swp => arg,
    }
}

#[inline]
fn alu_u16(op: AtomicAluOp, old: u16, arg: u16) -> u16 {
    match op {
        AtomicAluOp::Add => old.wrapping_add(arg),
        AtomicAluOp::Clr => old & !arg,
        AtomicAluOp::Eor => old ^ arg,
        AtomicAluOp::Set => old | arg,
        AtomicAluOp::Smax => (old as i16).max(arg as i16) as u16,
        AtomicAluOp::Smin => (old as i16).min(arg as i16) as u16,
        AtomicAluOp::Umax => old.max(arg),
        AtomicAluOp::Umin => old.min(arg),
        AtomicAluOp::Swp => arg,
    }
}

#[inline]
fn alu_u32(op: AtomicAluOp, old: u32, arg: u32) -> u32 {
    match op {
        AtomicAluOp::Add => old.wrapping_add(arg),
        AtomicAluOp::Clr => old & !arg,
        AtomicAluOp::Eor => old ^ arg,
        AtomicAluOp::Set => old | arg,
        AtomicAluOp::Smax => (old as i32).max(arg as i32) as u32,
        AtomicAluOp::Smin => (old as i32).min(arg as i32) as u32,
        AtomicAluOp::Umax => old.max(arg),
        AtomicAluOp::Umin => old.min(arg),
        AtomicAluOp::Swp => arg,
    }
}

#[inline]
fn alu_u64(op: AtomicAluOp, old: u64, arg: u64) -> u64 {
    match op {
        AtomicAluOp::Add => old.wrapping_add(arg),
        AtomicAluOp::Clr => old & !arg,
        AtomicAluOp::Eor => old ^ arg,
        AtomicAluOp::Set => old | arg,
        AtomicAluOp::Smax => (old as i64).max(arg as i64) as u64,
        AtomicAluOp::Smin => (old as i64).min(arg as i64) as u64,
        AtomicAluOp::Umax => old.max(arg),
        AtomicAluOp::Umin => old.min(arg),
        AtomicAluOp::Swp => arg,
    }
}

/// Pure decoder and executor for ARMv8.3 PAC, ARMv8.1 LSE atomics, and ARMv8.3 RCpc `LDAPR`.
/// Does not modify global counters; call [`emulate_and_record`] from runtime paths.
pub fn emulate_insn(regs: &mut TrapRegs<'_>, mem: &mut impl MemoryOps, mode: AddrMode, insn: u32) -> EmuResult {
    // 1. Hint-space PAC instructions: 11010101 00000011 0010 imm7 11111
    if insn & 0xffff_f01f == 0xd503_201f {
        let imm = (insn >> 5) & 0x7f;
        match imm {
            // pacia1716, pacib1716, paciaz, paciasp, pacibz, pacibsp: software no-PAC mode leaves value clean
            8 | 10 | 24 | 25 | 26 | 27 => {
                *regs.pc = regs.pc.wrapping_add(4);
                return EmuResult::Handled(EmuClass::Pac);
            }
            // xpaclri, autiaz, autiasp, autibz, autibsp: strip PAC bits from x30
            7 | 28 | 29 | 30 | 31 => {
                regs.x[30] = strip_pac(regs.x[30]);
                *regs.pc = regs.pc.wrapping_add(4);
                return EmuResult::Handled(EmuClass::Pac);
            }
            // autia1716, autib1716: strip PAC bits from x17
            12 | 14 => {
                regs.x[17] = strip_pac(regs.x[17]);
                *regs.pc = regs.pc.wrapping_add(4);
                return EmuResult::Handled(EmuClass::Pac);
            }
            _ => return EmuResult::Unhandled,
        }
    }

    // 2. Data-processing (1 source) PAC instructions: 0xdac1_0000
    //    opcode 0..=7:  pacia, pacib, pacda, pacdb, autia, autib, autda, autdb
    //    opcode 8..=17: paciza, pacizb, pacdza, pacdzb, autiza, autizb, autdza, autdzb, xpaci, xpacd (Rn == 31)
    if insn & 0xffff_0000 == 0xdac1_0000 {
        let opcode = (insn >> 10) & 0x3f;
        let rn = (insn >> 5) & 31;
        let rd = insn & 31;
        if opcode <= 17 && (opcode < 8 || rn == 31) {
            let stripped = strip_pac(regs.get_zr(rd));
            regs.set_zr(rd, stripped);
            *regs.pc = regs.pc.wrapping_add(4);
            return EmuResult::Handled(EmuClass::Pac);
        }
        return EmuResult::Unhandled;
    }

    // 3. PACGA Xd, Xn, Xm: 10011010 110 Rm 001100 Rn Rd -> Xd = 0
    if insn & 0xffe0_fc00 == 0x9ac0_3000 {
        let rd = insn & 31;
        regs.set_zr(rd, 0);
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Pac);
    }

    // 4. Authenticated branches & returns:
    //    retaa (0xd65f_0bff), retab (0xd65f_0fff)
    //    braaz (0xd61f_081f), brabz (0xd61f_0c1f), blraaz (0xd63f_081f), blrabz (0xd63f_0c1f)
    //    braa  (0xd71f_0800), brab  (0xd71f_0c00), blraa  (0xd73f_0800), blrab  (0xd73f_0c00)
    if insn == 0xd65f_0bff || insn == 0xd65f_0fff {
        *regs.pc = strip_pac(regs.x[30]);
        return EmuResult::Handled(EmuClass::Pac);
    }
    if insn & 0xffff_f81f == 0xd61f_081f || insn & 0xffff_f800 == 0xd71f_0800 {
        let rn = (insn >> 5) & 31;
        *regs.pc = strip_pac(regs.get_zr(rn));
        return EmuResult::Handled(EmuClass::Pac);
    }
    if insn & 0xffff_f81f == 0xd63f_081f || insn & 0xffff_f800 == 0xd73f_0800 {
        let rn = (insn >> 5) & 31;
        let target = strip_pac(regs.get_zr(rn));
        regs.x[30] = regs.pc.wrapping_add(4);
        *regs.pc = target;
        return EmuResult::Handled(EmuClass::Pac);
    }

    // 5. Authenticated loads: LDRAA / LDRAB Xt, [Xn, #simm]!
    //    11111000 M S 1 imm9 W 1 Rn Rt  (mask 0xff20_0400 == 0xf820_0400)
    if insn & 0xff20_0400 == 0xf820_0400 {
        let s = (insn >> 22) & 1;
        let imm9 = (insn >> 12) & 0x1ff;
        let raw10 = (s << 9) | imm9;
        let simm10 = ((raw10 as i32) << 22) >> 22;
        let offset = (simm10 as i64) * 8;
        let writeback = (insn & (1 << 11)) != 0;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let base = strip_pac(regs.get_sp(rn));
        let eff_va = base.wrapping_add(offset as u64);
        let addr = match prepare_addr(eff_va, 8, false, false, mode) {
            Ok(a) => a,
            Err(f) => return EmuResult::Fault(f),
        };
        let val = match mem.read_u64(addr) {
            Ok(v) => v,
            Err(mut f) => {
                f.va = eff_va;
                f.write = false;
                return EmuResult::Fault(f);
            }
        };
        if writeback {
            regs.set_sp(rn, eff_va);
        }
        regs.set_zr(rt, val);
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Pac);
    }

    // 6. ARMv8.1 LSE Compare-and-Swap: CASB / CASH / CAS (and A/L/AL variants)
    //    size 001000 1 L 1 Rs o0 11111 Rn Rt  (mask 0x3fa0_7c00 == 0x08a0_7c00)
    if insn & 0x3fa0_7c00 == 0x08a0_7c00 {
        let size = (insn >> 30) & 3;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let va = regs.get_sp(rn);
        let bytes = 1u64 << size;
        let addr = match prepare_addr(va, bytes, true, true, mode) {
            Ok(a) => a,
            Err(f) => return EmuResult::Fault(f),
        };
        let cmp = regs.get_zr(rs);
        let new = regs.get_zr(rt);
        let old = match size {
            0 => mem.cas_u8(addr, cmp as u8, new as u8).map(u64::from),
            1 => mem.cas_u16(addr, cmp as u16, new as u16).map(u64::from),
            2 => mem.cas_u32(addr, cmp as u32, new as u32).map(u64::from),
            _ => mem.cas_u64(addr, cmp, new),
        };
        let old = match old {
            Ok(v) => v,
            Err(mut f) => {
                f.va = va;
                f.write = true;
                return EmuResult::Fault(f);
            }
        };
        regs.set_zr(rs, old);
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Lse);
    }

    // 7. ARMv8.1 LSE Compare-and-Swap Pair: CASP / CASPA / CASPL / CASPAL
    //    0 sz 001000 0 L 1 Rs o0 11111 Rn Rt  (mask 0xbfa0_7c00 == 0x0820_7c00; Rs and Rt even)
    if insn & 0xbfa0_7c00 == 0x0820_7c00 {
        let is_64 = (insn & (1 << 30)) != 0;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        if (rs & 1) != 0 || (rt & 1) != 0 {
            return EmuResult::Unhandled;
        }
        let va = regs.get_sp(rn);
        let bytes = if is_64 { 16u64 } else { 8u64 };
        let addr = match prepare_addr(va, bytes, true, true, mode) {
            Ok(a) => a,
            Err(f) => return EmuResult::Fault(f),
        };
        if !is_64 {
            let cmp = u64::from(regs.get_zr(rs) as u32) | (u64::from(regs.get_zr(rs + 1) as u32) << 32);
            let new = u64::from(regs.get_zr(rt) as u32) | (u64::from(regs.get_zr(rt + 1) as u32) << 32);
            let old = match mem.cas_u64(addr, cmp, new) {
                Ok(v) => v,
                Err(mut f) => {
                    f.va = va;
                    f.write = true;
                    return EmuResult::Fault(f);
                }
            };
            regs.set_zr(rs, u64::from(old as u32));
            regs.set_zr(rs + 1, u64::from((old >> 32) as u32));
        } else {
            let cmp0 = regs.get_zr(rs);
            let cmp1 = regs.get_zr(rs + 1);
            let new0 = regs.get_zr(rt);
            let new1 = regs.get_zr(rt + 1);
            let (old0, old1) = match mem.cas_u128(addr, cmp0, cmp1, new0, new1) {
                Ok(v) => v,
                Err(mut f) => {
                    f.va = va;
                    f.write = true;
                    return EmuResult::Fault(f);
                }
            };
            regs.set_zr(rs, old0);
            regs.set_zr(rs + 1, old1);
        }
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Lse);
    }

    // 8. ARMv8.3 RCpc Load-Acquire: LDAPR / LDAPRB / LDAPRH
    //    size 111000 1 0 1 11111 1 100 00 Rn Rt (opc == 4, o3 == 1, Rs == 31, (A, R) == (1, 0))
    if insn & 0x3fff_fc00 == 0x38bf_c000 {
        let size = (insn >> 30) & 3;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let va = regs.get_sp(rn);
        let bytes = 1u64 << size;
        let addr = match prepare_addr(va, bytes, true, false, mode) {
            Ok(a) => a,
            Err(f) => return EmuResult::Fault(f),
        };
        let val = match size {
            0 => mem.read_u8(addr).map(u64::from),
            1 => mem.read_u16(addr).map(u64::from),
            2 => mem.read_u32(addr).map(u64::from),
            _ => mem.read_u64(addr),
        };
        let val = match val {
            Ok(v) => v,
            Err(mut f) => {
                f.va = va;
                f.write = false;
                return EmuResult::Fault(f);
            }
        };
        regs.set_zr(rt, val);
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Rcpc);
    }

    // 9. ARMv8.1 LSE Atomic Memory Operations: LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/LDUMIN/SWP
    //    size 111000 A R 1 Rs o3 opc 00 Rn Rt  (mask 0x3f20_0c00 == 0x3820_0000)
    if insn & 0x3f20_0c00 == 0x3820_0000 {
        let op = match (insn >> 12) & 0xf {
            0 => AtomicAluOp::Add,
            1 => AtomicAluOp::Clr,
            2 => AtomicAluOp::Eor,
            3 => AtomicAluOp::Set,
            4 => AtomicAluOp::Smax,
            5 => AtomicAluOp::Smin,
            6 => AtomicAluOp::Umax,
            7 => AtomicAluOp::Umin,
            8 => AtomicAluOp::Swp,
            _ => return EmuResult::Unhandled,
        };
        let size = (insn >> 30) & 3;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let va = regs.get_sp(rn);
        let bytes = 1u64 << size;
        let addr = match prepare_addr(va, bytes, true, true, mode) {
            Ok(a) => a,
            Err(f) => return EmuResult::Fault(f),
        };
        let arg = regs.get_zr(rs);
        let old = match size {
            0 => mem.rmw_u8(addr, |old| alu_u8(op, old, arg as u8)).map(u64::from),
            1 => mem.rmw_u16(addr, |old| alu_u16(op, old, arg as u16)).map(u64::from),
            2 => mem.rmw_u32(addr, |old| alu_u32(op, old, arg as u32)).map(u64::from),
            _ => mem.rmw_u64(addr, |old| alu_u64(op, old, arg)),
        };
        let old = match old {
            Ok(v) => v,
            Err(mut f) => {
                f.va = va;
                f.write = true;
                return EmuResult::Fault(f);
            }
        };
        regs.set_zr(rt, old);
        *regs.pc = regs.pc.wrapping_add(4);
        return EmuResult::Handled(EmuClass::Lse);
    }

    EmuResult::Unhandled
}

/// Emulates `insn` and updates the global atomic telemetry counters.
pub fn emulate_and_record(regs: &mut TrapRegs<'_>, mem: &mut impl MemoryOps, mode: AddrMode, insn: u32) -> EmuResult {
    let res = emulate_insn(regs, mem, mode, insn);
    match res {
        EmuResult::Handled(EmuClass::Pac) => {
            PAC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        EmuResult::Handled(EmuClass::Lse) => {
            LSE_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        EmuResult::Handled(EmuClass::Rcpc) => {
            RCPC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        EmuResult::Handled(EmuClass::Fp16 | EmuClass::A13Ext) => {}
        EmuResult::Fault(_) => {
            FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        EmuResult::Unhandled => {}
    }
    res
}

// ---- Concrete runtime MemoryOps backends (kernel RAM/KVA + remote user task process) -------------------------------

fn process_vm_read_exact(pid: i32, addr: u64, buf: &mut [u8]) -> Result<(), MemFault> {
    if pid <= 0 {
        return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
    }
    let local = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
    let remote = libc::iovec { iov_base: addr as usize as *mut libc::c_void, iov_len: buf.len() };
    // SAFETY: local is a valid writable slice of buf.len() bytes; the Linux kernel validates remote safely (EFAULT).
    let n = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if n == buf.len() as isize {
        Ok(())
    } else {
        Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false })
    }
}

fn process_vm_write_exact(pid: i32, addr: u64, buf: &[u8]) -> Result<(), MemFault> {
    if pid <= 0 {
        return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
    }
    let local = libc::iovec { iov_base: buf.as_ptr() as *mut libc::c_void, iov_len: buf.len() };
    let remote = libc::iovec { iov_base: addr as usize as *mut libc::c_void, iov_len: buf.len() };
    // SAFETY: local is a valid readable slice of buf.len() bytes; the Linux kernel validates remote safely (EFAULT).
    let n = unsafe { libc::process_vm_writev(pid, &local, 1, &remote, 1, 0) };
    if n == buf.len() as isize {
        Ok(())
    } else {
        Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false })
    }
}

/// Kernel-mode memory backend: uses direct hardware atomics (ARMv8.0 LL/SC via Rust `AtomicU*` / `ldaxp`+`stlxp`)
/// across BOTH the guest RAM window (`[ram_lo, ram_hi)`) AND XNU's KVA region (`[kva_lo, kva_hi)` where zones,
/// threads, `hwlock`, `lck_spin`, and `lck_mtx` live), rejects the `PROT_NONE` I/O aperture, and falls back to
/// crash-safe `process_vm_readv`/`process_vm_writev` outside guest RAM/KVA.
struct KernelMem {
    ram_lo: u64,
    ram_hi: u64,
    kva_lo: u64,
    kva_hi: u64,
    io_lo: u64,
    io_hi: u64,
    pid: i32,
}

impl KernelMem {
    fn current() -> Self {
        let m = crate::mem::state();
        let ram_lo = m.host as u64;
        let ram_hi = if ram_lo != 0 { ram_lo.saturating_add(m.size) } else { 0 };
        let kva_lo = m.kva;
        let kva_hi = if kva_lo != 0 { kva_lo.saturating_add(m.kva_size) } else { 0 };
        let io_lo = m.io_host as u64;
        let io_hi = if io_lo != 0 { io_lo.saturating_add(m.io_size) } else { 0 };
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        Self { ram_lo, ram_hi, kva_lo, kva_hi, io_lo, io_hi, pid }
    }

    #[inline]
    fn in_ram(&self, addr: u64, len: u64) -> bool {
        self.ram_lo != 0 && addr >= self.ram_lo && addr.checked_add(len).is_some_and(|end| end <= self.ram_hi)
    }

    #[inline]
    fn in_kva(&self, addr: u64, len: u64) -> bool {
        self.kva_lo != 0 && addr >= self.kva_lo && addr.checked_add(len).is_some_and(|end| end <= self.kva_hi)
    }

    #[inline]
    fn in_direct(&self, addr: u64, len: u64) -> bool {
        self.in_ram(addr, len) || self.in_kva(addr, len)
    }

    #[inline]
    fn in_io(&self, addr: u64, len: u64) -> bool {
        self.io_lo != 0 && addr < self.io_hi && addr.checked_add(len).is_some_and(|end| end > self.io_lo)
    }
}

impl MemoryOps for KernelMem {
    fn read_u8(&mut self, addr: u64) -> Result<u8, MemFault> {
        if self.in_direct(addr, 1) {
            // SAFETY: address lies within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU8) };
            return Ok(a.load(Ordering::Acquire));
        }
        if self.in_io(addr, 1) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let mut b = [0u8; 1];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self, addr: u64) -> Result<u16, MemFault> {
        if self.in_direct(addr, 2) {
            if addr & 1 == 0 {
                // SAFETY: aligned address within the mapped guest RAM or KVA window.
                let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU16) };
                return Ok(a.load(Ordering::Acquire));
            }
            // SAFETY: unaligned address within the mapped guest RAM or KVA window.
            return Ok(unsafe { (addr as usize as *const u16).read_unaligned() });
        }
        if self.in_io(addr, 2) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let mut b = [0u8; 2];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u16::from_ne_bytes(b))
    }

    fn read_u32(&mut self, addr: u64) -> Result<u32, MemFault> {
        if self.in_direct(addr, 4) {
            if addr & 3 == 0 {
                // SAFETY: aligned address within the mapped guest RAM or KVA window.
                let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU32) };
                return Ok(a.load(Ordering::Acquire));
            }
            // SAFETY: unaligned address within the mapped guest RAM or KVA window.
            return Ok(unsafe { (addr as usize as *const u32).read_unaligned() });
        }
        if self.in_io(addr, 4) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let mut b = [0u8; 4];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u32::from_ne_bytes(b))
    }

    fn read_u64(&mut self, addr: u64) -> Result<u64, MemFault> {
        if self.in_direct(addr, 8) {
            if addr & 7 == 0 {
                // SAFETY: aligned address within the mapped guest RAM or KVA window.
                let a = unsafe { &*(addr as usize as *const AtomicU64) };
                return Ok(a.load(Ordering::Acquire));
            }
            // SAFETY: unaligned address within the mapped guest RAM or KVA window.
            return Ok(unsafe { (addr as usize as *const u64).read_unaligned() });
        }
        if self.in_io(addr, 8) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let mut b = [0u8; 8];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u64::from_ne_bytes(b))
    }

    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault> {
        if self.in_direct(addr, 1) {
            // SAFETY: address lies within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU8) };
            a.store(val, Ordering::Release);
            return Ok(());
        }
        if self.in_io(addr, 1) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        process_vm_write_exact(self.pid, addr, &[val])
    }

    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault> {
        if self.in_direct(addr, 2) && (addr & 1) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU16) };
            a.store(val, Ordering::Release);
            return Ok(());
        }
        if self.in_io(addr, 2) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault> {
        if self.in_direct(addr, 4) && (addr & 3) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU32) };
            a.store(val, Ordering::Release);
            return Ok(());
        }
        if self.in_io(addr, 4) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault> {
        if self.in_direct(addr, 8) && (addr & 7) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const AtomicU64) };
            a.store(val, Ordering::Release);
            return Ok(());
        }
        if self.in_io(addr, 8) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn cas_u8(&mut self, addr: u64, expected: u8, new: u8) -> Result<u8, MemFault> {
        if self.in_direct(addr, 1) {
            // SAFETY: address lies within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU8) };
            return Ok(match a.compare_exchange(expected, new, Ordering::SeqCst, Ordering::Acquire) {
                Ok(v) | Err(v) => v,
            });
        }
        if self.in_io(addr, 1) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let old = self.read_u8(addr)?;
        if old == expected {
            self.write_u8(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u16(&mut self, addr: u64, expected: u16, new: u16) -> Result<u16, MemFault> {
        if self.in_direct(addr, 2) && (addr & 1) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU16) };
            return Ok(match a.compare_exchange(expected, new, Ordering::SeqCst, Ordering::Acquire) {
                Ok(v) | Err(v) => v,
            });
        }
        if self.in_io(addr, 2) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let old = self.read_u16(addr)?;
        if old == expected {
            self.write_u16(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u32(&mut self, addr: u64, expected: u32, new: u32) -> Result<u32, MemFault> {
        if self.in_direct(addr, 4) && (addr & 3) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const std::sync::atomic::AtomicU32) };
            return Ok(match a.compare_exchange(expected, new, Ordering::SeqCst, Ordering::Acquire) {
                Ok(v) | Err(v) => v,
            });
        }
        if self.in_io(addr, 4) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let old = self.read_u32(addr)?;
        if old == expected {
            self.write_u32(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u64(&mut self, addr: u64, expected: u64, new: u64) -> Result<u64, MemFault> {
        if self.in_direct(addr, 8) && (addr & 7) == 0 {
            // SAFETY: aligned address within the mapped guest RAM or KVA window.
            let a = unsafe { &*(addr as usize as *const AtomicU64) };
            return Ok(match a.compare_exchange(expected, new, Ordering::SeqCst, Ordering::Acquire) {
                Ok(v) | Err(v) => v,
            });
        }
        if self.in_io(addr, 8) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        let old = self.read_u64(addr)?;
        if old == expected {
            self.write_u64(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u128(&mut self, addr: u64, exp0: u64, exp1: u64, new0: u64, new1: u64) -> Result<(u64, u64), MemFault> {
        if self.in_io(addr, 16) {
            return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
        }
        #[cfg(target_arch = "aarch64")]
        if self.in_direct(addr, 16) && (addr & 15) == 0 {
            let mut old0: u64;
            let mut old1: u64;
            let mut status: u32;
            // SAFETY: 16-byte aligned address within the mapped guest RAM or KVA window; ARMv8.0 ldaxp/stlxp + dmb ish.
            unsafe {
                std::arch::asm!(
                    "1:",
                    "ldaxp {o0}, {o1}, [{ptr}]",
                    "cmp {o0}, {e0}",
                    "ccmp {o1}, {e1}, #0, eq",
                    "b.ne 2f",
                    "stlxp {st:w}, {n0}, {n1}, [{ptr}]",
                    "cbnz {st:w}, 1b",
                    "dmb ish",
                    "b 3f",
                    "2:",
                    "clrex",
                    "3:",
                    ptr = in(reg) addr,
                    e0 = in(reg) exp0,
                    e1 = in(reg) exp1,
                    n0 = in(reg) new0,
                    n1 = in(reg) new1,
                    o0 = out(reg) old0,
                    o1 = out(reg) old1,
                    st = out(reg) status,
                    options(nostack),
                );
            }
            let _ = status;
            return Ok((old0, old1));
        }
        let old0 = self.read_u64(addr)?;
        let old1 = self.read_u64(addr + 8)?;
        if old0 == exp0 && old1 == exp1 {
            self.write_u64(addr, new0)?;
            self.write_u64(addr + 8, new1)?;
        }
        Ok((old0, old1))
    }
}

/// Striped locks serializing emulated userland LSE RMW/CAS operations across vCPU threads on the same address.
static USER_LSE_LOCKS: [std::sync::Mutex<()>; 64] = [const { std::sync::Mutex::new(()) }; 64];

#[inline]
fn user_lse_lock(pid: i32, addr: u64) -> std::sync::MutexGuard<'static, ()> {
    let idx = (((pid as u64).wrapping_mul(0x9e37_79b9)) ^ (addr >> 3)) as usize & 63;
    USER_LSE_LOCKS[idx].lock().unwrap_or_else(|e| e.into_inner())
}

/// User-mode iOS task memory backend using `process_vm_readv`/`process_vm_writev` (same idiom as `task.rs`).
struct UserMem {
    pid: i32,
}

impl MemoryOps for UserMem {
    fn read_u8(&mut self, addr: u64) -> Result<u8, MemFault> {
        let mut b = [0u8; 1];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(b[0])
    }

    fn read_u16(&mut self, addr: u64) -> Result<u16, MemFault> {
        let mut b = [0u8; 2];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u16::from_ne_bytes(b))
    }

    fn read_u32(&mut self, addr: u64) -> Result<u32, MemFault> {
        let mut b = [0u8; 4];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u32::from_ne_bytes(b))
    }

    fn read_u64(&mut self, addr: u64) -> Result<u64, MemFault> {
        let mut b = [0u8; 8];
        process_vm_read_exact(self.pid, addr, &mut b)?;
        Ok(u64::from_ne_bytes(b))
    }

    fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault> {
        process_vm_write_exact(self.pid, addr, &[val])
    }

    fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault> {
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault> {
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault> {
        process_vm_write_exact(self.pid, addr, &val.to_ne_bytes())
    }

    fn cas_u8(&mut self, addr: u64, expected: u8, new: u8) -> Result<u8, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u8(addr)?;
        if old == expected {
            self.write_u8(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u16(&mut self, addr: u64, expected: u16, new: u16) -> Result<u16, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u16(addr)?;
        if old == expected {
            self.write_u16(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u32(&mut self, addr: u64, expected: u32, new: u32) -> Result<u32, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u32(addr)?;
        if old == expected {
            self.write_u32(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u64(&mut self, addr: u64, expected: u64, new: u64) -> Result<u64, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u64(addr)?;
        if old == expected {
            self.write_u64(addr, new)?;
        }
        Ok(old)
    }

    fn cas_u128(&mut self, addr: u64, exp0: u64, exp1: u64, new0: u64, new1: u64) -> Result<(u64, u64), MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old0 = self.read_u64(addr)?;
        let old1 = self.read_u64(addr + 8)?;
        if old0 == exp0 && old1 == exp1 {
            self.write_u64(addr, new0)?;
            self.write_u64(addr + 8, new1)?;
        }
        Ok((old0, old1))
    }

    fn rmw_u8(&mut self, addr: u64, op: impl Fn(u8) -> u8) -> Result<u8, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u8(addr)?;
        self.write_u8(addr, op(old))?;
        Ok(old)
    }

    fn rmw_u16(&mut self, addr: u64, op: impl Fn(u16) -> u16) -> Result<u16, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u16(addr)?;
        self.write_u16(addr, op(old))?;
        Ok(old)
    }

    fn rmw_u32(&mut self, addr: u64, op: impl Fn(u32) -> u32) -> Result<u32, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u32(addr)?;
        self.write_u32(addr, op(old))?;
        Ok(old)
    }

    fn rmw_u64(&mut self, addr: u64, op: impl Fn(u64) -> u64) -> Result<u64, MemFault> {
        let _g = user_lse_lock(self.pid, addr);
        let old = self.read_u64(addr)?;
        self.write_u64(addr, op(old))?;
        Ok(old)
    }
}

/// Reserves an adjacent RWX stub pool below guest RAM (`fd_phys - 4 MiB`) so kernel ARMv8.1 LSE atomics
/// (`CAS`, `CASP`, `LDADD`/`LDCLR`/`LDEOR`/`LDSET`/`LDSMAX`/`LDSMIN`/`LDUMAX`/`LDUMIN`, `SWP`) can be
/// dynamically patched on first trap to `B stub` -> ARMv8.0 LL/SC loop -> `B site+4`, eliminating millions
/// of kernel `SIGILL` traps per boot. Only called when [`is_active`] is true.
pub fn init_kernel_stub_pool(ram_fd_phys: u64) -> Option<(u64, u64)> {
    if ram_fd_phys < KERNEL_STUB_POOL_SIZE + 0x100_0000 {
        return None;
    }
    let mut want = ram_fd_phys - KERNEL_STUB_POOL_SIZE;
    let floor = ram_fd_phys.saturating_sub(64 * 1024 * 1024);
    while want >= floor {
        // SAFETY: private anonymous RWX reservation outside guest RAM with MAP_FIXED_NOREPLACE.
        let p = unsafe {
            libc::mmap(
                want as usize as *mut libc::c_void,
                KERNEL_STUB_POOL_SIZE as usize,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | crate::mem::MAP_FIXED_NOREPLACE,
                -1,
                0,
            )
        };
        if p != libc::MAP_FAILED && p as u64 == want {
            let end = want + KERNEL_STUB_POOL_SIZE;
            STUB_POOL_BASE.store(want, Ordering::Relaxed);
            STUB_POOL_CURSOR.store(want, Ordering::Relaxed);
            STUB_POOL_END.store(end, Ordering::Release);
            return Some((want, end));
        }
        if p != libc::MAP_FAILED {
            // SAFETY: unmapping a wrong-address mapping returned by an older kernel ignoring MAP_FIXED_NOREPLACE.
            unsafe { libc::munmap(p, KERNEL_STUB_POOL_SIZE as usize) };
        }
        want = want.saturating_sub(KERNEL_STUB_POOL_SIZE);
    }
    None
}

/// Returns `(one_word_patches, lse_stub_patches)` applied to guest kernel code so far.
pub fn kernel_patch_counts() -> (u64, u64) {
    (PATCHED_ONE_WORD.load(Ordering::Relaxed), PATCHED_LSE_STUBS.load(Ordering::Relaxed))
}

#[inline]
fn flush_icache_range(start: u64, len: usize) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural cache maintenance for self-modifying code over mapped RWX memory.
    unsafe {
        let mut a = start & !63u64;
        let end = start.wrapping_add(len as u64);
        while a < end {
            std::arch::asm!("dc cvau, {addr}", addr = in(reg) a, options(nostack, preserves_flags));
            a = a.wrapping_add(64);
        }
        std::arch::asm!("dsb ish", options(nostack, preserves_flags));
        let mut a = start & !63u64;
        while a < end {
            std::arch::asm!("ic ivau, {addr}", addr = in(reg) a, options(nostack, preserves_flags));
            a = a.wrapping_add(64);
        }
        std::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (start, len);
}

// ---- ARMv8.0 LL/SC stub emitter for kernel ARMv8.1 LSE atomics (adapted from Switch a64x_rewrite.c) ----------------

const A64_CLREX: u32 = 0xd503_305f;
const A64_DMB_ISH: u32 = 0xd503_3bbf;
const A64_LOG_BIC: u32 = 0x0a20_0000;
const A64_LOG_ORR: u32 = 0x2a00_0000;
const A64_LOG_EOR: u32 = 0x4a00_0000;
const A64_COND_GT: u32 = 0xc;
const A64_COND_LT: u32 = 0xb;
const A64_COND_HI: u32 = 0x8;
const A64_COND_LO: u32 = 0x3;
/// Preserve Darwin's 128-byte leaf red zone below SP before spilling scratch registers.
const STUB_REDZONE: u32 = 128;

#[inline]
fn enc_b_checked(from: u64, to: u64) -> Option<u32> {
    if (from & 3) != 0 || (to & 3) != 0 {
        return None;
    }
    let delta = (to as i64).checked_sub(from as i64)?;
    if !(-(1i64 << 27)..(1i64 << 27)).contains(&delta) {
        return None;
    }
    Some(0x1400_0000u32 | (((delta >> 2) as u32) & 0x03ff_ffff))
}

#[inline]
const fn enc_cbnz(x: bool, rt: u32, delta_bytes: i64) -> u32 {
    (if x { 0xb500_0000u32 } else { 0x3500_0000u32 }) | ((((delta_bytes >> 2) as u32) & 0x7_ffff) << 5) | rt
}

#[inline]
const fn enc_mov_reg(x: bool, rd: u32, rm: u32) -> u32 {
    (if x { 0xaa00_03e0u32 } else { 0x2a00_03e0u32 }) | (rm << 16) | rd
}

#[inline]
const fn enc_addi(x: bool, rd: u32, rn: u32, imm12: u32) -> u32 {
    (if x { 0x9100_0000u32 } else { 0x1100_0000u32 }) | (imm12 << 10) | (rn << 5) | rd
}

#[inline]
const fn enc_log_reg(x: bool, opc_n: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    (if x { 0x8000_0000u32 } else { 0 }) | opc_n | (rm << 16) | (rn << 5) | rd
}

#[inline]
const fn enc_add_reg(x: bool, rd: u32, rn: u32, rm: u32) -> u32 {
    (if x { 0x8b00_0000u32 } else { 0x0b00_0000u32 }) | (rm << 16) | (rn << 5) | rd
}

#[inline]
const fn enc_cmp_reg(x: bool, rn: u32, rm: u32) -> u32 {
    (if x { 0xeb00_001fu32 } else { 0x6b00_001fu32 }) | (rm << 16) | (rn << 5)
}

#[inline]
const fn enc_csel(x: bool, rd: u32, rn: u32, rm: u32, cond: u32) -> u32 {
    (if x { 0x9a80_0000u32 } else { 0x1a80_0000u32 }) | (rm << 16) | (cond << 12) | (rn << 5) | rd
}

#[inline]
const fn enc_sxt(size: u32, rd: u32, rn: u32) -> u32 {
    0x1300_0000u32 | ((if size != 0 { 15u32 } else { 7u32 }) << 10) | (rn << 5) | rd
}

#[inline]
const fn enc_uxt(size: u32, rd: u32, rn: u32) -> u32 {
    0x5300_0000u32 | ((if size != 0 { 15u32 } else { 7u32 }) << 10) | (rn << 5) | rd
}

#[inline]
const fn enc_and_mask(size: u32, rd: u32, rn: u32) -> u32 {
    0x1200_0000u32 | ((if size != 0 { 15u32 } else { 7u32 }) << 10) | (rn << 5) | rd
}

#[inline]
const fn enc_ldxr(size: u32, acq: bool, rt: u32, rn: u32) -> u32 {
    (size << 30) | 0x085f_7c00u32 | (if acq { 1u32 << 15 } else { 0 }) | (rn << 5) | rt
}

#[inline]
const fn enc_stxr(size: u32, rel: bool, rs: u32, rt: u32, rn: u32) -> u32 {
    (size << 30) | 0x0800_7c00u32 | (if rel { 1u32 << 15 } else { 0 }) | (rs << 16) | (rn << 5) | rt
}

#[inline]
const fn enc_ldxp(x: bool, acq: bool, rt: u32, rt2: u32, rn: u32) -> u32 {
    (if x { 0xc87f_0000u32 } else { 0x887f_0000u32 })
        | (if acq { 1u32 << 15 } else { 0 })
        | (rt2 << 10)
        | (rn << 5)
        | rt
}

#[inline]
const fn enc_stxp(x: bool, rel: bool, rs: u32, rt: u32, rt2: u32, rn: u32) -> u32 {
    (if x { 0xc820_0000u32 } else { 0x8820_0000u32 })
        | (if rel { 1u32 << 15 } else { 0 })
        | (rs << 16)
        | (rt2 << 10)
        | (rn << 5)
        | rt
}

#[inline]
const fn enc_mrs_nzcv(rt: u32) -> u32 {
    0xd53b_4200u32 | rt
}

#[inline]
const fn enc_msr_nzcv(rt: u32) -> u32 {
    0xd51b_4200u32 | rt
}

#[inline]
const fn enc_stp_sp(t1: u32, t2: u32, off: u32) -> u32 {
    0xa900_0000u32 | (((off / 8) & 0x7f) << 15) | (t2 << 10) | (31u32 << 5) | t1
}

#[inline]
const fn enc_ldp_sp(t1: u32, t2: u32, off: u32) -> u32 {
    0xa940_0000u32 | (((off / 8) & 0x7f) << 15) | (t2 << 10) | (31u32 << 5) | t1
}

#[inline]
const fn enc_str_sp(t: u32, off: u32) -> u32 {
    0xf900_0000u32 | ((off / 8) << 10) | (31u32 << 5) | t
}

#[inline]
const fn enc_ldr_sp(t: u32, off: u32) -> u32 {
    0xf940_0000u32 | ((off / 8) << 10) | (31u32 << 5) | t
}

#[inline]
const fn reg_mask(r: u32) -> u32 {
    if r < 31 {
        1u32 << r
    } else {
        0
    }
}

fn pick_stub_regs(avoid: u32, need: usize, base_sp: bool) -> Option<([u32; 6], u32, u32)> {
    const PREF: [u32; 28] =
        [16, 17, 9, 10, 11, 12, 13, 14, 15, 8, 7, 6, 5, 4, 3, 2, 1, 0, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28];
    let mut sc = [0u32; 6];
    let mut k = 0usize;
    let mut used = avoid;
    let mut spill = 0u32;
    for &r in &PREF {
        if k >= need {
            break;
        }
        if (used & (1u32 << r)) == 0 {
            sc[k] = r;
            k += 1;
            used |= 1u32 << r;
            spill |= 1u32 << r;
        }
    }
    if k != need {
        return None;
    }
    let mut adr = 31u32;
    if base_sp && spill != 0 {
        let mut found = false;
        for &r in &PREF {
            if (used & (1u32 << r)) == 0 {
                adr = r;
                spill |= 1u32 << r;
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }
    Some((sc, adr, spill))
}

#[inline]
const fn stub_frame_bytes(spill_mask: u32) -> u32 {
    let n = spill_mask.count_ones();
    if n == 0 {
        0
    } else {
        STUB_REDZONE + ((n + 1) & !1) * 8
    }
}

struct StubBuf {
    words: [u32; 32],
    len: usize,
    pc0: u64,
    overflow: bool,
}

impl StubBuf {
    fn new(pc0: u64) -> Self {
        Self { words: [0; 32], len: 0, pc0, overflow: false }
    }

    #[inline]
    fn here(&self) -> u64 {
        self.pc0 + (self.len as u64) * 4
    }

    #[inline]
    fn push(&mut self, w: u32) {
        if self.len < self.words.len() {
            self.words[self.len] = w;
            self.len += 1;
        } else {
            self.overflow = true;
        }
    }

    fn emit_spill(&mut self, spill_mask: u32, save: bool) {
        let frame = stub_frame_bytes(spill_mask);
        if frame == 0 {
            return;
        }
        let mut regs = [0u32; 8];
        let mut n = 0usize;
        for r in 0..31u32 {
            if (spill_mask & (1u32 << r)) != 0 {
                regs[n] = r;
                n += 1;
            }
        }
        if save {
            if n >= 2 {
                let imm7 = ((-(frame as i32) / 8) as u32) & 0x7f;
                self.push(0xa980_0000u32 | (imm7 << 15) | (regs[1] << 10) | (31u32 << 5) | regs[0]);
            } else {
                let imm9 = (-(frame as i32) as u32) & 0x1ff;
                self.push(0xf800_0c00u32 | (imm9 << 12) | (31u32 << 5) | regs[0]);
            }
            let mut i = 2usize;
            while i < n {
                if i + 1 < n {
                    self.push(enc_stp_sp(regs[i], regs[i + 1], (i as u32) * 8));
                } else {
                    self.push(enc_str_sp(regs[i], (i as u32) * 8));
                }
                i += 2;
            }
        } else {
            let mut i = 2usize;
            while i < n {
                if i + 1 < n {
                    self.push(enc_ldp_sp(regs[i], regs[i + 1], (i as u32) * 8));
                } else {
                    self.push(enc_ldr_sp(regs[i], (i as u32) * 8));
                }
                i += 2;
            }
            if n >= 2 {
                let imm7 = ((frame / 8) & 0x7f) << 15;
                self.push(0xa8c0_0000u32 | imm7 | (regs[1] << 10) | (31u32 << 5) | regs[0]);
            } else {
                let imm9 = (frame & 0x1ff) << 12;
                self.push(0xf840_0400u32 | imm9 | (31u32 << 5) | regs[0]);
            }
        }
    }

    fn emit_base(&mut self, rn: u32, frame: u32, adr: u32) -> u32 {
        if rn != 31 || frame == 0 {
            return rn;
        }
        self.push(enc_addi(true, adr, 31, frame));
        adr
    }

    fn emit_ret(&mut self, ret_pc: u64) -> bool {
        let Some(b) = enc_b_checked(self.here(), ret_pc) else {
            return false;
        };
        self.push(b);
        true
    }
}

/// Emits a self-contained ARMv8.0 LL/SC trampoline stub at `stub_pc` returning to `ret_pc` for any ARMv8.1 LSE
/// atomic instruction (`CAS`, `CASP`, `LDADD`/`LDCLR`/`LDEOR`/`LDSET`/`LDSMAX`/`LDSMIN`/`LDUMAX`/`LDUMIN`, `SWP`).
/// Preserves all guest GPRs (`X0..X30`), `SP`, Darwin's 128-byte red zone, and `NZCV`, and appends `DMB ISH` after
/// successful store-exclusives on acquire+release (`*AL`) forms.
pub fn emit_lse_stub(insn: u32, stub_pc: u64, ret_pc: u64) -> Option<([u32; 32], usize)> {
    // 1. LSE CAS / CASB / CASH
    if insn & 0x3fa0_7c00 == 0x08a0_7c00 {
        let size = (insn >> 30) & 3;
        let x = size == 3;
        let acq = ((insn >> 22) & 1) != 0;
        let rel = ((insn >> 15) & 1) != 0;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let avoid = reg_mask(rs) | reg_mask(rn) | reg_mask(rt) | reg_mask(18) | reg_mask(29) | reg_mask(30);
        let (sc, adr, spill) = pick_stub_regs(avoid, 2, rn == 31)?;
        let (old, tmp) = (sc[0], sc[1]);
        let frame = stub_frame_bytes(spill);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        let base = e.emit_base(rn, frame, adr);
        let loop_pc = e.here();
        e.push(enc_ldxr(size, acq, old, base));
        e.push(enc_log_reg(x, A64_LOG_EOR, tmp, old, rs));
        if size < 2 {
            e.push(enc_and_mask(size, tmp, tmp));
        }
        let fail_br = e.len;
        e.push(0);
        e.push(enc_stxr(size, rel, tmp, rt, base));
        e.push(enc_cbnz(false, tmp, (loop_pc as i64) - (e.here() as i64)));
        if acq && rel {
            e.push(A64_DMB_ISH);
        }
        if !x && rs != 31 {
            e.push(enc_mov_reg(false, rs, old));
        }
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) {
            return None;
        }
        let fail_pc = e.here();
        e.words[fail_br] = enc_cbnz(x, tmp, (fail_pc as i64) - ((stub_pc + (fail_br as u64) * 4) as i64));
        e.push(A64_CLREX);
        if rs != 31 {
            e.push(enc_mov_reg(x, rs, old));
        }
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 2. LSE CASP
    if insn & 0xbfa0_7c00 == 0x0820_7c00 {
        let x = ((insn >> 30) & 1) != 0;
        let acq = ((insn >> 22) & 1) != 0;
        let rel = ((insn >> 15) & 1) != 0;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        if (rs & 1) != 0 || (rt & 1) != 0 || rs >= 30 || rt >= 30 {
            return None;
        }
        let avoid = reg_mask(rs)
            | reg_mask(rs + 1)
            | reg_mask(rn)
            | reg_mask(rt)
            | reg_mask(rt + 1)
            | reg_mask(18)
            | reg_mask(29)
            | reg_mask(30);
        let (sc, adr, spill) = pick_stub_regs(avoid, 3, rn == 31)?;
        let (o1, o2, t1) = (sc[0], sc[1], sc[2]);
        let frame = stub_frame_bytes(spill);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        let base = e.emit_base(rn, frame, adr);
        let loop_pc = e.here();
        e.push(enc_ldxp(x, acq, o1, o2, base));
        e.push(enc_log_reg(x, A64_LOG_EOR, t1, o1, rs));
        let fail_br1 = e.len;
        e.push(0);
        e.push(enc_log_reg(x, A64_LOG_EOR, t1, o2, rs + 1));
        let fail_br2 = e.len;
        e.push(0);
        e.push(enc_stxp(x, rel, t1, rt, rt + 1, base));
        e.push(enc_cbnz(false, t1, (loop_pc as i64) - (e.here() as i64)));
        if acq && rel {
            e.push(A64_DMB_ISH);
        }
        if !x {
            e.push(enc_mov_reg(false, rs, o1));
            e.push(enc_mov_reg(false, rs + 1, o2));
        }
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) {
            return None;
        }
        let fail_pc = e.here();
        e.words[fail_br1] = enc_cbnz(x, t1, (fail_pc as i64) - ((stub_pc + (fail_br1 as u64) * 4) as i64));
        e.words[fail_br2] = enc_cbnz(x, t1, (fail_pc as i64) - ((stub_pc + (fail_br2 as u64) * 4) as i64));
        // Store back unchanged pair so the 128-bit load is guaranteed atomic (non-torn).
        e.push(enc_stxp(x, rel, t1, o1, o2, base));
        e.push(enc_cbnz(false, t1, (loop_pc as i64) - (e.here() as i64)));
        e.push(enc_mov_reg(x, rs, o1));
        e.push(enc_mov_reg(x, rs + 1, o2));
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 3. LSE LD<op> / ST<op> / SWP (exclude LDAPR which has op4 == 12)
    if insn & 0x3f20_0c00 == 0x3820_0000 {
        let op4 = (insn >> 12) & 0xf;
        if op4 > 8 {
            return None;
        }
        let swp = op4 == 8;
        let opc = op4 & 7;
        let size = (insn >> 30) & 3;
        let x = size == 3;
        let acq = ((insn >> 23) & 1) != 0;
        let rel = ((insn >> 22) & 1) != 0;
        let rs = (insn >> 16) & 31;
        let rn = (insn >> 5) & 31;
        let rt = insn & 31;
        let minmax = !swp && opc >= 4;
        let narrow_minmax = minmax && size < 2;
        let direct = rt != 31 && rt != rs && rt != rn;
        let reuse_old = rt == 31 && !narrow_minmax;
        let need = 1
            + usize::from(!swp)
            + usize::from(!(direct || reuse_old))
            + usize::from(minmax)
            + usize::from(narrow_minmax);
        let avoid = reg_mask(rs) | reg_mask(rn) | reg_mask(rt) | reg_mask(18) | reg_mask(29) | reg_mask(30);
        let (sc, adr, spill) = pick_stub_regs(avoid, need, rn == 31)?;
        let mut k = 0usize;
        let st = sc[k];
        k += 1;
        let nw = if swp {
            rs
        } else {
            let r = sc[k];
            k += 1;
            r
        };
        let old = if direct {
            rt
        } else if reuse_old {
            if swp {
                st
            } else {
                nw
            }
        } else {
            let r = sc[k];
            k += 1;
            r
        };
        let nz = if minmax {
            let r = sc[k];
            k += 1;
            r
        } else {
            0
        };
        let xs = if narrow_minmax { sc[k] } else { rs };
        let frame = stub_frame_bytes(spill);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        let base = e.emit_base(rn, frame, adr);
        if minmax {
            e.push(enc_mrs_nzcv(nz));
        }
        if narrow_minmax {
            let signed = opc == 4 || opc == 5;
            e.push(if signed { enc_sxt(size, xs, rs) } else { enc_uxt(size, xs, rs) });
        }
        let loop_pc = e.here();
        e.push(enc_ldxr(size, acq, old, base));
        if !swp {
            match opc {
                0 => e.push(enc_add_reg(x, nw, old, rs)),
                1 => e.push(enc_log_reg(x, A64_LOG_BIC, nw, old, rs)),
                2 => e.push(enc_log_reg(x, A64_LOG_EOR, nw, old, rs)),
                3 => e.push(enc_log_reg(x, A64_LOG_ORR, nw, old, rs)),
                _ => {
                    let cmpv = if size < 2 && (opc == 4 || opc == 5) {
                        e.push(enc_sxt(size, nw, old));
                        nw
                    } else {
                        old
                    };
                    e.push(enc_cmp_reg(x, cmpv, xs));
                    let cond = match opc {
                        4 => A64_COND_GT,
                        5 => A64_COND_LT,
                        6 => A64_COND_HI,
                        _ => A64_COND_LO,
                    };
                    e.push(enc_csel(x, nw, old, xs, cond));
                }
            }
        }
        e.push(enc_stxr(size, rel, st, nw, base));
        e.push(enc_cbnz(false, st, (loop_pc as i64) - (e.here() as i64)));
        if acq && rel {
            e.push(A64_DMB_ISH);
        }
        if minmax {
            e.push(enc_msr_nzcv(nz));
        }
        if !direct && rt != 31 {
            e.push(enc_mov_reg(x, rt, old));
        }
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    None
}

#[inline]
const fn enc_movz(x: bool, rd: u32, imm16: u32) -> u32 {
    (if x { 0xd280_0000u32 } else { 0x5280_0000u32 }) | ((imm16 & 0xffff) << 5) | rd
}

#[inline]
const fn enc_movn(x: bool, rd: u32, imm16: u32) -> u32 {
    (if x { 0x9280_0000u32 } else { 0x1280_0000u32 }) | ((imm16 & 0xffff) << 5) | rd
}

#[inline]
const fn enc_sub_from_zero(x: bool, rd: u32, rm: u32) -> u32 {
    (if x { 0xcb00_03e0u32 } else { 0x4b00_03e0u32 }) | (rm << 16) | rd
}

/// Emits a self-contained ARMv8.0 stub at `stub_pc` returning to `ret_pc` for any `FEAT_CSSC` instruction whose
/// destination is not `XZR`/`WZR` (`SMAX`/`UMAX`/`SMIN`/`UMIN` reg and imm8, `CTZ`, `ABS`, `CNT`).
pub fn emit_cssc_stub(insn: u32, stub_pc: u64, ret_pc: u64) -> Option<([u32; 32], usize)> {
    let rd = insn & 31;
    if rd == 31 {
        return None;
    }
    let avoid_common = reg_mask(rd) | reg_mask(18) | reg_mask(29) | reg_mask(30);
    let cond_for = |op: u32| -> u32 {
        match op {
            0 => 0xa, // GE (SMAX)
            1 => 0x2, // HS (UMAX)
            2 => 0xd, // LE (SMIN)
            _ => 0x9, // LS (UMIN)
        }
    };

    // 1. CSSC 2-source SMAX / UMAX / SMIN / UMIN.
    if (insn & 0x7fe0_f000) == 0x1ac0_6000 {
        let x = (insn >> 31) != 0;
        let rm = (insn >> 16) & 31;
        let op = (insn >> 10) & 3;
        let rn = (insn >> 5) & 31;
        let avoid = avoid_common | reg_mask(rn) | reg_mask(rm);
        let (sc, _, spill) = pick_stub_regs(avoid, 1, false)?;
        let nz = sc[0];
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        e.push(enc_mrs_nzcv(nz));
        e.push(enc_cmp_reg(x, rn, rm));
        e.push(enc_csel(x, rd, rn, rm, cond_for(op)));
        e.push(enc_msr_nzcv(nz));
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 2. CSSC immediate SMAX / UMAX / SMIN / UMIN.
    if (insn & 0x7ff0_0000) == 0x11c0_0000 {
        let x = (insn >> 31) != 0;
        let op = (insn >> 18) & 3;
        let uimm8 = (insn >> 10) & 0xff;
        let simm8 = uimm8 as u8 as i8;
        let rn = (insn >> 5) & 31;
        let avoid = avoid_common | reg_mask(rn);
        let (sc, _, spill) = pick_stub_regs(avoid, 2, false)?;
        let (nz, imm_r) = (sc[0], sc[1]);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        e.push(enc_mrs_nzcv(nz));
        if (op == 0 || op == 2) && simm8 < 0 {
            let inv = (!(simm8 as i32) as u32) & 0xff;
            e.push(enc_movn(x, imm_r, inv));
        } else {
            e.push(enc_movz(x, imm_r, uimm8));
        }
        e.push(enc_cmp_reg(x, rn, imm_r));
        e.push(enc_csel(x, rd, rn, imm_r, cond_for(op)));
        e.push(enc_msr_nzcv(nz));
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 3. CSSC CTZ -> RBIT + CLZ (zero spill, zero NZCV touch).
    if (insn & 0x7fff_fc00) == 0x5ac0_1800 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let mut e = StubBuf::new(stub_pc);
        e.push((if x { 0xdac0_0000 } else { 0x5ac0_0000 }) | (rn << 5) | rd); // rbit
        e.push((if x { 0xdac0_1000 } else { 0x5ac0_1000 }) | (rd << 5) | rd); // clz
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 4. CSSC ABS -> SUB neg, XZR, Rn; CMP Rn, XZR; CSEL Rd, neg, Rn, MI.
    if (insn & 0x7fff_fc00) == 0x5ac0_2000 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let avoid = avoid_common | reg_mask(rn);
        let (sc, _, spill) = pick_stub_regs(avoid, 2, false)?;
        let (nz, neg_r) = (sc[0], sc[1]);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        e.push(enc_mrs_nzcv(nz));
        e.push(enc_sub_from_zero(x, neg_r, rn));
        // CMP with Rm=31 (XZR/WZR) handles Rn=31 (XZR) too without interpreting 31 as SP.
        e.push(enc_cmp_reg(x, rn, 31));
        e.push(enc_csel(x, rd, neg_r, rn, 0x4)); // MI
        e.push(enc_msr_nzcv(nz));
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    // 5. CSSC CNT -> scalar Kernighan popcount loop (handles Rd == Rn and Rn == 31, preserves NZCV).
    if (insn & 0x7fff_fc00) == 0x5ac0_1c00 {
        let x = (insn >> 31) != 0;
        let rn = (insn >> 5) & 31;
        let avoid = avoid_common | reg_mask(rn);
        let (sc, _, spill) = pick_stub_regs(avoid, 2, false)?;
        let (a, b) = (sc[0], sc[1]);
        let mut e = StubBuf::new(stub_pc);
        e.emit_spill(spill, true);
        e.push(enc_mov_reg(x, a, rn));
        e.push(enc_movz(true, rd, 0));
        let cbz_pc = e.here();
        let cbz_idx = e.len;
        e.push(0);
        e.push(0xd100_0400 | (a << 5) | b); // sub Xb, Xa, #1
        e.push(0x8a00_0000 | (b << 16) | (a << 5) | a); // and Xa, Xa, Xb
        e.push(enc_addi(true, rd, rd, 1));
        let back = enc_b_checked(e.here(), cbz_pc)?;
        e.push(back);
        let done_pc = e.here();
        let cbz_off = (done_pc as i64 - cbz_pc as i64) >> 2;
        e.words[cbz_idx] = 0xb400_0000 | (((cbz_off as u32) & 0x7_ffff) << 5) | a; // cbz Xa, done
        e.emit_spill(spill, false);
        if !e.emit_ret(ret_pc) || e.overflow {
            return None;
        }
        return Some((e.words, e.len));
    }

    None
}

/// Returns `true` if `insn` at `pc` is already one of our valid ARMv8.0 patched replacements (either a `B` targeting
/// the kernel stub pool or a 1-word replacement emitted by `non_pac_one_word` / `v95_one_word`). Used to absorb the
/// benign SMP I-cache race where another vCPU traps microseconds after a sibling vCPU patched it.
pub fn is_patched_v80_insn(pc: u64, insn: u32) -> bool {
    // Unconditional B targeting our kernel stub pool
    if (insn & 0xfc00_0000) == 0x1400_0000 {
        let base = STUB_POOL_BASE.load(Ordering::Relaxed);
        let end = STUB_POOL_END.load(Ordering::Acquire);
        if base != 0 && end > base {
            let imm26 = (((insn & 0x03ff_ffff) as i32) << 6) >> 6;
            let target = pc.wrapping_add((imm26 as i64 * 4) as u64);
            if target >= base && target < end {
                return true;
            }
        }
    }
    // 1-word replacements produced by xh_core::insn::non_pac_one_word or v95_one_word:
    // NOP, RET, BR/BLR, MOVZ Xd,#0, LDAR/LDARB/LDARH, STLR/STLRB/STLRH, DC CVAC, LDR/LDUR, ADD/SUB, MADD/MSUB
    insn == 0xd503_201f
        || insn == 0xd65f_03c0
        || (insn & 0xffff_fc1f) == 0xd61f_0000
        || (insn & 0xffff_fc1f) == 0xd63f_0000
        || (insn & 0xffff_ffe0) == 0xd280_0000
        || (insn & 0x3fff_fc00) == 0x08df_fc00
        || (insn & 0x3fff_fc00) == 0x089f_fc00
        || (insn & 0xffff_ffe0) == 0xd50b_7a20
        || (insn & 0xffc0_0000) == 0xf940_0000
        || (insn & 0xffe0_0c00) == 0xf840_0000
        || (insn & 0xffe0_0c00) == 0xf840_0c00
        || (insn & 0xbf20_0000) == 0x8b00_0000
        || (insn & 0xbfe0_e000) == 0x8b20_6000
        || (insn & 0xffe0_0000) == 0x9b00_0000
}

fn patch_kernel_insn_raw(mem: &KernelMem, pc: u64, expected: u32, replacement: u32) -> bool {
    if pc & 3 != 0 || !mem.in_ram(pc, 4) || is_kernel_patch_excluded(pc) {
        return false;
    }
    // SAFETY: `pc` is 4-byte aligned and verified inside the permanently mapped RWX guest RAM window.
    let slot = unsafe { &*(pc as usize as *const std::sync::atomic::AtomicU32) };
    if slot.compare_exchange(expected, replacement, Ordering::Release, Ordering::Relaxed).is_err() {
        return false;
    }
    flush_icache_range(pc, 4);
    true
}

/// Atomically replaces a 1-word ARMv8.1-v8.3 instruction at `pc` inside the RWX guest RAM window with its exact
/// ARMv8.0 equivalent (`xh_core::insn::non_pac_one_word`) and synchronizes the instruction cache so subsequent
/// executions of that kernel site run natively without trapping again.
fn patch_kernel_insn(mem: &KernelMem, pc: u64, expected: u32, replacement: u32) -> bool {
    let ok = patch_kernel_insn_raw(mem, pc, expected, replacement);
    if ok {
        PATCHED_ONE_WORD.fetch_add(1, Ordering::Relaxed);
    }
    ok
}

type KernelStubEmitter = fn(u32, u64, u64) -> Option<([u32; 32], usize)>;

fn patch_kernel_stub(mem: &KernelMem, pc: u64, expected: u32, emit: KernelStubEmitter) -> bool {
    if pc & 3 != 0 || !mem.in_ram(pc, 4) || is_kernel_patch_excluded(pc) {
        return false;
    }
    let pool_end = STUB_POOL_END.load(Ordering::Acquire);
    if pool_end == 0 {
        return false;
    }
    let _guard = STUB_PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: `pc` is 4-byte aligned and verified inside the permanently mapped RWX guest RAM window.
    let slot = unsafe { &*(pc as usize as *const std::sync::atomic::AtomicU32) };
    if slot.load(Ordering::Acquire) != expected {
        return false;
    }
    let stub_pc = STUB_POOL_CURSOR.load(Ordering::Relaxed);
    let Some((words, n)) = emit(expected, stub_pc, pc.wrapping_add(4)) else {
        return false;
    };
    let bytes = (n as u64) * 4;
    if stub_pc.checked_add(bytes).is_none_or(|end| end > pool_end) {
        return false;
    }
    let Some(branch) = enc_b_checked(pc, stub_pc) else {
        return false;
    };
    // SAFETY: `[stub_pc, stub_pc + bytes)` lies inside the mapped RWX stub pool and is exclusively held under STUB_PATCH_LOCK.
    unsafe {
        std::ptr::copy_nonoverlapping(words.as_ptr(), stub_pc as usize as *mut u32, n);
    }
    flush_icache_range(stub_pc, bytes as usize);
    STUB_POOL_CURSOR.store(stub_pc + bytes, Ordering::Release);
    if slot.compare_exchange(expected, branch, Ordering::Release, Ordering::Relaxed).is_err() {
        return false;
    }
    flush_icache_range(pc, 4);
    true
}

/// Allocates an ARMv8.0 LL/SC stub from the kernel stub pool and atomically patches the LSE instruction at `pc`
/// to `B stub`, flushing the stub's I-cache BEFORE publishing the branch so sibling vCPUs never see a half-written stub.
fn patch_kernel_lse_stub(mem: &KernelMem, pc: u64, expected: u32) -> bool {
    let ok = patch_kernel_stub(mem, pc, expected, emit_lse_stub);
    if ok {
        PATCHED_LSE_STUBS.fetch_add(1, Ordering::Relaxed);
    }
    ok
}

fn patch_kernel_cssc_stub(mem: &KernelMem, pc: u64, expected: u32) -> bool {
    let ok = patch_kernel_stub(mem, pc, expected, emit_cssc_stub);
    if ok {
        V95_KERNEL_CSSC_STUBS.fetch_add(1, Ordering::Relaxed);
    }
    ok
}

#[inline]
fn absorb_patched_smp_race(mem: &KernelMem, pc: u64, insn: u32) -> bool {
    if mem.in_ram(pc, 4) && is_patched_v80_insn(pc, insn) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: `isb` only synchronizes this CPU's instruction stream; no memory, stack or flags are touched.
        unsafe {
            std::arch::asm!("isb", options(nostack, preserves_flags));
        }
        return true;
    }
    false
}

/// Emulates a kernel-mode ARMv9.4/9.5 `SIGILL` instruction (`FEAT_PAuth_LR`, `FEAT_CPA`, `FEAT_CSSC`) and patches
/// the site in-place inside guest RAM (1-word replacement or `B stub` for `FEAT_CSSC`) so subsequent runs never trap.
pub fn emulate_kernel_v95(regs: &mut xh_core::regs::Regs, insn: u32) -> bool {
    let pc = regs.pc;
    let kind = xnuhost_abi::stub::emulate_v95_kind(&mut regs.x, &mut regs.sp, &mut regs.pc, insn);
    let mem = KernelMem::current();
    if kind != xnuhost_abi::stub::V95_NONE {
        V95_GUEST_SEEN.store(true, Ordering::Release);
        V95_KERNEL_EMU.fetch_add(1, Ordering::Relaxed);
        if let Some(repl) = xh_core::insn::v95_one_word(insn) {
            if patch_kernel_insn_raw(&mem, pc, insn, repl) {
                V95_KERNEL_ONE_WORD.fetch_add(1, Ordering::Relaxed);
            }
        } else if kind == xnuhost_abi::stub::V95_CSSC {
            patch_kernel_cssc_stub(&mem, pc, insn);
        }
        return true;
    }
    absorb_patched_smp_race(&mem, pc, insn)
}

/// Emulates a kernel-mode `SIGILL` instruction when `sysreg::emulate` did not handle it.
/// Returns `true` if handled (registers and PC updated); `false` on unhandled or memory fault.
/// When the instruction has a 1-for-1 ARMv8.0 replacement (PAC/RCpc/LOR/DPB/DIT) or is an ARMv8.1 LSE atomic,
/// patches it in-place inside guest RAM (via 1-word rewrite or `B stub` to the adjacent LL/SC stub pool) so the
/// site never traps again.
pub fn emulate_kernel(regs: &mut xh_core::regs::Regs, insn: u32) -> bool {
    let pc = regs.pc;
    let mut view = TrapRegs::from_kernel(regs);
    let mut mem = KernelMem::current();
    match emulate_and_record(&mut view, &mut mem, AddrMode::Kernel, insn) {
        EmuResult::Handled(class) => {
            if let Some(repl) = xh_core::insn::non_pac_one_word(insn) {
                patch_kernel_insn(&mem, pc, insn, repl);
            } else if class == EmuClass::Lse {
                patch_kernel_lse_stub(&mem, pc, insn);
            }
            true
        }
        EmuResult::Unhandled if absorb_patched_smp_race(&mem, pc, insn) => true,
        _ => false,
    }
}

/// Emulates a user-mode `XH_TRAP_ILLEGAL` instruction from iOS task `pid` (bounded below `va_limit`).
/// On [`EmuResult::Handled`], `state` has updated registers and PC; on fault or unhandled, `state` is untouched.
pub fn emulate_user(pid: i32, va_limit: u64, state: &mut xnuhost_abi::XhUserState, insn: u32) -> EmuResult {
    let pc = state.pc;
    let mode = AddrMode::User { va_limit };
    let mut mem = UserMem { pid };
    let res = {
        let mut view = TrapRegs::from_user(state);
        emulate_and_record(&mut view, &mut mem, mode, insn)
    };
    if res != EmuResult::Unhandled {
        return res;
    }
    match a13::emulate(state, &mut mem, mode, insn) {
        EmuResult::Handled(EmuClass::Fp16) => {
            FP16_COUNT.fetch_add(1, Ordering::Relaxed);
            EmuResult::Handled(EmuClass::Fp16)
        }
        EmuResult::Handled(EmuClass::A13Ext) => {
            A13_EXT_COUNT.fetch_add(1, Ordering::Relaxed);
            EmuResult::Handled(EmuClass::A13Ext)
        }
        EmuResult::Handled(other) => EmuResult::Handled(other),
        EmuResult::Fault(f) => {
            FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
            EmuResult::Fault(f)
        }
        EmuResult::Unhandled => {
            note_unhandled(pid, pc, insn);
            EmuResult::Unhandled
        }
    }
}

/// Emulates any scalar or AdvSIMD `FEAT_FP16` word on `state` (without advancing `state.pc`), delegating to the
/// spec-exact pure-integer engine in [`a13::emulate_fp16`] (honouring `FPCR` rounding/DN/FZ16 and updating `FPSR`
/// exception flags). Returns `false` for any non-FP16 or unallocated encoding.
pub fn emulate_fp16(state: &mut xnuhost_abi::XhUserState, insn: u32) -> bool {
    a13::emulate_fp16(state, insn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    static V95_TEST_GLOBAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct TestShadowPool {
        buf: Vec<u32>,
        fd_off: u64,
    }

    impl TestShadowPool {
        fn new(pages: usize, fd_off: u64) -> Self {
            Self { buf: vec![0u32; pages * 1024], fd_off }
        }

        fn attach(&mut self, st: &mut V95UserCsscState) {
            let size = (self.buf.len() * 4) as u64;
            st.shadow_pool = UserCsscShadowPool {
                host_base: self.buf.as_mut_ptr() as u64,
                size,
                fd_off: self.fd_off,
                next_slot: 0,
                max_slots: (size / 4096) as u32,
                free_slots: Vec::new(),
            };
            st.pa_v95_shadows.clear();
        }

        fn word(&self, shadow_fd_off: u64, widx: usize) -> u32 {
            let page_off = ((shadow_fd_off - self.fd_off) / 4) as usize;
            self.buf[page_off + widx]
        }

        fn host_va(&mut self) -> u64 {
            self.buf.as_mut_ptr() as u64
        }

        fn byte_size(&self) -> u64 {
            (self.buf.len() * 4) as u64
        }
    }

    #[test]
    fn find_exec_page_trailing_zero_slack_validates_terminal_insns_and_bounds() {
        let mut words = [0u32; 1024];
        // All-zero page is rejected.
        assert_eq!(find_exec_page_trailing_zero_slack(&words), None);

        // Non-terminal instruction before trailing zeros (NOP / ADD) is rejected.
        words[0] = 0xd503_201f; // nop
        assert_eq!(find_exec_page_trailing_zero_slack(&words), None);

        // Pages shorter than 17 words (last_nz < 16) are rejected even ending in RET.
        let mut short_p = [0u32; 1024];
        short_p[0] = 0xdac1_a7fe; // pacibsppc
        short_p[1] = 0xd65f_03c0; // RET
        assert_eq!(find_exec_page_trailing_zero_slack(&short_p), None);

        // Exact terminal instructions on proven code pages (last_nz >= 16) succeed with 16B guard + 16B align.
        for term in [
            0xd65f_03c0u32, // RET
            0xd65f_0bff,    // RETAA
            0xd65f_0fff,    // RETAB
            0xd420_0020,    // BRK #1
            0xd420_0000,    // BRK #0
            0xd438_8e20,    // BRK #0xc471
            0xd440_0000,    // HLT #0
            0x1400_0010,    // B #imm26
            0xd61f_0200,    // BR x16
            0xd61f_0a1f,    // BRAAZ x16
            0xd61f_0e1f,    // BRABZ x16
            0xd71f_0a11,    // BRAA x16, x17
            0xd71f_0e11,    // BRAB x16, x17
        ] {
            let mut p = [0u32; 1024];
            for slot in &mut p[..16] {
                *slot = 0x9100_4020; // add x0, x1, #0x10
            }
            p[0] = 0xdac1_a7fe; // pacibsppc
            p[1] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
            p[16] = term;
            // last_nz = 16 -> end byte 68 + 16 guard = 84 -> round up to 16 = 96.
            assert_eq!(find_exec_page_trailing_zero_slack(&p), Some((96, 4096)), "term {term:#010x}");
        }

        // Non-terminal branches (BL, B.EQ) and ASCII rodata tables ending with RET are rejected.
        for non_term in [0x9400_0010u32, 0x5400_0020u32] {
            let mut branch_tail = [0x9100_4020u32; 1024];
            branch_tail[0] = 0xdac1_a7fe;
            branch_tail[16] = non_term;
            for w in &mut branch_tail[17..] {
                *w = 0;
            }
            assert_eq!(find_exec_page_trailing_zero_slack(&branch_tail), None, "non_term {non_term:#010x}");
        }

        let mut rodata = [0u32; 1024];
        for slot in &mut rodata[..16] {
            *slot = 0x6f6c_6548; // "Helo" ASCII
        }
        rodata[16] = 0xd65f_03c0; // accidental RET
        assert_eq!(find_exec_page_trailing_zero_slack(&rodata), None);

        // Mach-O header and dyld shared cache header pages (`dyld_v1 ` and `dyld_v1a`) are rejected.
        let mut macho = [0u32; 1024];
        macho[0] = 0xfeed_facf;
        macho[1] = 0x0100_000c; // CPU_TYPE_ARM64
        macho[16] = 0xd65f_03c0;
        assert_eq!(find_exec_page_trailing_zero_slack(&macho), None);

        for submagic in [*b"_v1 ", *b"_v1a"] {
            let mut dsc = [0u32; 1024];
            dsc[0] = u32::from_le_bytes(*b"dyld");
            dsc[1] = u32::from_le_bytes(submagic);
            dsc[16] = 0xd65f_03c0;
            assert_eq!(find_exec_page_trailing_zero_slack(&dsc), None);
        }

        // Exactly 12 trailing zero words (48 B -> 32 B usable at 4064..4096) succeeds; 11 trailing zeros (< 12) fails.
        let mut tight = [0x9100_4020u32; 1024];
        tight[0] = 0xdac1_a7fe;
        tight[1011] = 0xd65f_03c0;
        for w in &mut tight[1012..] {
            *w = 0; // tz == 12
        }
        assert_eq!(find_exec_page_trailing_zero_slack(&tight), Some((4064, 4096)));

        tight[1011] = 0x9100_4020;
        tight[1012] = 0xd65f_03c0; // tz == 11
        assert_eq!(find_exec_page_trailing_zero_slack(&tight), None);
    }

    #[test]
    fn v95_user_cssc_patches_distant_site_via_exec_page_trailing_slack() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 31u64;
        let slide = 0x0647_8000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let distant_tail_unslid = 0x1_ae8a_0000u64;
        let distant_cssc_unslid = 0x1_ae8b_00d0u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        // Tail page in a distant region: proven code ending with RET followed by zero padding.
        let mut tail_page = AlignedPage([0u32; 1024]);
        for slot in &mut tail_page.0[..16] {
            *slot = 0x9100_4020; // add x0, x1, #0x10
        }
        tail_page.0[0] = 0xdac1_a7fe; // pacibsppc
        tail_page.0[1] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
        tail_page.0[16] = 0xd65f_03c0; // RET

        // Hot page at 0x1ae8b0000 with CSSC smin w9, w10, w11 at +0xd0 (word index 52).
        let mut hot_page = AlignedPage([0xd503_201fu32; 1024]);
        hot_page.0[52] = 0x1acb_6549;

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let tail_pa = tail_page.0.as_ptr() as u64;
        let hot_pa = hot_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == dsc_pa || pa == tail_pa || pa == hot_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        // SAFETY: `tail_pa` and `hot_pa` point to page-sized test buffers aligned for 4 KiB reads.
        let tail_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail_pa as *const u8, 4096) };
        // SAFETY: `hot_pa` points to a valid 4 KiB test page buffer.
        let hot_bytes: &[u8] = unsafe { std::slice::from_raw_parts(hot_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            distant_tail_unslid + slide,
            tail_pa,
            tail_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            (distant_cssc_unslid & !0xfff) + slide,
            hot_pa,
            hot_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);
        let ops = st.try_patch_task_site(
            task,
            distant_cssc_unslid + slide,
            0x1acb_6549,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops.len, 2);
        assert_eq!(ops.ops[0].va, distant_tail_unslid + slide);
        assert_eq!(ops.ops[1].va, (distant_cssc_unslid & !0xfff) + slide);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(hot_page.0[52], 0x1acb_6549, "guest physical caller RAM must stay untouched");
        assert!(tail_page.0[17..].iter().all(|&w| w == 0), "guest physical slack RAM must stay untouched");
        assert_eq!(sh.word(ops.ops[1].offset, 52) & 0xfc00_0000, 0x1400_0000); // B trampoline in shadow
        assert_ne!(sh.word(ops.ops[0].offset, 96 / 4), 0); // stub words in shadow
    }

    #[test]
    fn user_fips_integrity_pass_line_is_recognised() {
        let ok = b"FIPSPOST_USER [7693232025950] fipspost_run_post:107: PASSED: (46 ms) - fipspost_post_integrity";
        assert!(is_user_fips_integrity_pass(ok));
        let hmac = b"FIPSPOST_USER [7693230882468] fipspost_run_post:107: PASSED: (37 ms) - fipspost_post_hmac";
        assert!(!is_user_fips_integrity_pass(hmac));
        let kext = b"FIPSPOST_KEXT [1] fipspost_run_post:107: PASSED: (4 ms) - fipspost_post_integrity";
        assert!(!is_user_fips_integrity_pass(kext));
        let failed = b"FIPSPOST_USER [1] fipspost_run_post:107: FAILED: fipspost_post_integrity";
        assert!(!is_user_fips_integrity_pass(failed));
    }

    /// Sparse byte-addressed mock memory with optional read-only ranges for fault testing.
    struct MockMem {
        pages: BTreeMap<u64, [u8; 4096]>,
        ro_pages: Vec<u64>,
    }

    impl MockMem {
        fn new() -> Self {
            Self { pages: BTreeMap::new(), ro_pages: Vec::new() }
        }

        fn map_page(&mut self, base: u64) {
            self.pages.entry(base & !0xfff).or_insert([0u8; 4096]);
        }

        fn map_ro_page(&mut self, base: u64) {
            let page = base & !0xfff;
            self.map_page(page);
            self.ro_pages.push(page);
        }

        fn put_bytes(&mut self, addr: u64, data: &[u8]) {
            for (i, &b) in data.iter().enumerate() {
                let a = addr + i as u64;
                let page = self.pages.entry(a & !0xfff).or_insert([0u8; 4096]);
                page[(a & 0xfff) as usize] = b;
            }
        }

        fn read_bytes(&self, addr: u64, out: &mut [u8]) -> Result<(), MemFault> {
            for (i, slot) in out.iter_mut().enumerate() {
                let a = addr + i as u64;
                let Some(page) = self.pages.get(&(a & !0xfff)) else {
                    return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
                };
                *slot = page[(a & 0xfff) as usize];
            }
            Ok(())
        }

        fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault> {
            for i in 0..data.len() {
                let p = (addr + i as u64) & !0xfff;
                if !self.pages.contains_key(&p) || self.ro_pages.contains(&p) {
                    return Err(MemFault { kind: MemFaultKind::Fault, va: addr, write: false });
                }
            }
            for (i, &b) in data.iter().enumerate() {
                let a = addr + i as u64;
                let page = self.pages.get_mut(&(a & !0xfff)).unwrap();
                page[(a & 0xfff) as usize] = b;
            }
            Ok(())
        }
    }

    impl MemoryOps for MockMem {
        fn read_u8(&mut self, addr: u64) -> Result<u8, MemFault> {
            let mut b = [0u8; 1];
            self.read_bytes(addr, &mut b)?;
            Ok(b[0])
        }
        fn read_u16(&mut self, addr: u64) -> Result<u16, MemFault> {
            let mut b = [0u8; 2];
            self.read_bytes(addr, &mut b)?;
            Ok(u16::from_le_bytes(b))
        }
        fn read_u32(&mut self, addr: u64) -> Result<u32, MemFault> {
            let mut b = [0u8; 4];
            self.read_bytes(addr, &mut b)?;
            Ok(u32::from_le_bytes(b))
        }
        fn read_u64(&mut self, addr: u64) -> Result<u64, MemFault> {
            let mut b = [0u8; 8];
            self.read_bytes(addr, &mut b)?;
            Ok(u64::from_le_bytes(b))
        }
        fn write_u8(&mut self, addr: u64, val: u8) -> Result<(), MemFault> {
            self.write_bytes(addr, &[val])
        }
        fn write_u16(&mut self, addr: u64, val: u16) -> Result<(), MemFault> {
            self.write_bytes(addr, &val.to_le_bytes())
        }
        fn write_u32(&mut self, addr: u64, val: u32) -> Result<(), MemFault> {
            self.write_bytes(addr, &val.to_le_bytes())
        }
        fn write_u64(&mut self, addr: u64, val: u64) -> Result<(), MemFault> {
            self.write_bytes(addr, &val.to_le_bytes())
        }
    }

    fn enc_cas(size: u32, acq: bool, rel: bool, rs: u32, rn: u32, rt: u32) -> u32 {
        (size << 30) | 0x08a0_7c00 | ((acq as u32) << 22) | (rs << 16) | ((rel as u32) << 15) | (rn << 5) | rt
    }

    fn enc_casp(is_64: bool, acq: bool, rel: bool, rs: u32, rn: u32, rt: u32) -> u32 {
        ((is_64 as u32) << 30) | 0x0820_7c00 | ((acq as u32) << 22) | (rs << 16) | ((rel as u32) << 15) | (rn << 5) | rt
    }

    fn enc_lse(size: u32, acq: bool, rel: bool, op4: u32, rs: u32, rn: u32, rt: u32) -> u32 {
        (size << 30)
            | 0x3820_0000
            | ((acq as u32) << 23)
            | ((rel as u32) << 22)
            | (rs << 16)
            | (op4 << 12)
            | (rn << 5)
            | rt
    }

    fn enc_ldapr(size: u32, rn: u32, rt: u32) -> u32 {
        (size << 30) | 0x38bf_c000 | (rn << 5) | rt
    }

    fn enc_ldra(key_b: bool, writeback: bool, simm10_words: i32, rn: u32, rt: u32) -> u32 {
        let raw = (simm10_words as u32) & 0x3ff;
        let s = (raw >> 9) & 1;
        let imm9 = raw & 0x1ff;
        0xf820_0400 | ((key_b as u32) << 23) | (s << 22) | (imm9 << 12) | ((writeback as u32) << 11) | (rn << 5) | rt
    }

    #[test]
    fn strip_pac_and_tbi0_canonical_va() {
        // User VA (bit 55 = 0): PAC bits in 63:48 cleared.
        assert_eq!(strip_pac(0x5a3f_0001_8040_1234), 0x0000_0001_8040_1234);
        assert_eq!(strip_pac(0x0000_7fff_1234_5678), 0x0000_7fff_1234_5678);
        // Kernel VA (bit 55 = 1): sign-extended to 0xffff_....
        assert_eq!(strip_pac(0x2a80_8000_1234_5678), 0xffff_8000_1234_5678);
        assert_eq!(strip_pac(0xffff_fe00_0700_4000), 0xffff_fe00_0700_4000);
        // TBI0 strips bits 63:56 only; bit 55 stays so upper-half VA remains invalid at EL0.
        assert_eq!(strip_tbi0(0xab00_0001_2345_6789), 0x0000_0001_2345_6789);
        assert_eq!(strip_tbi0(0xff80_0001_2345_6789), 0x0080_0001_2345_6789);
    }

    #[test]
    fn pac_hints_dp1_pacga_and_branches() {
        let mut mem = MockMem::new();
        let mode = AddrMode::User { va_limit: 0x7e_0000_0000 };

        // Hint-space PAC instructions
        let mut r = xh_core::regs::Regs { pc: 0x1000, ..Default::default() };
        r.x[30] = 0x5a3f_0001_0000_2000;
        r.x[17] = 0x7105_0001_0000_3000;
        for insn in [0xd503_233f, 0xd503_237f, 0xd503_231f, 0xd503_235f, 0xd503_211f, 0xd503_215f] {
            let before_pc = r.pc;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.pc, before_pc + 4);
        }
        // autiasp / autibsp / autiaz / autibz / xpaclri strip x30; autia1716 / autib1716 strip x17
        for insn in [0xd503_20ff, 0xd503_239f, 0xd503_23bf, 0xd503_23df, 0xd503_23ff] {
            r.x[30] = 0x4211_0001_0000_2000;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.x[30], 0x0000_0001_0000_2000);
        }
        for insn in [0xd503_219f, 0xd503_21df] {
            r.x[17] = 0x4211_0001_0000_3000;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.x[17], 0x0000_0001_0000_3000);
        }
        // Regular NOP (hint #0) is NOT handled as PAC
        assert_eq!(emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, 0xd503_201f), EmuResult::Unhandled);

        // DP1 PAC: all 18 valid opcodes (pacia..xpacd)
        for opcode in 0..=17u32 {
            let rn = if opcode >= 8 { 31 } else { 5 };
            let insn = 0xdac1_0000 | (opcode << 10) | (rn << 5) | 3;
            r.x[3] = 0x7a21_0001_8000_0040;
            let pc0 = r.pc;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.x[3], 0x0000_0001_8000_0040);
            assert_eq!(r.pc, pc0 + 4);
        }
        // Unallocated DP1 (opcode >= 8 with rn != 31, or opcode == 18)
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, 0xdac1_0000 | (16 << 10) | (1 << 5) | 3),
            EmuResult::Unhandled
        );
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, 0xdac1_0000 | (18 << 10) | (31 << 5) | 3),
            EmuResult::Unhandled
        );

        // PACGA x4, x5, x6 -> x4 = 0
        r.x[4] = 0xdead_beef;
        let pc0 = r.pc;
        let pacga = 0x9ac0_3000 | (6 << 16) | (5 << 5) | 4;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, pacga),
            EmuResult::Handled(EmuClass::Pac)
        );
        assert_eq!(r.x[4], 0);
        assert_eq!(r.pc, pc0 + 4);

        // RETAA / RETAB
        for ret in [0xd65f_0bff, 0xd65f_0fff] {
            r.pc = 0x2000;
            r.x[30] = 0x3b12_0001_8000_4444;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, ret),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.pc, 0x0000_0001_8000_4444);
        }
        // ERETAA / ERETAB stay unhandled
        assert_eq!(emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, 0xd69f_0bff), EmuResult::Unhandled);
        assert_eq!(emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, 0xd69f_0fff), EmuResult::Unhandled);

        // BRAAZ / BRABZ / BRAA / BRAB
        for insn in
            [0xd61f_081f | (9 << 5), 0xd61f_0c1f | (9 << 5), 0xd71f_0800 | (9 << 5) | 10, 0xd71f_0c00 | (9 << 5) | 10]
        {
            r.pc = 0x3000;
            r.x[9] = 0x197f_0001_9000_0080;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.pc, 0x0000_0001_9000_0080);
        }

        // BLRAAZ / BLRABZ / BLRAA / BLRAB (including rn == 30 so target is read before x30 = pc + 4!)
        for insn in [
            0xd63f_081f | (30 << 5),
            0xd63f_0c1f | (30 << 5),
            0xd73f_0800 | (30 << 5) | 16,
            0xd73f_0c00 | (30 << 5) | 16,
        ] {
            r.pc = 0x4000;
            r.x[30] = 0x6c20_0001_a000_0100;
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Pac)
            );
            assert_eq!(r.pc, 0x0000_0001_a000_0100);
            assert_eq!(r.x[30], 0x4004);
        }
    }

    #[test]
    fn pac_ldraa_ldrab_offsets_writeback_and_fault() {
        let mut mem = MockMem::new();
        mem.map_page(0x1_0000_4000);
        mem.put_bytes(0x1_0000_4020, &0x1122_3344_5566_7788u64.to_le_bytes());
        mem.put_bytes(0x1_0000_4008, &0xaabb_ccdd_eeff_0011u64.to_le_bytes());
        let mode = AddrMode::User { va_limit: 0x7e_0000_0000 };

        // ldraa x2, [x1, #16]! (positive offset + writeback, signed base pointer)
        let mut r = xh_core::regs::Regs { pc: 0x5000, ..Default::default() };
        r.x[1] = 0x5a00_0001_0000_4010;
        let insn = enc_ldra(false, true, 2, 1, 2); // +2 * 8 = +16
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
            EmuResult::Handled(EmuClass::Pac)
        );
        assert_eq!(r.x[2], 0x1122_3344_5566_7788);
        assert_eq!(r.x[1], 0x0000_0001_0000_4020);
        assert_eq!(r.pc, 0x5004);

        // ldrab x3, [x1, #-24] (negative offset, no writeback)
        r.x[1] = 0x7100_0001_0000_4020;
        let insn = enc_ldra(true, false, -3, 1, 3); // -3 * 8 = -24 -> 0x4008
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
            EmuResult::Handled(EmuClass::Pac)
        );
        assert_eq!(r.x[3], 0xaabb_ccdd_eeff_0011);
        assert_eq!(r.x[1], 0x7100_0001_0000_4020); // unchanged
        assert_eq!(r.pc, 0x5008);

        // ldrab x4, [sp, #-8]! with SP base and writeback
        r.sp = 0x3300_0001_0000_4010;
        let insn = enc_ldra(true, true, -1, 31, 4);
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
            EmuResult::Handled(EmuClass::Pac)
        );
        assert_eq!(r.x[4], 0xaabb_ccdd_eeff_0011);
        assert_eq!(r.sp, 0x0000_0001_0000_4008);

        // Unmapped fault on writeback LDRAA leaves base, dest, and PC completely untouched!
        let mut r = xh_core::regs::Regs { pc: 0x6000, ..Default::default() };
        r.x[1] = 0x5a00_0002_0000_0000;
        r.x[2] = 0xfeed_face;
        let insn = enc_ldra(false, true, 4, 1, 2);
        let res = emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn);
        assert_eq!(res, EmuResult::Fault(MemFault { kind: MemFaultKind::Fault, va: 0x2_0000_0020, write: false }));
        assert_eq!(r.x[1], 0x5a00_0002_0000_0000);
        assert_eq!(r.x[2], 0xfeed_face);
        assert_eq!(r.pc, 0x6000);
    }

    #[test]
    fn lse_cas_casp_swp_and_all_alu_ops_all_sizes() {
        let mut mem = MockMem::new();
        let base = 0x1_0000_8000u64;
        mem.map_page(base);
        let mode = AddrMode::User { va_limit: 0x7e_0000_0000 };

        // CAS across 8/16/32/64-bit: match updates memory, mismatch preserves memory and returns old in Rs
        for size in 0..=3u32 {
            let mask = if size == 3 { u64::MAX } else { (1u64 << (8 << size)) - 1 };
            let init = 0x1234_5678_9abc_def0u64 & mask;
            let want = 0xfedc_ba98_7654_3210u64 & mask;
            let addr = base + u64::from(size) * 16;
            mem.put_bytes(addr, &init.to_le_bytes()[..(1 << size)]);

            // Mismatch (with TBI0 top byte set on Rn!)
            let mut r = xh_core::regs::Regs { pc: 0x100, ..Default::default() };
            r.x[0] = (init ^ 1) | !mask; // upper bits ignored for sub-64
            r.x[1] = want;
            r.x[2] = 0xaa00_0000_0000_0000 | addr;
            let insn = enc_cas(size, true, true, 0, 2, 1);
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Lse)
            );
            assert_eq!(r.x[0], init, "CAS mismatch returns zero-extended old (size {size})");
            assert_eq!(r.pc, 0x104);

            // Match (r.x[0] now holds `init`)
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Lse)
            );
            assert_eq!(r.x[0], init);
            let stored = match size {
                0 => u64::from(mem.read_u8(addr).unwrap()),
                1 => u64::from(mem.read_u16(addr).unwrap()),
                2 => u64::from(mem.read_u32(addr).unwrap()),
                _ => mem.read_u64(addr).unwrap(),
            };
            assert_eq!(stored, want, "CAS match wrote new value (size {size})");
        }

        // CASP 32-bit pair and 64-bit pair
        mem.put_bytes(base + 0x100, &0x0000_0002_0000_0001u64.to_le_bytes());
        let mut r = xh_core::regs::Regs { pc: 0x200, ..Default::default() };
        (r.x[0], r.x[1], r.x[2], r.x[3], r.x[4]) = (1, 2, 10, 20, base + 0x100);
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_casp(false, true, true, 0, 4, 2)),
            EmuResult::Handled(EmuClass::Lse)
        );
        assert_eq!((r.x[0], r.x[1]), (1, 2));
        assert_eq!(mem.read_u64(base + 0x100).unwrap(), 0x0000_0014_0000_000a);

        mem.put_bytes(base + 0x120, &0x1111u64.to_le_bytes());
        mem.put_bytes(base + 0x128, &0x2222u64.to_le_bytes());
        (r.x[0], r.x[1], r.x[2], r.x[3], r.x[4]) = (0x1111, 0x2222, 0x3333, 0x4444, base + 0x120);
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_casp(true, false, false, 0, 4, 2)),
            EmuResult::Handled(EmuClass::Lse)
        );
        assert_eq!((mem.read_u64(base + 0x120).unwrap(), mem.read_u64(base + 0x128).unwrap()), (0x3333, 0x4444));
        // Odd Rs in CASP is unallocated
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_casp(true, false, false, 1, 4, 2)),
            EmuResult::Unhandled
        );

        // SWP + LDADD / LDCLR / LDEOR / LDSET / LDSMAX / LDSMIN / LDUMAX / LDUMIN across 8/16/32/64-bit
        // Including the exact LDUMIN edge case from laurel 2960 (mem < arg must keep mem, NOT always store arg!).
        let cases: &[(u32, u64, u64, u64, u64, u64, u64)] = &[
            // (op4, init, arg, exp8, exp16, exp32, exp64)
            (0, 0x0000_0000_0000_00fe, 5, 0x03, 0x0103, 0x0103, 0x0103), // LDADD
            (1, 0x00ff_00ff_00ff_00ff, 0x0f, 0xf0, 0x00f0, 0x00ff_00f0, 0x00ff_00ff_00ff_00f0), // LDCLR
            (2, 0x55aa_55aa_55aa_55aa, 0xff, 0x55, 0x5555, 0x55aa_5555, 0x55aa_55aa_55aa_5555), // LDEOR
            (3, 0x0000_0000_0000_0010, 0x05, 0x15, 0x0015, 0x0015, 0x0015), // LDSET
            // LDSMAX: init = -1 (0xff..ff), arg = 1 -> signed max is 1
            (4, u64::MAX, 1, 1, 1, 1, 1),
            // LDSMIN: init = -1 (0xff..ff), arg = 1 -> signed min is -1 (0xff / 0xffff / 0xffff_ffff / u64::MAX)
            (5, u64::MAX, 1, 0xff, 0xffff, 0xffff_ffff, u64::MAX),
            // LDUMAX: init = 2, arg = 0xff..ff -> unsigned max is 0xff..ff
            (6, 2, u64::MAX, 0xff, 0xffff, 0xffff_ffff, u64::MAX),
            // LDUMIN (laurel 2960 regression): init = 2 < arg = 10 -> MUST keep 2 (not store 10)!
            (7, 2, 10, 2, 2, 2, 2),
            // LDUMIN: init = 10 > arg = 2 -> stores 2
            (7, 10, 2, 2, 2, 2, 2),
            // SWP
            (8, 0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00, 0x00, 0xff00, 0xddee_ff00, 0x99aa_bbcc_ddee_ff00),
        ];
        for &(op4, init, arg, e8, e16, e32, e64) in cases {
            for (size, expected) in [(0u32, e8), (1, e16), (2, e32), (3, e64)] {
                let addr = base + 0x200;
                let bytes = 1usize << size;
                let mask = if size == 3 { u64::MAX } else { (1u64 << (8 << size)) - 1 };
                mem.put_bytes(addr, &init.to_le_bytes()[..bytes]);
                let mut r = xh_core::regs::Regs { pc: 0x300, ..Default::default() };
                r.x[1] = arg;
                r.x[2] = 0x5500_0000_0000_0000 | addr; // TBI0 tag in top byte
                r.x[3] = 0xdead_beef_dead_beef;
                let insn = enc_lse(size, true, true, op4, 1, 2, 3);
                assert_eq!(
                    emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                    EmuResult::Handled(EmuClass::Lse),
                    "op4={op4} size={size}"
                );
                assert_eq!(r.x[3], init & mask, "old value returned zero-extended (op4={op4} size={size})");
                assert_eq!(r.pc, 0x304);
                let got = match size {
                    0 => u64::from(mem.read_u8(addr).unwrap()),
                    1 => u64::from(mem.read_u16(addr).unwrap()),
                    2 => u64::from(mem.read_u32(addr).unwrap()),
                    _ => mem.read_u64(addr).unwrap(),
                };
                assert_eq!(got, expected, "stored value (op4={op4} size={size})");
            }
        }

        // STADD (LDADD with Rt == 31) discards old value and updates memory
        mem.put_bytes(base + 0x300, &40u64.to_le_bytes());
        let mut r = xh_core::regs::Regs { pc: 0x400, ..Default::default() };
        r.x[1] = 2;
        r.sp = base + 0x300; // also test Rn == 31 (SP)!
        let stadd = enc_lse(3, false, true, 0, 1, 31, 31);
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, stadd),
            EmuResult::Handled(EmuClass::Lse)
        );
        assert_eq!(mem.read_u64(base + 0x300).unwrap(), 42);
        assert_eq!(r.pc, 0x404);
    }

    #[test]
    fn rcpc_ldapr_valid_and_invalid_encodings() {
        let mut mem = MockMem::new();
        let base = 0x1_0000_9000u64;
        mem.map_page(base);
        mem.put_bytes(base, &0x0123_4567_89ab_cdefu64.to_le_bytes());
        let mode = AddrMode::User { va_limit: 0x7e_0000_0000 };

        for (size, expect) in [(0u32, 0xefu64), (1, 0xcdef), (2, 0x89ab_cdef), (3, 0x0123_4567_89ab_cdef)] {
            let mut r = xh_core::regs::Regs { pc: 0x700, ..Default::default() };
            r.x[1] = 0x9900_0000_0000_0000 | base; // TBI0 top byte ignored
            r.x[0] = u64::MAX;
            let insn = enc_ldapr(size, 1, 0);
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, insn),
                EmuResult::Handled(EmuClass::Rcpc)
            );
            assert_eq!(r.x[0], expect);
            assert_eq!(r.pc, 0x704);
        }

        // Invalid (A, R) combinations (0,0), (0,1), (1,1) and Rs != 31 must stay Unhandled!
        let mut r = xh_core::regs::Regs { pc: 0x700, ..Default::default() };
        r.x[1] = base;
        for bad in [
            0xb83f_c020u32, // (A,R) = (0,0)
            0xb87f_c020,    // (A,R) = (0,1)
            0xb8ff_c020,    // (A,R) = (1,1)
            0xb8be_c020,    // Rs = 30 != 31
        ] {
            assert_eq!(
                emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, bad),
                EmuResult::Unhandled,
                "{bad:#x}"
            );
            assert_eq!(r.pc, 0x700);
        }
    }

    #[test]
    fn alignment_bounds_and_unmapped_faults_leave_state_untouched() {
        let mut mem = MockMem::new();
        let base = 0x1_0000_a000u64;
        mem.map_ro_page(base);
        let mode = AddrMode::User { va_limit: 0x7e_0000_0000 };

        // 1. Unaligned 64-bit LDADD: Align fault BEFORE memory access (even on unmapped address!)
        let mut r = xh_core::regs::Regs { pc: 0x800, ..Default::default() };
        r.x[1] = 1;
        r.x[2] = 0xab00_0000_dead_beef; // unaligned & unmapped, TBI0 tag set
        r.x[3] = 0x5555;
        let ldadd_x = enc_lse(3, false, false, 0, 1, 2, 3);
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, ldadd_x),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Align, va: 0xab00_0000_dead_beef, write: true })
        );
        assert_eq!((r.pc, r.x[3]), (0x800, 0x5555));

        // 2. Unaligned 32-bit LDAPR: Align fault
        r.x[2] = base + 2;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_ldapr(2, 2, 3)),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Align, va: base + 2, write: false })
        );
        assert_eq!((r.pc, r.x[3]), (0x800, 0x5555));

        // 3. Upper-half address (bit 55 set) in EL0: Fault (never reaches memory)
        r.x[2] = 0xffff_8000_0000_0000;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_ldapr(3, 2, 3)),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Fault, va: 0xffff_8000_0000_0000, write: false })
        );
        assert_eq!((r.pc, r.x[3]), (0x800, 0x5555));

        // 4. Address past va_limit (stub region) in EL0: Fault
        r.x[2] = 0x7e_0000_0000;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_ldapr(3, 2, 3)),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Fault, va: 0x7e_0000_0000, write: false })
        );

        // 5. Write to read-only page via LDADD: Fault, registers & PC untouched
        r.x[2] = base;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, ldadd_x),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Fault, va: base, write: true })
        );
        assert_eq!((r.pc, r.x[3]), (0x800, 0x5555));

        // 6. Read of unmapped page via LDAPR: Fault, registers & PC untouched
        r.x[2] = base + 0x4000;
        assert_eq!(
            emulate_insn(&mut TrapRegs::from_kernel(&mut r), &mut mem, mode, enc_ldapr(3, 2, 3)),
            EmuResult::Fault(MemFault { kind: MemFaultKind::Fault, va: base + 0x4000, write: false })
        );
        assert_eq!((r.pc, r.x[3]), (0x800, 0x5555));
    }

    #[test]
    fn resolve_active_and_summary_formatting() {
        // S24 Ultra (has_hw_pac = true): Auto is OFF (zero overhead), On forces ON, Off is OFF.
        assert!(!resolve_active(NonPacEmu::Auto, true));
        assert!(!resolve_active(NonPacEmu::Off, true));
        assert!(resolve_active(NonPacEmu::On, true));
        // Non-PAC host (has_hw_pac = false): Auto is ON, On is ON, Off is OFF.
        assert!(resolve_active(NonPacEmu::Auto, false));
        assert!(!resolve_active(NonPacEmu::Off, false));
        assert!(resolve_active(NonPacEmu::On, false));

        assert_eq!(format_summary_for(Stats::default()), None);
        let s = Stats { pac: 12, lse: 34, rcpc: 5, faults: 1, ..Stats::ZERO };
        assert_eq!(
            format_summary_for(s).as_deref(),
            Some("non-pac-emu: emulated 51 traps (pac 12, lse 34, rcpc 5, faults 1)")
        );
        assert_eq!(format_delta(s, s, 60), None);
        let s2 = Stats { pac: 15, lse: 40, rcpc: 5, faults: 2, ..Stats::ZERO };
        assert_eq!(
            format_delta(s2, s, 60).as_deref(),
            Some("non-pac-emu: 60 s: +9 emulated (+3 pac, +6 lse, +0 rcpc, +1 faults; total 60)")
        );
        let s3 = Stats { unhandled: 2, header_pages: 7, ..s2 };
        assert_eq!(
            format_delta(s3, s2, 60).as_deref(),
            Some(
                "non-pac-emu: 60 s: +0 emulated (+0 pac, +0 lse, +0 rcpc, +0 faults; total 60), +2 not emulated (iOS got \
                 an undefined instruction), +7 Mach-O header pages kept as signed"
            )
        );
    }

    #[test]
    fn lse_stub_emitter_covers_cas_casp_ldop_swp_and_barriers() {
        let stub_pc = 0x1f_ffc0_0000u64;
        let site_pc = 0x20_03bd_8da8u64;
        let ret_pc = site_pc + 4;

        // 1. CASAL W8, W1, [X2] (acquire+release -> must contain DMB ISH and end with B ret_pc on both paths)
        let casal = enc_cas(2, true, true, 8, 2, 1);
        let (words, len) = emit_lse_stub(casal, stub_pc, ret_pc).expect("CASAL stub");
        assert!((12..=28).contains(&len), "unexpected CASAL stub len {len}");
        assert!(words[..len].contains(&A64_DMB_ISH), "CASAL must emit DMB ISH");
        assert!(words[..len].contains(&A64_CLREX), "CASAL fail path must emit CLREX");
        let last_b = enc_b_checked(stub_pc + ((len - 1) as u64) * 4, ret_pc).unwrap();
        assert_eq!(words[len - 1], last_b);

        // 2. CASP X4, X5, X4, X5, [X1] (0x48247c24, actual hot kernel instruction!)
        let casp = 0x4824_7c24u32;
        let (words, len) = emit_lse_stub(casp, stub_pc, ret_pc).expect("CASP stub");
        assert!((14..=28).contains(&len), "unexpected CASP stub len {len}");
        assert!(!words[..len].contains(&A64_DMB_ISH), "relaxed CASP must not emit DMB ISH");
        // Acquire+release CASPAL must emit DMB ISH
        let caspal = enc_casp(true, true, true, 4, 1, 6);
        let (words_al, len_al) = emit_lse_stub(caspal, stub_pc, ret_pc).expect("CASPAL stub");
        assert!(words_al[..len_al].contains(&A64_DMB_ISH), "CASPAL must emit DMB ISH");
        // Odd register pair is rejected
        assert!(emit_lse_stub(enc_casp(true, false, false, 3, 1, 4), stub_pc, ret_pc).is_none());

        // 3. All LD<op>/ST<op>/SWP forms across 8/16/32/64-bit, including Rn=SP, Rt=XZR, Rt==Rs, Rt==Rn
        for size in 0..=3u32 {
            for op4 in 0..=8u32 {
                for &(rs, rn, rt) in &[(1, 2, 3), (1, 31, 3), (1, 2, 31), (1, 2, 1), (1, 2, 2)] {
                    let insn = enc_lse(size, true, true, op4, rs, rn, rt);
                    let (words, len) = emit_lse_stub(insn, stub_pc, ret_pc)
                        .unwrap_or_else(|| panic!("stub failed for size={size} op4={op4} rs={rs} rn={rn} rt={rt}"));
                    assert!((7..=32).contains(&len), "unexpected stub len {len}");
                    assert!(words[..len].contains(&A64_DMB_ISH), "AL form must emit DMB ISH");
                    let expect_b = enc_b_checked(stub_pc + ((len - 1) as u64) * 4, ret_pc).unwrap();
                    assert_eq!(words[len - 1], expect_b);
                    if (4..=7).contains(&op4) {
                        // Min/max must save and restore NZCV
                        assert!(words[..len].iter().any(|&w| (w & 0xffff_ffe0) == 0xd53b_4200));
                        assert!(words[..len].iter().any(|&w| (w & 0xffff_ffe0) == 0xd51b_4200));
                    }
                }
            }
        }

        // 4. Non-LSE (e.g. LDAPR, NOP) returns None, out-of-range branch returns None
        assert!(emit_lse_stub(enc_ldapr(3, 2, 3), stub_pc, ret_pc).is_none());
        assert!(emit_lse_stub(0xd503_201f, stub_pc, ret_pc).is_none());
        assert!(emit_lse_stub(casal, stub_pc, stub_pc + 0x1000_0000).is_none());

        // 5. Patched ARMv8.0 detector recognizes 1-word replacements and ignores arbitrary illegal encodings
        assert!(is_patched_v80_insn(site_pc, 0xd503_201f)); // NOP
        assert!(is_patched_v80_insn(site_pc, 0xd65f_03c0)); // RET
        assert!(!is_patched_v80_insn(site_pc, casal));
        assert!(!is_patched_v80_insn(site_pc, 0x0000_0000));
    }

    #[test]
    fn find_macho_fips_text_detects_corecrypto_header() {
        let mut page = [0u8; 4096];
        // Synthetic 64-bit Mach-O header with 1 LC_SEGMENT_64 ("__TEXT") holding 2 sections ("__text", "__fips_hmacs")
        page[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        page[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
        let cmdsize = (72 + 2 * 80) as u32;
        page[20..24].copy_from_slice(&cmdsize.to_le_bytes()); // sizeofcmds
        let seg = 32usize;
        page[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        page[seg + 4..seg + 8].copy_from_slice(&cmdsize.to_le_bytes());
        page[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
        page[seg + 24..seg + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes()); // vmaddr
        page[seg + 64..seg + 68].copy_from_slice(&2u32.to_le_bytes()); // nsects
                                                                       // Section 0: __text in __TEXT at +0x1000, size 0x42000
        let s0 = seg + 72;
        page[s0..s0 + 6].copy_from_slice(b"__text");
        page[s0 + 16..s0 + 22].copy_from_slice(b"__TEXT");
        page[s0 + 32..s0 + 40].copy_from_slice(&0x1_8000_1000u64.to_le_bytes());
        page[s0 + 40..s0 + 48].copy_from_slice(&0x42000u64.to_le_bytes());
        // Section 1: __fips_hmacs in __TEXT, size 32
        let s1 = s0 + 80;
        page[s1..s1 + 12].copy_from_slice(b"__fips_hmacs");
        page[s1 + 16..s1 + 22].copy_from_slice(b"__TEXT");
        page[s1 + 40..s1 + 48].copy_from_slice(&32u64.to_le_bytes());

        assert_eq!(find_macho_fips_text(&page), Some((0x1000, 0x42000)));
        // Without __fips_hmacs (e.g. regular dylib), returns None
        page[s1..s1 + 12].copy_from_slice(b"__const\0\0\0\0\0");
        assert_eq!(find_macho_fips_text(&page), None);
    }

    // FEAT_FP16 scalar: the word backboardd died of on the Mi A3 (fmov h1, #1.0 = 0x1eee1001), other immediates,
    // and fcmp/fcmpe of halves (ordered, equal, against #0.0, NaNs with FPSR.IOC).
    #[test]
    fn fp16_fmov_immediate_and_compare() {
        let mut s = xnuhost_abi::XhUserState::default();
        s.v[1] = xnuhost_abi::XhVreg { lo: u64::MAX, hi: u64::MAX };
        assert!(emulate_fp16(&mut s, 0x1eee_1001)); // fmov h1, #1.0
        assert_eq!((s.v[1].lo, s.v[1].hi), (0x3c00, 0));
        let fmov = |imm8: u32, rd: u32| 0x1ee0_1000 | (imm8 << 13) | rd;
        for (imm8, half) in
            [(0x00u32, 0x4000u64), (0x60, 0x3800), (0x80, 0xc000), (0x70, 0x3c00), (0x08, 0x4200), (0x7f, 0x3fc0)]
        {
            assert!(emulate_fp16(&mut s, fmov(imm8, 2)));
            assert_eq!(s.v[2].lo, half, "imm8 {imm8:#x}");
        }
        let fcmp = |rn: u32, rm: u32| 0x1ee0_2000 | (rm << 16) | (rn << 5);
        let nzcv = |s: &xnuhost_abi::XhUserState| (s.pstate >> 28) & 0xf;
        s.v[0].lo = 0x3c00; // 1.0
        s.v[1].lo = 0x4000; // 2.0
        assert!(emulate_fp16(&mut s, fcmp(0, 1)));
        assert_eq!(nzcv(&s), 0b1000); // less
        assert!(emulate_fp16(&mut s, fcmp(1, 0)));
        assert_eq!(nzcv(&s), 0b0010); // greater
        s.v[1].lo = 0x3c00;
        assert!(emulate_fp16(&mut s, fcmp(0, 1)));
        assert_eq!(nzcv(&s), 0b0110); // equal
        s.v[3].lo = 0x8000; // -0.0 against #0.0: equal
        assert!(emulate_fp16(&mut s, fcmp(3, 0) | 0x8));
        assert_eq!(nzcv(&s), 0b0110);
        s.v[4].lo = 0x0001; // the smallest subnormal is greater than #0.0
        assert!(emulate_fp16(&mut s, fcmp(4, 0) | 0x8));
        assert_eq!(nzcv(&s), 0b0010);
        s.v[5].lo = 0x7e00; // quiet NaN: unordered; fcmp leaves IOC, fcmpe sets it
        s.fpsr = 0;
        assert!(emulate_fp16(&mut s, fcmp(5, 0)));
        assert_eq!((nzcv(&s), s.fpsr & 1), (0b0011, 0));
        assert!(emulate_fp16(&mut s, fcmp(5, 0) | 0x10));
        assert_eq!((nzcv(&s), s.fpsr & 1), (0b0011, 1));
        s.fpsr = 0;
        s.v[6].lo = 0x7d00; // signalling NaN: IOC even for fcmp
        assert!(emulate_fp16(&mut s, fcmp(6, 0)));
        assert_eq!(s.fpsr & 1, 1);
        // The rest of the family: the word backboardd met next (fmov w8, h9 = 0x1ee60128) and its siblings.
        s.v[9].lo = 0x3c00;
        s.x[8] = u64::MAX;
        assert!(emulate_fp16(&mut s, 0x1ee6_0128));
        assert_eq!(s.x[8], 0x3c00);
        s.x[3] = 0x1234_c000; // fmov h4, w3: low 16 bits
        assert!(emulate_fp16(&mut s, 0x1ee7_0064));
        assert_eq!((s.v[4].lo, s.v[4].hi), (0xc000, 0));
        let two = |op: u32, rn: u32, rm: u32| 0x1ee0_0800 | (rm << 16) | (op << 12) | (rn << 5) | 7;
        s.v[0].lo = 0x3c00; // 1.0
        s.v[1].lo = 0x4200; // 3.0
        for (op, want) in
            [(0u32, 0x4200u64), (1, 0x3555), (2, 0x4400), (3, 0xc000), (4, 0x4200), (5, 0x3c00), (8, 0xc200)]
        {
            assert!(emulate_fp16(&mut s, two(op, 0, 1)));
            assert_eq!(s.v[7].lo, want, "2-source op {op}");
        }
        s.v[5].lo = 0x7e00; // fmaxnm with a quiet NaN gives the number; fadd gives the NaN
        assert!(emulate_fp16(&mut s, two(6, 5, 1)));
        assert_eq!(s.v[7].lo, 0x4200);
        assert!(emulate_fp16(&mut s, two(2, 1, 5)));
        assert_eq!(s.v[7].lo, 0x7e00);
        s.v[2].lo = 0x7bff; // 65504 + 65504 overflows to infinity
        assert!(emulate_fp16(&mut s, two(2, 2, 2)));
        assert_eq!(s.v[7].lo, 0x7c00);
        s.v[3].lo = 0xc400; // fabs, fneg, fsqrt(4.0)
        assert!(emulate_fp16(&mut s, 0x1ee0_c000 | (3 << 5) | 6));
        assert_eq!(s.v[6].lo, 0x4400);
        assert!(emulate_fp16(&mut s, 0x1ee1_4000 | (3 << 5) | 6));
        assert_eq!(s.v[6].lo, 0x4400);
        s.v[3].lo = 0x4400;
        assert!(emulate_fp16(&mut s, 0x1ee1_c000 | (3 << 5) | 6));
        assert_eq!(s.v[6].lo, 0x4000);
        s.pstate = 0b0110 << 28; // fcsel h7, h0, h1, eq: Z set -> h0
        assert!(emulate_fp16(&mut s, 0x1ee0_0c00 | (1 << 16) | (5 << 5) | 7)); // cond 0 (eq), Rn 5
        assert_eq!(s.v[7].lo, 0x7e00);
        s.v[5].lo = 0x3c00;
        assert!(emulate_fp16(&mut s, 0x1ee0_1c00 | (1 << 16) | (5 << 5) | 7)); // cond 1 (ne): Z set -> h1
        assert_eq!(s.v[7].lo, 0x4200);
        // fmadd h7, h0, h1, h1 = 1*3 + 3 = 6; fnmsub (o1, o0) = 1*3 - 3 = 0
        assert!(emulate_fp16(&mut s, 0x1fc0_0000 | (1 << 16) | (1 << 10) | 7));
        assert_eq!(s.v[7].lo, 0x4600);
        assert!(emulate_fp16(&mut s, 0x1fe0_8000 | (1 << 16) | (1 << 10) | 7));
        assert_eq!(s.v[7].lo & 0x7fff, 0);
        // scvtf h7, w3 (-2); fcvtzs w8, h1 (3.0); fcvtzu x8 of -1.0 saturates to 0
        s.x[3] = (-2i32) as u32 as u64;
        assert!(emulate_fp16(&mut s, 0x1ee2_0000 | (3 << 5) | 7));
        assert_eq!(s.v[7].lo, 0xc000);
        assert!(emulate_fp16(&mut s, 0x1ef8_0000 | (1 << 5) | 8));
        assert_eq!(s.x[8], 3);
        s.v[1].lo = 0xbc00;
        assert!(emulate_fp16(&mut s, 0x9ef9_0000 | (1 << 5) | 8));
        assert_eq!(s.x[8], 0);
        // rounding: 1 + 2^-11 is a tie: to even (1.0); 1 + 3*2^-11 rounds up to 0x3c02; subnormals and 65519
        s.v[0].lo = 0x3c00; // 1.0
        s.v[1].lo = 0x1000; // 2^-11
        assert!(emulate_fp16(&mut s, two(2, 0, 1)));
        assert_eq!(s.v[7].lo, 0x3c00);
        s.v[1].lo = 0x1600; // 3 * 2^-11 (1.5 * 2^-10)
        assert!(emulate_fp16(&mut s, two(2, 0, 1)));
        assert_eq!(s.v[7].lo, 0x3c02);
        s.v[0].lo = 0x0c00; // 2^-12
        assert!(emulate_fp16(&mut s, two(0, 0, 0))); // 2^-24 = smallest subnormal
        assert_eq!(s.v[7].lo, 0x0001);
        s.v[0].lo = 0x0800; // 2^-13
        assert!(emulate_fp16(&mut s, two(0, 0, 0))); // 2^-26 underflows to +0.0
        assert_eq!(s.v[7].lo, 0x0000);
        s.x[3] = 65519; // scvtf h7, w3 -> 65504 (max normal, tie-to-even is 65520 -> inf)
        assert!(emulate_fp16(&mut s, 0x1ee2_0000 | (3 << 5) | 7));
        assert_eq!(s.v[7].lo, 0x7bff);
        // Not FP16 (a single-precision fmov #imm, a plain add, unallocated fcmp #0.0 with Rm!=0): left alone.
        assert!(!emulate_fp16(&mut s, 0x1e2e_1000));
        assert!(!emulate_fp16(&mut s, 0x8b02_0020));
        assert!(!emulate_fp16(&mut s, 0x1ee1_2008));
    }

    // A header page with 4416 bytes of load commands (24A446's usermanagerd): exec hashes round_page(4448) = 8 KiB on
    // the 4 KiB kernel, so the next 4 KiB page mapped after it is kept unrewritten (protected), the pages after that
    // are not (2026-12-01: they were, to 16 KiB); a page that only looks like it (another task's address with no
    // header) is not either.
    #[test]
    fn pages_of_a_signed_header_range_keep_apples_words() {
        let mut head = vec![0u8; 4096];
        for (i, w) in [0xfeed_facfu32, 0x0100_000c, 0x8000_0002, 2, 31, 4416].iter().enumerate() {
            head[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let mut code_words = [0xd503_201fu32; 1024];
        code_words[0] = 0xd65f_0bff; // retaa
        code_words[1] = 0xd53b_d060; // mrs x0, tpidrro_el0
        let code: Vec<u8> = code_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let va = 0x7_7700_0000u64; // an address no other test uses
        let pa = 0x7_7000_0000u64;
        let task1 = 0x1111u64;
        let task2 = 0x2222u64;
        note_signed_header_run(task1, va, pa, &head, true, false);
        for k in 1..4u64 {
            note_signed_header_run(task1, va + k * 4096, pa + k * 0x10_000, &code, true, false);
        }
        note_signed_header_run(task1, va + 4 * 4096, pa + 4 * 0x10_000, &code, true, false);
        note_signed_header_run(task1, 0x7_7800_1000, pa + 5 * 0x10_000, &code, true, false);
        // A non-exec (heap/data) page in the same task or an exec page in a DIFFERENT task must NOT poison protected_pas.
        note_signed_header_run(task1, va + 4096, pa + 6 * 0x10_000, &code, false, false);
        note_signed_header_run(task2, va + 4096, pa + 7 * 0x10_000, &code, true, false);
        let st = user_fips_state().lock().unwrap();
        assert!(st.protected_pas.contains_key(&(pa + 0x10_000)), "page 1 holds load commands: hashed at exec");
        for k in 2..4u64 {
            assert!(!st.protected_pas.contains_key(&(pa + k * 0x10_000)), "page {k} is past the hashed range");
        }
        assert!(!st.protected_pas.contains_key(&(pa + 4 * 0x10_000)));
        assert!(!st.protected_pas.contains_key(&(pa + 5 * 0x10_000)));
        assert!(!st.protected_pas.contains_key(&(pa + 6 * 0x10_000)), "non-exec mapping must not protect PA");
        assert!(!st.protected_pas.contains_key(&(pa + 7 * 0x10_000)), "other task VA collision must not protect PA");
        assert!(!st.protected_pas.contains_key(&pa), "the header page itself is kept by is_macho_header_page");
        drop(st);
        // A protected page with matching content gets only the TSD fixup from then on.
        let mut same_words = code_words;
        let n = user_text_fixup(pa + 0x10_000, &mut same_words);
        assert_eq!((n, same_words[0], same_words[1]), (1, 0xd65f_0bff, 0xd53b_d040));

        // If XNU frees and recycles that same physical frame for a different page (different content),
        // stale protection is evicted and non-PAC lowering applies normally.
        let mut recycled_words = [0xd503_201fu32; 1024];
        recycled_words[0] = 0xd65f_0bff; // retaa -> ret
        recycled_words[1] = 0xd53b_d060; // TSD
        recycled_words[2] = 0xaa00_03e0; // distinguishes content fingerprint from `code_words`
        let n_recycled = user_text_fixup(pa + 0x10_000, &mut recycled_words);
        assert_eq!((n_recycled, recycled_words[0], recycled_words[1]), (2, 0xd65f_03c0, 0xd53b_d040));
        assert!(!user_fips_state().lock().unwrap().protected_pas.contains_key(&(pa + 0x10_000)));

        // A dyld shared-cache dylib (`MH_DYLIB_IN_CACHE` = 0x8000_0000 in `words[6]`) is never re-hashed by exec and
        // must NOT register a signed header run that would roll back A64T trampolines on following pages.
        let mut dsc_dylib = vec![0u8; 4096];
        for (i, w) in [0xfeed_facfu32, 0x0100_000c, 0x8000_0002, 6, 21, 5192, 0x8200_0085].iter().enumerate() {
            dsc_dylib[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let dsc_va = 0x7_7900_0000u64;
        let dsc_pa = 0x7_7100_0000u64;
        note_signed_header_run(task1, dsc_va, dsc_pa, &dsc_dylib, true, false);
        note_signed_header_run(task1, dsc_va + 4096, dsc_pa + 0x10_000, &code, true, false);
        assert!(!user_fips_state().lock().unwrap().protected_pas.contains_key(&(dsc_pa + 0x10_000)));

        // A dyld shared-cache header page (`dyld_v1  arm64e\0`) is left completely untouched by `user_text_fixup`.
        let mut dsc_hdr = [0u32; 16];
        dsc_hdr[0] = u32::from_le_bytes(*b"dyld");
        dsc_hdr[1] = u32::from_le_bytes(*b"_v1 ");
        dsc_hdr[2] = u32::from_le_bytes(*b" arm");
        dsc_hdr[3] = u32::from_le_bytes(*b"64e\0");
        dsc_hdr[4] = 0xd65f_0bff;
        let orig_hdr = dsc_hdr;
        assert_eq!(user_text_fixup(0x7_7200_0000, &mut dsc_hdr), 0);
        assert_eq!(dsc_hdr, orig_hdr);
    }

    // The Mi A3, 2026-12-01: an executable whose load commands fit in page 0 (most of them) had pages 1..3 of its
    // `__text` given Apple's words back (the 16 KiB rounding): its `__auth_stubs` `braa x16, x17` and `retab`s trapped
    // to the stub on every call, 2-3.7 M traps a minute (`sample pc 0x102b02828 insn 0xd71f0a11`, `+353 pages of signed
    // headers given Apple's words back`). Exec hashes only page 0 of such a file: pages 1..3 are lowered.
    #[test]
    fn code_past_a_one_page_header_is_lowered_and_named_in_the_stub_split() {
        let mut head = vec![0u8; 4096];
        for (i, w) in [0xfeed_facfu32, 0x0100_000c, 0x8000_0002, 2, 18, 2000].iter().enumerate() {
            head[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let mut stub_words = [0xd503_201fu32; 1024];
        stub_words[0] = 0xd71f_0a11; // braa x16, x17 (an __auth_stubs entry)
        stub_words[1] = 0xd65f_0fff; // retab
        let stubs: Vec<u8> = stub_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let (task, va, pa) = (0x4444u64, 0x7_7b00_0000u64, 0x7_7400_0000u64); // addresses no other test uses
        note_signed_header_run(task, va, pa, &head, true, false);
        for k in 1..4u64 {
            note_signed_header_run(task, va + k * 4096, pa + k * 0x10_000, &stubs, true, false);
        }
        {
            let st = user_fips_state().lock().unwrap();
            for k in 1..4u64 {
                assert!(!st.protected_pas.contains_key(&(pa + k * 0x10_000)), "page {k} must be lowered");
            }
            assert!(!st.signed_heads.contains_key(&(task, va)), "a one-page range needs no give-back record");
        }
        let mut words = stub_words;
        let n = user_text_fixup(pa + 0x2_0000, &mut words);
        assert_eq!((n, words[0], words[1]), (2, 0xd61f_0200, 0xd65f_03c0)); // br x16; ret

        // The 60 s line's split: page 0 is the kept header range, page 1 is ordinary code.
        assert_eq!(stub_pc_region(task, va + 0xff0), StubPcRegion::ExecHeader);
        assert_eq!(stub_pc_region(task, va + 0x1000), StubPcRegion::Other);
        assert_eq!(stub_pc_region(0x5555, va + 0xff0), StubPcRegion::Other, "another task's address");
        let before = STUB_BY_PC[StubPcRegion::ExecHeader as usize].load(Ordering::Relaxed);
        note_stub_hits_at(task, va + 0x800, 9);
        assert!(STUB_BY_PC[StubPcRegion::ExecHeader as usize].load(Ordering::Relaxed) >= before + 9);
        forget_task(task);
        assert_eq!(stub_pc_region(task, va + 0xff0), StubPcRegion::Other);
    }

    #[test]
    fn a_reused_task_handle_forgets_the_previous_processes_header_ranges() {
        let mut head = vec![0u8; 4096];
        for (i, w) in [0xfeed_facfu32, 0x0100_000c, 0x8000_0002, 2, 31, 4416].iter().enumerate() {
            head[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let code: Vec<u8> = [0xd65f_0bffu32; 1024].iter().flat_map(|w| w.to_le_bytes()).collect();
        let (task, va, pa) = (0x3333u64, 0x7_7a00_0000u64, 0x7_7300_0000u64); // addresses no other test uses
        note_signed_header_run(task, va, pa, &head, true, false);
        // The process exits; a new one gets the same handle and maps ordinary code where the old header range was.
        forget_task(task);
        note_signed_header_run(task, va + 4096, pa + 0x10_000, &code, true, false);
        let st = user_fips_state().lock().unwrap();
        assert!(!st.signed_heads.keys().any(|&(t, _)| t == task));
        assert!(!st.protected_pas.contains_key(&(pa + 0x10_000)), "a stale range must not keep a page's PAC words");
    }

    static TABLE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn telemetry_formats_table_and_a13_ext_counts() {
        let base = Stats { pac: 1, ..Stats::ZERO };
        let after =
            Stats { pac: 1, a13_ext: 17, table_pages: 42, table_words: 310, table_zero_pages: 3, ..Stats::ZERO };
        assert_eq!(
            format_delta(after, base, 60).as_deref(),
            Some(
                "non-pac-emu: 60 s: +0 emulated (+0 pac, +0 lse, +0 rcpc, +0 faults; total 1), +17 a13-ext, \
                 +42 pages lowered from table (+310 words, +3 zero-slack pages)"
            )
        );
        let only_table = Stats { table_pages: 5, table_words: 20, table_zero_pages: 1, ..Stats::ZERO };
        assert!(only_table.any());
        assert_eq!(
            format_summary_for(only_table).as_deref(),
            Some(
                "non-pac-emu: emulated 0 traps (pac 0, lse 0, rcpc 0, faults 0), \
                 5 pages lowered from table (20 words, 1 zero-slack pages)"
            )
        );
    }

    #[test]
    fn user_text_fixup_applies_table_edits_with_fixup_word_and_aborts_on_mismatch() {
        let _guard = TABLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_patch_table();

        // Build a synthetic 4 KiB page containing:
        // - word 0: TSD `mrs x0, tpidrro_el0` (0xd53b_d060) -> rewritten by fixup_word to 0xd53b_d040
        // - word 1: `retaa` (0xd65f_0bff) -> rewritten by fixup_word to `ret` (0xd65f_03c0)
        // - word 10: ARMv8.1 LSE `ldaddal w1, w2, [x3]` (0xb8e1_0062) -> patched by table to `b +0x200` (0x1400_0080)
        // - word 11: `fjcvtzs w0, d1` (0x1e7e_0020) -> patched by table to `b +0x300` (0x1400_00c0)
        let mut page = [0xd503_201fu32; 1024]; // NOP fill
        page[0] = 0xd53b_d060;
        page[1] = 0xd65f_0bff;
        page[10] = 0xb8e1_0062;
        page[11] = 0x1e7e_0020;
        let orig_bytes: Vec<u8> = page.iter().flat_map(|w| w.to_le_bytes()).collect();
        let hash = table::sha256(&orig_bytes);

        // Also build a second page whose table entry intentionally has a mismatched expected_old on edit #2.
        let mut bad_page = [0xd503_201fu32; 1024];
        bad_page[2] = 0xd65f_0bff; // retaa
        bad_page[20] = 0xb8e1_0062;
        bad_page[21] = 0x1e7e_0020;
        let bad_bytes: Vec<u8> = bad_page.iter().flat_map(|w| w.to_le_bytes()).collect();
        let bad_hash = table::sha256(&bad_bytes);

        let edits_ok = [
            table::WordEdit { word_idx: 10, reserved: 0, expected_old: 0xb8e1_0062, new_word: 0x1400_0080 },
            table::WordEdit { word_idx: 11, reserved: 0, expected_old: 0x1e7e_0020, new_word: 0x1400_00c0 },
        ];
        let edits_bad = [
            table::WordEdit { word_idx: 20, reserved: 0, expected_old: 0xb8e1_0062, new_word: 0x1400_0080 },
            table::WordEdit { word_idx: 21, reserved: 0, expected_old: 0xdead_beef, new_word: 0x1400_00c0 },
        ];
        let unslid_va = 0x1_8123_4000u64;
        let bytes = table::encode_test_table(
            0x1_8000_0000,
            0x1_0000_0000,
            0x4000_0000,
            &[
                (hash, unslid_va, table::FLAG_UNIQUE_DSC_VA | table::FLAG_HAS_TRAMPOLINE, &edits_ok),
                (bad_hash, 0x1_8123_5000, 0, &edits_bad),
            ],
            &[],
        );
        let tbl = table::PatchTable::from_bytes(bytes).unwrap();
        install_patch_table(tbl);

        let before = stats();
        let pa = 0x8_8100_0000u64;
        let changed = user_text_fixup(pa, &mut page);
        assert_eq!(changed, 4);
        assert_eq!(page[0], 0xd53b_d040); // TSD fixup applied
        assert_eq!(page[1], 0xd65f_03c0); // non-table PAC word lowered by fixup_word
        assert_eq!(page[10], 0x1400_0080); // table edit 0 applied
        assert_eq!(page[11], 0x1400_00c0); // table edit 1 applied

        let after = stats();
        assert_eq!(after.table_pages - before.table_pages, 1);
        assert_eq!(after.table_words - before.table_words, 2);

        // Unique DSC VA was recorded for Method 2 slide detection, and non-TSD originals were saved for FIPS restore.
        {
            let st = user_fips_state().lock().unwrap();
            assert_eq!(st.pa_to_unslid.get(&pa), Some(&unslid_va));
            let origs = st.non_pac_originals.get(&pa).expect("originals saved");
            assert!(origs.contains(&(1, 0xd65f_0bff)));
            assert!(origs.contains(&(10, 0xb8e1_0062)));
            assert!(origs.contains(&(11, 0x1e7e_0020)));
            assert!(!origs.iter().any(|&(idx, _)| idx == 0), "TSD fixup stays across FIPS restore");
        }

        // Mismatched expected_old aborts ALL table edits on bad_page without partial corruption,
        // while still applying normal fixup_word on word 2!
        let before2 = stats();
        let changed2 = user_text_fixup(0x8_8200_0000, &mut bad_page);
        assert_eq!(changed2, 1);
        assert_eq!(bad_page[2], 0xd65f_03c0);
        assert_eq!(bad_page[20], 0xb8e1_0062, "first edit must NOT be partially applied on second-edit mismatch");
        assert_eq!(bad_page[21], 0x1e7e_0020);
        let after2 = stats();
        assert_eq!(after2.table_pages, before2.table_pages);
        assert_eq!(after2.table_words, before2.table_words);

        clear_patch_table();
    }

    #[test]
    fn non_pac_originals_is_bounded_fifo() {
        let mut st = UserFipsState::default();
        for i in 0..(MAX_NON_PAC_ORIGINALS as u64 + 64) {
            st.insert_non_pac_original(i << 12, vec![(0, i as u32)]);
        }
        assert_eq!(st.non_pac_originals.len(), MAX_NON_PAC_ORIGINALS);
        // Oldest 64 evicted, newest retained.
        assert!(!st.non_pac_originals.contains_key(&0));
        assert!(!st.non_pac_originals.contains_key(&(63 << 12)));
        assert!(st.non_pac_originals.contains_key(&(64 << 12)));
        assert!(st.non_pac_originals.contains_key(&((MAX_NON_PAC_ORIGINALS as u64 + 63) << 12)));
    }

    #[test]
    fn objc_msgsend_bucket_race_fallback_rewrites_without_table() {
        let _guard = TABLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_patch_table();

        // Construct exact 4-word objc_msgSend bucket-race sequence:
        // [4]: b.ne [10]    (+6 words)
        // [5]: eor x10, x10, x1   (0xca01_014a)
        // [6]: eor x10, x10, x16  (0xca10_014a)
        // [7]: brab x17, x10      (0xd71f_0e2a)
        // [10]: cbz x9, [30]      (+20 words -> miss at word 30)
        let mut page = [0xd503_201fu32; 1024];
        page[4] = 0x5400_0001 | (6u32 << 5); // b.ne +6
        page[5] = 0xca01_014a;
        page[6] = 0xca10_014a;
        page[7] = 0xd71f_0e2a; // brab x17, x10
        page[10] = 0xb400_0009 | (20u32 << 5); // cbz x9, +20 (miss = 30)

        let changed = user_text_fixup(0x8_8300_0000, &mut page);
        assert_eq!(changed, 3); // brab -> br + two bucket-race words
                                // miss = 30, site = 5 -> offset = +25 words -> cbz x17, +25
        assert_eq!(page[5], 0xb400_0000 | (25u32 << 5) | 17);
        assert_eq!(page[6], 0xd503_201f); // nop
        assert_eq!(page[7], 0xd61f_0220); // br x17
    }

    #[test]
    fn dsc_slide_detection_both_methods_and_zero_slack_patching() {
        let _guard = TABLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_patch_table();

        let sr_start = 0x1_8000_0000u64;
        let sr_size = 0x1_0000_0000u64;
        let zero_unslid = 0x1_8050_0000u64;
        let zero_words = vec![
            table::ZeroWord { word_idx: 0, reserved: 0, new_word: 0xc85f_7c20 }, // ldxr x0, [x1]
            table::ZeroWord { word_idx: 1, reserved: 0, new_word: 0x1400_0004 }, // b +16
        ];
        let bytes =
            table::encode_test_table(sr_start, sr_size, 0x4000_0000, &[], &[(zero_unslid, zero_words.as_slice())]);
        let tbl = table::PatchTable::from_bytes(bytes).unwrap();
        install_patch_table(tbl);
        assert_eq!(dsc_slide(), None);

        // Method 1: dyld_v1  arm64e\0 header page with mappingOffset = 0x200, first mapping address = sr_start.
        let mut hdr = [0u8; 4096];
        hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        hdr[0x10..0x14].copy_from_slice(&0x200u32.to_le_bytes());
        hdr[0x200..0x208].copy_from_slice(&sr_start.to_le_bytes());
        let expected_slide = 0x0840_0000u64;
        {
            let tbl_ref = current_patch_table().unwrap();
            assert_eq!(
                try_detect_dsc_slide(&tbl_ref, sr_start + expected_slide, 0x9_0000_0000, &hdr),
                Some(expected_slide)
            );
            assert_eq!(dsc_slide(), Some(expected_slide));
        }

        // Method 2: reset slide and detect from pa_to_unslid recorded by FLAG_UNIQUE_DSC_VA.
        DSC_SLIDE.store(u64::MAX, Ordering::Release);
        let unique_pa = 0x9_1234_0000u64;
        let unique_unslid = 0x1_8090_0000u64;
        {
            let mut st = user_fips_state().lock().unwrap();
            st.pa_to_unslid.insert(unique_pa, unique_unslid);
            PA_TO_UNSLID_NONEMPTY.store(true, Ordering::Release);
        }
        {
            let tbl_ref = current_patch_table().unwrap();
            let blank = [0u8; 4096];
            let slide2 = 0x0c00_0000u64;
            assert_eq!(try_detect_dsc_slide(&tbl_ref, unique_unslid + slide2, unique_pa, &blank), Some(slide2));
            assert_eq!(dsc_slide(), Some(slide2));
            assert!(!PA_TO_UNSLID_NONEMPTY.load(Ordering::Acquire));
            assert!(user_fips_state().lock().unwrap().pa_to_unslid.is_empty());
        }

        // Zero-slack trampoline patching: first map patches, second is idempotent, non-zero page refuses cleanly.
        let mut zpage = [0u32; 1024];
        assert_eq!(apply_zero_page_words(&mut zpage, &zero_words), ZeroPageOutcome::Patched(2));
        assert_eq!((zpage[0], zpage[1], zpage[2]), (0xc85f_7c20, 0x1400_0004, 0));
        assert_eq!(apply_zero_page_words(&mut zpage, &zero_words), ZeroPageOutcome::AlreadyPatched);

        let mut dirty = [0u32; 1024];
        dirty[512] = 0xdead_beef;
        assert_eq!(apply_zero_page_words(&mut dirty, &zero_words), ZeroPageOutcome::NotZero);
        assert_eq!((dirty[0], dirty[1], dirty[512]), (0, 0, 0xdead_beef));

        clear_patch_table();
    }

    #[test]
    fn emulate_user_dispatches_to_a13_fallback_and_updates_counters() {
        let before = stats();
        let mut s = xnuhost_abi::XhUserState { pc: 0x4000, ..Default::default() };
        s.v[1].lo = (-7.0f64).to_bits();
        // FJCVTZS W0, D1 -> A13Ext
        let res = emulate_user(0, 0x7e_0000_0000, &mut s, 0x1e7e_0020);
        assert_eq!(res, EmuResult::Handled(EmuClass::A13Ext));
        assert_eq!(s.x[0], u64::from((-7i32) as u32));
        assert_eq!(s.pc, 0x4004);
        assert_eq!((s.pstate >> 28) & 0xf, 0b0100);

        // AdvSIMD FP16 FADD V0.4H, V1.4H, V2.4H (0x0e42_1420) -> Fp16 via a13 fallback
        s.v[1] = xnuhost_abi::XhVreg { lo: 0x3c00_3c00_3c00_3c00, hi: 0 }; // 4 x 1.0h
        s.v[2] = xnuhost_abi::XhVreg { lo: 0x4000_4000_4000_4000, hi: 0 }; // 4 x 2.0h
        let res2 = emulate_user(0, 0x7e_0000_0000, &mut s, 0x0e42_1420);
        assert_eq!(res2, EmuResult::Handled(EmuClass::Fp16));
        assert_eq!(s.v[0].lo, 0x4200_4200_4200_4200); // 4 x 3.0h
        assert_eq!(s.pc, 0x4008);

        let after = stats();
        assert!(after.a13_ext > before.a13_ext);
        assert!(after.fp16 > before.fp16);
    }

    #[test]
    fn user_text_fixup_lowers_dsc_dylib_header_page_past_load_commands_and_preserves_fips_and_exec() {
        let _guard = TABLE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_patch_table();

        // 1. Model libobjc.A.dylib / libobjcMsgSend page 0 (MH_DYLIB + MH_DYLIB_IN_CACHE, sizeofcmds = 0x630 ->
        //    header + load commands occupy bytes 0..0x650 = words 0..404; objc_msgSend starts at +0x800 = word 512).
        let mut page = [0xd503_201fu32; 1024];
        page[0] = 0xfeed_facf; // MH_MAGIC_64
        page[1] = 0x0100_000c; // CPU_TYPE_ARM64
        page[2] = 0x8000_0002; // arm64e
        page[3] = 6; // MH_DYLIB
        page[4] = 17; // ncmds
        page[5] = 0x630; // sizeofcmds -> end = 0x650 = word 404
        page[6] = 0x8210_0085; // MH_DYLIB_IN_CACHE
        page[7] = 0;
        // Put PAC/TSD-looking words INSIDE load commands (words 8..404): must stay bit-exact!
        page[100] = 0xdac1_1950; // autda x16, x10
        page[101] = 0xd53b_d060; // mrs x0, tpidrro_el0

        // Put live objc_msgSend words at +0x818 (word 518) and +0x844..+0x854 (words 529..533), plus retab at 600:
        page[518] = 0xdac1_1950; // autda x16, x10 -> nop
        page[529] = 0x5400_0081; // b.ne +4 (to word 533)
        page[530] = 0xca01_014a; // eor x10, x10, x1 -> cbz x17, miss
        page[531] = 0xca10_014a; // eor x10, x10, x16 -> nop
        page[532] = 0xd71f_0e2a; // brab x17, x10 -> br x17
        page[533] = 0xb400_0049; // cbz x9, +2 (miss = word 535)
        page[600] = 0xd65f_0fff; // retab -> ret
        page[601] = 0xb8e1_0062; // LSE ldaddal w1, w2, [x3] -> lowered via A64T table

        let orig_bytes: Vec<u8> = page.iter().flat_map(|w| w.to_le_bytes()).collect();
        let hash = table::sha256(&orig_bytes);
        let edits = [table::WordEdit { word_idx: 601, reserved: 0, expected_old: 0xb8e1_0062, new_word: 0x1400_0080 }];
        let tbl_bytes = table::encode_test_table(
            0x1_8000_0000,
            0x1_0000_0000,
            0x4000_0000,
            &[(hash, 0x1_8800_0000, table::FLAG_UNIQUE_DSC_VA, &edits)],
            &[],
        );
        install_patch_table(table::PatchTable::from_bytes(tbl_bytes).unwrap());

        let before = stats();
        let changed = user_text_fixup(0x8_8400_0000, &mut page);
        assert_eq!(changed, 6); // autda + brab + retab + 2 bucket-race + 1 table LSE edit
        assert_eq!(page[100], 0xdac1_1950, "load command bytes must never be rewritten");
        assert_eq!(page[101], 0xd53b_d060, "load command bytes must never be rewritten");
        assert_eq!(page[518], 0xd503_201f); // nop
        assert_eq!(page[530], 0xb400_0000 | (5u32 << 5) | 17); // cbz x17, +5 (530 -> 535)
        assert_eq!(page[531], 0xd503_201f); // nop
        assert_eq!(page[532], 0xd61f_0220); // br x17
        assert_eq!(page[600], 0xd65f_03c0); // ret
        assert_eq!(page[601], 0x1400_0080); // table edit applied
        let after = stats();
        assert_eq!(after.dsc_header_pages - before.dsc_header_pages, 1);
        assert_eq!(after.header_pages, before.header_pages);

        // 2. A table edit targeting inside 0..min_word_idx is rejected cleanly (defense-in-depth).
        let mut guarded = [0xd503_201fu32; 1024];
        guarded[0] = 0xfeed_facf;
        guarded[1] = 0x0100_000c;
        guarded[2] = 0x8000_0002;
        guarded[3] = 6;
        guarded[4] = 1;
        guarded[5] = 0x100; // end = 0x120 = word 72
        guarded[6] = 0x8000_0000;
        guarded[20] = 0xb8e1_0062;
        guarded[80] = 0xd65f_0fff;
        let g_hash = table::sha256(&guarded.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<_>>());
        let bad_edits =
            [table::WordEdit { word_idx: 20, reserved: 0, expected_old: 0xb8e1_0062, new_word: 0x1400_0080 }];
        let tbl2 = table::encode_test_table(
            0x1_8000_0000,
            0x1_0000_0000,
            0x4000_0000,
            &[(g_hash, 0x1_8800_1000, 0, &bad_edits)],
            &[],
        );
        install_patch_table(table::PatchTable::from_bytes(tbl2).unwrap());
        let n2 = user_text_fixup(0x8_8410_0000, &mut guarded);
        assert_eq!(n2, 1);
        assert_eq!(guarded[20], 0xb8e1_0062, "table edit inside load commands must be rejected");
        assert_eq!(guarded[80], 0xd65f_03c0);

        // 3. A FIPS MH_DYLIB_IN_CACHE header page (__TEXT,__fips_hmacs, like libcorecrypto.dylib) stays unpatched!
        let mut fips_bytes = vec![0u8; 4096];
        fips_bytes[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        fips_bytes[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        fips_bytes[8..12].copy_from_slice(&0x8000_0002u32.to_le_bytes());
        fips_bytes[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        fips_bytes[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        let cmdsize = 72u32 + 2 * 80;
        fips_bytes[20..24].copy_from_slice(&cmdsize.to_le_bytes());
        fips_bytes[24..28].copy_from_slice(&0x8000_0000u32.to_le_bytes()); // MH_DYLIB_IN_CACHE

        // LC_SEGMENT_64 __TEXT with __text + __fips_hmacs (32 bytes)
        let seg = 32usize;
        fips_bytes[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes());
        fips_bytes[seg + 4..seg + 8].copy_from_slice(&cmdsize.to_le_bytes());
        fips_bytes[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
        fips_bytes[seg + 24..seg + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        fips_bytes[seg + 32..seg + 40].copy_from_slice(&0x4000u64.to_le_bytes());
        fips_bytes[seg + 64..seg + 68].copy_from_slice(&2u32.to_le_bytes());
        let s0 = seg + 72;
        fips_bytes[s0..s0 + 6].copy_from_slice(b"__text");
        fips_bytes[s0 + 16..s0 + 22].copy_from_slice(b"__TEXT");
        fips_bytes[s0 + 32..s0 + 40].copy_from_slice(&0x1_8000_0800u64.to_le_bytes());
        fips_bytes[s0 + 40..s0 + 48].copy_from_slice(&0x1000u64.to_le_bytes());
        let s1 = s0 + 80;
        fips_bytes[s1..s1 + 12].copy_from_slice(b"__fips_hmacs");
        fips_bytes[s1 + 16..s1 + 22].copy_from_slice(b"__TEXT");
        fips_bytes[s1 + 32..s1 + 40].copy_from_slice(&0x1_8000_1800u64.to_le_bytes());
        fips_bytes[s1 + 40..s1 + 48].copy_from_slice(&32u64.to_le_bytes());
        let mut fips_words = [0u32; 1024];
        for i in 0..1024 {
            fips_words[i] = u32::from_le_bytes(fips_bytes[i * 4..i * 4 + 4].try_into().unwrap());
        }
        fips_words[512] = 0xd65f_0fff; // retab inside FIPS __text: must stay untouched!
        let n_fips = user_text_fixup(0x8_8420_0000, &mut fips_words);
        assert_eq!(n_fips, 0);
        assert_eq!(fips_words[512], 0xd65f_0fff, "FIPS dylib page 0 must keep Apple's original words");

        // 4. Standalone executable header page (no MH_DYLIB_IN_CACHE) keeps Apple's words and bumps header_pages.
        let mut exec_page = [0xd503_201fu32; 1024];
        exec_page[0] = 0xfeed_facf;
        exec_page[1] = 0x0100_000c;
        exec_page[2] = 0x8000_0002;
        exec_page[3] = 2; // MH_EXECUTE
        exec_page[5] = 0x200;
        exec_page[6] = 0x0020_0085;
        exec_page[512] = 0xd65f_0bff; // retaa
        let before_exec = stats();
        assert_eq!(user_text_fixup(0x8_8430_0000, &mut exec_page), 0);
        assert_eq!(exec_page[512], 0xd65f_0bff);
        assert_eq!(stats().header_pages - before_exec.header_pages, 1);

        clear_patch_table();
    }

    #[test]
    fn telemetry_formats_stub_fast_and_dsc_header_counts() {
        let base = Stats::ZERO;
        let after = Stats {
            dsc_header_pages: 412,
            stub_fast: StubFastStats {
                pac: 12,
                lse: 34,
                rcpc: 0,
                fp16: 5,
                sample_pc: 0x1_a165_0818,
                sample_insn: 0xdac1_1950,
                by_pc: [0; 4],
            },
            ..Stats::ZERO
        };
        assert_eq!(
            format_delta(after, base, 60).as_deref(),
            Some(
                "non-pac-emu: 60 s: +0 emulated (+0 pac, +0 lse, +0 rcpc, +0 faults; total 0), \
                 +51 stub-fast (+12 pac, +34 lse, +0 rcpc, +5 fp16; sample pc 0x1a1650818 insn 0xdac11950), \
                 +412 dsc-header pages lowered"
            )
        );
        // The `by last pc` split, as deltas, inside the stub-fast group.
        let earlier = Stats { stub_fast: StubFastStats { by_pc: [7, 30, 9, 5], ..StubFastStats::ZERO }, ..Stats::ZERO };
        let later = Stats { stub_fast: StubFastStats { by_pc: [8, 70, 9, 6], ..after.stub_fast }, ..after };
        assert_eq!(
            format_delta(later, earlier, 60).as_deref(),
            Some(
                "non-pac-emu: 60 s: +0 emulated (+0 pac, +0 lse, +0 rcpc, +0 faults; total 0), \
                 +51 stub-fast (+12 pac, +34 lse, +0 rcpc, +5 fp16; sample pc 0x1a1650818 insn 0xdac11950; by last pc \
                 +1 fips, +40 dsc, +0 exec header, +1 other), +412 dsc-header pages lowered"
            )
        );
    }

    #[test]
    fn emit_cssc_stub_and_v95_delta() {
        let stub_pc = 0x2000_0000u64;
        let ret_pc = 0x2000_1000u64;

        // 1. 2-source CSSC (umin x8, x8, x19), imm CSSC with negative simm8 (smax w0, w1, #-128), CTZ, ABS, CNT.
        for insn in [
            0x9ad3_6d08u32, // umin x8, x8, x19
            0x1ac2_6020u32, // smax w0, w1, w2
            0x11c2_0020u32, // smax w0, w1, #-128
            0x11c4_0908u32, // umax w8, w8, #2
            0x5ac0_1820u32, // ctz w0, w1
            0xdac0_1820u32, // ctz x0, x1
            0x5ac0_2020u32, // abs w0, w1
            0xdac0_2020u32, // abs x0, x1
            0xdac0_23e0u32, // abs x0, xzr (rn == 31)
            0x5ac0_1c21u32, // cnt w1, w1 (rd == rn)
            0xdac0_1c20u32, // cnt x0, x1
        ] {
            let (words, len) = emit_cssc_stub(insn, stub_pc, ret_pc).unwrap_or_else(|| panic!("insn {insn:#x}"));
            assert!((3..=32).contains(&len), "len={len} for {insn:#x}");
            // Last word must branch back to ret_pc.
            let last_pc = stub_pc + ((len as u64) - 1) * 4;
            assert_eq!(words[len - 1], enc_b_checked(last_pc, ret_pc).unwrap());
        }
        // Negative signed imm8 encodes MOVN; CTZ has zero spill (3 words: rbit, clz, b).
        let (imm_neg, _) = emit_cssc_stub(0x11c2_0020, stub_pc, ret_pc).unwrap();
        assert!(imm_neg.iter().any(|&w| (w & 0x7f80_0000) == 0x1280_0000));
        let (ctz_w, ctz_len) = emit_cssc_stub(0x5ac0_1820, stub_pc, ret_pc).unwrap();
        assert_eq!(ctz_len, 3);
        assert_eq!(ctz_w[0], 0x5ac0_0020);
        assert_eq!(ctz_w[1], 0x5ac0_1000);
        // Rd == 31 yields None from emit_cssc_stub (handled 1-word by v95_one_word -> NOP).
        assert!(emit_cssc_stub(0x9ad3_6d1f, stub_pc, ret_pc).is_none());

        // 2. v95 delta formatting returns None when zero (no noise on S24 Ultra) and formats non-zero deltas cleanly.
        assert_eq!(format_v95_delta(V95Stats::ZERO, V95Stats::ZERO, 60), None);
        let cur = V95Stats {
            kernel_emu: 100,
            kernel_one_word: 95,
            kernel_cssc_stubs: 5,
            user_pages: 42,
            user_words: 510,
            user_cssc_slack_pages: 0,
            user_cssc_pool_stubs: 0,
            user_cssc_relay_stubs: 0,
            user_cssc_shadow_pages: 0,
            stub_fast: V95StubStats {
                pauth: 1,
                cpa: 2,
                cssc: 3,
                cssc_patched: 0,
                cssc_deferred: 0,
                cssc_retrap: 0,
                sample_pc: 0x1_8000_1234,
                sample_insn: 0x9ad3_6d08,
            },
        };
        assert_eq!(
            format_v95_delta(cur, V95Stats::ZERO, 60).as_deref(),
            Some(
                "v95: 60 s: +100 kernel emulated (+95 1-word, +5 cssc stubs), +42 user pages lowered (+510 words), \
                 +6 stub-fast (+1 pauth, +2 cpa, +3 cssc; sample pc 0x180001234 insn 0x9ad36d08)"
            )
        );
        let cur_patched =
            V95Stats { user_cssc_slack_pages: 2, stub_fast: V95StubStats { cssc_patched: 4, ..cur.stub_fast }, ..cur };
        assert_eq!(
            format_v95_delta(cur_patched, V95Stats::ZERO, 60).as_deref(),
            Some(
                "v95: 60 s: +100 kernel emulated (+95 1-word, +5 cssc stubs), +42 user pages lowered (+510 words), \
                 +6 stub-fast (+1 pauth, +2 cpa, +3 cssc, +4 cssc patched (+2 slack); sample pc 0x180001234 insn 0x9ad36d08)"
            )
        );
        let cur_pool = V95Stats { user_cssc_pool_stubs: 3, ..cur_patched };
        assert_eq!(
            format_v95_delta(cur_pool, V95Stats::ZERO, 60).as_deref(),
            Some(
                "v95: 60 s: +100 kernel emulated (+95 1-word, +5 cssc stubs), +42 user pages lowered (+510 words), \
                 +6 stub-fast (+1 pauth, +2 cpa, +3 cssc, +4 cssc patched (+2 slack, +3 pool); sample pc 0x180001234 insn 0x9ad36d08)"
            )
        );
        let cur_shadow = V95Stats { user_cssc_shadow_pages: 4, ..cur_pool };
        assert_eq!(
            format_v95_delta(cur_shadow, V95Stats::ZERO, 60).as_deref(),
            Some(
                "v95: 60 s: +100 kernel emulated (+95 1-word, +5 cssc stubs), +42 user pages lowered (+510 words), \
                 +6 stub-fast (+1 pauth, +2 cpa, +3 cssc, +4 cssc patched (+2 slack, +3 pool, +4 shadow); sample pc 0x180001234 insn 0x9ad36d08)"
            )
        );
        let cur_relay = V95Stats { user_cssc_relay_stubs: 2, ..cur_shadow };
        assert_eq!(
            format_v95_delta(cur_relay, V95Stats::ZERO, 60).as_deref(),
            Some(
                "v95: 60 s: +100 kernel emulated (+95 1-word, +5 cssc stubs), +42 user pages lowered (+510 words), \
                 +6 stub-fast (+1 pauth, +2 cpa, +3 cssc, +4 cssc patched (+2 slack, +3 pool, +2 relay, +4 shadow); sample pc 0x180001234 insn 0x9ad36d08)"
            )
        );
    }

    fn build_test_dsc_dylib_hdr(
        vmaddr: u64,
        vmsize: u64,
        sect_addr: u64,
        sect_size: u64,
        flags: u32,
        filetype: u32,
        with_fips: bool,
    ) -> [u8; 4096] {
        let mut page = [0u8; 4096];
        let nsects = if with_fips { 2usize } else { 1usize };
        let cmdsize = 72u32 + (nsects as u32) * 80;
        page[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        page[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        page[8..12].copy_from_slice(&0x8000_0002u32.to_le_bytes());
        page[12..16].copy_from_slice(&filetype.to_le_bytes());
        page[16..20].copy_from_slice(&1u32.to_le_bytes());
        page[20..24].copy_from_slice(&cmdsize.to_le_bytes());
        page[24..28].copy_from_slice(&flags.to_le_bytes());

        let seg = 32usize;
        page[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes());
        page[seg + 4..seg + 8].copy_from_slice(&cmdsize.to_le_bytes());
        page[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
        page[seg + 24..seg + 32].copy_from_slice(&vmaddr.to_le_bytes());
        page[seg + 32..seg + 40].copy_from_slice(&vmsize.to_le_bytes());
        page[seg + 64..seg + 68].copy_from_slice(&(nsects as u32).to_le_bytes());

        let s0 = seg + 72;
        page[s0..s0 + 6].copy_from_slice(b"__text");
        page[s0 + 16..s0 + 22].copy_from_slice(b"__TEXT");
        page[s0 + 32..s0 + 40].copy_from_slice(&sect_addr.to_le_bytes());
        page[s0 + 40..s0 + 48].copy_from_slice(&sect_size.to_le_bytes());

        if with_fips {
            let s1 = s0 + 80;
            page[s1..s1 + 12].copy_from_slice(b"__fips_hmacs");
            page[s1 + 16..s1 + 22].copy_from_slice(b"__TEXT");
            page[s1 + 32..s1 + 40].copy_from_slice(&(sect_addr + sect_size).to_le_bytes());
            page[s1 + 40..s1 + 48].copy_from_slice(&32u64.to_le_bytes());
        }
        page
    }

    #[test]
    fn find_dsc_dylib_text_slack_candidates_extracts_tail_and_skips_fips_and_non_cache() {
        let slide = 0x0400_0000u64;
        let base_unslid = 0x1_8010_0000u64;
        let hdr_slid = base_unslid + slide;

        // 1. Valid MH_DYLIB_IN_CACHE with __text [base+0x200..base+0x1c00] inside 2-page __TEXT (0x2000 bytes).
        //    Post-load-command gap [0xd0..0x200) on page 0 and tail gap [0xc10..0x1000) on page 1 (>= 32 B) are extracted
        //    (`pick_slack_slot` prefers non-header tail pages `prefix_off == 0` first).
        let hdr = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1a00, 0x8000_0000, 6, false);
        let cands = find_dsc_dylib_text_slack_candidates(hdr_slid, &hdr);
        assert_eq!(cands, vec![(hdr_slid, 0xd0, 0x200), (hdr_slid + 0x1000, 0xc10, 4096)]);

        // 1b. Tail 32-byte gap is accepted, while 28-byte tail gap is skipped (post-header page-0 gap stays valid).
        let hdr_32b = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1dd0, 0x8000_0000, 6, false);
        assert_eq!(
            find_dsc_dylib_text_slack_candidates(hdr_slid, &hdr_32b),
            vec![(hdr_slid, 0xd0, 0x200), (hdr_slid + 0x1000, 0xfe0, 4096)]
        );
        let hdr_28b = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1dd4, 0x8000_0000, 6, false);
        assert_eq!(find_dsc_dylib_text_slack_candidates(hdr_slid, &hdr_28b), vec![(hdr_slid, 0xd0, 0x200)]);

        // 2. Skip standalone MH_DYLIB (missing MH_DYLIB_IN_CACHE), MH_EXECUTE (filetype 2), and FIPS __fips_hmacs.
        let non_cache = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1a00, 0x0, 6, false);
        assert!(find_dsc_dylib_text_slack_candidates(hdr_slid, &non_cache).is_empty());
        let exec_hdr =
            build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1a00, 0x8000_0000, 2, false);
        assert!(find_dsc_dylib_text_slack_candidates(hdr_slid, &exec_hdr).is_empty());
        let fips_hdr = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0x200, 0x1a00, 0x8000_0000, 6, true);
        assert!(find_dsc_dylib_text_slack_candidates(hdr_slid, &fips_hdr).is_empty());

        // 3. Large frameworks with sizeofcmds > 4096 (LC_SEGMENT_64 __TEXT inside page 0, trailing load commands on
        //    page 1 ending at cmds_end = 6032 = 0x1790 -> safe aligned gap starts at 0x17a0) preserve both page-1
        //    post-load-command gap and page-3 tail slack without overlapping load commands.
        let mut large_cmds =
            build_test_dsc_dylib_hdr(base_unslid, 0x4000, base_unslid + 0x2000, 0x1810, 0x8000_0000, 6, false);
        large_cmds[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds = 2
        large_cmds[20..24].copy_from_slice(&6000u32.to_le_bytes()); // sizeofcmds = 6000 (cmds_end = 6032 = 0x1790)
        let cmd1 = 32usize + 152usize;
        large_cmds[cmd1..cmd1 + 4].copy_from_slice(&0x0cu32.to_le_bytes()); // LC_LOAD_DYLIB
        large_cmds[cmd1 + 4..cmd1 + 8].copy_from_slice(&5848u32.to_le_bytes());
        let large_slack = find_dsc_dylib_text_slack_candidates(hdr_slid, &large_cmds);
        assert_eq!(large_slack, vec![(hdr_slid + 0x1000, 0x7a0, 0x1000), (hdr_slid + 0x3000, 0x820, 0x1000)]);

        // If LC_SEGMENT_64(__TEXT) itself extends past page 0, refuse rather than truncating its section table.
        let mut trunc_text = large_cmds;
        trunc_text[16..20].copy_from_slice(&1u32.to_le_bytes());
        trunc_text[20..24].copy_from_slice(&5000u32.to_le_bytes());
        trunc_text[36..40].copy_from_slice(&5000u32.to_le_bytes());
        assert!(find_dsc_dylib_text_slack_candidates(hdr_slid, &trunc_text).is_empty());
    }

    #[test]
    fn v95_user_cssc_zero_slack_patch_integrity_and_eviction_replay() {
        let task1 = 1u64;
        let slide = 0x0400_0000u64;
        let base_unslid = 0x1_8020_0000u64;
        let hdr_va = base_unslid + slide;
        let tail_va = hdr_va + 0x1000;
        let code_va = hdr_va + 0x1000; // code on prefix of page 1 (0..0xc00), slack in tail [0xc10..0x1000)

        let mut hdr_buf = vec![0u8; 4096];
        let hdr = build_test_dsc_dylib_hdr(base_unslid, 0x2000, base_unslid + 0xc0, 0x1b40, 0x8000_0000, 6, false);
        hdr_buf.copy_from_slice(&hdr);

        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);
        let mut page1 = AlignedPage([0u32; 1024]);
        // Non-trivial __text prefix before slack: umin x8, x8, x19 (`0x9ad3_6d08`) and smax w0, w1, w2 (`0x1ac2_6020`).
        page1.0[0] = 0xd503_201f;
        page1.0[10] = 0x9ad3_6d08;
        page1.0[11] = 0xd65f_03c0;
        page1.0[20] = 0x1ac2_6020;

        let hdr_pa = hdr_buf.as_ptr() as u64;
        let page1_pa = page1.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == hdr_pa || pa == page1_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        // Map page 1 before slide is known: buffered in pending_exec_pages (not yet promoted).
        // As soon as hdr_va teaches the slide, pending_exec_pages replays and promotes slack!
        // SAFETY: `page1` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(page1_pa as *const u8, 4096) };
        st.on_task_page_mapped(
            task1,
            tail_va,
            page1_pa,
            p1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 0);

        st.on_task_page_mapped(task1, hdr_va, hdr_pa, &hdr_buf, true, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
        assert!(slack_cnt.load(Ordering::Relaxed) >= 1);

        // Patch umin x8, x8, x19 at code_va + 40 (word 10): same page serves caller + slack, deduplicated to 1 op.
        let pc = code_va + 40;
        let ops1 = st.try_patch_task_site(task1, pc, 0x9ad3_6d08, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
        assert_eq!(ops1.len, 1);
        let sh_off = ops1.ops[0].offset;
        assert_eq!(ops1.ops[0].va, tail_va);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);

        // Guest RAM stays untouched; shadow word holds unconditional B #imm26 landing in the promoted slack slot.
        assert_eq!(page1.0[10], 0x9ad3_6d08);
        let b_word = sh.word(sh_off, 10);
        assert_eq!(b_word & 0xfc00_0000, 0x1400_0000);
        let expected_stub_va = tail_va + 0xc10;
        assert_eq!(b_word, xnuhost_abi::stub::enc_b_pc(pc, expected_stub_va).unwrap());

        // Trampoline words starting at 0xc10 (word 772) live strictly in shadow and end with B (pc+4).
        let stub_start = 0xc10 / 4;
        assert_eq!(page1.0[stub_start], 0);
        let saved_stub_word = sh.word(sh_off, stub_start);
        assert_ne!(saved_stub_word, 0);

        // Patch a second CSSC instruction on the same shadowed page (word 20): shadow validation succeeds without
        // colliding with word 10's caller patch, and guest RAM word 20 stays untouched.
        let ops2 =
            st.try_patch_task_site(task1, code_va + 80, 0x1ac2_6020, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
        assert_eq!(ops2.len, 1);
        assert_eq!(ops2.ops[0].offset, sh_off);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);
        assert_eq!(page1.0[20], 0x1ac2_6020);
        let b_word2 = sh.word(sh_off, 20);
        assert_eq!(b_word2 & 0xfc00_0000, 0x1400_0000);

        // Eviction/reload with matching orig_fp and prot=RX returns the already-patched shadow page; writable prot or
        // mismatched guest orig_fp returns None cleanly.
        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;
        let rwx = rx | xnuhost_abi::XH_PROT_WRITE;
        let verify_fp = |res: Option<(u64, u64)>, pa: u64| {
            res.and_then(|(off, fp)| (page_fingerprint_guest_ro(pa) == fp).then_some(off))
        };
        // SAFETY: `page1` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let p1_bytes_reloaded: &[u8] = unsafe { std::slice::from_raw_parts(page1_pa as *const u8, 4096) };
        assert_eq!(
            verify_fp(
                st.on_task_page_mapped_ex(
                    task1,
                    tail_va,
                    page1_pa,
                    p1_bytes_reloaded,
                    true,
                    rx,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                ),
                page1_pa,
            ),
            Some(sh_off)
        );
        assert_eq!(
            verify_fp(
                st.on_task_page_mapped_ex(
                    task1,
                    tail_va,
                    page1_pa,
                    p1_bytes_reloaded,
                    true,
                    rwx,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                ),
                page1_pa,
            ),
            None
        );
        let saved_prefix = page1.0[0];
        page1.0[0] = 0xaa00_03e0;
        // SAFETY: `page1` is alive for this test.
        let p1_bytes_bad: &[u8] = unsafe { std::slice::from_raw_parts(page1_pa as *const u8, 4096) };
        assert_eq!(
            verify_fp(
                st.on_task_page_mapped_ex(
                    task1,
                    tail_va,
                    page1_pa,
                    p1_bytes_bad,
                    true,
                    rx,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                ),
                page1_pa,
            ),
            None
        );
        page1.0[0] = saved_prefix;
        assert_eq!(page1.0[0], saved_prefix);
        // SAFETY: `page1` is alive for this test.
        let p1_bytes_restored: &[u8] = unsafe { std::slice::from_raw_parts(page1_pa as *const u8, 4096) };
        assert_eq!(
            verify_fp(
                st.on_task_page_mapped_ex(
                    task1,
                    tail_va,
                    page1_pa,
                    p1_bytes_restored,
                    true,
                    rx,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                ),
                page1_pa,
            ),
            Some(sh_off)
        );
        assert_eq!(sh.word(sh_off, 10), b_word);
        assert_eq!(sh.word(sh_off, 20), b_word2);
        assert_eq!(sh.word(sh_off, stub_start), saved_stub_word);
    }

    #[test]
    fn v95_user_cssc_multi_slide_shared_pages_produce_identical_offsets_and_reject_inconsistent_task() {
        let (task1, task2, task3, task_bad) = (10u64, 11u64, 12u64, 13u64);
        let slide1 = 0x0800_0000u64;
        let slide2 = 0x0a43_c000u64; // +36.2 MiB overlap slide (reproduces Fold4 Slide #2)
        let slide3 = 0x2_4000_0000u64; // high >= 0x3c0000000 slide

        let dsc_base_unslid = 0x1_8000_0000u64;
        let dylib_unslid = 0x1_8020_0000u64;
        let dylib2_unslid = 0x1_8100_0000u64;
        let fips_unslid = 0x1_9000_0000u64;

        // 1. Parse dyld_v1 cache header (PROT_READ only) to verify slide detection before any RX map.
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);
        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes()); // mappingOffset
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // mappingCount
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());
        assert_eq!(parse_dyld_cache_header_info(&dsc_hdr).map(|i| i.unslid_base), Some(dsc_base_unslid));

        let hdr1_buf =
            build_test_dsc_dylib_hdr(dylib_unslid, 0x2000, dylib_unslid + 0xc0, 0x1b40, 0x8000_0000, 6, false);
        let hdr2_buf =
            build_test_dsc_dylib_hdr(dylib2_unslid, 0x2000, dylib2_unslid + 0xc0, 0x1b40, 0x8000_0000, 6, false);
        let fips_hdr_buf =
            build_test_dsc_dylib_hdr(fips_unslid, 0x2000, fips_unslid + 0x1000, 0x1000, 0x8000_0000, 6, true);

        let mut page1 = AlignedPage([0u32; 1024]);
        page1.0[0] = 0xd503_201f;
        page1.0[10] = 0x9ad3_6d08; // umin x8, x8, x19
        page1.0[11] = 0xd65f_03c0;

        let mut fips_code = AlignedPage([0u32; 1024]);
        fips_code.0[4] = 0x9ad3_6d08;

        let bogus_pa = AlignedPage([0u32; 1024]);

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let hdr1_pa = hdr1_buf.as_ptr() as u64;
        let hdr2_pa = hdr2_buf.as_ptr() as u64;
        let fips_hdr_pa = fips_hdr_buf.as_ptr() as u64;
        let page1_pa = page1.0.as_ptr() as u64;
        let fips_code_pa = fips_code.0.as_ptr() as u64;
        let bogus_raw_pa = bogus_pa.0.as_ptr() as u64;
        let is_valid =
            |pa: u64| [dsc_pa, hdr1_pa, hdr2_pa, fips_hdr_pa, page1_pa, fips_code_pa, bogus_raw_pa].contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.on_task_page_mapped(
            task1,
            dsc_base_unslid + slide1,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.task_slides.get(&task1), Some(&TaskSlide::Known(slide1)));
        assert!(!st.exec_pages.contains_key(&dsc_base_unslid));

        // Task 1 maps dylib header read-only (exec_map = false) -> candidates registered; page 1 RX promotes slack!
        st.on_task_page_mapped(
            task1,
            dylib_unslid + slide1,
            hdr1_pa,
            &hdr1_buf,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        // SAFETY: `page1` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(page1_pa as *const u8, 4096) };
        st.on_task_page_mapped(
            task1,
            dylib_unslid + 0x1000 + slide1,
            page1_pa,
            p1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);

        // Task 2 and Task 3 map the same physical DSC pages at overlapping (+36.2 MiB) and high (>=0x3c0000000) slides.
        st.on_task_page_mapped(
            task2,
            dylib_unslid + slide2,
            hdr1_pa,
            &hdr1_buf,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task2,
            dylib_unslid + 0x1000 + slide2,
            page1_pa,
            p1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task3,
            dsc_base_unslid + slide3,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task3,
            dylib_unslid + 0x1000 + slide3,
            page1_pa,
            p1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );

        // Patching from Task 2 (slide2) writes into shadow while guest RAM stays untouched, producing the exact same
        // B displacement for all 3 slides.
        let pc_unslid = dylib_unslid + 0x1000 + 40;
        let stub_unslid = dylib_unslid + 0x1000 + 0xc10;
        let ops2 = st.try_patch_task_site(
            task2,
            pc_unslid + slide2,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops2.len, 1);
        let p1_sh_off = ops2.ops[0].offset;
        assert_eq!(ops2.ops[0].va, dylib_unslid + 0x1000 + slide2);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(page1.0[10], 0x9ad3_6d08);

        let b_word = sh.word(p1_sh_off, 10);
        let b1 = xnuhost_abi::stub::enc_b_pc(pc_unslid + slide1, stub_unslid + slide1).unwrap();
        let b2 = xnuhost_abi::stub::enc_b_pc(pc_unslid + slide2, stub_unslid + slide2).unwrap();
        let b3 = xnuhost_abi::stub::enc_b_pc(pc_unslid + slide3, stub_unslid + slide3).unwrap();
        assert_eq!(b_word, b1);
        assert_eq!(b_word, b2);
        assert_eq!(b_word, b3);

        // Task 1 and Task 3 trapping on the already-patched site reuse the shared shadow slot without double-patching.
        let ops1 = st.try_patch_task_site(
            task1,
            pc_unslid + slide1,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops1.len, 1);
        assert_eq!(
            ops1.ops[0],
            ShadowPatchOp { va: dylib_unslid + 0x1000 + slide1, offset: p1_sh_off, size: 4096, band_idx: None }
        );
        let ops3 = st.try_patch_task_site(
            task3,
            pc_unslid + slide3,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops3.len, 1);
        assert_eq!(
            ops3.ops[0],
            ShadowPatchOp { va: dylib_unslid + 0x1000 + slide3, offset: p1_sh_off, size: 4096, band_idx: None }
        );
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);

        // FIPS protection discovered on Task 1 protects Task 2 (even without Task 2 mapping the FIPS header) & Task 3.
        st.on_task_page_mapped(
            task1,
            fips_unslid + slide1,
            fips_hdr_pa,
            &fips_hdr_buf,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        // SAFETY: `fips_code` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let fips_bytes: &[u8] = unsafe { std::slice::from_raw_parts(fips_code_pa as *const u8, 4096) };
        st.on_task_page_mapped(
            task1,
            fips_unslid + 0x1000 + slide1,
            fips_code_pa,
            fips_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        let fips_pc_unslid = fips_unslid + 0x1000 + 16;
        let fips_ops = st.try_patch_task_site(
            task2,
            fips_pc_unslid + slide2,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(fips_ops.len, 0);
        assert_eq!(fips_code.0[4], 0x9ad3_6d08);

        // Inconsistent slide task becomes TaskSlide::Inconsistent and cannot patch or overwrite exec_pages.
        st.on_task_page_mapped(
            task_bad,
            dylib_unslid + slide1,
            hdr1_pa,
            &hdr1_buf,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task_bad,
            dylib2_unslid + slide2,
            hdr2_pa,
            &hdr2_buf,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.task_slides.get(&task_bad), Some(&TaskSlide::Inconsistent));
        // SAFETY: `bogus_pa` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let bogus_bytes: &[u8] = unsafe { std::slice::from_raw_parts(bogus_raw_pa as *const u8, 4096) };
        st.on_task_page_mapped(
            task_bad,
            dylib_unslid + 0x1000 + slide1,
            bogus_raw_pa,
            bogus_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.exec_pages.get(&(dylib_unslid + 0x1000)), Some(&page1_pa));

        // Verify forget_task drops recycled task handle state cleanly from V95_USER_CSSC.
        let scratch_handle = u64::MAX - 1;
        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            g.task_slides.insert(scratch_handle, TaskSlide::Known(0x0400_0000));
        }
        forget_task(scratch_handle);
        assert!(!v95_user_cssc_state()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .task_slides
            .contains_key(&scratch_handle));
    }

    #[test]
    fn v95_user_cssc_pa_to_unslid_slide_learning_and_one_word_pauth_cpa_patch() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let (task1, task2) = (21u64, 22u64);
        let (slide1, slide2) = (0x0818_0000u64, 0x024e_4000u64);
        let dsc_base_unslid = 0x1_8000_0000u64;
        let code_unslid = 0x1_80ae_b000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        let mut code_page = AlignedPage([0xd503_201fu32; 1024]);
        code_page.0[41] = 0x5520_0e3f; // retabsppc #0x71
        code_page.0[42] = 0x9a0a_2109; // addpt x9, x8, x10

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == dsc_pa || pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        // Task 1 establishes slide1 and maps the code page RX, populating pa_to_unslid[code_pa] -> code_unslid.
        st.on_task_page_mapped(
            task1,
            dsc_base_unslid + slide1,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        // SAFETY: `code_page` is a 4096-byte aligned `[u32; 1024]` array alive for this test.
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };
        st.on_task_page_mapped(
            task1,
            code_unslid + slide1,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.pa_to_unslid.get(&code_pa), Some(&code_unslid));

        // Task 2 NEVER maps any header page; mapping the same shared physical page at slide2 learns slide2 via pa_to_unslid.
        st.on_task_page_mapped(
            task2,
            code_unslid + slide2,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.task_slides.get(&task2), Some(&TaskSlide::Known(slide2)));

        // Both PAuth_LR (retabsppc) and CPA (addpt) patch into shadow with zero slack consumed and guest RAM untouched.
        let ops_pauth = st.try_patch_task_site(
            task2,
            code_unslid + slide2 + 41 * 4,
            0x5520_0e3f,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops_pauth.len, 1);
        let ops_cpa = st.try_patch_task_site(
            task2,
            code_unslid + slide2 + 42 * 4,
            0x9a0a_2109,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops_cpa.len, 1);
        assert_eq!(ops_cpa.ops[0], ops_pauth.ops[0]);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 0);
        assert_eq!(code_page.0[41], 0x5520_0e3f);
        assert_eq!(code_page.0[42], 0x9a0a_2109);
        assert_eq!(sh.word(ops_pauth.ops[0].offset, 41), 0xd65f_03c0); // RET in shadow
        assert_eq!(sh.word(ops_pauth.ops[0].offset, 42), 0x8b0a_0109); // ADD x9, x8, x10 in shadow
    }

    #[test]
    fn v95_user_cssc_handles_dyld_v1arm64ex1_sibling_patching_and_retrap_replay() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 41u64;
        let slide = 0x0647_8000u64;
        let subcache_unslid = 0x2_0400_0000u64;
        let tail_unslid = 0x2_0401_0000u64;
        let code_unslid = 0x2_0402_0000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1arm64ex1\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&subcache_unslid.to_le_bytes());
        assert_eq!(parse_dyld_cache_header_info(&dsc_hdr).map(|i| i.unslid_base), Some(subcache_unslid));

        // Proven code tail page for trampoline allocation.
        let mut tail_page = AlignedPage([0u32; 1024]);
        for slot in &mut tail_page.0[..16] {
            *slot = 0x9100_4020;
        }
        tail_page.0[0] = 0xdac1_a7fe; // pacibsppc
        tail_page.0[1] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
        tail_page.0[16] = 0xd65f_03c0; // RET

        // Proven code page holding two CSSC instructions (primary site + 1-word CSSC sibling).
        let mut code_page = AlignedPage([0x9100_4020u32; 1024]);
        code_page.0[0] = 0xdac1_a7fe; // pacibsppc
        code_page.0[1] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
        code_page.0[20] = 0xdac0_1909; // ctz x9, x8
        code_page.0[80] = 0x1ac8_653f; // smin wzr, w9, w8 (1-word CSSC NOP sibling)

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let tail_pa = tail_page.0.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == dsc_pa || pa == tail_pa || pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        // SAFETY: `tail_pa` and `code_pa` point to valid 4 KiB test page buffers.
        let tail_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail_pa as *const u8, 4096) };
        // SAFETY: `code_pa` points to a valid 4 KiB test page buffer.
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.on_task_page_mapped(
            task,
            subcache_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.task_slides.get(&task), Some(&TaskSlide::Known(slide)));

        st.on_task_page_mapped(
            task,
            tail_unslid + slide,
            tail_pa,
            tail_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            code_unslid + slide,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);

        // Patching word 20 proactively patches sibling CSSC word 80 on the caller shadow page; guest RAM stays clean.
        let ops = st.try_patch_task_site(
            task,
            code_unslid + slide + 20 * 4,
            0xdac0_1909,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops.len, 2);
        assert_eq!(ops.ops[0].va, tail_unslid + slide);
        assert_eq!(ops.ops[1].va, code_unslid + slide);
        let tail_sh_off = ops.ops[0].offset;
        let code_sh_off = ops.ops[1].offset;
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);
        assert_eq!(code_page.0[20], 0xdac0_1909);
        assert_eq!(code_page.0[80], 0x1ac8_653f);
        assert!(tail_page.0[17..].iter().all(|&w| w == 0));
        let b20 = sh.word(code_sh_off, 20);
        let b80 = sh.word(code_sh_off, 80);
        assert_eq!(b20 & 0xfc00_0000, 0x1400_0000);
        assert_eq!(b80, 0xd503_201f);
        assert_ne!(sh.word(tail_sh_off, 96 / 4), 0);

        // Second-task / retrap lookup for patched pc emits [slot, caller] shadow ops without re-patching.
        let retrap_ops = st.try_patch_task_site(
            task,
            code_unslid + slide + 20 * 4,
            0xdac0_1909,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(retrap_ops.len, 2);
        assert_eq!(
            retrap_ops.ops[0],
            ShadowPatchOp { va: tail_unslid + slide, offset: tail_sh_off, size: 4096, band_idx: None }
        );
        assert_eq!(
            retrap_ops.ops[1],
            ShadowPatchOp { va: code_unslid + slide, offset: code_sh_off, size: 4096, band_idx: None }
        );
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn v95_user_cssc_harvests_reserve_tail_pages_and_prunes_exhausted_slots() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 51u64;
        let slide = 0x0500_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let tail1_unslid = 0x1_9000_0000u64;
        let code2_unslid = 0x1_9000_8000u64;
        let tail2_unslid = 0x1_9001_0000u64;
        let tail3_unslid = 0x1_9002_0000u64;
        let full_unslid = 0x1_9003_0000u64;
        let code_unslid = 0x1_9004_0000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        // tail1 has exactly 128 bytes of usable trailing slack (3968..4096) after RET at word 987.
        let mut tail1 = AlignedPage([0u32; 1024]);
        tail1.0[..987].fill(0x9100_4020);
        tail1.0[0] = 0xdac1_a7fe; // pacibsppc
        tail1.0[987] = 0xd65f_03c0; // RET

        // tail2 and tail3 have large trailing slack after BRK #0xc471 and B #imm26.
        let mut tail2 = AlignedPage([0u32; 1024]);
        tail2.0[..16].fill(0x9100_4020);
        tail2.0[0] = 0xdac1_a7fe;
        tail2.0[16] = 0xd438_8e20; // BRK #0xc471

        let mut tail3 = AlignedPage([0u32; 1024]);
        tail3.0[..16].fill(0x9100_4020);
        tail3.0[0] = 0xdac1_a7fe;
        tail3.0[16] = 0x1400_0010; // B #imm26

        // Full code page fails the 2-read fast filter (words[1023] != 0) and is never added to reserve_tail_pages.
        let full_page = AlignedPage([0xd503_201fu32; 1024]);

        let mut code_page = AlignedPage([0xd503_201fu32; 1024]);
        code_page.0[10] = 0x9ad3_6d08; // umin x8, x8, x19 (36 B stub)
        code_page.0[20] = 0x5ac0_2020; // abs w0, w1 (40 B stub)
        code_page.0[30] = 0x1acb_6549; // smin w9, w10, w11 (36 B stub)
        code_page.0[40] = 0x5ac0_1820; // ctz w0, w1 (12 B stub -> 124 B used, leaves 4 B < V95_SLACK_MIN_FREE)
        code_page.0[50] = 0xdac0_1820; // ctz x0, x1 (harvests reserve pages)
        code_page.0[60] = 0x9ad3_6d08; // umin x8, x8, x19 (verifies shadowed slack survives guest corruption)

        let mut code2_page = AlignedPage([0xd503_201fu32; 1024]);
        code2_page.0[10] = 0x5ac0_1820; // ctz w0, w1 (closer to tail2; tests unshadowed dead slot pruning)

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let tail1_pa = tail1.0.as_ptr() as u64;
        let tail2_pa = tail2.0.as_ptr() as u64;
        let tail3_pa = tail3.0.as_ptr() as u64;
        let full_pa = full_page.0.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        let code2_pa = code2_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| [dsc_pa, tail1_pa, tail2_pa, tail3_pa, full_pa, code_pa, code2_pa].contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        // SAFETY: each `AlignedPage` is a 4096-byte `[u32; 1024]` array alive for the duration of this test.
        let tail1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail1_pa as *const u8, 4096) };
        // SAFETY: see above (`tail2`).
        let tail2_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail2_pa as *const u8, 4096) };
        // SAFETY: see above (`tail3`).
        let tail3_bytes: &[u8] = unsafe { std::slice::from_raw_parts(tail3_pa as *const u8, 4096) };
        // SAFETY: see above (`full_page`).
        let full_bytes: &[u8] = unsafe { std::slice::from_raw_parts(full_pa as *const u8, 4096) };
        // SAFETY: see above (`code_page`).
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };
        // SAFETY: see above (`code2_page`).
        let code2_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code2_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            tail1_unslid + slide,
            tail1_pa,
            tail1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(st.active_slack.len(), 1);
        assert!(st.reserve_tail_pages.is_empty());

        // tail2 and tail3 see >= 128 B nearby on tail1, so they defer into reserve_tail_pages without full 4 KiB read.
        for (u_va, pa, bytes) in [
            (tail2_unslid, tail2_pa, tail2_bytes),
            (tail3_unslid, tail3_pa, tail3_bytes),
            (full_unslid, full_pa, full_bytes),
            (code_unslid, code_pa, code_bytes),
        ] {
            st.on_task_page_mapped(
                task,
                u_va + slide,
                pa,
                bytes,
                true,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
        }
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);
        assert!(st.reserve_tail_pages.contains(&tail2_unslid));
        assert!(st.reserve_tail_pages.contains(&tail3_unslid));
        assert!(!st.reserve_tail_pages.contains(&full_unslid));

        // Exhaust tail1's 128 B slot across 4 patches into shadow (124 B used -> 4 B left < V95_SLACK_MIN_FREE).
        let mut tail1_sh_off = 0u64;
        let mut code_sh_off = 0u64;
        for (widx, insn) in [(10u64, 0x9ad3_6d08u32), (20, 0x5ac0_2020), (30, 0x1acb_6549), (40, 0x5ac0_1820)] {
            let ops = st.try_patch_task_site(
                task,
                code_unslid + slide + widx * 4,
                insn,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            assert_eq!(ops.len, 2);
            tail1_sh_off = ops.ops[0].offset;
            code_sh_off = ops.ops[1].offset;
        }
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 4);
        assert!(st.active_slack.is_empty(), "exhausted slot must be pruned from active_slack");
        assert!(st.slack_prefix_fps.contains_key(&tail1_unslid));
        assert_eq!(code_page.0[10], 0x9ad3_6d08);
        assert_eq!(tail1.0[3968 / 4], 0);
        let b10 = sh.word(code_sh_off, 10);
        assert_eq!(b10 & 0xfc00_0000, 0x1400_0000);
        assert_ne!(sh.word(tail1_sh_off, 3968 / 4), 0);

        // Even after tail1 was pruned from active_slack, clean guest reloads still resolve tail1 & code shadow pages.
        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;
        assert_eq!(
            st.on_task_page_mapped_ex(
                task,
                tail1_unslid + slide,
                tail1_pa,
                tail1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .map(|(off, _)| off),
            Some(tail1_sh_off)
        );
        assert_eq!(
            st.on_task_page_mapped_ex(
                task,
                code_unslid + slide,
                code_pa,
                code_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .map(|(off, _)| off),
            Some(code_sh_off)
        );

        // Next patch finds active_slack empty, harvests reserve_tail_pages on demand, and patches word 50 into shadow.
        let ops50 = st.try_patch_task_site(
            task,
            code_unslid + slide + 50 * 4,
            0xdac0_1820,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops50.len, 2);
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 3);
        assert!(st.reserve_tail_pages.is_empty());
        assert_eq!(sh.word(code_sh_off, 50) & 0xfc00_0000, 0x1400_0000);
        let first_harvested = ops50.ops[0].va;
        assert_eq!(first_harvested, tail3_unslid + slide);

        // Once `tail3` (closer to `code`) is shadowed, corrupting its guest RAM copy must NOT kill the
        // shadow-backed active slot (`validate_slack_idx` validates against shadow_host_va).
        let surv_w = (st.active_slack.iter().find(|s| s.unslid_va == tail3_unslid).unwrap().cur_off / 4) as usize;
        // SAFETY: page is alive on stack; simulates XNU eviction/zeroing of guest slack page after shadowing.
        unsafe { std::ptr::write_volatile(tail3.0.as_mut_ptr().add(surv_w), 0xdead_beef) };
        assert!(st.active_slack.iter().any(|s| s.unslid_va == tail3_unslid));
        let ops60 = st.try_patch_task_site(
            task,
            code_unslid + slide + 60 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops60.len, 2);
        assert_eq!(ops60.ops[0].va, tail3_unslid + slide);
        assert_eq!(sh.word(code_sh_off, 60) & 0xfc00_0000, 0x1400_0000);

        // Now corrupt unshadowed `tail2`'s next free word and patch `code2` (closest to `tail2`):
        // pick_slack_slot visits `tail2` first, prunes it as dead, and falls back to shadowed `tail3`.
        st.on_task_page_mapped(
            task,
            code2_unslid + slide,
            code2_pa,
            code2_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        let victim_cur_w = (st.active_slack.iter().find(|s| s.unslid_va == tail2_unslid).unwrap().cur_off / 4) as usize;
        // SAFETY: page is alive on stack for duration of test and `victim_cur_w < 1024`.
        unsafe { std::ptr::write_volatile(tail2.0.as_mut_ptr().add(victim_cur_w), 0xdead_beef) };
        let ops_c2 = st.try_patch_task_site(
            task,
            code2_unslid + slide + 10 * 4,
            0x5ac0_1820,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops_c2.len, 2);
        assert_eq!(ops_c2.ops[0].va, tail3_unslid + slide);
        assert!(st.active_slack.iter().all(|s| s.unslid_va != tail2_unslid));
        assert!(st.active_slack.iter().any(|s| s.unslid_va == tail3_unslid));
    }

    #[allow(clippy::too_many_arguments)]
    fn build_test_standalone_exec_hdr(
        seg_vmaddr: u64,
        seg_vmsize: u64,
        sizeofcmds: u32,
        sect_addr: u64,
        sect_size: u64,
        flags: u32,
        filetype: u32,
        with_fips: bool,
    ) -> [u8; 4096] {
        let mut page = [0u8; 4096];
        let nsects = if with_fips { 2usize } else { 1usize };
        let text_cmdsize = 72u32 + (nsects as u32) * 80;
        let min_cmds = 72u32 + text_cmdsize;
        let ncmds = if sizeofcmds > min_cmds { 3u32 } else { 2u32 };

        page[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        page[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        page[8..12].copy_from_slice(&0x8000_0002u32.to_le_bytes());
        page[12..16].copy_from_slice(&filetype.to_le_bytes());
        page[16..20].copy_from_slice(&ncmds.to_le_bytes());
        page[20..24].copy_from_slice(&sizeofcmds.max(min_cmds).to_le_bytes());
        page[24..28].copy_from_slice(&flags.to_le_bytes());

        // LC_SEGMENT_64 __PAGEZERO
        let pz = 32usize;
        page[pz..pz + 4].copy_from_slice(&0x19u32.to_le_bytes());
        page[pz + 4..pz + 8].copy_from_slice(&72u32.to_le_bytes());
        page[pz + 8..pz + 18].copy_from_slice(b"__PAGEZERO");
        page[pz + 32..pz + 40].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());

        // LC_SEGMENT_64 __TEXT
        let seg = pz + 72;
        page[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes());
        page[seg + 4..seg + 8].copy_from_slice(&text_cmdsize.to_le_bytes());
        page[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
        page[seg + 24..seg + 32].copy_from_slice(&seg_vmaddr.to_le_bytes());
        page[seg + 32..seg + 40].copy_from_slice(&seg_vmsize.to_le_bytes());
        page[seg + 64..seg + 68].copy_from_slice(&(nsects as u32).to_le_bytes());

        let s0 = seg + 72;
        page[s0..s0 + 6].copy_from_slice(b"__text");
        page[s0 + 16..s0 + 22].copy_from_slice(b"__TEXT");
        page[s0 + 32..s0 + 40].copy_from_slice(&sect_addr.to_le_bytes());
        page[s0 + 40..s0 + 48].copy_from_slice(&sect_size.to_le_bytes());

        if with_fips {
            let s1 = s0 + 80;
            page[s1..s1 + 12].copy_from_slice(b"__fips_hmacs");
            page[s1 + 16..s1 + 22].copy_from_slice(b"__TEXT");
            page[s1 + 32..s1 + 40].copy_from_slice(&(sect_addr + sect_size).to_le_bytes());
            page[s1 + 40..s1 + 48].copy_from_slice(&32u64.to_le_bytes());
        }
        if ncmds == 3 {
            let cmd2 = 32usize + min_cmds as usize;
            page[cmd2..cmd2 + 4].copy_from_slice(&0x0cu32.to_le_bytes()); // LC_LOAD_DYLIB
            page[cmd2 + 4..cmd2 + 8].copy_from_slice(&(sizeofcmds - min_cmds).to_le_bytes());
        }
        page
    }

    #[test]
    fn v95_user_cssc_patches_standalone_exec_past_signed_header_only() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct StandaloneTestReset {
            pauth_lr: bool,
            cpa: bool,
            cssc: bool,
            guest_seen: bool,
            shadow_before: u64,
            pool_stubs_before: u64,
            user_pages_before: u64,
            user_words_before: u64,
            scratch: u64,
        }
        impl Drop for StandaloneTestReset {
            fn drop(&mut self) {
                set_v95_host_features(self.pauth_lr, self.cpa, self.cssc);
                V95_GUEST_SEEN.store(self.guest_seen, Ordering::Release);
                V95_USER_CSSC_SHADOW_PAGES.store(self.shadow_before, Ordering::Relaxed);
                V95_USER_CSSC_POOL_STUBS.store(self.pool_stubs_before, Ordering::Relaxed);
                V95_USER_PAGES.store(self.user_pages_before, Ordering::Relaxed);
                V95_USER_WORDS.store(self.user_words_before, Ordering::Relaxed);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                forget_task_cssc(&mut g, self.scratch);
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = u64::MAX - 2;
        let _reset = StandaloneTestReset {
            pauth_lr: v95_host_has_pauth_lr(),
            cpa: v95_host_has_cpa(),
            cssc: v95_host_has_cssc(),
            guest_seen: v95_guest_seen(),
            shadow_before: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
            pool_stubs_before: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
            user_pages_before: V95_USER_PAGES.load(Ordering::Relaxed),
            user_words_before: V95_USER_WORDS.load(Ordering::Relaxed),
            scratch,
        };
        set_v95_host_features(false, false, false);

        let seg_vmaddr = 0x1_0000_0000u64;
        let hdr_va = 0x1_0400_0000u64;
        // sizeofcmds = 4416 -> header_end_off = 0x1160 (word 88 on page 1), safe_off = 0x2000.
        let hdr = build_test_standalone_exec_hdr(seg_vmaddr, 0x4000, 4416, seg_vmaddr + 0x1190, 0x2070, 0, 2, false);
        assert_eq!(parse_standalone_exec_header(&hdr), Some((0x1160, 0x2000, 0x4000, vec![(0x3000, 0x210, 0x1000)])));

        // Reject MH_DYLIB_IN_CACHE and __fips_hmacs images.
        let dsc_flag_hdr = build_test_standalone_exec_hdr(
            seg_vmaddr,
            0x4000,
            4416,
            seg_vmaddr + 0x1190,
            0x2070,
            0x8000_0000,
            6,
            false,
        );
        assert_eq!(parse_standalone_exec_header(&dsc_flag_hdr), None);
        let fips_hdr =
            build_test_standalone_exec_hdr(seg_vmaddr, 0x4000, 4416, seg_vmaddr + 0x1190, 0x2070, 0, 2, true);
        assert_eq!(parse_standalone_exec_header(&fips_hdr), None);

        let task = 61u64;
        // Page 1 (< safe_off = 0x2000): words 0..88 hold remaining load commands (must never be patched),
        // while words >= 88 hold __text PAuth_LR + CSSC words that MUST be shadow-patched without touching guest RAM.
        let mut page1 = AlignedPage([0u32; 1024]);
        page1.0[..980].fill(0x9100_4020);
        page1.0[8] = 0x9ad3_6d08; // inside 0..32+sizeofcmds (word 8 < 88)
        page1.0[10] = 0xdac1_a7fe; // pacibsppc inside 0..32+sizeofcmds (must stay verbatim in shadow)
        page1.0[90] = 0xdac1_a7fe; // pacibsppc past 32+sizeofcmds -> NOP in shadow
        page1.0[95] = 0x9ad3_6d08; // umin x8, x8, x19 -> B __PAGEZERO tramp in shadow
        page1.0[98] = 0x5520_011f; // retabsppc #8 (distance 8 from word 90) -> RET in shadow
        page1.0[980] = 0xd65f_03c0;

        // Page 2 (0x2000 >= safe_off) is proven code with a 1-word CSSC (Rd == xzr) and two trampoline CSSC words.
        let mut page2 = AlignedPage([0x9100_4020u32; 1024]);
        page2.0[0] = 0xdac1_a7fe;
        page2.0[1] = 0xa9bf_7bfd;
        page2.0[10] = 0x9ad3_6d1f; // umin xzr, x8, x19 -> NOP
        page2.0[20] = 0x9ad3_6d08; // umin x8, x8, x19 -> B stub
        page2.0[40] = 0x1ac2_6020; // smax w0, w1, w2 -> sibling B stub

        // Page 3 (0x3000) holds __text prefix (0..0x200) and candidate slack (0x210..0x1000).
        let mut page3 = AlignedPage([0u32; 1024]);
        page3.0[..128].fill(0x9100_4020);

        // Small 1-page header binary (sizeofcmds = 512 -> header_end_off = 0x220 = word 136, safe_off = 0x1000)
        // to test page 0 past 32+sizeofcmds shadow patching (bulk PAuth_LR/CPA + CSSC via __PAGEZERO tramp).
        let hdr_small_raw =
            build_test_standalone_exec_hdr(seg_vmaddr, 0x2000, 512, seg_vmaddr + 0x220, 0x1000, 0, 2, false);
        let mut hdr_small = AlignedPage([0u32; 1024]);
        for (i, chunk) in hdr_small_raw.chunks_exact(4).enumerate() {
            hdr_small.0[i] = u32::from_le_bytes(chunk.try_into().unwrap());
        }
        hdr_small.0[70] = 0xdac1_a7fe; // inside load-command padding (< 0x220)
        hdr_small.0[72] = 0x9ad3_6d08; // inside load-command padding (< 0x220)
        hdr_small.0[136..].fill(0x9100_4020);
        hdr_small.0[140] = 0xdac1_a7fe; // pacibsppc past 32+sizeofcmds -> NOP in shadow
        hdr_small.0[144] = 0x9a08_2f1a; // addpt x26, x24, x8, lsl #3 -> ADD in shadow
        hdr_small.0[145] = 0x9ad3_6d08; // umin x8, x8, x19 -> B __PAGEZERO tramp
        hdr_small.0[148] = 0x5520_011f; // retabsppc #8 (distance 8 from 140) -> RET in shadow
        let hdr_small_orig = hdr_small.0;
        let hdr_small_va = 0x1_0500_0000u64;

        let hdr_pa = hdr.as_ptr() as u64;
        let p1_pa = page1.0.as_ptr() as u64;
        let p2_pa = page2.0.as_ptr() as u64;
        let p3_pa = page3.0.as_ptr() as u64;
        let hdr_small_pa = hdr_small.0.as_ptr() as u64;
        let is_valid = |pa: u64| [hdr_pa, p1_pa, p2_pa, p3_pa, hdr_small_pa].contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        // SAFETY: `page1`, `page2`, `page3`, `hdr_small` are 4096-byte `[u32; 1024]` arrays alive across this test.
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p1_pa as *const u8, 4096) };
        // SAFETY: see above (`page2`).
        let p2_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p2_pa as *const u8, 4096) };
        // SAFETY: see above (`page3`).
        let p3_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p3_pa as *const u8, 4096) };
        // SAFETY: see above (`hdr_small`).
        let hdr_small_bytes: &[u8] = unsafe { std::slice::from_raw_parts(hdr_small_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(16, 0x2000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.on_task_page_mapped(task, hdr_va, hdr_pa, &hdr, false, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
        st.on_task_page_mapped(
            task,
            hdr_va + 0x1000,
            p1_pa,
            p1_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            hdr_va + 0x2000,
            p2_pa,
            p2_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            hdr_va + 0x3000,
            p3_pa,
            p3_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        // Only page 3 (>= safe_lo) promoted slack; page 1 (< safe_lo) must never promote trailing-zero slack.
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);

        // Bytes inside 0..32+sizeofcmds on page 0 and page 1 (< code_lo) must never be shadow-patched.
        assert_eq!(
            st.try_patch_task_site(
                task,
                hdr_va + 0x900,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .len,
            0
        );
        assert_eq!(
            st.try_patch_task_site(
                task,
                hdr_va + 0x1000 + 8 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .len,
            0
        );
        assert_eq!(page1.0[8], 0x9ad3_6d08);

        // Page 1 past 32+sizeofcmds (< safe_lo) IS shadow-patched via __PAGEZERO trampoline + bulk text_fixup_v95,
        // leaving guest RAM 100% untouched and preserving 0..32+sizeofcmds in the shadow page too.
        let p1_ops = st.try_patch_task_site(
            task,
            hdr_va + 0x1000 + 95 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(p1_ops.len, 2);
        assert!((STANDALONE_TRAMP_LO..STANDALONE_TRAMP_HI).contains(&p1_ops.ops[0].va));
        assert_eq!(p1_ops.ops[0].va, 0x0000_ffff_f000);
        assert_eq!(p1_ops.ops[1].va, hdr_va + 0x1000);
        let tramp_off = p1_ops.ops[0].offset;
        let p1_sh_off = p1_ops.ops[1].offset;
        let p1_cursor = st.task_tramp_pages.get(&task).unwrap()[0].cursor;
        assert_eq!(page1.0[8], 0x9ad3_6d08);
        assert_eq!(page1.0[10], 0xdac1_a7fe);
        assert_eq!(page1.0[90], 0xdac1_a7fe);
        assert_eq!(page1.0[95], 0x9ad3_6d08);
        assert_eq!(page1.0[98], 0x5520_011f);
        assert_eq!(sh.word(p1_sh_off, 8), 0x9ad3_6d08);
        assert_eq!(sh.word(p1_sh_off, 10), 0xdac1_a7fe);
        assert_eq!(sh.word(p1_sh_off, 90), 0xd503_201f); // bulk PAuth_LR NOP
        assert_eq!(sh.word(p1_sh_off, 98), 0xd65f_03c0); // bulk PAuth_LR RET
        assert_eq!(
            sh.word(p1_sh_off, 95),
            xnuhost_abi::stub::enc_b_pc(hdr_va + 0x1000 + 95 * 4, 0x0000_ffff_f000 + u64::from(p1_cursor)).unwrap()
        );
        assert_ne!(sh.word(tramp_off, (p1_cursor / 4) as usize), 0);

        // Page 2 (>= safe_lo) patches 1-word CSSC and trampoline CSSC + sibling into shadow, reusing the same
        // __PAGEZERO trampoline page while keeping guest RAM untouched.
        let p2_ops = st.try_patch_task_site(
            task,
            hdr_va + 0x2000 + 20 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(p2_ops.len, 2);
        assert_eq!(p2_ops.ops[0].va, 0x0000_ffff_f000);
        assert_eq!(p2_ops.ops[0].offset, tramp_off);
        assert_eq!(p2_ops.ops[1].va, hdr_va + 0x2000);
        let p2_sh_off = p2_ops.ops[1].offset;
        assert_eq!(page2.0[10], 0x9ad3_6d1f);
        assert_eq!(page2.0[20], 0x9ad3_6d08);
        assert_eq!(sh.word(p2_sh_off, 10), 0xd503_201f);
        assert_eq!(sh.word(p2_sh_off, 20) & 0xfc00_0000, 0x1400_0000);
        assert_eq!(sh.word(p2_sh_off, 40) & 0xfc00_0000, 0x1400_0000);

        // Page 0 past 32+sizeofcmds on a 1-page header binary mapped RX IS shadow-patched while bytes 0..0x220
        // and guest RAM stay untouched.
        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;
        let (p0_pa_sh_off, p0_pa_fp) = st
            .on_task_page_mapped_ex(
                task,
                hdr_small_va,
                hdr_small_pa,
                hdr_small_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .expect("RX page 0 past 32+sizeofcmds populates shared PA shadow");
        assert_eq!(p0_pa_fp, page_fingerprint(&hdr_small_orig));
        assert_eq!(hdr_small.0, hdr_small_orig, "guest RAM header page must remain 100% untouched");
        assert_eq!(sh.word(p0_pa_sh_off, 70), 0xdac1_a7fe);
        assert_eq!(sh.word(p0_pa_sh_off, 72), 0x9ad3_6d08);
        assert_eq!(sh.word(p0_pa_sh_off, 140), 0xd503_201f); // bulk PAuth_LR NOP
        assert_eq!(sh.word(p0_pa_sh_off, 144), 0x8b08_0f1a); // bulk CPA ADD
        assert_eq!(sh.word(p0_pa_sh_off, 145), 0x9ad3_6d08); // CSSC untouched in shared PA shadow
        assert_eq!(sh.word(p0_pa_sh_off, 148), 0xd65f_03c0); // bulk PAuth_LR RET
        assert_eq!(
            st.try_patch_task_site(
                task,
                hdr_small_va + 72 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .len,
            0
        );
        let p0_ops = st.try_patch_task_site(
            task,
            hdr_small_va + 145 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(p0_ops.len, 2);
        assert_eq!(p0_ops.ops[0].va, 0x0000_ffff_f000);
        assert_eq!(p0_ops.ops[1].va, hdr_small_va);
        let p0_sh_off = p0_ops.ops[1].offset;
        assert_ne!(p0_sh_off, p0_pa_sh_off);
        assert_eq!(sh.word(p0_pa_sh_off, 145), 0x9ad3_6d08);
        assert_eq!(hdr_small.0, hdr_small_orig, "guest RAM header page must remain 100% untouched");
        assert_eq!(sh.word(p0_sh_off, 70), 0xdac1_a7fe);
        assert_eq!(sh.word(p0_sh_off, 72), 0x9ad3_6d08);
        assert_eq!(sh.word(p0_sh_off, 140), 0xd503_201f); // bulk PAuth_LR NOP
        assert_eq!(sh.word(p0_sh_off, 144), 0x8b08_0f1a); // bulk CPA ADD
        assert_eq!(sh.word(p0_sh_off, 145) & 0xfc00_0000, 0x1400_0000); // B __PAGEZERO tramp
        assert_eq!(sh.word(p0_sh_off, 148), 0xd65f_03c0); // bulk PAuth_LR RET
        assert_eq!(
            st.on_task_page_mapped_ex(
                task,
                hdr_small_va,
                hdr_small_pa,
                hdr_small_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .map(|(off, _)| off),
            Some(p0_sh_off)
        );

        // Standalone binary above __PAGEZERO B-branch reach (> 0x1_0800_0000) still falls back to __TEXT slack.
        let high_va = 0x1_1000_0000u64;
        st.on_task_page_mapped(task, high_va, hdr_pa, &hdr, false, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
        st.on_task_page_mapped(
            task,
            high_va + 0x2000,
            p2_pa,
            p2_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            high_va + 0x3000,
            p3_pa,
            p3_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        let high_ops = st.try_patch_task_site(
            task,
            high_va + 0x2000 + 20 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(high_ops.len, 2);
        assert_eq!(high_ops.ops[0].va, high_va + 0x3000);
        assert_eq!(high_ops.ops[1].va, high_va + 0x2000);
        assert_eq!(page3.0[0x210 / 4], 0);
        assert_ne!(sh.word(high_ops.ops[0].offset, 0x210 / 4), 0);

        // Verify forget_task drops standalone segments + task_tramp_pages, recycles all shadow_pool slots into
        // free_slots, and standalone __PAGEZERO trampoline pages resolve through v95_user_shadow_trampoline_for_pc.
        let mut g_sh = TestShadowPool::new(8, 0x3000_0000);
        let (s_ops, tramp_stub_va) = {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            g_sh.attach(&mut g);
            g.on_task_page_mapped(
                scratch,
                hdr_va,
                hdr_pa,
                &hdr,
                false,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            g.on_task_page_mapped(
                scratch,
                hdr_va + 0x2000,
                p2_pa,
                p2_bytes,
                true,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            let s_ops = g.try_patch_task_site(
                scratch,
                hdr_va + 0x2000 + 20 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            assert_eq!(s_ops.len, 2);
            assert_eq!(s_ops.ops[0].va, 0x0000_ffff_f000);
            assert_eq!(s_ops.ops[1].va, hdr_va + 0x2000);
            assert_eq!(g.shadow_pool.free_slots.len(), 0);
            assert!(g.task_exec_segs.contains_key(&scratch));
            let tp_cur = g.task_tramp_pages.get(&scratch).unwrap()[0].cursor;
            (s_ops, 0x0000_ffff_f000 + u64::from(tp_cur))
        };
        assert_eq!(
            v95_user_shadow_trampoline_for_pc(scratch, tramp_stub_va),
            Some((0x0000_ffff_f000, s_ops.ops[0].offset))
        );
        assert_eq!(
            v95_user_trampoline_fault_mapping(scratch, tramp_stub_va, tramp_stub_va),
            Some((0x0000_ffff_f000, s_ops.ops[0].offset, 4096))
        );
        // Caller-only page (`hdr_va + 0x2000`, `has_tramp == false`) must not resolve as trampoline.
        assert_eq!(v95_user_shadow_trampoline_for_pc(scratch, hdr_va + 0x2050), None);
        forget_task(scratch);
        {
            let g = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
            assert!(!g.task_exec_segs.contains_key(&scratch));
            assert!(!g.task_tramp_pages.contains_key(&scratch));
            assert_eq!(g.shadow_pool.free_slots.len(), 2);
        }
        assert_eq!(v95_user_shadow_trampoline_for_pc(scratch, tramp_stub_va), None);
    }

    #[test]
    fn v95_standalone_pagezero_cssc_trampoline_patches_dense_binary_and_recycles_on_forget() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct DenseReset {
            stubs_before: u64,
            shadow_before: u64,
            task: u64,
        }
        impl Drop for DenseReset {
            fn drop(&mut self) {
                V95_USER_CSSC_POOL_STUBS.store(self.stubs_before, Ordering::Relaxed);
                V95_USER_CSSC_SHADOW_PAGES.store(self.shadow_before, Ordering::Relaxed);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                forget_task_cssc(&mut g, self.task);
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let task = u64::MAX - 20;
        let _reset = DenseReset {
            stubs_before: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
            shadow_before: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
            task,
        };

        let seg_vmaddr = 0x1_0000_0000u64;
        let hdr_va = 0x1_0200_0000u64;
        // Zero slack in __TEXT (page 0 is header/cmds, page 1 is completely packed with code).
        let hdr = build_test_standalone_exec_hdr(seg_vmaddr, 0x2000, 4064, seg_vmaddr + 0x1000, 0x1000, 0, 2, false);
        let mut dense_p1 = AlignedPage([0x9100_4020u32; 1024]);
        dense_p1.0[0] = 0xdac1_a7fe;
        dense_p1.0[12] = 0x9ad3_6d08; // umin x8, x8, x19
        dense_p1.0[1023] = 0xd65f_03c0; // RET (zero trailing slack)

        let hdr_pa = hdr.as_ptr() as u64;
        let p1_pa = dense_p1.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == hdr_pa || pa == p1_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);
        // SAFETY: `dense_p1` is a 4096-byte `[u32; 1024]` array alive for this test.
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p1_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(8, 0x3800_0000);
        let (ops, stub_va) = {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            sh.attach(&mut g);
            g.on_task_page_mapped(task, hdr_va, hdr_pa, &hdr, false, &is_valid, &flush_noop, &patched_cnt, &slack_cnt);
            g.on_task_page_mapped(
                task,
                hdr_va + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            assert_eq!(slack_cnt.load(Ordering::Relaxed), 0);

            let ops = g.try_patch_task_site(
                task,
                hdr_va + 0x1000 + 12 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            assert_eq!(ops.len, 2);
            assert_eq!(ops.ops[0].va, 0x0000_ffff_f000);
            assert_eq!(ops.ops[1].va, hdr_va + 0x1000);
            let tp = g.task_tramp_pages.get(&task).unwrap()[0];
            assert_eq!(tp.va, 0x0000_ffff_f000);
            assert!(tp.cursor < 4096);
            let stub_va = tp.va + u64::from(tp.cursor);
            assert_eq!(dense_p1.0[12], 0x9ad3_6d08, "guest RAM must stay untouched");
            assert_eq!(
                sh.word(ops.ops[1].offset, 12),
                xnuhost_abi::stub::enc_b_pc(hdr_va + 0x1000 + 12 * 4, stub_va).unwrap()
            );
            assert_ne!(sh.word(ops.ops[0].offset, (tp.cursor / 4) as usize), 0);

            // Retrap replays [0x0000_ffff_f000, caller_page] without allocating another stub.
            let retrap = g.try_patch_task_site(
                task,
                hdr_va + 0x1000 + 12 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
            assert_eq!(retrap.len, 2);
            assert_eq!(retrap.ops[0], ops.ops[0]);
            assert_eq!(retrap.ops[1], ops.ops[1]);
            assert_eq!(g.task_tramp_pages.get(&task).unwrap()[0].cursor, tp.cursor);
            (ops, stub_va)
        };

        assert_eq!(v95_user_shadow_trampoline_for_pc(task, stub_va), Some((0x0000_ffff_f000, ops.ops[0].offset)));
        assert_eq!(v95_user_trampoline_fault_op(task, stub_va, stub_va), Some(ops.ops[0]));
        forget_task(task);
        assert_eq!(v95_user_shadow_trampoline_for_pc(task, stub_va), None);
        let g = v95_user_cssc_state().read().unwrap_or_else(|e| e.into_inner());
        assert!(!g.task_tramp_pages.contains_key(&task));
        assert_eq!(g.shadow_pool.free_slots.len(), 2);
    }

    #[test]
    fn v95_is_fips_protected_user_page_lazy_allows_signed_header_shadow_and_blocks_fips_until_release() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct FipsLazyReset {
            pauth_lr: bool,
            cpa: bool,
            cssc: bool,
            guest_seen: bool,
            fips_released: bool,
            shadow_before: u64,
            pool_stubs_before: u64,
            user_pages_before: u64,
            user_words_before: u64,
            task: u64,
            pa_signed: u64,
            pa_fips: u64,
            unslid_fips: u64,
        }
        impl Drop for FipsLazyReset {
            fn drop(&mut self) {
                set_v95_host_features(self.pauth_lr, self.cpa, self.cssc);
                V95_GUEST_SEEN.store(self.guest_seen, Ordering::Release);
                USER_FIPS_RELEASED.store(self.fips_released, Ordering::Release);
                V95_USER_CSSC_SHADOW_PAGES.store(self.shadow_before, Ordering::Relaxed);
                V95_USER_CSSC_POOL_STUBS.store(self.pool_stubs_before, Ordering::Relaxed);
                V95_USER_PAGES.store(self.user_pages_before, Ordering::Relaxed);
                V95_USER_WORDS.store(self.user_words_before, Ordering::Relaxed);
                {
                    let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
                    st.protected_pas.remove(&self.pa_signed);
                    st.protected_pas.remove(&self.pa_fips);
                    st.fips_pas.remove(&self.pa_signed);
                    st.fips_pas.remove(&self.pa_fips);
                    st.non_pac_originals.remove(&self.pa_signed);
                    st.non_pac_originals.remove(&self.pa_fips);
                    st.sync_counts();
                }
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                forget_task_cssc(&mut g, self.task);
                g.pa_v95_shadows.clear();
                g.exec_pages.remove(&self.unslid_fips);
                g.shadow_pages.remove(&self.unslid_fips);
                g.pa_to_unslid.remove(&self.pa_fips);
                g.patched_pcs.retain(|&pc| (pc & !0xfff) != self.unslid_fips);
                g.user_pool = UserCsscPool::default();
                g.shadow_pool = UserCsscShadowPool::default();
            }
        }

        let _machine_guard = crate::cpu::tests::machine();
        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let task = u64::MAX - 21;
        let slide = 0x0500_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let unslid_fips = 0x1_8000_4000u64;

        let mut pages = [AlignedPage([0x9100_4020u32; 1024]), AlignedPage([0x9100_4020u32; 1024])];
        pages[0].0[90] = 0xdac1_a7fe; // pacibsppc
        pages[0].0[95] = 0x9ad3_6d08; // umin x8, x8, x19
        pages[0].0[98] = 0x5520_011f; // retabsppc #8
        pages[1].0[10] = 0xdac1_a7fe; // pacibsppc
        pages[1].0[18] = 0x5520_011f; // retabsppc #8
        pages[1].0[20] = 0x9ad3_6d08; // umin x8, x8, x19

        let pa_signed = pages[0].0.as_ptr() as u64;
        let pa_fips = pages[1].0.as_ptr() as u64;
        let _reset = FipsLazyReset {
            pauth_lr: v95_host_has_pauth_lr(),
            cpa: v95_host_has_cpa(),
            cssc: v95_host_has_cssc(),
            guest_seen: v95_guest_seen(),
            fips_released: USER_FIPS_RELEASED.load(Ordering::Acquire),
            shadow_before: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
            pool_stubs_before: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
            user_pages_before: V95_USER_PAGES.load(Ordering::Relaxed),
            user_words_before: V95_USER_WORDS.load(Ordering::Relaxed),
            task,
            pa_signed,
            pa_fips,
            unslid_fips,
        };

        let _win = crate::mem::tests::window(pages.as_mut_ptr() as *mut u8, pa_signed, 8192);
        set_v95_host_features(false, false, false);
        V95_GUEST_SEEN.store(true, Ordering::Release);
        USER_FIPS_RELEASED.store(false, Ordering::Release);

        let orig_signed = pages[0].0;
        let orig_fips = pages[1].0;
        {
            let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
            st.protected_pas.insert(pa_signed, page_fingerprint(&orig_signed));
            st.protected_pas.insert(pa_fips, page_fingerprint(&orig_fips));
            st.fips_pas.insert(pa_fips);
            st.sync_counts();
        }

        // In-place user_text_fixup_v95 still skips signed-header-run page (protected_pas), while
        // is_fips_protected_user_page_lazy allows copy-on-patch shadow patching on it.
        assert!(is_protected_user_page_lazy(pa_signed));
        assert!(!is_fips_protected_user_page_lazy(pa_signed));
        assert!(is_fips_protected_user_page_lazy(pa_fips));
        assert_eq!(user_text_fixup_v95(pa_signed, &mut pages[0].0), 0);
        assert_eq!(pages[0].0, orig_signed);

        let seg_vmaddr = 0x1_0000_0000u64;
        let hdr_va = 0x1_0600_0000u64;
        let hdr = build_test_standalone_exec_hdr(seg_vmaddr, 0x3000, 4416, seg_vmaddr + 0x1190, 0x1e00, 0, 2, false);
        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        let mut pool_buf = vec![0u32; (crate::mem::USER_CSSC_POOL_SIZE / 4) as usize];
        let mut sh = TestShadowPool::new(8, 0x3c00_0000);
        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            sh.attach(&mut g);
            g.user_pool = UserCsscPool {
                host_base: pool_buf.as_mut_ptr() as u64,
                size: crate::mem::USER_CSSC_POOL_SIZE,
                fd_off: 0x4300_0000,
                cursor: crate::mem::USER_CSSC_POOL_SIZE,
                disabled: false,
            };
        }

        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;
        // SAFETY: `pages` is a live 8192-byte window containing `pa_signed` and `pa_fips`.
        let signed_bytes: &[u8] = unsafe { std::slice::from_raw_parts(pa_signed as *const u8, 4096) };
        // SAFETY: see above (`pages[1]`).
        let fips_bytes: &[u8] = unsafe { std::slice::from_raw_parts(pa_fips as *const u8, 4096) };
        assert_eq!(on_user_task_map_v95_cssc(task, hdr_va, pa_signed, &hdr, false, xnuhost_abi::XH_PROT_READ), None);
        let signed_pa_sh_off = on_user_task_map_v95_cssc(task, hdr_va + 0x1000, pa_signed, signed_bytes, true, rx)
            .expect("non-FIPS signed-header-run page populates shared PA shadow on RX map");
        assert_eq!(pages[0].0, orig_signed);
        assert_eq!(sh.word(signed_pa_sh_off, 90), 0xd503_201f);
        assert_eq!(sh.word(signed_pa_sh_off, 95), 0x9ad3_6d08);
        assert_eq!(sh.word(signed_pa_sh_off, 98), 0xd65f_03c0);
        assert_eq!(
            on_user_task_map_v95_cssc(task, dsc_base_unslid + slide, pa_fips, &dsc_hdr, false, xnuhost_abi::XH_PROT_READ),
            None
        );
        assert_eq!(on_user_task_map_v95_cssc(task, unslid_fips + slide, pa_fips, fips_bytes, true, rx), None);

        // Signed-header-run page (not in fips_pas) shadow-patches cleanly while guest RAM stays untouched.
        let signed_ops = try_patch_user_cssc_site(task, hdr_va + 0x1000 + 95 * 4, 0x9ad3_6d08);
        assert_eq!(signed_ops.len, 2);
        assert_ne!(signed_ops.ops[1].offset, signed_pa_sh_off);
        assert_eq!(sh.word(signed_pa_sh_off, 95), 0x9ad3_6d08);
        assert_eq!(pages[0].0, orig_signed);
        assert_eq!(sh.word(signed_ops.ops[1].offset, 90), 0xd503_201f);
        assert_eq!(sh.word(signed_ops.ops[1].offset, 98), 0xd65f_03c0);

        // FIPS page (in fips_pas, pre-release) is blocked from shadow patching until user_fips_release().
        assert_eq!(try_patch_user_cssc_site(task, unslid_fips + slide + 20 * 4, 0x9ad3_6d08).len, 0);
        user_fips_release();
        assert!(!is_fips_protected_user_page_lazy(pa_fips));
        assert_ne!(pages[1].0[10], orig_fips[10], "user_fips_release lowers FIPS guest RAM");
        let fips_ops = try_patch_user_cssc_site(task, unslid_fips + slide + 20 * 4, 0x9ad3_6d08);
        assert_eq!(fips_ops.len, 1);

        // Also verify recycled-frame eviction in is_fips_protected_user_page_lazy when fingerprint mismatches.
        USER_FIPS_RELEASED.store(false, Ordering::Release);
        {
            let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
            st.protected_pas.insert(pa_fips, 0xdead_beef_cafe_babe);
            st.fips_pas.insert(pa_fips);
            st.sync_counts();
        }
        assert!(!is_fips_protected_user_page_lazy(pa_fips));
        let st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
        assert!(!st.protected_pas.contains_key(&pa_fips));
        assert!(!st.fips_pas.contains(&pa_fips));
    }

    #[test]
    fn out_of_order_signed_header_restore_undoes_early_non_pac_edits() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct OutOfOrderReset {
            pauth_lr: bool,
            cpa: bool,
            cssc: bool,
            guest_seen: bool,
            user_pages_before: u64,
            user_words_before: u64,
            signed_run_before: u64,
            task: u64,
            pa1: u64,
        }
        impl Drop for OutOfOrderReset {
            fn drop(&mut self) {
                set_v95_host_features(self.pauth_lr, self.cpa, self.cssc);
                V95_GUEST_SEEN.store(self.guest_seen, Ordering::Release);
                V95_USER_PAGES.store(self.user_pages_before, Ordering::Relaxed);
                V95_USER_WORDS.store(self.user_words_before, Ordering::Relaxed);
                SIGNED_RUN_PAGES.store(self.signed_run_before, Ordering::Relaxed);
                let mut st = user_fips_state().lock().unwrap_or_else(|e| e.into_inner());
                st.signed_heads.retain(|&(t, _), _| t != self.task);
                st.exec_heads.retain(|&(t, _), _| t != self.task);
                st.early_standalone_exec.remove(&self.task);
                st.protected_pas.remove(&self.pa1);
                st.non_pac_originals.remove(&self.pa1);
                SIGNED_HEADS_COUNT.store(st.signed_heads.len(), Ordering::Release);
                st.sync_counts();
            }
        }

        let _machine_guard = crate::cpu::tests::machine();
        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let task = u64::MAX - 22;
        let hdr_va = 0x1_0700_0000u64;
        let hdr_raw = build_test_standalone_exec_hdr(0x1_0000_0000, 0x3000, 4416, 0x1_0000_1190, 0x1e00, 0, 2, false);
        let mut pages = [AlignedPage([0u32; 1024]), AlignedPage([0x9100_4020u32; 1024])];
        for (i, chunk) in hdr_raw.chunks_exact(4).enumerate() {
            pages[0].0[i] = u32::from_le_bytes(chunk.try_into().unwrap());
        }
        pages[1].0[90] = 0xdac1_a7fe; // pacibsppc
        pages[1].0[94] = 0x9a08_2f1a; // addpt x26, x24, x8, lsl #3
        pages[1].0[98] = 0x5520_011f; // retabsppc #8

        let orig_p1 = pages[1].0;
        let pa0 = pages[0].0.as_ptr() as u64;
        let pa1 = pages[1].0.as_ptr() as u64;
        let _reset = OutOfOrderReset {
            pauth_lr: v95_host_has_pauth_lr(),
            cpa: v95_host_has_cpa(),
            cssc: v95_host_has_cssc(),
            guest_seen: v95_guest_seen(),
            user_pages_before: V95_USER_PAGES.load(Ordering::Relaxed),
            user_words_before: V95_USER_WORDS.load(Ordering::Relaxed),
            signed_run_before: SIGNED_RUN_PAGES.load(Ordering::Relaxed),
            task,
            pa1,
        };

        let _win = crate::mem::tests::window(pages.as_mut_ptr() as *mut u8, pa0, 8192);
        set_v95_host_features(false, false, false);

        // 1. Page 1 is lowered in-place before page 0 is mapped.
        assert_eq!(user_text_fixup_v95(pa1, &mut pages[1].0), 3);
        assert_ne!(pages[1].0, orig_p1);
        assert!(user_fips_state().lock().unwrap().non_pac_originals.contains_key(&pa1));

        // 2. Page 1 is mapped exec before page 0 header -> recorded in early_standalone_exec.
        // SAFETY: `pages` is a live 8192-byte window covering `pa0` and `pa1`.
        let p0_bytes: &[u8] = unsafe { std::slice::from_raw_parts(pa0 as *const u8, 4096) };
        // SAFETY: see above (`pages[1]`).
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(pa1 as *const u8, 4096) };
        note_signed_header_run(task, hdr_va + 4096, pa1, p1_bytes, true, false);
        {
            let st = user_fips_state().lock().unwrap();
            assert!(!st.protected_pas.contains_key(&pa1));
            assert_eq!(st.early_standalone_exec.get(&task).map(Vec::as_slice), Some([(hdr_va + 4096, pa1)].as_slice()));
        }

        // 3. Mapping page 0 later restores page 1 in guest RAM to Apple's exact original words and protects pa1.
        note_signed_header_run(task, hdr_va, pa0, p0_bytes, false, false);
        assert_eq!(pages[1].0, orig_p1, "page 1 in guest RAM must be restored to original words");
        {
            let st = user_fips_state().lock().unwrap();
            assert!(!st.non_pac_originals.contains_key(&pa1));
            assert!(!st.early_standalone_exec.contains_key(&task));
            assert_eq!(st.protected_pas.get(&pa1), Some(&page_fingerprint(&orig_p1)));
        }
        assert_eq!(user_text_fixup_v95(pa1, &mut pages[1].0), 0);
        assert_eq!(pages[1].0, orig_p1);
    }

    #[test]
    fn v95_user_cssc_pool_patches_dense_first_128mib_without_slack_and_replays_after_eviction() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct GlobalPoolReset {
            stubs_before: u64,
            shadow_before: u64,
            tasks: [u64; 4],
            unslid_keys: [u64; 2],
        }
        impl Drop for GlobalPoolReset {
            fn drop(&mut self) {
                V95_USER_CSSC_POOL_READY.store(false, Ordering::Release);
                V95_USER_BAND_POOLS_ACTIVE.store(false, Ordering::Release);
                V95_MAIN_DSC_SUBCACHE_PENDING.store(false, Ordering::Release);
                V95_USER_CSSC_POOL_STUBS.store(self.stubs_before, Ordering::Relaxed);
                V95_USER_CSSC_SHADOW_PAGES.store(self.shadow_before, Ordering::Relaxed);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                g.user_pool = UserCsscPool::default();
                g.band_pools = UserCsscBandPools::default();
                g.blocked_band_bases.clear();
                g.main_dsc_subcache = None;
                g.main_subcache_done = false;
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
                for t in self.tasks {
                    g.task_slides.remove(&t);
                    g.pending_exec_pages.remove(&t);
                    g.task_exec_segs.remove(&t);
                }
                for u in self.unslid_keys {
                    g.shadow_pages.remove(&u);
                }
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let task = u64::MAX - 10;
        let small_tasks = [u64::MAX - 11, u64::MAX - 12, u64::MAX - 13];
        let mut sh = TestShadowPool::new(16, 0x5000_0000);
        let tramp_unslid = 0x1_8000_c000u64;
        let caller_unslid = 0x1_8000_4000u64;
        let _reset = GlobalPoolReset {
            stubs_before: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
            shadow_before: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
            tasks: [task, small_tasks[0], small_tasks[1], small_tasks[2]],
            unslid_keys: [tramp_unslid, caller_unslid],
        };

        let mut pool_buf = vec![0u32; (crate::mem::USER_CSSC_POOL_SIZE / 4) as usize];
        let pool_pa = pool_buf.as_mut_ptr() as u64;
        let fd_off = 0x4000_0000u64;
        let slide = 0x106c_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let dense1_unslid = 0x1_8000_4000u64;
        let dense2_unslid = 0x1_8000_8000u64;
        let far_unslid = 0x1_9000_0000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        // Zero trailing slack (`words[1023] == RET != 0`) inside dense first 128 MiB of DSC.
        let mut dense1 = AlignedPage([0xd503_201f; 1024]);
        dense1.0[10] = 0x9ad3_6d08; // umin x8, x8, x19
        dense1.0[1023] = 0xd65f_03c0;

        let mut dense2 = AlignedPage([0xd503_201f; 1024]);
        dense2.0[20] = 0x5ac0_1820; // ctz w0, w1
        dense2.0[1023] = 0xd65f_03c0;

        let mut far_page = AlignedPage([0xd503_201f; 1024]);
        far_page.0[10] = 0x9ad3_6d08;
        far_page.0[1023] = 0xd65f_03c0;

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let dense1_pa = dense1.0.as_ptr() as u64;
        let dense2_pa = dense2.0.as_ptr() as u64;
        let far_pa = far_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| [dsc_pa, dense1_pa, dense2_pa, far_pa].contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        // SAFETY: each `AlignedPage` is a 4096-byte `[u32; 1024]` array alive for the duration of this test.
        let dense1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(dense1_pa as *const u8, 4096) };
        // SAFETY: see above (`dense2`).
        let dense2_bytes: &[u8] = unsafe { std::slice::from_raw_parts(dense2_pa as *const u8, 4096) };
        // SAFETY: see above (`far_page`).
        let far_bytes: &[u8] = unsafe { std::slice::from_raw_parts(far_pa as *const u8, 4096) };

        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.user_pool = UserCsscPool {
            host_base: pool_pa,
            size: crate::mem::USER_CSSC_POOL_SIZE,
            fd_off,
            cursor: crate::mem::USER_CSSC_POOL_SIZE,
            disabled: false,
        };
        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        for (unslid, pa, bytes) in [
            (dense1_unslid, dense1_pa, dense1_bytes),
            (dense2_unslid, dense2_pa, dense2_bytes),
            (far_unslid, far_pa, far_bytes),
        ] {
            st.on_task_page_mapped(
                task,
                unslid + slide,
                pa,
                bytes,
                true,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            );
        }
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 0);
        assert!(st.active_slack.is_empty());

        // Distant page (> +/-128 MiB from pool) must leave pool.cursor untouched and fall through.
        assert_eq!(
            st.try_patch_task_site(
                task,
                far_unslid + slide + 10 * 4,
                0x9ad3_6d08,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .len,
            0
        );
        assert_eq!(st.user_pool.cursor, crate::mem::USER_CSSC_POOL_SIZE);

        // Dense first-128-MiB sites allocate top-down from user_pool and patch into caller shadow (guest RAM untouched).
        let ops1 = st.try_patch_task_site(
            task,
            dense1_unslid + slide + 10 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops1.len, 1);
        assert_eq!(ops1.ops[0].va, dense1_unslid + slide);
        let d1_sh_off = ops1.ops[0].offset;
        let cursor1 = st.user_pool.cursor;
        assert!(cursor1 < crate::mem::USER_CSSC_POOL_SIZE);
        let stub1_va = USER_CSSC_POOL_UNSLID_BASE + cursor1;
        let expected_b1 = xnuhost_abi::stub::enc_b_pc(dense1_unslid + 10 * 4, stub1_va).unwrap();
        assert_eq!(dense1.0[10], 0x9ad3_6d08);
        assert_eq!(sh.word(d1_sh_off, 10), expected_b1);
        assert_ne!(pool_buf[(cursor1 >> 2) as usize], 0);

        let ops2 = st.try_patch_task_site(
            task,
            dense2_unslid + slide + 20 * 4,
            0x5ac0_1820,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops2.len, 1);
        assert_eq!(ops2.ops[0].va, dense2_unslid + slide);
        assert!(st.user_pool.cursor < cursor1);
        let cursor2 = st.user_pool.cursor;
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 0);
        assert_eq!(dense2.0[20], 0x5ac0_1820);

        // Already-patched site / second task re-trap returns caller shadow op without consuming pool bytes.
        let ops1_replay = st.try_patch_task_site(
            task,
            dense1_unslid + slide + 10 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops1_replay.len, 1);
        assert_eq!(
            ops1_replay.ops[0],
            ShadowPatchOp { va: dense1_unslid + slide, offset: d1_sh_off, size: 4096, band_idx: None }
        );
        assert_eq!(st.user_pool.cursor, cursor2);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 2);

        // Verify global mapping, Layer 2 fault, & UDF #0 shadow trampoline helpers across all valid DSC slides.
        init_user_cssc_pool(pool_pa, crate::mem::USER_CSSC_POOL_SIZE, fd_off);
        init_user_cssc_shadow(sh.host_va(), sh.byte_size(), sh.fd_off);
        assert!(v95_user_pool_ready());
        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.record_task_slide(task, slide), Some(slide));
            g.shadow_pages
                .insert(tramp_unslid, ShadowPageEntry { slot_idx: 2, orig_fp: 1, has_tramp: true, has_caller: false });
            g.shadow_pages
                .insert(caller_unslid, ShadowPageEntry { slot_idx: 3, orig_fp: 2, has_tramp: false, has_caller: true });
        }
        let pool_va = USER_CSSC_POOL_UNSLID_BASE + slide;
        assert_eq!(v95_user_pool_mapping_for_task(task), Some((pool_va, fd_off, crate::mem::USER_CSSC_POOL_SIZE)));
        assert_eq!(
            v95_user_trampoline_fault_mapping(task, pool_va + 0x1000, pool_va + 0x1000),
            Some((pool_va, fd_off, crate::mem::USER_CSSC_POOL_SIZE))
        );
        assert_eq!(v95_user_trampoline_fault_mapping(task, pool_va + 0x1000, pool_va + 0x1004), None);
        assert_eq!(
            v95_user_trampoline_fault_mapping(task, tramp_unslid + slide + 0xf00, tramp_unslid + slide + 0xf00),
            Some((tramp_unslid + slide, sh.fd_off + 2 * 4096, 4096))
        );
        assert_eq!(
            v95_user_shadow_trampoline_for_pc(task, tramp_unslid + slide + 0xf00),
            Some((tramp_unslid + slide, sh.fd_off + 2 * 4096))
        );
        // Caller-only shadow page (`has_tramp == false`) must NOT be treated as a trampoline target.
        assert_eq!(v95_user_shadow_trampoline_for_pc(task, caller_unslid + slide + 0x40), None);
        assert_eq!(
            v95_user_trampoline_fault_mapping(task, caller_unslid + slide + 0x40, caller_unslid + slide + 0x40),
            None
        );

        for (&small_task, small_slide) in small_tasks.iter().zip([0x0u64, 0x2_4000, 0x10_0000]) {
            {
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                assert_eq!(g.record_task_slide(small_task, small_slide), Some(small_slide));
            }
            let expected_va = USER_CSSC_POOL_UNSLID_BASE + small_slide;
            assert!(v95_user_pool_ready());
            assert_eq!(
                v95_user_pool_mapping_for_task(small_task),
                Some((expected_va, fd_off, crate::mem::USER_CSSC_POOL_SIZE))
            );
            assert_eq!(
                v95_user_trampoline_fault_mapping(small_task, expected_va + 0x1000, expected_va + 0x1000),
                Some((expected_va, fd_off, crate::mem::USER_CSSC_POOL_SIZE))
            );
            assert_eq!(v95_user_trampoline_fault_mapping(small_task, expected_va + 0x1000, expected_va + 0x1004), None);
            assert_eq!(
                v95_user_trampoline_fault_mapping(small_task, expected_va.wrapping_sub(4), expected_va.wrapping_sub(4)),
                None
            );
            assert_eq!(
                v95_user_trampoline_fault_mapping(
                    small_task,
                    expected_va + crate::mem::USER_CSSC_POOL_SIZE,
                    expected_va + crate::mem::USER_CSSC_POOL_SIZE,
                ),
                None
            );
        }
    }

    #[test]
    fn v95_user_cssc_promotes_dsc_page0_header_slack_on_prot_read() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 71u64;
        let slide = 0x0600_0000u64;
        let dylib_unslid = 0x1_b600_0000u64;
        let code_unslid = dylib_unslid + 0x1000;
        let hdr_raw =
            build_test_dsc_dylib_hdr(dylib_unslid, 0x2000, dylib_unslid + 0x200, 0x1e00, 0x8000_0000, 6, false);
        let mut hdr_page = AlignedPage([0u32; 1024]);
        for (i, chunk) in hdr_raw.chunks_exact(4).enumerate() {
            hdr_page.0[i] = u32::from_le_bytes(chunk.try_into().unwrap());
        }
        let mut code_page = AlignedPage([0xd503_201fu32; 1024]);
        code_page.0[20] = 0x9ad3_6d08; // umin x8, x8, x19

        let hdr_pa = hdr_page.0.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        // SAFETY: both `AlignedPage` values are 4096-byte aligned and alive for this test.
        let hdr_bytes: &[u8] = unsafe { std::slice::from_raw_parts(hdr_pa as *const u8, 4096) };
        // SAFETY: see above (`code_page`).
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };
        let is_valid = |pa: u64| pa == hdr_pa || pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut sh = TestShadowPool::new(8, 0x6000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);

        // Mapping only `page 0` with PROT_READ (`exec_map = false`) must immediately promote page-0 header gap
        // [0xd0..0x200) without waiting for page 0 to be mapped executable.
        st.on_task_page_mapped(
            task,
            dylib_unslid + slide,
            hdr_pa,
            hdr_bytes,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(slack_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(st.active_slack.len(), 1);
        assert_eq!(st.active_slack[0].unslid_va, dylib_unslid);
        assert_eq!((st.active_slack[0].prefix_off, st.active_slack[0].end_off), (0xd0, 0x200));

        st.on_task_page_mapped(
            task,
            code_unslid + slide,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        let ops = st.try_patch_task_site(
            task,
            code_unslid + slide + 20 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops.len, 2);
        assert_eq!(ops.ops[0].va, dylib_unslid + slide);
        assert_eq!(ops.ops[1].va, code_unslid + slide);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(hdr_page.0[0xd0 / 4], 0, "guest page 0 must stay untouched");
        assert_eq!(code_page.0[20], 0x9ad3_6d08);
        assert_ne!(sh.word(ops.ops[0].offset, 0xd0 / 4), 0);
        assert_eq!(sh.word(ops.ops[1].offset, 20) & 0xfc00_0000, 0x1400_0000);
    }

    #[test]
    fn v95_user_cssc_relays_128_to_256mib_via_8byte_slack_to_pool() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let relay_before = V95_USER_CSSC_RELAY_STUBS.load(Ordering::Relaxed);
        let task = 72u64;
        let slide = 0x0500_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let relay_unslid = 0x1_8400_0000u64; // +64 MiB from pool end
        let code_unslid = 0x1_8a03_c000u64; // ~+160 MiB from pool (>128 MiB direct, <256 MiB relay)

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        let mut relay_page = AlignedPage([0u32; 1024]);
        relay_page.0[..987].fill(0x9100_4020);
        relay_page.0[0] = 0xdac1_a7fe;
        relay_page.0[987] = 0xd65f_03c0; // trailing slack [3968..4096)

        let mut code_page = AlignedPage([0xd503_201fu32; 1024]);
        code_page.0[10] = 0x9ad3_6d08; // umin x8, x8, x19

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let relay_pa = relay_page.0.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        // SAFETY: `AlignedPage` values stay alive across this test.
        let relay_bytes: &[u8] = unsafe { std::slice::from_raw_parts(relay_pa as *const u8, 4096) };
        // SAFETY: see above (`code_page`).
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };
        let is_valid = |pa: u64| pa == dsc_pa || pa == relay_pa || pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut pool_buf = vec![0u32; (crate::mem::USER_CSSC_POOL_SIZE / 4) as usize];
        let pool_pa = pool_buf.as_mut_ptr() as u64;
        let mut sh = TestShadowPool::new(8, 0x6200_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.user_pool = UserCsscPool {
            host_base: pool_pa,
            size: crate::mem::USER_CSSC_POOL_SIZE,
            fd_off: 0x4100_0000,
            cursor: crate::mem::USER_CSSC_POOL_SIZE,
            disabled: false,
        };

        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            relay_unslid + slide,
            relay_pa,
            relay_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            code_unslid + slide,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.active_slack.len(), 1);
        assert_eq!(st.active_slack[0].cur_off, 3968);

        let unslid_pc = code_unslid + 10 * 4;
        let ops = st.try_patch_task_site(
            task,
            unslid_pc + slide,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops.len, 2);
        assert_eq!(ops.ops[0].va, relay_unslid + slide);
        assert_eq!(ops.ops[1].va, code_unslid + slide);
        assert_eq!(patched_cnt.load(Ordering::Relaxed), 1);
        assert_eq!(V95_USER_CSSC_RELAY_STUBS.load(Ordering::Relaxed) - relay_before, 1);
        // Only 8 bytes of slack consumed for the B->pool / B->ret relay pair!
        assert_eq!(st.active_slack[0].cur_off, 3976);

        let relay_in_va = relay_unslid + 3968;
        let relay_out_va = relay_in_va + 4;
        let pool_stub_va = USER_CSSC_POOL_UNSLID_BASE + st.user_pool.cursor;
        assert_eq!(sh.word(ops.ops[1].offset, 10), xnuhost_abi::stub::enc_b_pc(unslid_pc, relay_in_va).unwrap());
        assert_eq!(
            sh.word(ops.ops[0].offset, 3968 / 4),
            xnuhost_abi::stub::enc_b_pc(relay_in_va, pool_stub_va).unwrap()
        );
        assert_eq!(
            sh.word(ops.ops[0].offset, 3972 / 4),
            xnuhost_abi::stub::enc_b_pc(relay_out_va, unslid_pc + 4).unwrap()
        );
        assert_eq!(code_page.0[10], 0x9ad3_6d08);
        assert_eq!(relay_page.0[3968 / 4], 0);
        assert_eq!(relay_page.0[3972 / 4], 0);
    }

    #[test]
    fn v95_user_cssc_skips_cold_multiword_siblings_outside_pool_reach() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 73u64;
        let slide = 0x0500_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let slack_unslid = 0x1_b600_0000u64; // >500 MiB away from pre-DSC pool
        let code_unslid = 0x1_b601_0000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());

        let mut slack_page = AlignedPage([0u32; 1024]);
        slack_page.0[..987].fill(0x9100_4020);
        slack_page.0[0] = 0xdac1_a7fe;
        slack_page.0[987] = 0xd65f_03c0;

        let mut code_page = AlignedPage([0x9100_4020u32; 1024]);
        code_page.0[0] = 0xdac1_a7fe; // pacibsppc (proves code page)
        code_page.0[20] = 0x9ad3_6d08; // hot umin (multi-word CSSC)
        code_page.0[24] = 0x1acb_6549; // cold smin (multi-word sibling — must NOT be speculated)
        code_page.0[28] = 0x9ad3_6d1f; // cold umin xzr (1-word CSSC NOP sibling — cheap to lower)

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let slack_pa = slack_page.0.as_ptr() as u64;
        let code_pa = code_page.0.as_ptr() as u64;
        // SAFETY: `AlignedPage` values stay alive for this test.
        let slack_bytes: &[u8] = unsafe { std::slice::from_raw_parts(slack_pa as *const u8, 4096) };
        // SAFETY: see above (`code_page`).
        let code_bytes: &[u8] = unsafe { std::slice::from_raw_parts(code_pa as *const u8, 4096) };
        let is_valid = |pa: u64| pa == dsc_pa || pa == slack_pa || pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        let mut pool_buf = vec![0u32; 4096];
        let mut sh = TestShadowPool::new(8, 0x6400_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.user_pool = UserCsscPool {
            host_base: pool_buf.as_mut_ptr() as u64,
            size: crate::mem::USER_CSSC_POOL_SIZE,
            fd_off: 0x4200_0000,
            cursor: crate::mem::USER_CSSC_POOL_SIZE,
            disabled: false,
        };

        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            slack_unslid + slide,
            slack_pa,
            slack_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            code_unslid + slide,
            code_pa,
            code_bytes,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );

        let ops = st.try_patch_task_site(
            task,
            code_unslid + slide + 20 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops.len, 2);
        // Only word 20 (hot) and word 28 (1-word CSSC NOP sibling) + word 0 (pacibsppc 1-word) are lowered;
        // cold multi-word sibling at word 24 stays untouched and consumes zero slack!
        let caller_off = ops.ops[1].offset;
        assert_eq!(sh.word(caller_off, 20) & 0xfc00_0000, 0x1400_0000);
        assert_eq!(sh.word(caller_off, 24), 0x1acb_6549);
        assert_eq!(sh.word(caller_off, 28), 0xd503_201f);
        assert_eq!(st.active_slack[0].cur_off, 3968 + 36);
    }

    #[test]
    fn v95_user_cssc_rwlock_fast_path_returns_shadow_and_rejects_recycled_page() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        let task = 74u64;
        let slide = 0x0400_0000u64;
        let unslid_page = 0x1_8800_0000u64;
        let page_va = unslid_page + slide;
        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;
        let rwx = rx | xnuhost_abi::XH_PROT_WRITE;

        let mut page = AlignedPage([0xd503_201fu32; 1024]);
        let page_pa = page.0.as_ptr() as u64;
        // SAFETY: `page` is 4096-byte aligned and alive for this test.
        let page_bytes: &[u8] = unsafe { std::slice::from_raw_parts(page_pa as *const u8, 4096) };
        let orig_fp = page_fingerprint(&page.0);

        let sh = TestShadowPool::new(4, 0x6600_0000);
        let mut st = V95UserCsscState {
            shadow_pool: UserCsscShadowPool {
                host_base: sh.buf.as_ptr() as u64,
                size: sh.byte_size(),
                fd_off: sh.fd_off,
                next_slot: 2,
                max_slots: 4,
                free_slots: Vec::new(),
            },
            ..Default::default()
        };
        st.task_slides.insert(task, TaskSlide::Known(slide));
        st.exec_pages.insert(unslid_page, page_pa);
        st.shadow_pages
            .insert(unslid_page, ShadowPageEntry { slot_idx: 1, orig_fp, has_tramp: false, has_caller: true });

        let lock = std::sync::RwLock::new(st);
        let expected_off = sh.fd_off + 4096;

        // 1. Concurrent read path hits immediately on RX execute map with matching frame fingerprint.
        assert_eq!(
            lookup_dsc_shadow_fast(&lock, task, page_va, page_pa, page_bytes, true, rx),
            Some(Some(expected_off))
        );
        // 2. Non-exec maps return None (defer to slow path).
        assert_eq!(
            lookup_dsc_shadow_fast(&lock, task, page_va, page_pa, page_bytes, false, xnuhost_abi::XH_PROT_READ),
            None
        );
        // 3. Writable RWX maps stay fast-handled cleanly with None (no shadow aliasing).
        assert_eq!(lookup_dsc_shadow_fast(&lock, task, page_va, page_pa, page_bytes, true, rwx), Some(None));
        // 4. Physical frame mismatch (COW / different PA) returns None so slow path refreshes `exec_pages`.
        assert_eq!(lookup_dsc_shadow_fast(&lock, task, page_va, page_pa + 4096, page_bytes, true, rx), None);
        // 5. Mutated guest RAM contents (recycled physical frame) fails off-lock orig_fp verification cleanly.
        // SAFETY: `page` stays pinned on the stack across the read; volatile store prevents dead-store elimination.
        unsafe { std::ptr::write_volatile(&mut page.0[0], page.0[0] ^ 1) };
        // SAFETY: `page.0` is an initialized 4 KiB buffer alive for the scope of `bad_bytes`.
        let bad_bytes: &[u8] = unsafe { std::slice::from_raw_parts(std::ptr::addr_of!(page.0) as *const u8, 4096) };
        assert_eq!(lookup_dsc_shadow_fast(&lock, task, page_va, page_pa, bad_bytes, true, rx), Some(None));
    }

    #[test]
    fn v95_user_cssc_main_dsc_subcache_array_path_a_excludes_special_and_blocks_path_b_for_adjacent_ro() {
        let task = 75u64;
        let slide = 0x0500_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;
        let array_off = 0x1fc8u32; // spans +0x1000 and +0x2000

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x190u32.to_le_bytes());
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x188..0x18c].copy_from_slice(&array_off.to_le_bytes());
        dsc_hdr[0x18c..0x190].copy_from_slice(&6u32.to_le_bytes());
        dsc_hdr[0x190..0x198].copy_from_slice(&dsc_base_unslid.to_le_bytes());
        dsc_hdr[0x198..0x1a0].copy_from_slice(&0x000c_0000u64.to_le_bytes());
        dsc_hdr[0x1a8..0x1ac].copy_from_slice(&5u32.to_le_bytes());

        let mut arr_pages = vec![0u8; 8192];
        let entries: &[(u64, &[u8])] = &[
            (0x0400_0000, b".01"),          // TEXT -> included
            (0x0800_0000, b".02.dylddata"), // data -> excluded
            (0x0c00_0000, b".03"),          // immediately after .dylddata -> excluded by !prev_is_data
            (0x0c40_0000, b".04"), // TEXT after TEXT (0x40_0000 gap? wait < 0x10_0000 -> wait 0x40_0000 >= 0x10_0000!)
            (0x1400_0000, b".55.dyldreadonly"),
            (0x1440_0000, b".56"), // TEXT immediately after .dyldreadonly -> excluded by !prev_is_data
        ];
        let rel = (array_off & 0xfff) as usize;
        for (i, &(vm_off, sfx)) in entries.iter().enumerate() {
            let off = rel + i * 56;
            arr_pages[off + 16..off + 24].copy_from_slice(&vm_off.to_le_bytes());
            arr_pages[off + 24..off + 24 + sfx.len()].copy_from_slice(sfx);
        }

        // Split TEXT header for `.56` (`maxProt=5`, 4 MiB aligned) to ensure Path B does NOT override Path A.
        let mut sub56_hdr = vec![0u8; 4096];
        sub56_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        sub56_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        sub56_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        sub56_hdr[0x48..0x50].copy_from_slice(&(dsc_base_unslid + 0x1440_0000).to_le_bytes());
        sub56_hdr[0x50..0x58].copy_from_slice(&0x0100_0000u64.to_le_bytes());
        sub56_hdr[0x60..0x64].copy_from_slice(&5u32.to_le_bytes());

        let bands_buf = vec![0u32; (crate::mem::USER_CSSC_BAND_POOLS_SIZE / 4) as usize];
        let mut sh = TestShadowPool::new(8, 0x7000_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);
        st.band_pools = UserCsscBandPools {
            host_base: bands_buf.as_ptr() as u64,
            size: crate::mem::USER_CSSC_BAND_POOLS_SIZE,
            fd_off: 0x5100_0000,
            bands: Vec::new(),
        };

        let dsc_pa = dsc_hdr.as_ptr() as u64;
        let p1_pa = arr_pages[0..4096].as_ptr() as u64;
        let p2_pa = arr_pages[4096..8192].as_ptr() as u64;
        let s56_pa = sub56_hdr.as_ptr() as u64;
        let is_valid = |_: u64| true;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_pa,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert!(st.main_dsc_subcache.is_some());
        assert!(!st.main_subcache_done);

        // Non-exec maps deliver pages +0x1000 and +0x2000 covering the split array.
        st.on_task_page_mapped(
            task,
            dsc_base_unslid + 0x1000 + slide,
            p1_pa,
            &arr_pages[0..4096],
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert!(st.main_dsc_subcache.is_some());

        st.on_task_page_mapped(
            task,
            dsc_base_unslid + 0x2000 + slide,
            p2_pa,
            &arr_pages[4096..8192],
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert!(st.main_subcache_done);
        assert!(st.main_dsc_subcache.is_none());
        let registered: Vec<u64> = st.band_pools.bands.iter().map(|b| b.unslid_base).collect();
        assert_eq!(
            registered,
            vec![
                dsc_base_unslid + 0x0400_0000 - crate::mem::USER_CSSC_BAND_POOL_SIZE,
                dsc_base_unslid + 0x0c40_0000 - crate::mem::USER_CSSC_BAND_POOL_SIZE,
            ]
        );

        // Split header `.56` mapped afterward must NOT be added via Path B because Path A completed.
        st.on_task_page_mapped(
            task,
            dsc_base_unslid + 0x1440_0000 + slide,
            s56_pa,
            &sub56_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.band_pools.bands.len(), 2);
    }

    #[test]
    fn v95_user_cssc_split_subcache_path_b_fallback_registers_band_without_subcache_array() {
        let task = 76u64;
        let slide = 0x0400_0000u64;
        let dsc_base_unslid = 0x1_8000_0000u64;

        let mut dsc_hdr = vec![0u8; 4096];
        dsc_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        dsc_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes()); // < 0x190 => no subCacheArray
        dsc_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        dsc_hdr[0x48..0x50].copy_from_slice(&dsc_base_unslid.to_le_bytes());
        dsc_hdr[0x50..0x58].copy_from_slice(&0x000c_0000u64.to_le_bytes());
        dsc_hdr[0x60..0x64].copy_from_slice(&5u32.to_le_bytes());

        let mut split_text_hdr = vec![0u8; 4096];
        split_text_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        split_text_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        split_text_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        split_text_hdr[0x48..0x50].copy_from_slice(&0x1_c040_0000u64.to_le_bytes());
        split_text_hdr[0x50..0x58].copy_from_slice(&0x0100_0000u64.to_le_bytes());
        split_text_hdr[0x60..0x64].copy_from_slice(&5u32.to_le_bytes()); // X bit set

        let mut split_ro_hdr = vec![0u8; 4096];
        split_ro_hdr[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        split_ro_hdr[16..20].copy_from_slice(&0x48u32.to_le_bytes());
        split_ro_hdr[20..24].copy_from_slice(&1u32.to_le_bytes());
        split_ro_hdr[0x48..0x50].copy_from_slice(&0x1_c800_0000u64.to_le_bytes());
        split_ro_hdr[0x50..0x58].copy_from_slice(&0x0010_0000u64.to_le_bytes());
        split_ro_hdr[0x60..0x64].copy_from_slice(&1u32.to_le_bytes()); // RO only, no X bit

        let bands_buf = vec![0u32; (crate::mem::USER_CSSC_BAND_POOLS_SIZE / 4) as usize];
        let mut st = V95UserCsscState {
            band_pools: UserCsscBandPools {
                host_base: bands_buf.as_ptr() as u64,
                size: crate::mem::USER_CSSC_BAND_POOLS_SIZE,
                fd_off: 0x5200_0000,
                bands: Vec::new(),
            },
            ..Default::default()
        };

        let is_valid = |_: u64| true;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        st.on_task_page_mapped(
            task,
            dsc_base_unslid + slide,
            dsc_hdr.as_ptr() as u64,
            &dsc_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            0x1_c040_0000 + slide,
            split_text_hdr.as_ptr() as u64,
            &split_text_hdr,
            true,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        st.on_task_page_mapped(
            task,
            0x1_c800_0000 + slide,
            split_ro_hdr.as_ptr() as u64,
            &split_ro_hdr,
            false,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(st.band_pools.bands.len(), 1);
        assert_eq!(st.band_pools.bands[0].unslid_base, 0x1_c040_0000 - crate::mem::USER_CSSC_BAND_POOL_SIZE);
    }

    #[test]
    fn v95_user_cssc_band_pools_patch_boot9_subcache_pcs_and_resolve_faults() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct BandReset;
        impl Drop for BandReset {
            fn drop(&mut self) {
                init_user_cssc_band_pools(0, 0, 0);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
                g.exec_pages.clear();
                g.shadow_pages.clear();
                g.patched_pcs.clear();
                g.task_slides.clear();
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = BandReset;

        let task1 = 77u64;
        let task2 = 78u64;
        let slide1 = 0x0500_0000u64;
        let slide2 = 0x0900_0000u64;

        let mut bands_buf = vec![0u32; (crate::mem::USER_CSSC_BAND_POOLS_SIZE / 4) as usize];
        let bands_fd_off = 0x5300_0000u64;
        let mut sh = TestShadowPool::new(16, 0x5400_0000);
        init_user_cssc_band_pools(bands_buf.as_mut_ptr() as u64, crate::mem::USER_CSSC_BAND_POOLS_SIZE, bands_fd_off);
        init_user_cssc_shadow(sh.host_va(), sh.byte_size(), sh.fd_off);

        // 3 subcaches covering Boot 9's observed unslid PCs across .03, .07, .28.
        let sub_bases = [0x1_8800_0000u64, 0x1_9800_0000u64, 0x2_0000_0000u64];
        let pcs = [0x1_8b31_0ffcu64, 0x1_99e9_6fccu64, 0x2_0337_be28u64];
        let mut pages = [
            AlignedPage([0xd503_201fu32; 1024]),
            AlignedPage([0xd503_201fu32; 1024]),
            AlignedPage([0xd503_201fu32; 1024]),
        ];
        for (i, &pc) in pcs.iter().enumerate() {
            pages[i].0[((pc & 0xfff) >> 2) as usize] = 0x9ad3_6d08; // umin x8, x8, x19
        }
        let page_pas = [pages[0].0.as_ptr() as u64, pages[1].0.as_ptr() as u64, pages[2].0.as_ptr() as u64];
        let is_valid = |pa: u64| page_pas.contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.record_task_slide(task1, slide1), Some(slide1));
            assert_eq!(g.record_task_slide(task2, slide2), Some(slide2));
            for sub in sub_bases {
                assert!(g.register_band_pool(sub - crate::mem::USER_CSSC_BAND_POOL_SIZE));
            }
            for (i, &pc) in pcs.iter().enumerate() {
                // SAFETY: `pages[i]` is 4 KiB-aligned and live.
                let bytes = unsafe { std::slice::from_raw_parts(page_pas[i] as *const u8, 4096) };
                g.on_task_page_mapped(
                    task1,
                    (pc & !0xfff) + slide1,
                    page_pas[i],
                    bytes,
                    true,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                );
            }
            for (i, &pc) in pcs.iter().enumerate() {
                let ops = g.try_patch_task_site(
                    task1,
                    pc + slide1,
                    0x9ad3_6d08,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                );
                assert_eq!(ops.len, 2);
                let expected_band_base = sub_bases[i] - crate::mem::USER_CSSC_BAND_POOL_SIZE;
                assert_eq!(ops.ops[0].va, expected_band_base + slide1);
                assert_eq!(ops.ops[0].size, crate::mem::USER_CSSC_BAND_POOL_SIZE);
                assert_eq!(ops.ops[0].band_idx, Some(i as u8));
                assert_eq!(ops.ops[1].va, (pc & !0xfff) + slide1);
                assert_eq!(ops.ops[1].size, 4096);
                assert_eq!(ops.ops[1].band_idx, None);

                let retrap = g.try_patch_task_site(
                    task1,
                    pc + slide1,
                    0x9ad3_6d08,
                    &is_valid,
                    &flush_noop,
                    &patched_cnt,
                    &slack_cnt,
                );
                assert_eq!(retrap.len, 2);
                assert_eq!(retrap.ops[0], ops.ops[0]);
                assert_eq!(retrap.ops[1], ops.ops[1]);

                let fault_pc = expected_band_base + slide2 + crate::mem::USER_CSSC_BAND_POOL_SIZE - 4;
                drop(g);
                assert_eq!(
                    v95_user_trampoline_fault_op(task2, fault_pc, fault_pc),
                    Some(ShadowPatchOp {
                        va: expected_band_base + slide2,
                        offset: bands_fd_off + (i as u64) * crate::mem::USER_CSSC_BAND_POOL_SIZE,
                        size: crate::mem::USER_CSSC_BAND_POOL_SIZE,
                        band_idx: Some(i as u8),
                    })
                );
                g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    #[test]
    fn v95_user_cssc_band_overlap_disables_band() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct OverlapReset;
        impl Drop for OverlapReset {
            fn drop(&mut self) {
                init_user_cssc_band_pools(0, 0, 0);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
                g.exec_pages.clear();
                g.shadow_pages.clear();
                g.patched_pcs.clear();
                g.task_slides.clear();
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = OverlapReset;

        let task = 79u64;
        let slide = 0x0600_0000u64;
        let sub_base = 0x1_8800_0000u64;
        let band_base = sub_base - crate::mem::USER_CSSC_BAND_POOL_SIZE;
        let bands_buf = vec![0u32; (crate::mem::USER_CSSC_BAND_POOLS_SIZE / 4) as usize];
        let code_page = AlignedPage([0xd503_201fu32; 1024]);
        let code_pa = code_page.0.as_ptr() as u64;
        let is_valid = |pa: u64| pa == code_pa;
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);

        init_user_cssc_band_pools(bands_buf.as_ptr() as u64, crate::mem::USER_CSSC_BAND_POOLS_SIZE, 0x5500_0000);
        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.record_task_slide(task, slide), Some(slide));
            assert!(g.register_band_pool(band_base));
        }
        v95_check_guest_map_band_overlap(task, (band_base + 0x1000) + slide, 0x2000);
        {
            let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
            assert!(g.band_pools.bands[0].disabled);
            assert!(g.blocked_band_bases.contains(&band_base));

            // Second band at 0x1_9800_0000 is disabled if an exec page maps inside it later.
            let sub2 = 0x1_9800_0000u64;
            let band2 = sub2 - crate::mem::USER_CSSC_BAND_POOL_SIZE;
            assert!(g.register_band_pool(band2));
            assert!(!g.band_pools.bands[1].disabled);
            g.register_exec_page(band2 + 0x2000, code_pa, &is_valid, &flush_noop, &slack_cnt);
            assert!(g.band_pools.bands[1].disabled);
            assert!(g.blocked_band_bases.contains(&band2));
            let _ = patched_cnt;
        }
    }

    #[test]
    fn v95_terminal_exec_tail_recognizes_retaasppc_and_retabsppc() {
        assert!(is_terminal_exec_tail_insn(0x5500_001f)); // RETAASPPC #0
        assert!(is_terminal_exec_tail_insn(0x5520_041f)); // RETABSPPC #imm
        assert!(is_terminal_exec_tail_insn(0xd65f_0be0)); // RETAASPPCR x0
        assert!(is_terminal_exec_tail_insn(0xd65f_0fff)); // RETABSPPCR x31
        assert!(!is_terminal_exec_tail_insn(0x9400_0001)); // BL (not terminal)
    }

    #[test]
    fn v95_standalone_dylinker_pa_shadow_cache_lowers_and_reuses_across_tasks() {
        #[repr(align(4096))]
        struct AlignedPage([u32; 1024]);

        struct DylinkerTestReset {
            pauth_lr: bool,
            cpa: bool,
            cssc: bool,
            guest_seen: bool,
            shadow_before: u64,
            pool_stubs_before: u64,
            user_pages_before: u64,
            user_words_before: u64,
            tasks: [u64; 2],
        }
        impl Drop for DylinkerTestReset {
            fn drop(&mut self) {
                set_v95_host_features(self.pauth_lr, self.cpa, self.cssc);
                V95_GUEST_SEEN.store(self.guest_seen, Ordering::Release);
                V95_USER_CSSC_SHADOW_PAGES.store(self.shadow_before, Ordering::Relaxed);
                V95_USER_CSSC_POOL_STUBS.store(self.pool_stubs_before, Ordering::Relaxed);
                V95_USER_PAGES.store(self.user_pages_before, Ordering::Relaxed);
                V95_USER_WORDS.store(self.user_words_before, Ordering::Relaxed);
                let mut g = v95_user_cssc_state().write().unwrap_or_else(|e| e.into_inner());
                for t in self.tasks {
                    forget_task_cssc(&mut g, t);
                }
                g.pa_v95_shadows.clear();
                g.shadow_pool = UserCsscShadowPool::default();
            }
        }

        let _global_guard = V95_TEST_GLOBAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (task1, task2) = (u64::MAX - 31, u64::MAX - 32);
        let _reset = DylinkerTestReset {
            pauth_lr: v95_host_has_pauth_lr(),
            cpa: v95_host_has_cpa(),
            cssc: v95_host_has_cssc(),
            guest_seen: v95_guest_seen(),
            shadow_before: V95_USER_CSSC_SHADOW_PAGES.load(Ordering::Relaxed),
            pool_stubs_before: V95_USER_CSSC_POOL_STUBS.load(Ordering::Relaxed),
            user_pages_before: V95_USER_PAGES.load(Ordering::Relaxed),
            user_words_before: V95_USER_WORDS.load(Ordering::Relaxed),
            tasks: [task1, task2],
        };
        set_v95_host_features(false, false, false);

        // 1. MH_DYLINKER (filetype = 7) header registers standalone segment (sizeofcmds = 4416 -> code_lo +0x1160, safe_lo +0x2000).
        let hdr = build_test_standalone_exec_hdr(0, 0x3000, 4416, 0x1190, 0x1e70, 0, xh_core::insn::MH_DYLINKER, false);
        assert_eq!(parse_standalone_exec_header(&hdr), Some((0x1160, 0x2000, 0x3000, Vec::new())));

        // Page 1 (< safe_lo): words < 88 are load-command padding (untouched); words >= 88 hold PAuth_LR + CPA + CSSC.
        let mut page1 = AlignedPage([0u32; 1024]);
        page1.0[..980].fill(0x9100_4020);
        page1.0[10] = 0xdac1_a7fe; // inside 0..32+sizeofcmds -> must stay verbatim
        page1.0[90] = 0xdac1_a7fe; // pacibsppc -> NOP in PA shadow
        page1.0[94] = 0x9a08_2f1a; // addpt x26, x24, x8, lsl #3 -> ADD in PA shadow
        page1.0[95] = 0x9ad3_6d08; // umin x8, x8, x19 -> CSSC (untouched in shared PA shadow)
        page1.0[98] = 0x5520_011f; // retabsppc #8 -> RET in PA shadow
        page1.0[980] = 0xd65f_03c0;
        let orig_p1 = page1.0;
        let orig_p1_fp = page_fingerprint(&orig_p1);

        // Page 2 (>= safe_lo): proven PAuth_LR + CPA + CSSC code page.
        let mut page2 = AlignedPage([0x9100_4020u32; 1024]);
        page2.0[0] = 0xdac1_a7fe; // pacibsppc -> NOP
        page2.0[4] = 0x9a08_2f1a; // addpt -> ADD
        page2.0[5] = 0x9ad3_6d08; // umin -> CSSC
        page2.0[8] = 0x5520_011f; // retabsppc #8 -> RET
        let orig_p2 = page2.0;
        let orig_p2_fp = page_fingerprint(&orig_p2);

        let hdr_pa = hdr.as_ptr() as u64;
        let p1_pa = page1.0.as_ptr() as u64;
        let p2_pa = page2.0.as_ptr() as u64;
        let is_valid = |pa: u64| [hdr_pa, p1_pa, p2_pa].contains(&pa);
        let flush_noop = |_: u64, _: usize| {};
        let patched_cnt = AtomicU64::new(0);
        let slack_cnt = AtomicU64::new(0);
        let rx = xnuhost_abi::XH_PROT_READ | xnuhost_abi::XH_PROT_EXEC;

        // SAFETY: `page1` stays live and unaliased across this read slice.
        let p1_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p1_pa as *const u8, 4096) };
        // SAFETY: `page2` stays live and unaliased across this read slice.
        let p2_bytes: &[u8] = unsafe { std::slice::from_raw_parts(p2_pa as *const u8, 4096) };

        let mut sh = TestShadowPool::new(16, 0x2800_0000);
        let mut st = V95UserCsscState::default();
        sh.attach(&mut st);

        let va1 = 0x1_0400_0000u64;
        let va2 = 0x1_0600_0000u64;

        assert_eq!(
            st.on_task_page_mapped_ex(
                task1,
                va1,
                hdr_pa,
                &hdr,
                false,
                xnuhost_abi::XH_PROT_READ,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            None
        );
        let seg1 = &st.task_exec_segs.get(&task1).expect("MH_DYLINKER must register seg")[0];
        assert_eq!((seg1.code_lo, seg1.safe_lo, seg1.seg_end), (va1 + 0x1160, va1 + 0x2000, va1 + 0x3000));

        // 2. First task RX map lowers PAuth_LR + CPA in PA shadow while guest RAM stays untouched.
        let (p1_pa_off, p1_fp_out) = st
            .on_task_page_mapped_ex(
                task1,
                va1 + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .expect("page1 RX map creates PA shadow");
        assert_eq!(p1_fp_out, orig_p1_fp);
        assert_eq!(page1.0, orig_p1);
        assert_eq!(sh.word(p1_pa_off, 10), 0xdac1_a7fe);
        assert_eq!(sh.word(p1_pa_off, 90), 0xd503_201f);
        assert_eq!(sh.word(p1_pa_off, 94), 0x8b08_0f1a);
        assert_eq!(sh.word(p1_pa_off, 95), 0x9ad3_6d08);
        assert_eq!(sh.word(p1_pa_off, 98), 0xd65f_03c0);

        let (p2_pa_off, p2_fp_out) = st
            .on_task_page_mapped_ex(
                task1,
                va1 + 0x2000,
                p2_pa,
                p2_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .expect("page2 RX map creates PA shadow via PAuth_LR anchor");
        assert_eq!(p2_fp_out, orig_p2_fp);
        assert_eq!(page2.0, orig_p2);
        assert_eq!(sh.word(p2_pa_off, 0), 0xd503_201f);
        assert_eq!(sh.word(p2_pa_off, 4), 0x8b08_0f1a);
        assert_eq!(sh.word(p2_pa_off, 5), 0x9ad3_6d08);
        assert_eq!(sh.word(p2_pa_off, 8), 0xd65f_03c0);
        assert_eq!(st.pa_v95_shadows.len(), 2);
        assert_eq!(st.shadow_pool.next_slot, 2);

        // 3. Second task mapping same page_pa at a different ASLR VA returns exact same fd_off with zero new slots.
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2,
                hdr_pa,
                &hdr,
                false,
                xnuhost_abi::XH_PROT_READ,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            None
        );
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2 + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            Some((p1_pa_off, orig_p1_fp))
        );
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2 + 0x2000,
                p2_pa,
                p2_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            Some((p2_pa_off, orig_p2_fp))
        );
        assert_eq!(st.shadow_pool.next_slot, 2);
        assert!(st.shadow_pool.free_slots.is_empty());

        // 5. Patching a CSSC site in task 1 creates a per-task shadow page without mutating the shared PA shadow slot.
        let ops1 = st.try_patch_task_site(
            task1,
            va1 + 0x1000 + 95 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops1.len, 2);
        let task1_p1_sh_off = ops1.ops[1].offset;
        assert_ne!(task1_p1_sh_off, p1_pa_off);
        assert_eq!(sh.word(task1_p1_sh_off, 95) & 0xfc00_0000, 0x1400_0000);
        assert_eq!(sh.word(p1_pa_off, 95), 0x9ad3_6d08);
        assert_eq!(page1.0, orig_p1);
        assert_eq!(
            st.on_task_page_mapped_ex(
                task1,
                va1 + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            Some((task1_p1_sh_off, orig_p1_fp))
        );
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2 + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            Some((p1_pa_off, orig_p1_fp))
        );

        // Also verify standalone >= safe_lo CSSC shadow lowers PAuth_LR + CPA in its per-task shadow slot.
        let ops2 = st.try_patch_task_site(
            task1,
            va1 + 0x2000 + 5 * 4,
            0x9ad3_6d08,
            &is_valid,
            &flush_noop,
            &patched_cnt,
            &slack_cnt,
        );
        assert_eq!(ops2.len, 2);
        let task1_p2_sh_off = ops2.ops[1].offset;
        assert_ne!(task1_p2_sh_off, p2_pa_off);
        assert_eq!(sh.word(task1_p2_sh_off, 0), 0xd503_201f);
        assert_eq!(sh.word(task1_p2_sh_off, 4), 0x8b08_0f1a);
        assert_eq!(sh.word(task1_p2_sh_off, 5) & 0xfc00_0000, 0x1400_0000);
        assert_eq!(sh.word(task1_p2_sh_off, 8), 0xd65f_03c0);
        assert_eq!(sh.word(p2_pa_off, 5), 0x9ad3_6d08);

        // Forgetting task 1 frees only task 1's per-task slots, leaving shared PA shadow entries intact for task 2.
        forget_task_cssc(&mut st, task1);
        assert_eq!(st.shadow_pool.free_slots.len(), 3);
        assert_eq!(st.pa_v95_shadows.len(), 2);
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2 + 0x1000,
                p1_pa,
                p1_bytes,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            Some((p1_pa_off, orig_p1_fp))
        );

        // 4. Modifying guest PA bytes invalidates stale cache entry.
        page2.0[1] = 0x9100_0420;
        let new_fp = page_fingerprint(&page2.0);
        assert_ne!(new_fp, orig_p2_fp);
        // SAFETY: `page2` is aligned, initialized, and no other slice borrows it.
        let p2_bytes_reloaded: &[u8] = unsafe { std::slice::from_raw_parts(p2_pa as *const u8, 4096) };
        let (reloaded_off, reloaded_fp) = st
            .on_task_page_mapped_ex(
                task2,
                va2 + 0x2000,
                p2_pa,
                p2_bytes_reloaded,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            )
            .expect("stale PA shadow is invalidated and re-populated for modified PAuth_LR page");
        assert_eq!(reloaded_fp, new_fp);
        assert_eq!(sh.word(reloaded_off, 1), 0x9100_0420);
        assert_eq!(sh.word(reloaded_off, 0), 0xd503_201f);

        // Mutating page2 to plain non-v95 code removes the stale PA cache entry and frees its slot cleanly.
        page2.0.fill(0xd503_201f);
        let free_before = st.shadow_pool.free_slots.len();
        // SAFETY: see above (`page2`).
        let p2_bytes_plain: &[u8] = unsafe { std::slice::from_raw_parts(p2_pa as *const u8, 4096) };
        assert_eq!(
            st.on_task_page_mapped_ex(
                task2,
                va2 + 0x2000,
                p2_pa,
                p2_bytes_plain,
                true,
                rx,
                &is_valid,
                &flush_noop,
                &patched_cnt,
                &slack_cnt,
            ),
            None
        );
        assert!(!st.pa_v95_shadows.contains_key(&(p2_pa & !0xfff)));
        assert_eq!(st.shadow_pool.free_slots.len(), free_before + 1);
    }
}
