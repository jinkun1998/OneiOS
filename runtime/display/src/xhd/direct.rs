// SPDX-License-Identifier: MIT
//! Direct frames: the helper copies the guest's scanout from guest RAM itself (xnuhost's "memory" and "frame"
//! messages, runtime/xnuhost/src/display.rs).
use super::protocol::Message;
use super::Rect;
use crate::sys::{self, Errno, Map, Result};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use xh_core::bytes::le;

/// A slot of the direct table, as xnuhost writes it (struct xhd_slot, 64 bytes): the frame `seq`, rows of `stride`
/// bytes from byte `offset` of the segments (the guest's pages as offsets into the RAM memfd, in the scanout's order),
/// `width` x `height`, the rectangle x, y, w, h changed, format 1 (B,G,R,X/A). seq is written last. The slot's
/// `nsegs` segments ([`Seg`]) follow it in the table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    pub seq: u64,
    pub offset: u64,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    pub nsegs: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub format: u32,
}

impl Slot {
    pub const BYTES: usize = 64;
    /// The byte offset of seq in a slot (written last, with release, by xnuhost).
    pub const SEQ_OFFSET: usize = 0;

    pub fn decode(b: &[u8]) -> Slot {
        Slot {
            seq: le::u64(b, 0),
            offset: le::u64(b, 8),
            stride: le::u32(b, 16),
            width: le::u32(b, 20),
            height: le::u32(b, 24),
            nsegs: le::u32(b, 28),
            x: le::u32(b, 32),
            y: le::u32(b, 36),
            w: le::u32(b, 40),
            h: le::u32(b, 44),
            format: le::u32(b, 48),
        }
    }

    /// The slot's 64 bytes (the padding zero).
    pub fn encode(&self) -> [u8; Slot::BYTES] {
        let mut out = [0u8; Slot::BYTES];
        out[0..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..16].copy_from_slice(&self.offset.to_le_bytes());
        let words = [self.stride, self.width, self.height, self.nsegs, self.x, self.y, self.w, self.h, self.format];
        for (i, v) in words.into_iter().enumerate() {
            out[16 + i * 4..20 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn changed(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
    }
}

/// A segment of a slot: `length` bytes at `offset` of the RAM memfd (struct xhd_seg, 16 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seg {
    pub offset: u64,
    pub length: u64,
}

impl Seg {
    pub const BYTES: usize = 16;

    pub fn decode(b: &[u8]) -> Seg {
        Seg { offset: le::u64(b, 0), length: le::u64(b, 8) }
    }

    pub fn encode(&self) -> [u8; Seg::BYTES] {
        let mut out = [0u8; Seg::BYTES];
        out[..8].copy_from_slice(&self.offset.to_le_bytes());
        out[8..].copy_from_slice(&self.length.to_le_bytes());
        out
    }
}

/// The newest frame xnuhost sent: that slot, that seq, and its `sent` (0: not known).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingFrame {
    pub slot: u32,
    pub seq: u64,
    pub sent_us: u32,
}

/// Guest RAM and the table, both mapped read-only.
struct Memory {
    ram: Map,
    table: Map,
    slots: u32,
    slot_bytes: u32,
    _fds: Vec<OwnedFd>,
}

/// In-flight chunked guest RAM handoff (`"XHDC"` followed by `"XHDB"` batches) before all chunks are mapped.
struct PendingChunks {
    ram: Map,
    table: Map,
    table_fd: OwnedFd,
    total_bytes: usize,
    chunk_shift: u32,
    chunk_size: usize,
    slots: u32,
    slot_bytes: u32,
    mapped: Vec<bool>,
    mapped_count: usize,
}

/// Validates direct slot-table geometry (`slots` in `1..=64`, 8-byte-aligned `slot_bytes` >= `Slot::BYTES`, <= 64 MiB)
/// and returns the total table size in bytes.
fn valid_table_bytes(slots: u32, slot_bytes: u32) -> Option<usize> {
    if !(1..=64).contains(&slots)
        || (slot_bytes as usize) < Slot::BYTES
        || slot_bytes > (64 << 20)
        || slot_bytes % 8 != 0
    {
        return None;
    }
    (slots as usize).checked_mul(slot_bytes as usize)
}

/// Verifies `fd` has at least `bytes` bytes via `fstat` and maps it read-only.
fn map_readonly_checked(fd: BorrowedFd<'_>, bytes: usize) -> Option<Map> {
    let (file_bytes, _) = sys::file_size(fd).ok()?;
    if file_bytes < 0 || (file_bytes as u64) < bytes as u64 {
        return None;
    }
    Map::new(fd, bytes, false).ok()
}

/// The helper's end of direct frames: the maps (none until xnuhost's "memory") and the pending frame.
#[derive(Default)]
pub struct Direct {
    memory: Option<Memory>,
    pending_chunks: Option<PendingChunks>,
    /// A frame came: the newest.
    pub pending: Option<PendingFrame>,
    /// xnuhost's options (OPTION_*), 0 until an "options" message says otherwise.
    pub options: u32,
    /// The foldable's hinge state: true folded (cover display), false unfolded (inner display).
    pub hinge: Option<bool>,
    /// New guest frame `(width, height)` captured when `End::Resize` fires.
    pub resized: Option<(u32, u32)>,
    /// Last snapshot preserved across `End::Hinge` so switching panels while idle re-posts immediately.
    pub(crate) last_snapshot: Option<super::Snapshot>,
    /// Last direct frame confirmed valid (`0` or `DONE_UNCHANGED`) so direct-to-AHB can materialize it on `End::Hinge`.
    pub(crate) last_direct_frame: Option<PendingFrame>,
}

impl Direct {
    pub fn new() -> Direct {
        Direct::default()
    }

