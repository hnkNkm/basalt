//! Per-process virtual memory areas for anonymous `mmap`.
//!
//! A fixed-size, sorted, non-overlapping table of page-aligned
//! `[start, end)` ranges with a protection (`PROT_READ`, optionally
//! `PROT_WRITE`). Adjacent ranges with the same protection are always merged.
//! The table is plain `Copy` data (no pointers, no frames): a fork can copy it
//! with `*child = *parent`, and every mutation is all-or-nothing (it is
//! computed into a scratch array and only committed when it fits), so a
//! failing `munmap`/`mprotect` changes nothing.
//!
//! This module knows nothing about page tables; `process.rs` maps, unmaps
//! and re-protects the pages inside the ranges.

use common::{MMAP_BASE, MMAP_END};

/// Table capacity. A split needs one free entry (an `mprotect` in the middle
/// of a range needs two).
pub const MAX_VMAS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    /// `PROT_READ` or `PROT_READ | PROT_WRITE`.
    pub prot: u64,
}

const EMPTY: Vma = Vma { start: 0, end: 0, prot: 0 };

#[derive(Clone, Copy)]
pub struct VmaTable {
    v: [Vma; MAX_VMAS],
    n: usize,
}

/// Scratch size: a split adds at most two entries to a full table.
const SCRATCH: usize = MAX_VMAS + 3;

impl VmaTable {
    pub const fn new() -> Self {
        VmaTable { v: [EMPTY; MAX_VMAS], n: 0 }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    pub fn as_slice(&self) -> &[Vma] {
        &self.v[..self.n]
    }

    /// The area containing `addr`.
    pub fn find(&self, addr: u64) -> Option<&Vma> {
        self.as_slice().iter().find(|v| addr >= v.start && addr < v.end)
    }

    /// Total mapped bytes.
    pub fn total(&self) -> u64 {
        self.as_slice().iter().map(|v| v.end - v.start).sum()
    }

    /// No area overlaps `[start, end)`.
    pub fn is_free(&self, start: u64, end: u64) -> bool {
        self.as_slice().iter().all(|v| end <= v.start || start >= v.end)
    }

    /// Lowest free, page-aligned range of `len` bytes inside the window that
    /// does not touch `avoid` (a `[lo, hi)` range kept out of the window, e.g.
    /// the framebuffer's 2 MiB leaves; `(0, 0)` = none).
    pub fn find_free(&self, len: u64, avoid: (u64, u64)) -> Option<u64> {
        let fit = |a: u64, b: u64| -> Option<u64> {
            // Candidate segments of [a, b) outside `avoid`.
            let (lo, hi) = avoid;
            if lo >= hi || hi <= a || lo >= b {
                return (b - a >= len).then_some(a);
            }
            if lo > a && lo - a >= len {
                return Some(a);
            }
            let a2 = hi.max(a);
            (b > a2 && b - a2 >= len).then_some(a2)
        };
        let mut cursor = MMAP_BASE;
        for v in self.as_slice() {
            if v.start > cursor {
                if let Some(s) = fit(cursor, v.start) {
                    return Some(s);
                }
            }
            cursor = v.end;
        }
        if MMAP_END > cursor {
            return fit(cursor, MMAP_END);
        }
        None
    }

    /// Add `[start, end)` (the caller has checked it is free and inside the
    /// window). False when the table is full; nothing changes then.
    pub fn insert(&mut self, start: u64, end: u64, prot: u64) -> bool {
        let mut tmp = [EMPTY; SCRATCH];
        let mut n = 0;
        let mut placed = false;
        for v in self.as_slice() {
            if !placed && start < v.start {
                tmp[n] = Vma { start, end, prot };
                n += 1;
                placed = true;
            }
            tmp[n] = *v;
            n += 1;
        }
        if !placed {
            tmp[n] = Vma { start, end, prot };
            n += 1;
        }
        self.commit(&mut tmp, n)
    }

    /// Remove `[start, end)` from every area, trimming or splitting. Holes
    /// are fine. False (unchanged) when a split finds no free entry.
    pub fn remove(&mut self, start: u64, end: u64) -> bool {
        let mut tmp = [EMPTY; SCRATCH];
        let mut n = 0;
        for v in self.as_slice() {
            if v.end <= start || v.start >= end {
                tmp[n] = *v;
                n += 1;
                continue;
            }
            if v.start < start {
                tmp[n] = Vma { start: v.start, end: start, prot: v.prot };
                n += 1;
            }
            if v.end > end {
                tmp[n] = Vma { start: end, end: v.end, prot: v.prot };
                n += 1;
            }
        }
        self.commit(&mut tmp, n)
    }

    /// True when every byte of `[start, end)` lies in some area.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        for v in self.as_slice() {
            if v.end <= at {
                continue;
            }
            if v.start > at {
                return false;
            }
            at = v.end;
            if at >= end {
                return true;
            }
        }
        at >= end
    }

    /// Set the protection of `[start, end)`, which must be fully covered.
    /// False (unchanged) when it is not, or when the splits do not fit.
    pub fn protect(&mut self, start: u64, end: u64, prot: u64) -> bool {
        if !self.covers(start, end) {
            return false;
        }
        let mut tmp = [EMPTY; SCRATCH];
        let mut n = 0;
        for v in self.as_slice() {
            if v.end <= start || v.start >= end {
                tmp[n] = *v;
                n += 1;
                continue;
            }
            if v.start < start {
                tmp[n] = Vma { start: v.start, end: start, prot: v.prot };
                n += 1;
            }
            tmp[n] = Vma { start: v.start.max(start), end: v.end.min(end), prot };
            n += 1;
            if v.end > end {
                tmp[n] = Vma { start: end, end: v.end, prot: v.prot };
                n += 1;
            }
        }
        self.commit(&mut tmp, n)
    }

    /// Merge adjacent same-protection entries of `tmp[..n]` and, when the
    /// result fits, make it the table.
    fn commit(&mut self, tmp: &mut [Vma; SCRATCH], n: usize) -> bool {
        let mut m = 0;
        for i in 0..n {
            if m > 0 && tmp[m - 1].end == tmp[i].start && tmp[m - 1].prot == tmp[i].prot {
                tmp[m - 1].end = tmp[i].end;
            } else {
                tmp[m] = tmp[i];
                m += 1;
            }
        }
        if m > MAX_VMAS {
            return false;
        }
        self.v = [EMPTY; MAX_VMAS];
        self.v[..m].copy_from_slice(&tmp[..m]);
        self.n = m;
        true
    }
}
