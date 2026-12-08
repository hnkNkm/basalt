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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vma {
    pub start: u64,
    pub end: u64,
    /// `PROT_READ` or `PROT_READ | PROT_WRITE`.
    pub prot: u64,
}

const EMPTY: Vma = Vma {
    start: 0,
    end: 0,
    prot: 0,
};

#[derive(Clone, Copy)]
pub struct VmaTable {
    v: [Vma; MAX_VMAS],
    n: usize,
}

/// Scratch size: a split adds at most two entries to a full table.
const SCRATCH: usize = MAX_VMAS + 3;

impl Default for VmaTable {
    fn default() -> Self {
        Self::new()
    }
}

impl VmaTable {
    pub const fn new() -> Self {
        VmaTable {
            v: [EMPTY; MAX_VMAS],
            n: 0,
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    pub fn as_slice(&self) -> &[Vma] {
        &self.v[..self.n]
    }

    /// The area containing `addr`.
    pub fn find(&self, addr: u64) -> Option<&Vma> {
        self.as_slice()
            .iter()
            .find(|v| addr >= v.start && addr < v.end)
    }

    /// Total mapped bytes.
    pub fn total(&self) -> u64 {
        self.as_slice().iter().map(|v| v.end - v.start).sum()
    }

    /// No area overlaps `[start, end)`.
    pub fn is_free(&self, start: u64, end: u64) -> bool {
        self.as_slice()
            .iter()
            .all(|v| end <= v.start || start >= v.end)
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
                tmp[n] = Vma {
                    start: v.start,
                    end: start,
                    prot: v.prot,
                };
                n += 1;
            }
            if v.end > end {
                tmp[n] = Vma {
                    start: end,
                    end: v.end,
                    prot: v.prot,
                };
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
                tmp[n] = Vma {
                    start: v.start,
                    end: start,
                    prot: v.prot,
                };
                n += 1;
            }
            tmp[n] = Vma {
                start: v.start.max(start),
                end: v.end.min(end),
                prot,
            };
            n += 1;
            if v.end > end {
                tmp[n] = Vma {
                    start: end,
                    end: v.end,
                    prot: v.prot,
                };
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

#[cfg(test)]
mod tests {
    use super::*;
    use common::{PROT_READ, PROT_WRITE};

    const P: u64 = 0x1000;

    fn vma(table: &VmaTable) -> &[Vma] {
        table.as_slice()
    }

    #[test]
    fn merges_adjacent_same_prot_only() {
        let mut t = VmaTable::new();
        assert!(t.insert(MMAP_BASE, MMAP_BASE + P, PROT_READ));
        assert!(t.insert(MMAP_BASE + P, MMAP_BASE + 2 * P, PROT_READ));
        assert_eq!(
            vma(&t),
            &[Vma {
                start: MMAP_BASE,
                end: MMAP_BASE + 2 * P,
                prot: PROT_READ
            }]
        );
        assert!(t.insert(MMAP_BASE + 2 * P, MMAP_BASE + 3 * P, PROT_READ | PROT_WRITE));
        assert_eq!(vma(&t).len(), 2);
    }

    #[test]
    fn remove_and_protect_split_then_merge() {
        let mut t = VmaTable::new();
        assert!(t.insert(MMAP_BASE, MMAP_BASE + 3 * P, PROT_READ));
        assert!(t.remove(MMAP_BASE + P, MMAP_BASE + 2 * P));
        assert_eq!(vma(&t).len(), 2);
        assert_eq!(vma(&t)[0].end, MMAP_BASE + P);
        assert_eq!(vma(&t)[1].start, MMAP_BASE + 2 * P);

        assert!(t.protect(MMAP_BASE + 2 * P, MMAP_BASE + 3 * P, PROT_READ | PROT_WRITE));
        assert_eq!(vma(&t).len(), 2);
        assert_eq!(vma(&t)[1].prot, PROT_READ | PROT_WRITE);

        assert!(!t.protect(MMAP_BASE, MMAP_BASE + 3 * P, PROT_READ)); // hole
        assert_eq!(vma(&t).len(), 2);
        assert!(!t.covers(MMAP_BASE, MMAP_BASE + 3 * P));
    }

    #[test]
    fn protect_requires_full_coverage_and_is_all_or_nothing() {
        let mut t = VmaTable::new();
        assert!(t.insert(MMAP_BASE, MMAP_BASE + 2 * P, PROT_READ));
        let before = t.v;
        assert!(!t.protect(MMAP_BASE + P, MMAP_BASE + 3 * P, PROT_WRITE));
        assert_eq!(t.v, before);
        assert!(t.covers(MMAP_BASE, MMAP_BASE + 2 * P));
        assert!(!t.covers(MMAP_BASE, MMAP_BASE + 2 * P + 1));
    }

    #[test]
    fn full_table_rejects_a_split_without_changing_anything() {
        let mut t = VmaTable::new();
        // 16 adjacent one-page entries with alternating protections: no merges.
        for i in 0..MAX_VMAS as u64 {
            let prot = if i % 2 == 0 {
                PROT_READ
            } else {
                PROT_READ | PROT_WRITE
            };
            assert!(t.insert(MMAP_BASE + i * P, MMAP_BASE + (i + 1) * P, prot));
        }
        assert_eq!(t.as_slice().len(), MAX_VMAS);
        let before: [Vma; MAX_VMAS] = t.v[..].try_into().unwrap();
        // Splitting the middle entry needs one extra slot; the table is full.
        assert!(!t.protect(
            MMAP_BASE + 8 * P + P / 4,
            MMAP_BASE + 8 * P + 3 * P / 4,
            PROT_READ | PROT_WRITE
        ));
        assert_eq!(t.v, before);
        // A 17th insert is refused unchanged.
        assert!(!t.insert(MMAP_BASE + 16 * P, MMAP_BASE + 17 * P, PROT_READ));
        assert_eq!(t.v, before);
    }

    #[test]
    fn find_free_uses_gaps_avoid_and_edges() {
        let mut t = VmaTable::new();
        assert_eq!(t.find_free(P, (0, 0)), Some(MMAP_BASE));
        assert_eq!(t.find_free(2 * P, (0, 0)), Some(MMAP_BASE));
        assert_eq!(t.find_free(MMAP_END - MMAP_BASE + P, (0, 0)), None);

        assert!(t.insert(MMAP_BASE, MMAP_BASE + P, PROT_READ));
        assert_eq!(t.find_free(P, (0, 0)), Some(MMAP_BASE + P));
        assert_eq!(
            t.find_free(P, (MMAP_BASE + P, MMAP_BASE + 3 * P)),
            Some(MMAP_BASE + 3 * P)
        );
        assert_eq!(
            t.find_free(P, (MMAP_BASE, MMAP_BASE + P)),
            Some(MMAP_BASE + P)
        );

        // The last page is usable, one byte more is not.
        let mut t2 = VmaTable::new();
        assert!(t2.insert(MMAP_BASE, MMAP_END - P, PROT_READ));
        assert_eq!(t2.find_free(P, (0, 0)), Some(MMAP_END - P));
        assert_eq!(t2.find_free(2 * P, (0, 0)), None);
    }

    #[test]
    fn overlap_and_outside_window_are_refused_by_is_free() {
        let mut t = VmaTable::new();
        assert!(t.insert(MMAP_BASE + 2 * P, MMAP_BASE + 4 * P, PROT_READ));
        assert!(t.is_free(MMAP_BASE, MMAP_BASE + 2 * P));
        assert!(t.is_free(MMAP_BASE + 4 * P, MMAP_BASE + 6 * P));
        assert!(!t.is_free(MMAP_BASE + P, MMAP_BASE + 3 * P));
        assert!(!t.is_free(MMAP_BASE + 3 * P, MMAP_BASE + 5 * P));
        assert!(!t.is_free(MMAP_BASE + 2 * P, MMAP_BASE + 4 * P));
        assert_eq!(t.total(), 2 * P);
    }
}