    /// Whether xnuhost's "memory" came and was mapped.
    pub fn is_mapped(&self) -> bool {
        self.memory.is_some()
    }

    pub fn ram_size(&self) -> u64 {
        self.memory.as_ref().map_or(0, |m| m.ram.len() as u64)
    }

    pub fn slots(&self) -> u32 {
        self.memory.as_ref().map_or(0, |m| m.slots)
    }

    /// xnuhost's "memory" with its descriptors (the RAM memfd and the table memfd). Only the first usable one is
    /// taken; anything else is dropped (its descriptors closed).
    pub(crate) fn take_memory(&mut self, m: &Message, fds: Vec<OwnedFd>) {
        let ram = Message::wide(m.a, m.b);
        let (slots, slot_bytes) = (m.c, m.d);
        if self.memory.is_some() || fds.len() != 2 || ram == 0 {
            return;
        }
        let Ok(ram_bytes) = usize::try_from(ram) else { return };
        let Some(table_bytes) = valid_table_bytes(slots, slot_bytes) else { return };
        let Some(ram_map) = map_readonly_checked(fds[0].as_fd(), ram_bytes) else { return };
        let Some(table) = map_readonly_checked(fds[1].as_fd(), table_bytes) else { return };
        self.pending_chunks = None;
        self.last_direct_frame = None;
        self.memory = Some(Memory { ram: ram_map, table, slots, slot_bytes, _fds: fds });
    }

    /// Begins a chunked guest RAM handoff (`"XHDC"`): maps the direct slot table from `fds[0]` and reserves
    /// `total_bytes` of `PROT_NONE` virtual address space for incoming `"XHDB"` chunk batches.
    pub(crate) fn begin_chunked_memory(&mut self, m: &Message, fds: Vec<OwnedFd>) {
        if self.memory.is_some() || self.pending_chunks.is_some() || fds.len() != 1 {
            return;
        }
        let total_bytes_u64 = Message::wide(m.a, m.b);
        let chunk_shift = m.c & 0xff;
        let slots = m.c >> 8;
        let slot_bytes = m.d;
        if total_bytes_u64 == 0 || !(12..=30).contains(&chunk_shift) {
            return;
        }
        let Ok(total_bytes) = usize::try_from(total_bytes_u64) else { return };
        let Some(table_bytes) = valid_table_bytes(slots, slot_bytes) else { return };
        let chunk_size = 1usize << chunk_shift;
        let chunk_count = total_bytes.div_ceil(chunk_size);
        if chunk_count == 0 || u32::try_from(chunk_count).is_err() {
            return;
        }
        let Some(table_fd) = fds.into_iter().next() else { return };
        let Some(table) = map_readonly_checked(table_fd.as_fd(), table_bytes) else { return };
        let Ok(ram) = Map::reserve_readonly(total_bytes) else { return };
        self.last_direct_frame = None;
        self.pending_chunks = Some(PendingChunks {
            ram,
            table,
            table_fd,
            total_bytes,
            chunk_shift,
            chunk_size,
            slots,
            slot_bytes,
            mapped: vec![false; chunk_count],
            mapped_count: 0,
        });
    }

