// SPDX-License-Identifier: MIT
//! AArch64 instruction decoding (`insn.c`) for the two things xnuhost emulates in kernel context: integer loads and
//! stores that hit a trapped device page, and system-register accesses that are undefined at EL0. Encodings: Arm ARM
//! (DDI 0487), C4.1 "A64 instruction set encoding". Also the TPIDRRO_EL0 text fixup of iOS's code pages.

use std::sync::atomic::{AtomicBool, Ordering};
/// An integer load or store (`xh_mem_insn`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemInsn {
    /// A load (to `rt`) or a store (from `rt`).
    pub load: bool,
    /// Access bytes: 1, 2, 4, 8.
    pub size: u32,
    /// The data register; 31 is the zero register.
    pub rt: u32,
    /// A sign-extending load.
    pub sign_extend: bool,
    /// Sign-extend to 64 bits (else 32).
    pub to64: bool,
    /// Pre/post index: the base is updated by `offset`.
    pub writeback: bool,
    /// The base register (31 = sp).
    pub rn: u32,
    /// The writeback amount.
    pub offset: i64,
    /// ldp/stp: the second register `rt2` at address + size.
    pub pair: bool,
    /// The second register of a pair.
    pub rt2: u32,
}

impl MemInsn {
    /// A loaded value `v` of `size` bytes extended as the instruction says.
    pub fn extend(&self, mut v: u64) -> u64 {
        if self.sign_extend && self.size < 8 {
            let bits = self.size * 8;
            if v & (1u64 << (bits - 1)) != 0 {
                v |= !0u64 << bits;
            }
            if !self.to64 {
                v &= 0xffff_ffff;
            }
        }
        v
    }
}

/// Decodes an AArch64 integer load/store (`xh_decode_mem`); `None` for anything else (SIMD, exclusive, prfm, ...).
pub fn decode_mem(insn: u32) -> Option<MemInsn> {
    let mut m = MemInsn { rt: insn & 31, rn: (insn >> 5) & 31, ..MemInsn::default() };
    if insn & (1 << 26) != 0 {
        return None; // SIMD&FP register
    }
    let size = insn >> 30;
    let opc = (insn >> 22) & 3;

    let imm9 = insn & 0x3b20_0000 == 0x3800_0000; // register, imm9 (unscaled, pre, post)
    if insn & 0x3b00_0000 == 0x3900_0000      // register, unsigned immediate
        || imm9
        || insn & 0x3b20_0c00 == 0x3820_0800
    // register, register offset
    {
        let kind = (insn >> 10) & 3;
        if imm9 && kind == 2 {
            return None; // unprivileged (ldtr/sttr)
        }
        if size == 3 && opc >= 2 {
            return None; // prfm, and opc 3 with size 3
        }
        m.size = 1 << size;
        m.load = opc != 0;
        m.sign_extend = opc >= 2;
        m.to64 = opc == 2 || (opc == 1 && size == 3);
        if opc == 3 && size == 2 {
            return None;
        }
        if imm9 && (kind == 1 || kind == 3) {
            m.writeback = true;
            m.offset = i64::from((insn >> 12) & 0x1ff);
            if m.offset & 0x100 != 0 {
                m.offset -= 0x200;
            }
        }
        return Some(m);
    }
    if insn & 0x3a00_0000 == 0x2800_0000 {
        // pair: stp/ldp/ldpsw
        let popc = insn >> 30;
        let kind = (insn >> 23) & 3;
        let load = insn & (1 << 22) != 0;
        if popc == 3 || (popc == 1 && !load) {
            return None;
        }
        m.pair = true;
        m.rt2 = (insn >> 10) & 31;
        m.size = if popc == 2 { 8 } else { 4 };
        m.load = load;
        m.sign_extend = popc == 1;
        m.to64 = popc != 0;
        if kind == 1 || kind == 3 {
            m.writeback = true;
            let mut imm7 = i64::from((insn >> 15) & 0x7f);
            if imm7 & 0x40 != 0 {
                imm7 -= 0x80;
            }
            m.offset = imm7 * i64::from(m.size);
        }
        return Some(m);
    }
    None
}

/// The key of a system register (`XH_SYSREG`): op0 << 14 | op1 << 11 | CRn << 7 | CRm << 3 | op2.
pub const fn sysreg(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    op0 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2
}

/// An mrs/msr with a register operand (`xh_sys_insn`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SysInsn {
    /// mrs (to `rt`) or msr (from `rt`).
    pub read: bool,
    /// op0 (2 or 3).
    pub op0: u32,
    /// op1.
    pub op1: u32,
    /// CRn.
    pub crn: u32,
    /// CRm.
    pub crm: u32,
    /// op2.
    pub op2: u32,
    /// The general register.
    pub rt: u32,
}

impl SysInsn {
    /// The register's [`sysreg`] key (`xh_sys_key`).
    pub const fn key(&self) -> u32 {
        sysreg(self.op0, self.op1, self.crn, self.crm, self.op2)
    }
}

/// Decodes an mrs/msr with op0 = 2 or 3 (`xh_decode_sys`); `None` otherwise.
pub fn decode_sys(insn: u32) -> Option<SysInsn> {
    if insn & 0xffd0_0000 != 0xd510_0000 {
        return None;
    }
    Some(SysInsn {
        read: insn & (1 << 21) != 0,
        op0: 2 + ((insn >> 19) & 1),
        op1: (insn >> 16) & 7,
        crn: (insn >> 12) & 15,
        crm: (insn >> 8) & 15,
        op2: (insn >> 5) & 7,
        rt: insn & 31,
    })
}

/// `udf #0x5c80`: what [`text_fixup`] leaves in place of `svc #0x80` without seccomp (`XH_SVC_MARK`).
pub const SVC_MARK: u32 = 0x0000_5c80;
/// Set (the task factory, on a host without seccomp): [`text_fixup`] also turns `svc #0x80` into [`SVC_MARK`]
/// (`xh_text_fixup_svc`).
pub static TEXT_FIXUP_SVC: AtomicBool = AtomicBool::new(false);
/// Set when `non-pac-emu` is active on an ARMv8.0 host without hardware PAC: [`text_fixup`] also applies exact
/// 1-for-1 ARMv8.0 rewrites (PAC/AUT/XPAC/RETAA/BRAA/BLRAA/LDRAA/LDAPR/LDLAR/STLLR/DC CVAP/DIT) right after XNU's
/// code-signature validation so Apple's disk images and seals stay untouched while eliminating >96% of SIGILL traps.
/// Default `false`: zero overhead on hardware-PAC hosts like Galaxy S24 Ultra.
pub static TEXT_FIXUP_NON_PAC: AtomicBool = AtomicBool::new(false);
/// `svc #0x80`, iOS's system call.
const SVC_80: u32 = 0xd400_1001;
const NOP_INSN: u32 = 0xd503_201f;
const RET_INSN: u32 = 0xd65f_03c0;

/// Exact 1-for-1 ARMv8.0 replacement word for an ARMv8.1–v8.3 instruction (PAC identity semantics, RCpc -> RCsc,
/// LORegion -> acquire/release, DC CVAP -> DC CVAC, DIT -> NOP/0), or `None` if not a 1-word rewrite.
/// Use [`non_pac_one_word`] when `w` is known to be an executed instruction (e.g. a trapped kernel `pc`), and
/// [`non_pac_one_word_page_safe`] when scanning an entire 4 KiB `__TEXT` page that may also contain `__const` tables.
#[inline]
pub fn non_pac_one_word(w: u32) -> Option<u32> {
    if let Some(r) = non_pac_one_word_page_safe(w) {
        return Some(r);
    }
    // PACGA Xd, Xn, Xm (17 fixed bits) -> MOV Xd, XZR (or NOP for XZR).
    if w & 0xffe0_fc00 == 0x9ac0_3000 {
        let rd = w & 31;
        return Some(if rd == 31 { NOP_INSN } else { 0xd280_0000 | rd });
    }
    // LDRAA / LDRAB Xt, [Xn, #simm10*8]{!} (only 10 fixed bits -> 1-in-1024 collision rate on constant tables,
    // so only applied on confirmed executed code, never blind page scans).
    if w & 0xff20_0400 == 0xf820_0400 {
        let s = (w >> 22) & 1;
        let imm9 = (w >> 12) & 0x1ff;
        let wb = (w >> 11) & 1 != 0;
        let mut simm10 = ((s << 9) | imm9) as i32;
        if simm10 & 0x200 != 0 {
            simm10 -= 0x400;
        }
        let byte_off = simm10 * 8;
        let rn_rt = w & 0x3ff;
        if wb {
            if (-256..=255).contains(&byte_off) {
                return Some(0xf840_0c00 | (((byte_off as u32) & 0x1ff) << 12) | rn_rt);
            }
            return None;
        }
        if byte_off >= 0 {
            return Some(0xf940_0000 | (((byte_off as u32) / 8) << 10) | rn_rt);
        }
        if byte_off >= -256 {
            return Some(0xf840_0000 | (((byte_off as u32) & 0x1ff) << 12) | rn_rt);
        }
        return None;
    }
    None
}