    /// Maps a contiguous batch of chunk FDs (`"XHDB"`) into the reserved guest RAM range and promotes it to active
    /// [`Memory`] once all chunks are mapped. Each chunk FD closes at the end of its loop iteration while `MAP_SHARED`
    /// keeps the kernel VM reference alive.
    pub(crate) fn take_memory_batch(&mut self, m: &Message, fds: Vec<OwnedFd>) {
        if self.memory.is_some() || self.pending_chunks.is_none() || fds.is_empty() || m.b == 0 {
            return;
        }
        let Some(mut p) = self.pending_chunks.take() else { return };
        let first_idx = m.a as usize;
        let total_chunks = p.mapped.len();
        if m.b as usize != total_chunks || first_idx.checked_add(fds.len()).is_none_or(|end| end > total_chunks) {
            return;
        }
        for (i, fd) in fds.into_iter().enumerate() {
            let idx = first_idx + i;
            let off = idx << p.chunk_shift;
            let chunk_len = p.chunk_size.min(p.total_bytes - off);
            let Ok((fd_bytes, _)) = sys::file_size(fd.as_fd()) else { return };
            if fd_bytes < chunk_len as i64 {
                return;
            }
            if p.ram.map_fixed_chunk(off, fd.as_fd(), chunk_len).is_err() {
                return;
            }
            if !p.mapped[idx] {
                p.mapped[idx] = true;
                p.mapped_count += 1;
            }
        }
        if p.mapped_count == total_chunks {
            eprintln!(
                "oneios-display: mapped {} x {} MiB RAM chunks directly ({} MiB)",
                total_chunks,
                p.chunk_size >> 20,
                p.total_bytes >> 20
            );
            self.last_direct_frame = None;
            self.memory = Some(Memory {
                ram: p.ram,
                table: p.table,
                slots: p.slots,
                slot_bytes: p.slot_bytes,
                _fds: vec![p.table_fd],
            });
        } else {
            self.pending_chunks = Some(p);
        }
    }

    /// xnuhost's "frame": the newest frame wins (an older seq, or a slot past the table, changes nothing).
    pub(crate) fn offer(&mut self, slot: u32, seq: u64, sent_us: u32) {
        if self.memory.as_ref().is_some_and(|m| slot < m.slots) && self.pending.is_none_or(|p| seq > p.seq) {
            self.pending = Some(PendingFrame { slot, seq, sent_us });
        }
    }

    /// Validated `(width, height)` of the pending frame's slot without consuming `pending`.
    pub(crate) fn pending_size(&self) -> Option<(u32, u32)> {
        let w = self.walk().ok()?;
        let (width, height) = (w.s.width, w.s.height);
        (width > 0 && height > 0 && width <= super::MAX_SIDE && height <= super::MAX_SIDE).then_some((width, height))
    }

    /// The rows of the pending frame's slot.
    pub(crate) fn walk(&self) -> Result<Walk<'_>> {
        self.walk_frame(self.pending.ok_or(Errno(libc::EINVAL))?)
    }

    /// The rows of a specific previously offered frame's slot (returns `ESTALE` if the ring slot was reused).
    pub(crate) fn walk_frame(&self, p: PendingFrame) -> Result<Walk<'_>> {
        let Some(mem) = &self.memory else { return Err(Errno(libc::EINVAL)) };
        if p.slot >= mem.slots {
            return Err(Errno(libc::EINVAL));
        }
        let table = mem.table.bytes();
        let base = p.slot as usize * mem.slot_bytes as usize;
        let s = Slot::decode(&table[base..base + Slot::BYTES]);
        // SAFETY: base is a multiple of slot_bytes (a multiple of 8) in a page-aligned map, so the seq word is aligned;
        // xnuhost writes it with a release store, read here with acquire.
        let seq =
            unsafe { &*(mem.table.as_ptr().add(base + Slot::SEQ_OFFSET) as *const AtomicU64) }.load(Ordering::Acquire);
        if seq != p.seq || s.seq != p.seq {
            return Err(Errno(libc::ESTALE)); // reused already
        }
        let max_segs = (mem.slot_bytes as usize - Slot::BYTES) / Seg::BYTES;
        if s.format != 1
            || s.width == 0
            || s.height == 0
            || (s.stride as u64) < s.width as u64 * 4
            || s.nsegs as usize > max_segs
        {
            return Err(Errno(libc::EINVAL));
        }
        Ok(Walk { ram: mem.ram.bytes(), segs: &table[base + Slot::BYTES..], s, at: 0, start: 0 })
    }

    /// Copy a rectangle of the pending frame (`only`, or None: the slot's changed rectangle; clipped to the frame and
    /// to dst_width x dst_height) from guest RAM into a B,G,R,X/A buffer (swap: R,G,B,X, alpha 0xff). The rectangle
    /// copied, or the error: a slot that changed (ESTALE) or does not fit RAM (EINVAL) copies nothing more.
    pub fn copy_direct(
        &self,
        dst: &mut [u8],
        dst_stride: usize,
        dst_width: u32,
        dst_height: u32,
        swap: bool,
        only: Option<Rect>,
    ) -> Result<Rect> {
        let mut k = self.walk()?;
        let mut r = only.unwrap_or_else(|| k.s.changed());
        if !r.clip(k.s.width, k.s.height) || !r.clip(dst_width, dst_height) {
            return Ok(Rect::EMPTY);
        }
        for row in r.y..r.y + r.h {
            let to = &mut dst[row as usize * dst_stride + r.x as usize * 4..][..r.w as usize * 4];
            k.row_into(row, r.x, to)?;
            if swap {
                super::swap_bgrx_in_place(to);
            }
        }
        Ok(r)
    }
}

/// One row's BGRX pixels: zero-copy directly from guest RAM when contiguous in one segment, else copied into `scratch`.
pub(crate) enum RowBytes<'ram, 'buf> {
    Direct(&'ram [u8]),
    Copied(&'buf [u8]),
}

impl RowBytes<'_, '_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            RowBytes::Direct(s) => s,
            RowBytes::Copied(s) => s,
        }
    }
}

/// A cursor over a slot's segments, for rows that only go forward.
pub(crate) struct Walk<'a> {
    ram: &'a [u8],
    segs: &'a [u8],
    pub(crate) s: Slot,
    at: u32,
    start: u64,
}

impl<'a> Walk<'a> {
    pub(crate) fn raw_parts(&self) -> (&'a [u8], &'a [u8], Slot) {
        (self.ram, self.segs, self.s)
    }

    #[allow(dead_code)]
    pub(crate) fn from_raw_parts(ram: &'a [u8], segs: &'a [u8], s: Slot) -> Self {
        Self::from_raw_parts_at(ram, segs, s, 0, 0)
    }

    pub(crate) fn from_raw_parts_at(ram: &'a [u8], segs: &'a [u8], s: Slot, at: u32, start: u64) -> Self {
        Self { ram, segs, s, at, start }
    }

    /// Advances `(at, start)` sequentially until `want < start + seg(at).length` (where `want = row * stride + offset`).
    /// Returns `(self.s.nsegs, start)` on checked overflow or `at >= self.s.nsegs` so `row_or_copy` produces `EINVAL`.
    pub(crate) fn advance_to_row(&self, row: u32, mut at: u32, mut start: u64) -> (u32, u64) {
        if at >= self.s.nsegs {
            return (self.s.nsegs, start);
        }
        let Some(want) = (row as u64).checked_mul(self.s.stride as u64).and_then(|v| v.checked_add(self.s.offset)) else {
            return (self.s.nsegs, start);
        };
        while at < self.s.nsegs {
            let Some(end) = start.checked_add(self.seg(at).length) else {
                return (self.s.nsegs, start);
            };
            if want < end {
                break;
            }
            start = end;
            at += 1;
        }
        (at, start)
    }