/// High-specificity (>=20 fixed bits) subset of [`non_pac_one_word`] safe for blind 4 KiB `__TEXT` page scans
/// (`text_fixup`), avoiding 1-in-1024 `LDRAA`/`LDRAB` false positives on `__TEXT,__const` crypto/math tables.
#[inline]
pub fn non_pac_one_word_page_safe(w: u32) -> Option<u32> {
    // 1. ARMv8.3 PAC 1-source data-processing (pacia..xpacd): identity -> NOP.
    if w & 0xffff_0000 == 0xdac1_0000 {
        let opcode = (w >> 10) & 0x3f;
        let rn = (w >> 5) & 31;
        if opcode < 18 && (opcode < 8 || rn == 31) {
            return Some(NOP_INSN);
        }
        return None;
    }
    // 2. RETAA / RETAB -> RET.
    if w == 0xd65f_0bff || w == 0xd65f_0fff {
        return Some(RET_INSN);
    }
    // 3. BRAAZ / BRABZ / BLRAAZ / BLRABZ / BRAA / BRAB / BLRAA / BLRAB -> BR / BLR Xn.
    if (w & 0xffff_fc1f) == 0xd61f_081f
        || (w & 0xffff_fc1f) == 0xd61f_0c1f
        || (w & 0xffff_fc00) == 0xd71f_0800
        || (w & 0xffff_fc00) == 0xd71f_0c00
    {
        let rn = (w >> 5) & 31;
        return (rn != 31).then_some(0xd61f_0000 | (rn << 5));
    }
    if (w & 0xffff_fc1f) == 0xd63f_081f
        || (w & 0xffff_fc1f) == 0xd63f_0c1f
        || (w & 0xffff_fc00) == 0xd73f_0800
        || (w & 0xffff_fc00) == 0xd73f_0c00
    {
        let rn = (w >> 5) & 31;
        return (rn != 31).then_some(0xd63f_0000 | (rn << 5));
    }
    // 4. ARMv8.3 RCpc LDAPR{B,H} -> ARMv8.0 RCsc LDAR{B,H} (stronger ordering, exact result).
    if w & 0x3fff_fc00 == 0x38bf_c000 {
        return Some((w & 0xc000_03ff) | 0x08df_fc00);
    }
    // 5. ARMv8.1 LORegion LDLAR{B,H} / STLLR{B,H} -> LDAR / STLR (set bit 15).
    if (w & 0x3fff_fc00) == 0x08df_7c00 || (w & 0x3fff_fc00) == 0x089f_7c00 {
        return Some(w | (1 << 15));
    }
    // 6. ARMv8.2 DPB DC CVAP -> DC CVAC (sys #3, c7, c12, #1 -> sys #3, c7, c10, #1).
    if w & 0xffff_ffe0 == 0xd50b_7c20 {
        return Some(0xd50b_7a20 | (w & 31));
    }
    // 7. ARMv8.4 DIT: msr DIT, #imm / msr DIT, xN -> NOP; mrs xN, DIT -> mov xN, #0.
    if w == 0xd503_415f || w == 0xd503_405f || (w & 0xffff_ffe0) == 0xd51b_42a0 {
        return Some(NOP_INSN);
    }
    if w & 0xffff_ffe0 == 0xd53b_42a0 {
        let rt = w & 31;
        return Some(if rt == 31 { NOP_INSN } else { 0xd280_0000 | rt });
    }
    None
}

/// Exact 1-for-1 ARMv8.0 / ARMv8.3 replacement word for an ARMv9.4/9.5 instruction (`FEAT_PAuth_LR`, `FEAT_CPA`,
/// and `Rd == XZR/WZR` forms of `FEAT_CSSC`).
///
/// `FEAT_PAuth_LR` lowers to NOP/RET matching `xnuhost_abi::stub::emulate_v95_kind` identically so functions that
/// straddle unrewritten header/FIPS pages never hit a mixed sign/auth state.
#[inline]
pub fn v95_one_word(w: u32) -> Option<u32> {
    // 1. FEAT_PAuth_LR PAC/AUT NOP forms -> NOP.
    if (w & 0xffff_fbff) == 0xdac1_a3fe      // paciasppc / pacibsppc
        || (w & 0xffff_fbff) == 0xdac1_83fe  // pacnbiasppc / pacnbibsppc
        || (w & 0xffff_fbff) == 0xdac1_8bfe  // pacia171615 / pacib171615
        || (w & 0xffff_fbff) == 0xdac1_bbfe  // autia171615 / autib171615
        || (w & 0xffff_f81f) == 0xdac1_901e  // autiasppcr Xm / autibsppcr Xm
        || (w & 0xffc0_001f) == 0xf380_001f
    // autiasppc #imm / autibsppc #imm
    {
        return Some(NOP_INSN);
    }

    // 2. FEAT_PAuth_LR authenticating returns -> RET (exclude native ARMv8.3 retaa/retab where Rm == 31).
    if (w & 0xffc0_001f) == 0x5500_001f || ((w & 0xffff_fbe0) == 0xd65f_0be0 && (w & 31) != 31) {
        return Some(RET_INSN);
    }

    // 3. FEAT_CPA ADDPT / SUBPT -> ADD / SUB (shifted reg for GPRs, extended UXTX #0..4 when SP is used).
    if (w & 0xbfe0_e000) == 0x9a00_2000 {
        let is_sub = (w >> 30) & 1;
        let rm = (w >> 16) & 31;
        let shift = (w >> 10) & 7;
        let rn = (w >> 5) & 31;
        let rd = w & 31;
        if rn != 31 && rd != 31 {
            return Some(0x8b00_0000 | (is_sub << 30) | (rm << 16) | (shift << 10) | (rn << 5) | rd);
        }
        if shift <= 4 {
            return Some(0x8b20_6000 | (is_sub << 30) | (rm << 16) | (shift << 10) | (rn << 5) | rd);
        }
        return None;
    }

    // 4. FEAT_CPA MADDPT / MSUBPT -> MADD / MSUB (31 is XZR in all 4 register fields for both encodings).
    if (w & 0xffe0_0000) == 0x9b60_0000 {
        return Some(0x9b00_0000 | (w & 0x001f_ffff));
    }

    // 5. FEAT_CSSC writing to zero register (Rd == 31) -> NOP.
    if (w & 31) == 31
        && ((w & 0x7fe0_f000) == 0x1ac0_6000
            || (w & 0x7ff0_0000) == 0x11c0_0000
            || (w & 0x7fff_fc00) == 0x5ac0_1800
            || (w & 0x7fff_fc00) == 0x5ac0_1c00
            || (w & 0x7fff_fc00) == 0x5ac0_2000)
    {
        return Some(NOP_INSN);
    }

    None
}

/// Fast 32-bit prologue anchor check: returns `true` iff any word in `words` is `pacibsppc`, `paciasppc`,
/// `pacnbibsppc`, or `pacnbiasppc` (exact 32-bit encodings used to detect iOS 27.2+ A20/v9.5 images with ~0 cost
/// on earlier images such as S24 Ultra's `24A446`).
#[inline]
pub fn page_has_pauth_lr_anchor(words: &[u32]) -> bool {
    words.iter().any(|&w| (w & 0xffff_dbff) == 0xdac1_83fe)
}

/// Returns `true` iff `w` encodes one of the five ARMv9.4/9.5 `FEAT_CSSC` integer instructions
/// (`SMAX/UMAX/SMIN/UMIN` register or immediate, `CTZ`, `CNT`, or `ABS`).
#[inline]
pub const fn is_v95_cssc_insn(w: u32) -> bool {
    (w & 0x7fe0_f000) == 0x1ac0_6000
        || (w & 0x7ff0_0000) == 0x11c0_0000
        || (w & 0x7fff_fc00) == 0x5ac0_1800
        || (w & 0x7fff_fc00) == 0x5ac0_1c00
        || (w & 0x7fff_fc00) == 0x5ac0_2000
}

/// Returns `true` when `words[..end_word]` is proven executable AArch64 code rather than a header, ASCII/rodata,
/// or unwind table: rejects Mach-O/dyld cache headers and `end_word < 16`, and requires either a `FEAT_PAuth_LR`
/// prologue anchor or `>= 2` function markers with `>= 85%` common AArch64 instructions.
pub fn is_proven_v95_code_page(words: &[u32], end_word: usize) -> bool {
    if end_word < 16 || end_word > words.len() {
        return false;
    }
    let slice = &words[..end_word];
    if is_macho_header_page(slice) {
        return false;
    }
    if slice.len() >= 2
        && slice[0] == u32::from_le_bytes(*b"dyld")
        && (slice[1] == u32::from_le_bytes(*b"_v1 ") || slice[1] == u32::from_le_bytes(*b"_v1a"))
    {
        return false;
    }
    if page_has_pauth_lr_anchor(slice) {
        return true;
    }
    let mut fn_markers = 0u32;
    let mut common_words = 0usize;
    for &w in slice {
        if is_fn_marker(w) {
            fn_markers = fn_markers.saturating_add(1);
        }
        if is_common_arm64_insn(w) {
            common_words += 1;
        }
    }
    fn_markers >= 2 && common_words * 100 >= end_word * 85
}

/// Returns `true` iff `words[idx]` is a `FEAT_CSSC` instruction past `code_start` surrounded by executable code
/// (`neighbor_common_count >= 6`), guarding 11-bit CSSC immediate encodings against inline literal pools.
#[inline]
pub fn is_v95_cssc_code_word(words: &[u32], code_start: usize, idx: usize) -> bool {
    idx >= code_start
        && idx < words.len()
        && is_v95_cssc_insn(words[idx])
        && neighbor_common_count(words, code_start, idx) >= 6
}

#[inline]
fn is_ascii4(w: u32) -> bool {
    let b = w.to_le_bytes();
    let mut nul = false;
    for &c in &b {
        if c == 0 {
            nul = true;
        } else if nul || !(0x20..=0x7e).contains(&c) {
            return false;
        }
    }
    true
}

/// Returns `true` when `w` falls in a common executable AArch64 instruction class (used as a neighborhood sanity
/// guard so short-bit encodings like 11-bit `ADDPT` or 15-bit `RETABSPPC` never alter `__TEXT,__const` data).
#[inline]
fn is_common_arm64_insn(w: u32) -> bool {
    if w == 0 || w == u32::MAX || is_ascii4(w) {
        return false;
    }
    // Branches, exceptions, system
    if (w & 0x7c00_0000) == 0x1400_0000         // B / BL
        || (w & 0x7e00_0000) == 0x3400_0000      // CBZ / CBNZ
        || (w & 0x7e00_0000) == 0x3600_0000      // TBZ / TBNZ
        || (w & 0xff00_0010) == 0x5400_0000      // B.cond
        || (w & 0xffc0_001f) == 0x5500_001f      // RET*SPPC #imm
        || (w & 0xfe00_0000) == 0xd600_0000      // BR / BLR / RET / RETAA / RETAB / BRAA*
        || (w & 0xff00_0000) == 0xd400_0000      // SVC / BRK / HLT
        || (w & 0xff00_0000) == 0xd500_0000      // NOP / HINT / BTI / PAC*SP / MRS / MSR / SYS
        || (w & 0xffc0_001f) == 0xf380_001f
    // AUT*SPPC #imm
    {
        return true;
    }
    // Data processing immediate: ADR/ADRP, ADD/SUB, LOGICAL, MOVZ/MOVN/MOVK, BFM/EXTR, CSSC imm
    if (w & 0x1f00_0000) == 0x1000_0000
        || (w & 0x1f80_0000) == 0x1100_0000
        || (w & 0x7ff0_0000) == 0x11c0_0000
        || (w & 0x1f80_0000) == 0x1200_0000
        || ((w & 0x1f80_0000) == 0x1280_0000 && ((w >> 29) & 3) != 1)
        || (w & 0x1f00_0000) == 0x1300_0000
    {
        return true;
    }
    // Loads and stores (GP & SIMD: atomics, literals, pairs, imm9, unsigned imm12, reg offset)
    if (w & 0x3f00_0000) == 0x0800_0000
        || (w & 0x3b00_0000) == 0x1800_0000
        || (w & 0x3a00_0000) == 0x2800_0000
        || (w & 0x3b00_0000) == 0x3900_0000
        || (w & 0x3b20_0000) == 0x3800_0000
        || (w & 0x3b20_0c00) == 0x3820_0800
        || (w & 0x3fff_fc00) == 0x38bf_c000
    {
        return true;
    }
    // Data processing register (logical, add/sub, 2-src, 1-src, CSEL, ADC/SBC, ADDPT/SUBPT, CSSC, MADD/MADDPT)
    if (w & 0x1f00_0000) == 0x0a00_0000
        || (w & 0x1f00_0000) == 0x0b00_0000
        || (w & 0x1f00_0000) == 0x1a00_0000
        || (w & 0x1f00_0000) == 0x1b00_0000
    {
        return true;
    }
    // Scalar FP & AdvSIMD data processing (including Q=1 128-bit vector ops) and AdvSIMD ld/st structures
    (w & 0x9f00_0000) == 0x0e00_0000
        || (w & 0x9f00_0000) == 0x0f00_0000
        || (w & 0x9f00_0000) == 0x1e00_0000
        || (w & 0x9f00_0000) == 0x1f00_0000
        || (w & 0xbf00_0000) == 0x0c00_0000
        || (w & 0xbf00_0000) == 0x0d00_0000
}

#[inline]
fn is_fn_marker(w: u32) -> bool {
    (w & 0xffff_dbff) == 0xdac1_83fe // paciasppc / pacibsppc / pacnbiasppc / pacnbibsppc
        || (w & 0xffff_fbff) == 0xdac1_8bfe // pacia171615 / pacib171615
        || (w & 0xffff_fbff) == 0xdac1_bbfe // autia171615 / autib171615
        || (w & 0xffff_f81f) == 0xdac1_901e // autiasppcr / autibsppcr
        || ((w & 0xffff_fbe0) == 0xd65f_0be0 && (w & 31) != 31) // retaasppcr / retabsppcr
        || w == 0xd503_237f // pacibsp
        || w == 0xd503_233f // paciasp
        || (w & 0xffff_ff3f) == 0xd503_241f // bti
        || w == 0xd65f_03c0 // ret
        || w == 0xd65f_0fff // retab
        || w == 0xd65f_0bff // retaa
        || (w & 0xffc0_7fff) == 0xa900_7bfd // stp x29, x30, [sp, #imm]
        || (w & 0xffc0_7fff) == 0xa980_7bfd // stp x29, x30, [sp, #imm]!
        || (w & 0xffc0_7fff) == 0xa940_7bfd // ldp x29, x30, [sp, #imm]
        || (w & 0xffc0_7fff) == 0xa8c0_7bfd // ldp x29, x30, [sp], #imm
        || (w & 0xffc0_03ff) == 0x9100_03fd // mov x29, sp / add x29, sp, #imm
}

#[inline]
fn neighbor_common_count(orig: &[u32], code_start: usize, idx: usize) -> usize {
    if orig.len() <= code_start {
        return 0;
    }
    let last = orig.len() - 1;
    let (lo, hi) = if last - code_start <= 8 {
        (code_start, last)
    } else {
        let mut lo = idx.saturating_sub(4).max(code_start);
        let mut hi = lo + 8;
        if hi > last {
            hi = last;
            lo = hi - 8;
        }
        (lo, hi)
    };
    let mut count = 0usize;
    for (j, &w) in orig.iter().enumerate().take(hi + 1).skip(lo) {
        if j != idx && is_common_arm64_insn(w) {
            count += 1;
        }
    }
    count
}

/// Lowers ARMv9.4/9.5 instructions (`FEAT_PAuth_LR`, `FEAT_CPA`) on a code page starting at `code_start` while
/// protecting `__TEXT,__const` data tables from accidental short-opcode matches.
///
/// Returns `(rewritten_word_count, original_words)` with `(word_index, original_word)` pairs for XNU's
/// `non_pac_originals` CS-hash undo table.
pub fn text_fixup_v95(
    words: &mut [u32],
    code_start: usize,
    lower_pauth_lr: bool,
    lower_cpa: bool,
) -> (u32, Vec<(u16, u32)>) {
    if (!lower_pauth_lr && !lower_cpa) || code_start >= words.len() {
        return (0, Vec::new());
    }
    let mut stack_orig = [0u32; 1024];
    let mut heap_orig = Vec::new();
    let orig: &[u32] = if words.len() <= stack_orig.len() {
        stack_orig[..words.len()].copy_from_slice(words);
        &stack_orig[..words.len()]
    } else {
        heap_orig.extend_from_slice(words);
        &heap_orig
    };

    // Pass 1: find exact 47-bit verified (pac{i,nbi}{a,b}sppc .. {ret,aut}{a,b}sppc #imm) spans and count markers.
    let mut proven = [0u64; 16];
    let mut heap_proven = Vec::new();
    let use_heap_proven = orig.len() > 1024;
    if use_heap_proven {
        heap_proven.resize(orig.len().div_ceil(64), 0u64);
    }
    let mark_proven = |i: usize, p: &mut [u64; 16], hp: &mut Vec<u64>| {
        if use_heap_proven {
            hp[i >> 6] |= 1u64 << (i & 63);
        } else {
            p[i >> 6] |= 1u64 << (i & 63);
        }
    };
    let is_proven = |i: usize, p: &[u64; 16], hp: &[u64]| -> bool {
        if use_heap_proven {
            (hp[i >> 6] >> (i & 63)) & 1 != 0
        } else {
            (p[i >> 6] >> (i & 63)) & 1 != 0
        }
    };

    let mut fn_markers = 0u32;
    let mut common_words = 0usize;
    for (i, &w) in orig.iter().enumerate().skip(code_start) {
        if is_common_arm64_insn(w) {
            common_words += 1;
        }
        if is_fn_marker(w) {
            fn_markers = fn_markers.saturating_add(1);
        }
        let is_b_auth_ret = (w & 0xffe0_001f) == 0x5520_001f || (w & 0xffe0_001f) == 0xf3a0_001f;
        let is_a_auth_ret = (w & 0xffe0_001f) == 0x5500_001f || (w & 0xffe0_001f) == 0xf380_001f;
        if is_b_auth_ret || is_a_auth_ret {
            let imm16 = ((w >> 5) & 0xffff) as usize;
            if imm16 > 0 && i >= code_start + imm16 {
                let start = i - imm16;
                let pac_at = |w: u32| {
                    if is_b_auth_ret {
                        w == 0xdac1_a7fe || w == 0xdac1_87fe || w == 0xd503_237f
                    } else {
                        w == 0xdac1_a3fe || w == 0xdac1_83fe || w == 0xd503_233f
                    }
                };
                let prefix_ok = orig[start] == 0xd503_24ff || (orig[start] & 0xffff_ff3f) == 0xd503_241f;
                let ok = pac_at(orig[start]) || (prefix_ok && start < i && pac_at(orig[start + 1]));
                if ok {
                    for idx in start..=i {
                        mark_proven(idx, &mut proven, &mut heap_proven);
                    }
                }
            }
        }
    }
    let scan_len = orig.len() - code_start;
    let mostly_code = scan_len >= 64 && common_words * 100 >= scan_len * 88;

    // Pass 2: apply exact 1-for-1 lowerings on verified/code-surrounded instructions only.
    let mut count = 0u32;
    let mut saved = Vec::new();
    for (i, &w) in orig.iter().enumerate().skip(code_start) {
        if words[i] != w {
            continue;
        }
        let mut replace: Option<u32> = None;
        if lower_pauth_lr {
            // High-specificity 27..32-bit FEAT_PAuth_LR encodings: pac*sppc, pac*171615, aut*171615, *sppcr
            if (w & 0xffff_dbff) == 0xdac1_83fe
                || (w & 0xffff_fbff) == 0xdac1_8bfe
                || (w & 0xffff_fbff) == 0xdac1_bbfe
                || (w & 0xffff_f81f) == 0xdac1_901e
                || ((w & 0xffff_fbe0) == 0xd65f_0be0 && (w & 31) != 31)
            {
                replace = v95_one_word(w);
            } else if (w & 0xffc0_001f) == 0x5500_001f || (w & 0xffc0_001f) == 0xf380_001f {
                let imm16 = ((w >> 5) & 0xffff) as usize;
                let span_matches = is_proven(i, &proven, &heap_proven);
                let nbr = neighbor_common_count(orig, code_start, i);
                let prev_lo = i.saturating_sub(4).max(code_start);
                let prev_common = orig[prev_lo..i].iter().filter(|&&x| is_common_arm64_insn(x)).count();
                let epil_short = i.saturating_sub(3).max(code_start);
                let epil_wide = i.saturating_sub(12).max(code_start);
                let is_lr_restore = |x: u32| {
                    (x & 0xffc0_7fff) == 0xa940_7bfd
                        || (x & 0xffc0_7fff) == 0xa8c0_7bfd
                        || (x & 0xffc0_03ff) == 0xf940_03fe
                        || (x & 0xffe0_0fff) == 0xf840_07fe
                };
                let has_epilogue_restore = orig[epil_short..i].iter().any(|&x| is_lr_restore(x))
                    || (prev_common >= 3 && orig[epil_wide..i].iter().any(|&x| is_lr_restore(x)));
                let multi_page_code = imm16 < 0x8000
                    && ((imm16 > i - code_start
                        && (((fn_markers >= 2 || mostly_code) && nbr >= 6) || (fn_markers >= 1 && nbr >= 7)))
                        || ((fn_markers >= 1 || mostly_code)
                            && (has_epilogue_restore
                                || (imm16 > i - code_start && i >= code_start + 4 && prev_common == 4))));
                if span_matches || multi_page_code {
                    replace = v95_one_word(w);
                }
            }
        }
        if replace.is_none() && lower_cpa && ((w & 0xbfe0_e000) == 0x9a00_2000 || (w & 0xffe0_0000) == 0x9b60_0000) {
            let is_addpt = (w & 0xbfe0_e000) == 0x9a00_2000;
            let shift_ok = !is_addpt || ((w >> 10) & 7) <= 4 || (((w >> 5) & 31) != 31 && (w & 31) != 31);
            let allow = is_proven(i, &proven, &heap_proven)
                || (shift_ok && (fn_markers >= 2 || mostly_code) && neighbor_common_count(orig, code_start, i) >= 6);
            if allow {
                replace = v95_one_word(w);
            }
        }
        if let Some(repl) = replace {
            if repl != w {
                if i < 1024 {
                    saved.push((i as u16, w));
                }
                words[i] = repl;
                count += 1;
            }
        }
    }
    (count, saved)
}