    fn seg(&self, i: u32) -> Seg {
        Seg::decode(&self.segs[i as usize * Seg::BYTES..][..Seg::BYTES])
    }

    /// Zero-copy view `&'a [u8]` of `len` bytes starting at `(row, x)` when they lie inside a single segment (or
    /// physically contiguous segments) of guest RAM; `Ok(None)` when the row crosses a non-contiguous segment
    /// boundary (caller falls back to [`Self::row_into`]); `Err(EINVAL)` when out of range.
    pub(crate) fn row_view(&mut self, row: u32, x: u32, len: usize) -> Result<Option<&'a [u8]>> {
        let invalid = Errno(libc::EINVAL);
        let want = (row as u64)
            .checked_mul(self.s.stride as u64)
            .and_then(|v| v.checked_add(self.s.offset))
            .and_then(|v| v.checked_add(x as u64 * 4))
            .ok_or(invalid)?;
        while self.at < self.s.nsegs {
            let end = self.start.checked_add(self.seg(self.at).length).ok_or(invalid)?;
            if want < end {
                break;
            }
            self.start = end;
            self.at += 1;
        }
        if self.at >= self.s.nsegs {
            return Err(invalid);
        }
        let g = self.seg(self.at);
        let ram_size = self.ram.len() as u64;
        if g.offset > ram_size || g.length > ram_size - g.offset || want < self.start {
            return Err(invalid);
        }
        let inside = want - self.start;
        let from = (g.offset + inside) as usize;
        let mut avail = g.length - inside;
        if avail >= len as u64 {
            return Ok(Some(&self.ram[from..from + len]));
        }
        // Also allow zero-copy across consecutive segments that are physically contiguous in guest RAM.
        let mut i = self.at + 1;
        let mut expected_off = g.offset + g.length;
        while avail < len as u64 {
            if i >= self.s.nsegs {
                return Err(invalid);
            }
            let ng = self.seg(i);
            if ng.offset > ram_size || ng.length > ram_size - ng.offset {
                return Err(invalid);
            }
            if ng.offset != expected_off {
                return Ok(None);
            }
            avail += ng.length;
            expected_off += ng.length;
            i += 1;
        }
        Ok(Some(&self.ram[from..from + len]))
    }

    /// Returns a zero-copy borrow of guest RAM when `len` bytes at `(row, 0)` lie within a single validated segment
    /// (or physically contiguous consecutive segments), falling back to [`Walk::row_into`] into `scratch[..len]`
    /// otherwise.
    pub(crate) fn row_or_copy<'b>(&mut self, row: u32, len: usize, scratch: &'b mut [u8]) -> Result<RowBytes<'a, 'b>> {
        if scratch.len() < len {
            return Err(Errno(libc::EINVAL));
        }
        if let Some(view) = self.row_view(row, 0, len)? {
            return Ok(RowBytes::Direct(view));
        }
        self.row_into(row, 0, &mut scratch[..len])?;
        Ok(RowBytes::Copied(&scratch[..len]))
    }

    /// Pixels [x, x + to.len() / 4) of a row into `to`, in order. EINVAL when the row reaches past the segments or a
    /// segment past RAM. (Sums that would wrap are refused as well: the C let them wrap.)
    pub(crate) fn row_into(&mut self, row: u32, x: u32, to: &mut [u8]) -> Result<()> {
        let invalid = Errno(libc::EINVAL);
        let want = (row as u64)
            .checked_mul(self.s.stride as u64)
            .and_then(|v| v.checked_add(self.s.offset))
            .and_then(|v| v.checked_add(x as u64 * 4))
            .ok_or(invalid)?;
        while self.at < self.s.nsegs {
            let end = self.start.checked_add(self.seg(self.at).length).ok_or(invalid)?;
            if want < end {
                break;
            }
            self.start = end;
            self.at += 1;
        }
        let ram_size = self.ram.len() as u64;
        let (mut i, mut i_start, mut pos, mut done) = (self.at, self.start, want, 0usize);
        while done < to.len() {
            if i >= self.s.nsegs {
                return Err(invalid);
            }
            let g = self.seg(i);
            if g.offset > ram_size || g.length > ram_size - g.offset || pos < i_start {
                return Err(invalid);
            }
            let inside = (pos - i_start).min(g.length);
            let n = ((g.length - inside) as usize).min(to.len() - done);
            let from = (g.offset + inside) as usize;
            to[done..done + n].copy_from_slice(&self.ram[from..from + n]);
            done += n;
            pos += n as u64;
            if done < to.len() {
                i_start = i_start.checked_add(g.length).ok_or(invalid)?;
                i += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xhd::protocol::{drain_direct, Kind};

    #[test]
    fn chunked_memory_multi_batch_and_copy_direct() {
        const CHUNK_SHIFT: u32 = 12;
        const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
        const CHUNKS: usize = 35;
        const TOTAL_BYTES: usize = CHUNKS * CHUNK_SIZE;
        const SLOTS: u32 = 4;
        const SLOT_BYTES: usize = Slot::BYTES + 8 * Seg::BYTES;
        const W: u32 = 64;
        const H: u32 = 64;
        const STRIDE: u32 = W * 4;

        let mut chunk_fds = Vec::with_capacity(CHUNKS);
        for c in 0..CHUNKS {
            let fd = sys::memfd("chunk", CHUNK_SIZE).unwrap();
            let mut map = Map::new(fd.as_fd(), CHUNK_SIZE, true).unwrap();
            for (i, b) in map.bytes_mut().iter_mut().enumerate() {
                let off = c * CHUNK_SIZE + i;
                *b = (off * 7 + off / CHUNK_SIZE) as u8;
            }
            chunk_fds.push(fd);
        }

        let table_fd = sys::memfd("table", SLOTS as usize * SLOT_BYTES).unwrap();
        let mut table_map = Map::new(table_fd.as_fd(), SLOTS as usize * SLOT_BYTES, true).unwrap();
        let (host, helper) = sys::seqpacket_pair().unwrap();

        let init = Message::new(
            Kind::MemoryChunks,
            TOTAL_BYTES as u32,
            (TOTAL_BYTES as u64 >> 32) as u32,
            (SLOTS << 8) | CHUNK_SHIFT,
            SLOT_BYTES as u32,
        );
        init.send(host.as_fd(), &[table_fd.as_fd()], 0).unwrap();

        let batch0: Vec<BorrowedFd<'_>> = chunk_fds[..32].iter().map(|f| f.as_fd()).collect();
        Message::new(Kind::MemoryBatch, 0, CHUNKS as u32, 0, 0).send(host.as_fd(), &batch0, 0).unwrap();

        let mut direct = Direct::new();
        let mut damage = Rect::EMPTY;
        assert!(drain_direct(helper.as_fd(), W, H, &mut damage, Some(&mut direct)));
        assert!(!direct.is_mapped());

        let batch1: Vec<BorrowedFd<'_>> = chunk_fds[32..].iter().map(|f| f.as_fd()).collect();
        Message::new(Kind::MemoryBatch, 32, CHUNKS as u32, 0, 0).send(host.as_fd(), &batch1, 0).unwrap();

        assert!(drain_direct(helper.as_fd(), W, H, &mut damage, Some(&mut direct)));
        assert!(direct.is_mapped());
        assert_eq!(direct.ram_size(), TOTAL_BYTES as u64);
        assert_eq!(direct.slots(), SLOTS);

        // 16 KiB frame split across batch 1 (chunk 33), batch 0 (chunk 0), and the 31->32 batch boundary (chunks 31..33).
        let segs = [
            Seg { offset: (33 * CHUNK_SIZE) as u64, length: CHUNK_SIZE as u64 },
            Seg { offset: 0, length: CHUNK_SIZE as u64 },
            Seg { offset: (31 * CHUNK_SIZE) as u64, length: (2 * CHUNK_SIZE) as u64 },
        ];
        let base = SLOT_BYTES; // slot 1
        let slot = Slot {
            seq: 0,
            offset: 0,
            stride: STRIDE,
            width: W,
            height: H,
            nsegs: segs.len() as u32,
            x: 0,
            y: 0,
            w: W,
            h: H,
            format: 1,
        };
        table_map.bytes_mut()[base..base + Slot::BYTES].copy_from_slice(&slot.encode());
        for (i, seg) in segs.iter().enumerate() {
            let at = base + Slot::BYTES + i * Seg::BYTES;
            table_map.bytes_mut()[at..at + Seg::BYTES].copy_from_slice(&seg.encode());
        }
        // SAFETY: `base` is 8-byte aligned inside a page-aligned map; store seq last with Release as xnuhost does.
        unsafe {
            (*(table_map.as_ptr().add(base + Slot::SEQ_OFFSET) as *const AtomicU64)).store(1, Ordering::Release);
        }

        Message::new(Kind::Frame, 1, 1, 0, 0).send(host.as_fd(), &[], 0).unwrap();
        assert!(drain_direct(helper.as_fd(), W, H, &mut damage, Some(&mut direct)));
        assert_eq!(direct.pending, Some(PendingFrame { slot: 1, seq: 1, sent_us: 0 }));

        let mut dst = vec![0u8; STRIDE as usize * H as usize];
        let copied = direct.copy_direct(&mut dst, STRIDE as usize, W, H, false, None).unwrap();
        assert_eq!(copied, Rect::whole(W, H));

        let mut want = Vec::with_capacity(STRIDE as usize * H as usize);
        for seg in segs {
            for off in seg.offset as usize..(seg.offset + seg.length) as usize {
                want.push((off * 7 + off / CHUNK_SIZE) as u8);
            }
        }
        assert_eq!(dst, want);
    }

    #[test]
    fn chunked_memory_aborts_on_short_chunk_fd() {
        const CHUNK_SHIFT: u32 = 12;
        const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
        const CHUNKS: usize = 2;
        const TOTAL_BYTES: usize = CHUNKS * CHUNK_SIZE;
        const SLOTS: u32 = 4;
        const SLOT_BYTES: usize = Slot::BYTES + 4 * Seg::BYTES;

        let ok_chunk = sys::memfd("chunk-ok", CHUNK_SIZE).unwrap();
        let short_chunk = sys::memfd("chunk-short", CHUNK_SIZE / 2).unwrap();
        let table_fd = sys::memfd("table", SLOTS as usize * SLOT_BYTES).unwrap();
        let (host, helper) = sys::seqpacket_pair().unwrap();

        Message::new(Kind::MemoryChunks, TOTAL_BYTES as u32, 0, (SLOTS << 8) | CHUNK_SHIFT, SLOT_BYTES as u32)
            .send(host.as_fd(), &[table_fd.as_fd()], 0)
            .unwrap();
        Message::new(Kind::MemoryBatch, 0, CHUNKS as u32, 0, 0)
            .send(host.as_fd(), &[ok_chunk.as_fd(), short_chunk.as_fd()], 0)
            .unwrap();

        let mut direct = Direct::new();
        let mut damage = Rect::EMPTY;
        assert!(drain_direct(helper.as_fd(), 64, 64, &mut damage, Some(&mut direct)));
        assert!(!direct.is_mapped());
        assert!(direct.pending_chunks.is_none());

        // A valid chunked handoff afterward succeeds cleanly because the failed attempt aborted.
        let chunk1 = sys::memfd("chunk-1", CHUNK_SIZE).unwrap();
        Message::new(Kind::MemoryChunks, TOTAL_BYTES as u32, 0, (SLOTS << 8) | CHUNK_SHIFT, SLOT_BYTES as u32)
            .send(host.as_fd(), &[table_fd.as_fd()], 0)
            .unwrap();
        Message::new(Kind::MemoryBatch, 0, CHUNKS as u32, 0, 0)
            .send(host.as_fd(), &[ok_chunk.as_fd(), chunk1.as_fd()], 0)
            .unwrap();
        assert!(drain_direct(helper.as_fd(), 64, 64, &mut damage, Some(&mut direct)));
        assert!(direct.is_mapped());
        assert_eq!(direct.ram_size(), TOTAL_BYTES as u64);
    }
}