/// Rewrites one page of iOS code (`xh_text_fixup`); returns the count of words changed.
///
/// iOS user code reads its thread-specific data base with `mrs xN, TPIDRRO_EL0` (0xd53bd060 | N). Linux leaves that
/// register 0 and user space cannot write it, so the host keeps the base in TPIDR_EL0 (`mrs xN, TPIDR_EL0` is
/// 0xd53bd040 | N) and rewrites the reads when the kernel maps a page executable. The risk is a data word in text that
/// happens to equal the encoding.
///
/// iOS itself uses TPIDR_EL0 for something else: XNU keeps the CPU number in its low 12 bits and _os_cpu_number()
/// reads it to pick a per-CPU slot (libmalloc's magazines, libdispatch). With the TSD base there the slot index would
/// be garbage, so those reads become `mov xN, #0`: every thread says CPU 0, which is always a valid slot (the number is
/// only a hint). A write of TPIDR_EL0 would destroy the TSD base and becomes a nop.
///
/// Each word is classified by its original value, so one pass is right; a second pass over the same page is not (it
/// would zero the TSD reads): the kernel fixes a page once, when it is first entered executable, and only pages of
/// code. A host with no seccomp (qemu-user) cannot trap a task's `svc`; there ([`TEXT_FIXUP_SVC`] set) `svc #0x80` also becomes
/// [`SVC_MARK`], which the task runner reports as the system call it stands for.
pub fn text_fixup(text: &mut [u32]) -> u32 {
    text_fixup_with(text, TEXT_FIXUP_NON_PAC.load(Ordering::Relaxed))
}

/// `MH_MAGIC_64` and `CPU_TYPE_ARM64`: the first two words of an arm64/arm64e Mach-O header.
const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
/// `MH_DYLIB` (`mach_header_64.filetype`, word 3).
pub const MH_DYLIB: u32 = 6;
/// `MH_DYLINKER` (`mach_header_64.filetype`, word 3; `/usr/lib/dyld`).
pub const MH_DYLINKER: u32 = 7;
/// `MH_BUNDLE` (`mach_header_64.filetype`, word 3).
pub const MH_BUNDLE: u32 = 8;
/// `MH_DYLIB_IN_CACHE` (bit 31 of `mach_header_64.flags`, word 6): set on every dylib inside Apple's dyld shared cache.
pub const MH_DYLIB_IN_CACHE: u32 = 0x8000_0000;

/// Whether `text` (one kernel page of code) begins with an arm64 Mach-O header.
///
/// For standalone executables/dylibs (`!is_dsc_dylib_header_page`), XNU's `exec` (`parse_machfile`, LC_CODE_SIGNATURE:
/// "validating initial pages", `cs_validate_range`) reads the header page with `read()` from RAM and hashes it without
/// `0025`'s `hosted_text_original()`, so a word changed in it fails the hash (`EBADEXEC` / lost `CS_VALID`).
///
/// Dyld shared-cache dylibs (`MH_DYLIB` + `MH_DYLIB_IN_CACHE`) are NEVER passed to `exec` (validated only through
/// `vm_page_validate_cs_mapped_slow` -> `hosted_text_original()`), and hot code such as `objc_msgSend` (`libobjc.A.dylib`
/// and `libobjcMsgSend*.dylib` at `+0x800`) and syscall stubs (`libsystem_kernel.dylib` at `+0x720`) live on page 0 right
/// after `32 + sizeofcmds`. Use [`dsc_dylib_header_end_word`] to preserve the Mach-O header and load commands while
/// lowering executable code after them.
#[inline]
pub fn is_macho_header_page(text: &[u32]) -> bool {
    text.len() >= 2 && text[0] == MH_MAGIC_64 && text[1] == CPU_TYPE_ARM64
}

/// Whether `text` begins with a dyld shared-cache dylib Mach-O header (`MH_MAGIC_64`, `CPU_TYPE_ARM64`, `MH_DYLIB`,
/// `MH_DYLIB_IN_CACHE`).
#[inline]
pub fn is_dsc_dylib_header_page(text: &[u32]) -> bool {
    is_macho_header_page(text) && text.len() >= 7 && text[3] == MH_DYLIB && (text[6] & MH_DYLIB_IN_CACHE) != 0
}

/// For a dyld shared-cache dylib header page ([`is_dsc_dylib_header_page`]), returns the first 32-bit word index past
/// `mach_header_64` and its load commands (`(32 + sizeofcmds).div_ceil(4)`, clamped to `text.len()`). Words below this
/// index are header metadata read by `dyld`/`libobjc`/`dladdr` and must stay intact; words at or above it are executable
/// `__TEXT` safe to lower on non-PAC hosts. Returns `None` for any other page.
#[inline]
pub fn dsc_dylib_header_end_word(text: &[u32]) -> Option<usize> {
    if !is_dsc_dylib_header_page(text) {
        return None;
    }
    let sizeofcmds = u64::from(text[5]);
    let end_bytes = 32u64.saturating_add(sizeofcmds);
    Some(end_bytes.div_ceil(4).min(text.len() as u64) as usize)
}

/// For any non-executable Mach-O image (`MH_DYLIB` standalone or in the dyld shared cache, or `MH_BUNDLE` plug-in)
/// whose page 0 begins with `mach_header_64`, returns the first 32-bit word index past `mach_header_64` and its load
/// commands (`(32 + sizeofcmds).div_ceil(4)`, clamped to `text.len()`). `MH_EXECUTE` is excluded because `exec`'s
/// `parse_machfile` re-hashes initial executable pages without `0025`'s `hosted_text_original()`.
#[inline]
pub fn non_exec_macho_header_end_word(text: &[u32]) -> Option<usize> {
    if !is_macho_header_page(text) || text.len() < 7 {
        return None;
    }
    if text[3] != MH_DYLIB && text[3] != MH_BUNDLE {
        return None;
    }
    let sizeofcmds = u64::from(text[5]);
    let end_bytes = 32u64.saturating_add(sizeofcmds);
    Some(end_bytes.div_ceil(4).min(text.len() as u64) as usize)
}

/// The page `exec` hashes the header range in: the hosted kernels' page (4 KiB). `parse_machfile` reads
/// `round_page(32 + sizeofcmds)` bytes with `vn_rdwr` and `cs_validate_range` checks them one kernel page at a time
/// against the native 4 KiB hash cache (`CONFIG_XNU_NATIVE_CS_HASH_CACHE`, `cs_validate_hash`: `PAGE_SHIFT == 12`
/// with a 16 KiB code directory). A page of the file past that is never hashed by exec, only at its fault, through
/// `0025`'s `hosted_text_original()`.
pub const EXEC_HASH_PAGE_BYTES: u64 = 4 << 10;

/// How far back from a mapped page a header can be whose hashed range still covers it: 64 KiB of load commands.
pub const MAX_SIGNED_HEADER_PAGES: u64 = 16;

/// The bytes from the start of a Mach-O file that exec hashes again at every exec, for a page that begins with an
/// arm64 Mach-O header ([`is_macho_header_page`]): the header and its load commands (`32 + sizeofcmds`), rounded up
/// to a whole kernel page ([`EXEC_HASH_PAGE_BYTES`]); `None` for any other page.
///
/// [`is_macho_header_page`] alone kept only the first 4 KiB page: a daemon whose load commands run past it has its
/// `__text` begin in the second page (24A446's usermanagerd: sizeofcmds 4416, `__text` at file offset 4520; keybagd:
/// 4320, 4520 -> 4416), which the non-PAC rewrites changed after its first run. Every later exec then found the
/// header range's hash wrong: the binary lost `CS_VALID` (AMFI's `vc: 0`, `Launch Constraint Violation ...
/// in-tc-with-constraint-category`) or was refused (`OS_REASON_EXEC` 1), and SpringBoard and backboardd waited forever
/// on RunningBoard, which waited on usermanagerd (the Xiaomi Mi A3, 2026-11-30).
///
/// Until 2026-12-01 this rounded up to 16 KiB (the code directory's page), which also kept the pages after the load
/// commands unrewritten: the first 8-12 KiB of every small executable's `__text` (its `__auth_stubs` `braa`, its
/// `retab`s) trapped on every execution, about 2-3.7 M in-stub traps a minute on the Mi A3 during SpringBoard's start.
pub fn macho_signed_header_bytes(text: &[u32]) -> Option<u64> {
    if !is_macho_header_page(text) || text.len() < 6 {
        return None;
    }
    let sizeofcmds = u64::from(text[5]); // mach_header_64: magic, cputype, cpusubtype, filetype, ncmds, sizeofcmds
    let end = 32 + sizeofcmds;
    Some(end.div_ceil(EXEC_HASH_PAGE_BYTES) * EXEC_HASH_PAGE_BYTES)
}

/// The fixup of one word of user code, or `None` to leave it: the TSD rewrites (and `svc` with `svc`), and with
/// `non_pac` also [`non_pac_one_word_page_safe`]'s 1-for-1 ARMv8.0 rewrites.
#[inline]
pub fn fixup_word(orig: u32, svc: bool, non_pac: bool) -> Option<u32> {
    let (insn, rt) = (orig & 0xffff_ffe0, orig & 31);
    match insn {
        _ if svc && orig == SVC_80 => Some(SVC_MARK),
        0xd53b_d060 => Some(0xd53b_d040 | rt), // mrs xN, TPIDRRO_EL0 -> mrs xN, TPIDR_EL0
        0xd53b_d040 => Some(0xd280_0000 | rt), // mrs xN, TPIDR_EL0   -> mov xN, #0
        0xd51b_d040 => Some(NOP_INSN),         // msr TPIDR_EL0, xN   -> nop
        _ if non_pac => non_pac_one_word_page_safe(orig),
        _ => None,
    }
}

/// [`text_fixup`] with the non-PAC rewrites chosen by the caller. A standalone Mach-O header page never gets them
/// ([`is_macho_header_page`] without [`is_dsc_dylib_header_page`]: exec would refuse the binary with `EBADEXEC`); its
/// PAC/LSE/RCpc words trap and are emulated instead. A dyld shared-cache dylib header page (`MH_DYLIB_IN_CACHE`) keeps
/// its Mach-O header and load commands (`0..dsc_dylib_header_end_word`) untouched and lowers executable code after them.
/// Without `non_pac` (every hardware-PAC host, e.g. the Galaxy S24 Ultra) nothing changes.
pub fn text_fixup_with(text: &mut [u32], non_pac: bool) -> u32 {
    let svc = TEXT_FIXUP_SVC.load(Ordering::Relaxed);
    if !non_pac {
        let mut count = 0;
        for word in text.iter_mut() {
            if let Some(repl) = fixup_word(*word, svc, false) {
                *word = repl;
                count += 1;
            }
        }
        return count;
    }
    if let Some(code_start) = dsc_dylib_header_end_word(text) {
        let mut count = 0;
        for word in text.iter_mut().skip(code_start) {
            if let Some(repl) = fixup_word(*word, svc, true) {
                *word = repl;
                count += 1;
            }
        }
        return count;
    }
    let allow_non_pac = !is_macho_header_page(text);
    let mut count = 0;
    for word in text.iter_mut() {
        if let Some(repl) = fixup_word(*word, svc, allow_non_pac) {
            *word = repl;
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    // test_xnuhost.c test_insn
    #[test]
    fn mem() {
        let m = decode_mem(0xb940_0001).unwrap(); // ldr w1, [x0]
        assert!(m.load && m.size == 4 && m.rt == 1 && m.rn == 0 && !m.sign_extend && !m.writeback);
        let m = decode_mem(0xf900_0462).unwrap(); // str x2, [x3, #8]
        assert!(!m.load && m.size == 8 && m.rt == 2 && m.rn == 3);
        let m = decode_mem(0x3866_68a4).unwrap(); // ldrb w4, [x5, x6]
        assert!(m.load && m.size == 1 && m.rt == 4);
        let m = decode_mem(0xb880_4507).unwrap(); // ldrsw x7, [x8], #4
        assert!(m.load && m.size == 4 && m.sign_extend && m.to64 && m.writeback && m.offset == 4 && m.rn == 8);
        let m = decode_mem(0x381f_fc20).unwrap(); // strb w0, [x1, #-1]!
        assert!(!m.load && m.size == 1 && m.writeback && m.offset == -1 && m.rn == 1);
        let m = decode_mem(0xa900_0801).unwrap(); // stp x1, x2, [x0]
        assert!(!m.load && m.pair && m.size == 8 && m.rt == 1 && m.rt2 == 2);
        let m = decode_mem(0x29c1_1003).unwrap(); // ldp w3, w4, [x0, #8]!
        assert!(m.load && m.pair && m.size == 4 && m.rt2 == 4 && m.writeback && m.offset == 8);
        let m = decode_mem(0x7940_0020).unwrap(); // ldrh w0, [x1]
        assert!(m.load && m.size == 2);
        assert!(decode_mem(0x3dc0_0000).is_none()); // ldr q0, [x0]
        assert!(decode_mem(0xf980_0000).is_none()); // prfm
        assert!(decode_mem(0x8b01_0000).is_none()); // add
    }

    #[test]
    fn sys() {
        let s = decode_sys(0xd538_d080).unwrap(); // mrs x0, tpidr_el1
        assert!(s.read && s.key() == sysreg(3, 0, 13, 0, 4) && s.rt == 0);
        let s = decode_sys(0xd51b_4223).unwrap(); // msr daif, x3
        assert!(!s.read && s.key() == sysreg(3, 3, 4, 2, 1) && s.rt == 3);
        assert!(decode_sys(0xd503_201f).is_none()); // nop
    }

    #[test]
    fn fixup() {
        // two TPIDRRO reads, a TPIDR read (iOS's CPU number), a TPIDRRO write (left alone), a TPIDR write
        let mut text = [0xd53b_d060, 0xd53b_d07e, 0xd53b_d043, 0xd51b_d060, 0xd51b_d049];
        assert_eq!(text_fixup(&mut text), 4);
        assert_eq!(text, [0xd53b_d040, 0xd53b_d05e, 0xd280_0003, 0xd51b_d060, 0xd503_201f]);
        // (the only test that sets the switch: the one above runs without svc words)
        let mut svc = [SVC_80, 0xd400_0001];
        TEXT_FIXUP_SVC.store(true, Ordering::Relaxed);
        let n = text_fixup(&mut svc);
        TEXT_FIXUP_SVC.store(false, Ordering::Relaxed);
        assert_eq!(n, 1);
        assert_eq!(svc, [SVC_MARK, 0xd400_0001]);
    }

    #[test]
    fn extend() {
        let ldrsw = decode_mem(0xb880_4507).unwrap();
        assert_eq!(ldrsw.extend(0xf00d_feed), 0xffff_ffff_f00d_feed);
        let ldr = decode_mem(0xb940_0001).unwrap();
        assert_eq!(ldr.extend(0xf00d_feed), 0xf00d_feed);
    }

    #[test]
    fn non_pac_one_word_rewrites() {
        // DP1 PAC/AUT/XPAC -> NOP
        assert_eq!(non_pac_one_word(0xdac1_0c11), Some(NOP_INSN)); // pacdb x17, x0
        assert_eq!(non_pac_one_word(0xdac1_47f1), Some(NOP_INSN)); // xpacd x17
                                                                   // PACGA x2, x0, x1 -> mov x2, #0
        assert_eq!(non_pac_one_word(0x9ac1_3002), Some(0xd280_0002));
        // RETAA / RETAB -> RET
        assert_eq!(non_pac_one_word(0xd65f_0bff), Some(RET_INSN));
        assert_eq!(non_pac_one_word(0xd65f_0fff), Some(RET_INSN));
        // BRAAZ x16 -> BR x16; BLRAA x16, x17 -> BLR x16
        assert_eq!(non_pac_one_word(0xd61f_0a1f), Some(0xd61f_0200));
        assert_eq!(non_pac_one_word(0xd73f_0a11), Some(0xd63f_0200));
        // LDRAA x0, [x1, #16] -> LDR x0, [x1, #16]; LDRAA x9, [x8, #56]! -> LDR x9, [x8, #56]!
        assert_eq!(non_pac_one_word(0xf820_2420), Some(0xf940_0820));
        assert_eq!(non_pac_one_word(0xf820_7d09), Some(0xf843_8d09));
        // LDAPR x0, [x1] -> LDAR x0, [x1]
        assert_eq!(non_pac_one_word(0xf8bf_c020), Some(0xc8df_fc20));
        // LDLAR x0, [x1] -> LDAR x0, [x1]; STLLR x0, [x1] -> STLR x0, [x1]
        assert_eq!(non_pac_one_word(0xc8df_7c20), Some(0xc8df_fc20));
        assert_eq!(non_pac_one_word(0xc89f_7c20), Some(0xc89f_fc20));
        // DC CVAP x0 -> DC CVAC x0; msr DIT, #1 -> NOP; mrs x3, DIT -> mov x3, #0
        assert_eq!(non_pac_one_word(0xd50b_7c20), Some(0xd50b_7a20));
        assert_eq!(non_pac_one_word(0xd503_415f), Some(NOP_INSN));
        assert_eq!(non_pac_one_word(0xd53b_42a3), Some(0xd280_0003));
        // Ordinary instructions untouched
        assert_eq!(non_pac_one_word(NOP_INSN), None);
        assert_eq!(non_pac_one_word(0xb940_0001), None);
        // Page-safe subset leaves LDRAA/PACGA untouched to prevent 1-in-1024 collisions on __TEXT,__const tables
        assert_eq!(non_pac_one_word_page_safe(0xf820_2420), None);
        assert_eq!(non_pac_one_word_page_safe(0x9ac1_3002), None);
        // text_fixup applies non_pac_one_word_page_safe only when TEXT_FIXUP_NON_PAC is set
        let mut page = [0xd65f_0bff, 0xf8bf_c020, 0xd53b_d060, 0xf820_2420];
        TEXT_FIXUP_NON_PAC.store(true, Ordering::Relaxed);
        let n = text_fixup(&mut page);
        TEXT_FIXUP_NON_PAC.store(false, Ordering::Relaxed);
        assert_eq!(n, 3);
        assert_eq!(page, [RET_INSN, 0xc8df_fc20, 0xd53b_d040, 0xf820_2420]);
    }

    #[test]
    fn macho_header_page_keeps_its_signed_words() {
        // A small executable's first page: the header, then __text with a RETAA, an LDAPR and a TPIDRRO read. exec
        // hashes this page again from RAM (EBADEXEC if it changed): only the TSD fixup, which every host makes.
        let mut page = [0xfeed_facf, 0x0100_000c, 0x8000_0002, 0xd65f_0bff, 0xf8bf_c020, 0xd53b_d060];
        assert!(is_macho_header_page(&page));
        assert_eq!(text_fixup_with(&mut page, true), 1);
        assert_eq!(page, [0xfeed_facf, 0x0100_000c, 0x8000_0002, 0xd65f_0bff, 0xf8bf_c020, 0xd53b_d040]);
        // Any other page of code gets the 1-for-1 rewrites; without non_pac (hardware PAC) it never does.
        let mut code = [0xd65f_0bff, 0xf8bf_c020, 0xd51b_d040];
        assert!(!is_macho_header_page(&code));
        let mut plain = code;
        assert_eq!(text_fixup_with(&mut plain, false), 1);
        assert_eq!(plain, [0xd65f_0bff, 0xf8bf_c020, NOP_INSN]);
        assert_eq!(text_fixup_with(&mut code, true), 3);
        assert_eq!(code, [RET_INSN, 0xc8df_fc20, NOP_INSN]);
        // An x86-64 or 32-bit header is not ours to skip
        assert!(!is_macho_header_page(&[0xfeed_facf, 0x0100_0007]));
        assert!(!is_macho_header_page(&[0xfeed_facf]));
        assert_eq!(fixup_word(0xd400_1001, true, false), Some(SVC_MARK));
        assert_eq!(fixup_word(0xd400_1001, false, true), None);
    }

    #[test]
    fn signed_header_bytes_cover_load_commands_past_the_first_page() {
        // 24A446's usermanagerd: 31 load commands, sizeofcmds 4416 (header ends at 4448, past 4 KiB): exec reads and
        // hashes round_page(4448) = 8 KiB on the 4 KiB hosted kernel, so page 1 (where `__text` begins) is hashed too.
        let mut page = vec![0u32; 1024];
        page[..6].copy_from_slice(&[0xfeed_facf, 0x0100_000c, 0x8000_0002, 2, 31, 4416]);
        assert_eq!(macho_signed_header_bytes(&page), Some(8 << 10));
        // Load commands that fit in page 0 (the usual case): only page 0, so pages 1..3 of `__text` get lowered
        // (2026-12-01: rounding to 16 KiB kept them, 2-3.7 M in-stub traps a minute on the Mi A3).
        page[5] = 2000;
        assert_eq!(macho_signed_header_bytes(&page), Some(4 << 10));
        page[5] = 4096 - 32;
        assert_eq!(macho_signed_header_bytes(&page), Some(4 << 10));
        page[5] = 4096 - 31;
        assert_eq!(macho_signed_header_bytes(&page), Some(8 << 10));
        // 16 KiB of load commands: 5 pages.
        page[5] = 16 << 10;
        assert_eq!(macho_signed_header_bytes(&page), Some(20 << 10));
        // Not a header (code, x86-64, too short): nothing.
        assert_eq!(macho_signed_header_bytes(&[0xd65f_0bff; 8]), None);
        assert_eq!(macho_signed_header_bytes(&[0xfeed_facf, 0x0100_0007, 0, 0, 0, 8]), None);
        assert_eq!(macho_signed_header_bytes(&[0xfeed_facf, 0x0100_000c]), None);
    }

    #[test]
    fn dsc_dylib_header_page_lowers_code_after_load_commands_and_preserves_header() {
        // Synthetic dyld shared-cache dylib page 0 (like libobjc.A.dylib / libobjcMsgSend*.dylib):
        // 32-byte mach_header_64 + 32 bytes of load commands (end = 64 bytes = word 16), then __text code.
        let mut page = [0u32; 32];
        page[0] = MH_MAGIC_64;
        page[1] = CPU_TYPE_ARM64;
        page[2] = 0x8000_0002; // arm64e
        page[3] = MH_DYLIB;
        page[4] = 1; // ncmds
        page[5] = 32; // sizeofcmds -> end at byte 64 (word 16)
        page[6] = MH_DYLIB_IN_CACHE | 0x0210_0085;
        // Put PAC/TSD-looking words INSIDE the load-command region (words 8..16): must NEVER be touched!
        page[10] = 0xdac1_1950; // autda x16, x10
        page[11] = 0xd53b_d060; // mrs x0, tpidrro_el0

        // Put real __text instructions AFTER load commands (words 16..): must be lowered!
        page[16] = 0xdac1_1950; // autda x16, x10 -> nop
        page[17] = 0xd71f_0e2a; // brab x17, x10 -> br x17
        page[18] = 0xd65f_0fff; // retab -> ret
        page[19] = 0xd53b_d060; // mrs x0, tpidrro_el0 -> mrs x0, tpidr_el0

        assert!(is_dsc_dylib_header_page(&page));
        assert_eq!(dsc_dylib_header_end_word(&page), Some(16));

        // Hardware-PAC mode (non_pac = false): never touches PAC words.
        let mut hw_pac = page;
        assert_eq!(text_fixup_with(&mut hw_pac, false), 2); // only TSD words (11, 19)
        assert_eq!(hw_pac[16], 0xdac1_1950);
        assert_eq!(hw_pac[17], 0xd71f_0e2a);
        assert_eq!(hw_pac[18], 0xd65f_0fff);

        // Non-PAC mode (non_pac = true): header + load commands (0..16) stay bit-exact; code (16..) is lowered.
        let mut non_pac = page;
        assert_eq!(text_fixup_with(&mut non_pac, true), 4);
        assert_eq!(non_pac[10], 0xdac1_1950, "load command bytes must never be altered");
        assert_eq!(non_pac[11], 0xd53b_d060, "load command bytes must never be altered");
        assert_eq!(non_pac[16], NOP_INSN);
        assert_eq!(non_pac[17], 0xd61f_0220); // br x17
        assert_eq!(non_pac[18], RET_INSN);
        assert_eq!(non_pac[19], 0xd53b_d040);

        // Standalone MH_DYLIB (no MH_DYLIB_IN_CACHE) and MH_EXECUTE with bit 31 are NOT DSC dylibs.
        let mut standalone_dylib = page;
        standalone_dylib[6] &= !MH_DYLIB_IN_CACHE;
        assert!(!is_dsc_dylib_header_page(&standalone_dylib));
        assert_eq!(dsc_dylib_header_end_word(&standalone_dylib), None);

        let mut fake_exec = page;
        fake_exec[3] = 2; // MH_EXECUTE
        assert!(!is_dsc_dylib_header_page(&fake_exec));
        assert_eq!(dsc_dylib_header_end_word(&fake_exec), None);
    }

    #[test]
    fn v95_one_word_rewrites() {
        // FEAT_PAuth_LR NOP forms -> NOP
        for w in
            [0xdac1_a7fe, 0xdac1_a3fe, 0xdac1_87fe, 0xdac1_83fe, 0xdac1_8bfe, 0xdac1_bbfe, 0xdac1_961e, 0xf3a0_045f]
        {
            assert_eq!(v95_one_word(w), Some(NOP_INSN), "w={w:#x}");
        }
        // FEAT_PAuth_LR return forms -> RET (native retaa/retab left alone)
        assert_eq!(v95_one_word(0x5520_04df), Some(RET_INSN)); // retabsppc #0x26
        assert_eq!(v95_one_word(0x5500_04df), Some(RET_INSN)); // retaasppc #0x26
        assert_eq!(v95_one_word(0xd65f_0ff0), Some(RET_INSN)); // retabsppcr x16
        assert_eq!(v95_one_word(0xd65f_0be2), Some(RET_INSN)); // retaasppcr x2
        assert_eq!(v95_one_word(0xd65f_0bff), None); // retaa
        assert_eq!(v95_one_word(0xd65f_0fff), None); // retab

        // FEAT_CPA ADDPT / SUBPT -> ADD / SUB
        assert_eq!(v95_one_word(0x9a08_2f1a), Some(0x8b08_0f1a)); // addpt x26, x24, x8, lsl #3 -> add x26, x24, x8, lsl #3
        assert_eq!(v95_one_word(0x9a08_23ff), Some(0x8b28_63ff)); // addpt sp, sp, x8 -> add sp, sp, x8, uxtx #0
        assert_eq!(v95_one_word(0xda01_2fe0), Some(0xcb21_6fe0)); // subpt x0, sp, x1, lsl #3 -> sub x0, sp, x1, uxtx #3
        assert_eq!(v95_one_word(0x9a01_37e0), None); // SP with shift #5 (>4) falls back to emulation
        assert_eq!(v95_one_word(0x9a08_3b1a), Some(0x8b08_1b1a)); // GP shift #6 supported directly by ADD

        // FEAT_CPA MADDPT / MSUBPT -> MADD / MSUB
        assert_eq!(v95_one_word(0x9b68_24e6), Some(0x9b08_24e6));
        assert_eq!(v95_one_word(0x9b6c_b56a), Some(0x9b0c_b56a));

        // FEAT_CSSC Rd==31 -> NOP; real Rd untouched
        assert_eq!(v95_one_word(0x9ad3_6d1f), Some(NOP_INSN));
        assert_eq!(v95_one_word(0x9ad3_6d08), None);
        assert_eq!(v95_one_word(0x11c4_091f), Some(NOP_INSN));
        assert_eq!(v95_one_word(0xdac0_183f), Some(NOP_INSN));

        // Native ARMv8 instructions untouched
        assert_eq!(v95_one_word(0x8b00_0000), None);
        assert_eq!(v95_one_word(0x9b08_24e6), None);
    }

    #[test]
    fn text_fixup_v95_lowers_code_and_protects_const() {
        // 1. Function with pacibsppc .. addpt .. maddpt .. retabsppc #6 plus multi-page return and leaf addpt.
        let mut code = vec![0xd503_201fu32; 32];
        code[0] = 0xfeed_facf; // simulate dsc_dylib header up to word 8
        code[8] = 0xdac1_a7fe; // pacibsppc
        code[9] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
        code[10] = 0x9a08_2f1a; // addpt x26, x24, x8, lsl #3
        code[11] = 0x9b6c_b56a; // msubpt x10, x11, x12, x13
        code[12] = 0xa8c1_7bfd; // ldp x29, x30, [sp], #16
        code[13] = 0xd503_201f; // nop
        code[14] = 0x5520_00df; // retabsppc #6 (distance 14 - 8 = 6 -> 6 << 5 = 0xc0 | 0x1f = 0xdf)
                                // Multi-page PAuth_LR function whose pacibsppc was on an earlier page (imm16 = 0x100) + leaf addpt
        code[16] = 0x9100_4020; // add x0, x1, #0x10
        code[17] = 0x9a02_2020; // addpt x0, x1, x2
        code[18] = 0xb940_0003; // ldr w3, [x0]
        code[19] = 0x9100_0463; // add w3, w3, #1 (64-bit: 0x9100_0463 is add x3...)
        code[20] = 0xf940_0404; // ldr x4, [x0, #8]
        code[21] = 0xaa04_03e5; // mov x5, x4
        code[22] = 0x5520_201f; // retabsppc #0x100
        code[23] = 0xd65f_03c0; // ret
        assert!(page_has_pauth_lr_anchor(&code));
        let (cnt, saved) = text_fixup_v95(&mut code, 8, true, true);
        assert_eq!(cnt, 6);
        assert_eq!(saved.len(), 6);
        assert_eq!(code[8], NOP_INSN);
        assert_eq!(code[10], 0x8b08_0f1a);
        assert_eq!(code[11], 0x9b0c_b56a);
        assert_eq!(code[14], RET_INSN);
        assert_eq!(code[17], 0x8b02_0020);
        assert_eq!(code[22], RET_INSN);

        // 2. Synthetic __TEXT,__const page with floats, zeroes, ASCII strings, and accidental ADDPT/RETABSPPC words.
        let mut cnst = vec![
            0x0000_0000,
            0x3f80_0000, // 1.0f
            0x4000_0000, // 2.0f
            0x6f6c_6548, // "Helo"
            0x9a08_2f1a, // accidental ADDPT bit pattern inside const table
            0x9b68_24e6, // accidental MADDPT bit pattern inside const table
            0x5520_201f, // accidental retabsppc #0x100 inside const table
            0x3ff0_0000, // double 1.0 hi
            0xffff_ffff,
            0x0000_0010,
            0x7473_6574, // "test"
            0x0000_0000,
        ];
        let orig = cnst.clone();
        let (c_cnt, c_saved) = text_fixup_v95(&mut cnst, 0, true, true);
        assert_eq!(c_cnt, 0);
        assert!(c_saved.is_empty());
        assert_eq!(cnst, orig);
    }

    #[test]
    fn text_fixup_v95_lowers_gpr_shift_and_mid_function_pages() {
        // 1. Mid-function 128-word ARM64 code page with zero function markers (fn_markers == 0).
        let filler = [0x9100_4020u32, 0xf940_0404, 0xaa04_03e5, 0x8b02_0020];
        let mut code: Vec<u32> = filler.into_iter().cycle().take(128).collect();
        code[16] = 0x9a0a_35a3; // addpt x3, x13, x10, lsl #5 (GPR shift > 4)
        code[32] = 0x9a0d_2109; // addpt x9, x8, x13
        code[48] = 0x9a01_37e0; // addpt x0, sp, x1, lsl #5 (SP shift > 4 -> left unpatched for emulation)
        code[96] = 0x5520_201f; // retabsppc #0x100 (multi-page return)

        let (cnt, saved) = text_fixup_v95(&mut code, 0, true, true);
        assert_eq!(cnt, 3);
        assert_eq!(saved.len(), 3);
        assert_eq!(code[16], 0x8b0a_15a3);
        assert_eq!(code[32], 0x8b0d_0109);
        assert_eq!(code[48], 0x9a01_37e0);
        assert_eq!(code[96], RET_INSN);

        // 2. 128-word synthetic __TEXT,__const page with floats/ints/ASCII + accidental ADDPT/RETABSPPC words.
        let const_pattern = [
            0x0000_0000u32,
            0x3f80_0000, // 1.0f
            0x4000_0000, // 2.0f
            0x6f6c_6548, // "Helo"
            0x3ff0_0000, // double 1.0 hi
            0xffff_ffff,
            0x0000_0010,
            0x7473_6574, // "test"
        ];
        let mut cnst: Vec<u32> = const_pattern.into_iter().cycle().take(128).collect();
        cnst[20] = 0x9a0a_35a3;
        cnst[80] = 0x5520_201f;
        let orig = cnst.clone();
        let (c_cnt, c_saved) = text_fixup_v95(&mut cnst, 0, true, true);
        assert_eq!(c_cnt, 0);
        assert!(c_saved.is_empty());
        assert_eq!(cnst, orig);
    }

    #[test]
    fn text_fixup_v95_does_not_reject_ascii_like_arm64_neighbors() {
        // Live Fold4 window around 0x18ae14210: ldrh w9, [x8, #0x28] (0x7940_5109, low byte 0x09 = '\t') and
        // tst w9, #0xffff (0x7200_3d3f, embedded NUL before 0x72) must be recognized as real ARM64 instructions.
        assert!(is_common_arm64_insn(0x7940_5109));
        assert!(is_common_arm64_insn(0x7200_3d3f));
        assert!(is_ascii4(0x6f6c_6548)); // "Helo"
        assert!(is_ascii4(0x0063_6261)); // "abc\0"
        assert!(is_ascii4(0x0000_6261)); // "ab\0\0"
        assert!(!is_ascii4(0x7940_5109));
        assert!(!is_ascii4(0x7200_3d3f));

        let mut code = vec![0xd503_201fu32; 32];
        code[0] = 0xa906_7bfd; // stp x29, x30, [sp, #96]
        code[1] = 0xa946_7bfd; // ldp x29, x30, [sp, #96]
        let window = [
            0xf940_6c09u32,
            0x9240_1d0a,
            0xd37f_f94a,
            0x8b28_014a,
            0x9a0a_3528, // addpt x8, x9, x10, lsl #5
            0x7940_5109,
            0x7200_3d3f,
            0x5400_0381,
            0xf140_043f,
        ];
        code[8..17].copy_from_slice(&window);
        let (cnt, saved) = text_fixup_v95(&mut code, 0, true, true);
        assert_eq!(cnt, 1);
        assert_eq!(saved, vec![(12, 0x9a0a_3528)]);
        assert_eq!(code[12], 0x8b0a_1528);
    }

    #[test]
    fn text_fixup_v95_lowers_addpt_inside_128bit_neon_loop() {
        // Live Fold4 window around 0x2dbc17e28: 128-bit Q=1 AdvSIMD vectors (`4e*`, `6e*`, `ad4062b7`)
        // surrounding `addpt x21, x5, x8` (`0x9a08_20b5`).
        let neon_window = [
            0x4e04_0e16u32,
            0x9102_43f3,
            0x9280_01f4,
            0x6ea0_bad6,
            0x9a08_20b5, // addpt x21, x5, x8 -> 0x8b08_00b5
            0xad40_62b7,
            0x4e00_02f9,
            0x4e01_02fa,
            0x4ea3_9f5a,
            0x4ea3_9f39,
        ];
        for &w in &neon_window {
            assert!(is_common_arm64_insn(w), "word {w:#010x} must count as common ARM64 instruction");
        }
        let mut code = vec![0xd503_201fu32; 32];
        code[0] = 0xa906_7bfd;
        code[1] = 0xa946_7bfd;
        code[8..18].copy_from_slice(&neon_window);
        let (cnt, saved) = text_fixup_v95(&mut code, 0, true, true);
        assert_eq!(cnt, 1);
        assert_eq!(saved, vec![(12, 0x9a08_20b5)]);
        assert_eq!(code[12], 0x8b08_00b5);
    }

    #[test]
    fn non_exec_macho_header_end_word_accepts_dylib_and_bundle_rejects_exec() {
        let mut hdr = vec![0u32; 1024];
        hdr[0] = MH_MAGIC_64;
        hdr[1] = CPU_TYPE_ARM64;
        hdr[5] = 0xb20; // live Fold4 MH_BUNDLE sizeofcmds

        hdr[3] = MH_BUNDLE;
        assert_eq!(non_exec_macho_header_end_word(&hdr), Some((32 + 0xb20) / 4));
        assert_eq!(dsc_dylib_header_end_word(&hdr), None);

        hdr[3] = MH_DYLIB;
        hdr[6] = 0x85; // standalone MH_DYLIB (without MH_DYLIB_IN_CACHE)
        assert_eq!(non_exec_macho_header_end_word(&hdr), Some((32 + 0xb20) / 4));
        assert_eq!(dsc_dylib_header_end_word(&hdr), None);

        hdr[3] = 2; // MH_EXECUTE
        assert_eq!(non_exec_macho_header_end_word(&hdr), None);
    }

    #[test]
    fn text_fixup_v95_lowers_multipage_epilogue_before_padding_or_const() {
        // Reproduces Fold4 0x188c6b0a4: `retabsppc #0x71` (0x5520_0e3f) at word index 41 (imm16 = 113 > 41),
        // preceded by an epilogue restore (`ldp x29, x30, [sp], #0x20`) and followed by zero padding / jump table
        // where `neighbor_common_count` is < 6 because trailing words are not code.
        let mut page = vec![0u32; 128];
        for slot in &mut page[..40] {
            *slot = 0x9100_4020; // add x0, x1, #0x10
        }
        page[39] = 0x9100_03fd; // mov x29, sp (fn marker)
        page[40] = 0xa8c2_7bfd; // ldp x29, x30, [sp], #0x20
        page[41] = 0x5520_0e3f; // retabsppc #0x71
        page[42..48].copy_from_slice(&[0x0000_0000, 0x0000_0004, 0x3f80_0000, 0x6f6c_6548, 0xffff_ffff, 0]);

        let (cnt, saved) = text_fixup_v95(&mut page, 0, true, true);
        assert_eq!(cnt, 1);
        assert_eq!(saved, vec![(41, 0x5520_0e3f)]);
        assert_eq!(page[41], RET_INSN);

        // An isolated 0x5520_0e3f inside a __const page with no fn_markers and non-code neighbors must stay untouched.
        let const_pattern =
            [0x0000_0000u32, 0x3f80_0000, 0x4000_0000, 0x6f6c_6548, 0x3ff0_0000, 0xffff_ffff, 0x0000_0010, 0x7473_6574];
        let mut cnst: Vec<u32> = const_pattern.into_iter().cycle().take(128).collect();
        cnst[41] = 0x5520_0e3f;
        let orig = cnst.clone();
        let (c_cnt, c_saved) = text_fixup_v95(&mut cnst, 0, true, true);
        assert_eq!(c_cnt, 0);
        assert!(c_saved.is_empty());
        assert_eq!(cnst, orig);
    }

    #[test]
    fn text_fixup_v95_proves_pacm_pacibsp_and_paciasp_spans_and_cpa() {
        let mut code = vec![0xd503_201fu32; 40];
        // Span 1: PACM (0xd503_24ff) + PACIBSP (0xd503_237f) .. ADDPT (0x9a02_2020) .. RETABSPPC #6 (distance 6)
        code[2] = 0xd503_24ff; // pacm
        code[3] = 0xd503_237f; // pacibsp
        code[4] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]!
        code[5] = 0x9a02_2020; // addpt x0, x1, x2
        code[6] = 0x9b68_24e6; // maddpt x6, x7, x8, x9
        code[7] = 0xa8c1_7bfd; // ldp x29, x30, [sp], #16
        code[8] = 0x5520_00df; // retabsppc #6 (8 - 2 = 6)

        // Span 2: PACIASP (0xd503_233f) .. AUTIASPPC #4
        code[12] = 0xd503_233f; // paciasp
        code[13] = 0xda01_2fe0; // subpt x0, sp, x1, lsl #3
        code[14] = 0x9100_4020; // add x0, x1, #0x10
        code[15] = 0xd503_201f; // nop
        code[16] = 0xf380_009f; // autiasppc #4 (16 - 12 = 4)

        let (cnt, saved) = text_fixup_v95(&mut code, 0, true, true);
        assert_eq!(cnt, 5);
        assert_eq!(saved.len(), 5);
        assert_eq!(code[5], 0x8b02_0020);
        assert_eq!(code[6], 0x9b08_24e6);
        assert_eq!(code[8], RET_INSN);
        assert_eq!(code[13], 0xcb21_6fe0);
        assert_eq!(code[16], NOP_INSN);

        // __TEXT,__const data must remain completely untouched even if accidental PACM/ADDPT patterns appear.
        let const_pattern =
            [0x0000_0000u32, 0x3f80_0000, 0x4000_0000, 0x6f6c_6548, 0x3ff0_0000, 0xffff_ffff, 0x0000_0010, 0x7473_6574];
        let mut cnst: Vec<u32> = const_pattern.into_iter().cycle().take(64).collect();
        cnst[8] = 0xd503_24ff;
        cnst[9] = 0xd503_237f;
        cnst[10] = 0x9a02_2020;
        let orig = cnst.clone();
        let (c_cnt, c_saved) = text_fixup_v95(&mut cnst, 0, true, true);
        assert_eq!(c_cnt, 0);
        assert!(c_saved.is_empty());
        assert_eq!(cnst, orig);
    }

    #[test]
    fn text_fixup_v95_lowers_same_page_epilogue_restore_without_matching_prologue() {
        // Outlined same-page epilogue whose imm16 <= i - code_start (so `imm16 > i - code_start` is false
        // and Pass 1 cannot find `pac*sp` at `i - imm16`), preceded by `ldp x29, x30, [sp], #16`.
        let mut page = vec![0x9100_4020u32; 64];
        page[10] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]! (fn marker)
        page[30] = 0xa8c1_7bfd; // ldp x29, x30, [sp], #16
        page[31] = 0x5520_00df; // retabsppc #6 (word 25 is add x0, not pac*)

        let (cnt, saved) = text_fixup_v95(&mut page, 0, true, true);
        assert_eq!(cnt, 1);
        assert_eq!(saved, vec![(31, 0x5520_00df)]);
        assert_eq!(page[31], RET_INSN);
    }

    #[test]
    fn text_fixup_v95_lowers_wide_callee_saved_epilogue_and_proves_code_pages() {
        // Multi-callee-saved epilogue: `ldp x29, x30` appears 8 words before `retabsppc` followed by callee restores.
        let mut page = vec![0x9100_4020u32; 64];
        page[10] = 0xa9bf_7bfd; // stp x29, x30, [sp, #-16]! (fn marker)
        page[22] = 0xa944_7bfd; // ldp x29, x30, [sp, #64]
        page[23] = 0xa943_4ff4; // ldp x20, x19, [sp, #48]
        page[24] = 0xa942_57f6; // ldp x22, x21, [sp, #32]
        page[25] = 0x6d41_23e8; // ldp d8, d8, [sp, #16]
        page[26] = 0x9101_43ff; // add sp, sp, #80
        page[27] = 0xd503_201f; // nop
        page[28] = 0xd503_201f; // nop
        page[29] = 0x9100_03e0; // mov x0, sp
        page[30] = 0x5520_00df; // retabsppc #6

        let (cnt, saved) = text_fixup_v95(&mut page, 0, true, true);
        assert_eq!(cnt, 1);
        assert_eq!(saved, vec![(30, 0x5520_00df)]);
        assert_eq!(page[30], RET_INSN);

        // is_proven_v95_code_page & is_v95_cssc_code_word accept real code and reject ASCII/rodata/short tables.
        assert!(is_proven_v95_code_page(&page, page.len()));
        assert!(!is_proven_v95_code_page(&page, 12));
        page[35] = 0x9ad3_6d08; // umin x8, x8, x19
        assert!(is_v95_cssc_code_word(&page, 0, 35));

        let mut rodata = vec![0x6f6c_6548u32; 64]; // "Helo" ASCII data
        rodata[20] = 0x11c4_0908; // umax w8, w8, #2
        assert!(!is_proven_v95_code_page(&rodata, rodata.len()));
        assert!(!is_v95_cssc_code_word(&rodata, 0, 20));
    }
}
