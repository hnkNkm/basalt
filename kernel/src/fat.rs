//! FAT16/FAT32 over `ahci::{read,write}_lba`: mount, lookup, streaming file
//! I/O (`open_file`/`read_at`/`write_at`/`commit`/`close`), long file names,
//! plus write support (create/truncate, unlink, mkdir, rmdir).
//! Supports bare-FAT images (BPB at LBA 0) and MBR partition layouts. FAT 0 is
//! cached in the heap.
//!
//! All disk transfers bounce through one shared physical buffer (up to 32
//! consecutive frames = 256 sectors, at least one frame = 8 sectors); results
//! are copied via the physmap alias. File data is never held in the heap:
//! `read_at`/`write_at` move at most one bounce buffer per AHCI command and
//! merge physically consecutive clusters into one command, so memory use does
//! not depend on the file size (a file is limited by FAT: a `u32` size and the
//! free clusters).
//!
//! Write model (single CPU, every operation runs to completion with IF=0 in
//! syscall or process-termination context, never inside an IRQ handler's own
//! work and never while other FAT state is borrowed):
//! - The FAT cache is the working copy. A mutating operation changes cache
//!   entries (marking their 512-byte sector dirty and keeping a pre-image of
//!   the sector), writes data clusters, then `flush_fat` (every dirty sector
//!   to ALL FAT copies), then the directory entry (read-modify-write of its
//!   sector), then `ahci::flush` (FLUSH CACHE).
//! - Open files (see "Streaming files"): `write_at` writes DATA through to
//!   disk at once but only changes the FAT CACHE and the in-memory file
//!   state; the FAT sectors, the directory entry (size, first cluster) and
//!   FLUSH CACHE follow in `commit` (called when an fd's last reference
//!   drops), in the order data -> FAT -> entry -> FLUSH, and only after the
//!   entry is written are the clusters of a truncated old chain freed (second
//!   FAT flush). `unlink`/`rmdir` mark the entry (and its LFN slots) deleted
//!   FIRST and free the chain afterwards (an unlinked file that is still open
//!   keeps its chain until the last close).
//! - A failure `rollback`s to the last `checkpoint`: the cache is restored
//!   from the pre-images (changed data is never marked clean without being
//!   written) and the pre-images are best-effort rewritten to every FAT copy,
//!   so clusters flushed as allocated earlier in the failed operation are
//!   freed again on disk. `checkpoint` runs at the start of an operation, once
//!   the directory entry that references the new state was written (fully or
//!   in part), and so after that a failure can only leak.
//! - FAT32 FSInfo free-count/next-free hints are set to "unknown" (0xFFFFFFFF)
//!   once per mount before the first FAT write.
//! - Long file names (VFAT LFN) are read and created (see the notes above
//!   `LFN_OFFS`). A new name that is a valid 8.3 name ignoring case is stored
//!   upper-cased as a plain short entry; any other valid name gets LFN entries
//!   in N+1 consecutive slots and a generated unique `BASIS~N.EXT` alias.

use crate::ahci;
use crate::frames::alloc_frame;
use crate::print;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use common::PHYSMAP_BASE;

/// Drive layout info.
struct Fat {
    bytes_per_sector: usize,
    sectors_per_cluster: usize,
    /// LBA of the volume's boot sector (0 for a bare FAT volume).
    base: u64,
    fat_start: u64, // LBA of FAT 0
    nfats: usize,
    fat32: bool,
    root_start: u64, // LBA of fixed root region (FAT16 only)
    fat_sectors: usize,
    root_sectors: usize,
    data_start: u64, // LBA of cluster 2
    root_cluster: u32, // FAT32 only
    /// Number of data clusters; valid cluster numbers are `2..clusters + 2`.
    clusters: u32,
    /// LBA of the FAT32 FSInfo sector, if the BPB names one.
    fsinfo_lba: Option<u64>,
}

static mut FAT: Option<Fat> = None;
static mut FAT_CACHE: Vec<u8> = Vec::new();
/// One flag per FAT sector: changed in `FAT_CACHE`, not yet written to disk.
static mut FAT_DIRTY: Vec<bool> = Vec::new();
/// Pre-images of the FAT sectors modified since the last `checkpoint`, taken
/// the first time each is touched (`set_fat_entry`). They stay until the
/// operation ends or a checkpoint says the new state is the baseline, so a
/// failure at ANY point (even after some sectors were flushed) can restore
/// both the cache and the disk.
static mut FAT_SNAP: Vec<(usize, [u8; 512])> = Vec::new();
/// Allocation hint: where the next free-cluster scan starts.
static mut NEXT_FREE: u32 = 2;
/// FSInfo hints already invalidated since mount.
static mut FSINFO_DONE: bool = false;
static mut BOUNCE: u64 = 0; // shared DMA bounce buffer (physical, contiguous)
static mut BOUNCE_SECTORS: usize = 0; // its capacity in sectors

fn fat() -> &'static Fat {
    unsafe { (&raw const FAT).as_ref().unwrap().as_ref().expect("fat: not mounted") }
}

/// True once fat::init() mounted a filesystem.
pub fn mounted() -> bool {
    unsafe { (&raw const FAT).as_ref().unwrap().is_some() }
}

fn cache() -> &'static Vec<u8> {
    unsafe { (&raw const FAT_CACHE).as_ref().unwrap() }
}

fn cache_mut() -> &'static mut Vec<u8> {
    unsafe { (&raw mut FAT_CACHE).as_mut().unwrap() }
}

fn dirty_mut() -> &'static mut Vec<bool> {
    unsafe { (&raw mut FAT_DIRTY).as_mut().unwrap() }
}

fn snap_mut() -> &'static mut Vec<(usize, [u8; 512])> {
    unsafe { (&raw mut FAT_SNAP).as_mut().unwrap() }
}

#[inline]
fn alias(phys: u64) -> *mut u8 {
    (PHYSMAP_BASE + phys) as *mut u8
}

/// Most frames of the bounce buffer: 32 frames = 128 KiB = 256 sectors, one
/// maximal AHCI command.
const BOUNCE_MAX_FRAMES: usize = 32;

/// The shared bounce buffer; allocated on first use. It tries to take
/// `BOUNCE_MAX_FRAMES` physically consecutive frames (the frame allocator
/// hands out ascending frames, so this normally works) and keeps the
/// consecutive prefix when it hits a used frame; the first frame always
/// counts, so there are always at least 8 sectors.
fn bounce() -> u64 {
    unsafe {
        if BOUNCE == 0 {
            let first = alloc_frame().expect("fat: out of frames for bounce buffer");
            let mut n = 1;
            while n < BOUNCE_MAX_FRAMES {
                match alloc_frame() {
                    Some(f) if f == first + n as u64 * 0x1000 => n += 1,
                    Some(f) => {
                        crate::frames::free_frame(f);
                        break;
                    }
                    None => break,
                }
            }
            BOUNCE = first;
            BOUNCE_SECTORS = n * 8;
            print!("[os] fat: bounce buffer {} sectors\n", n * 8);
        }
        BOUNCE
    }
}

/// Capacity of the bounce buffer in sectors (8..=256).
fn bounce_sectors() -> usize {
    bounce();
    unsafe { BOUNCE_SECTORS }
}

/// Read `count` sectors (at most `bounce_sectors()`) into `dest_phys`.
fn read_into(lba: u64, count: usize, dest_phys: u64) -> bool {
    ahci::read_lba(lba, count, dest_phys)
}

/// Read `count` sectors into a fresh heap Vec (bounce + copy).
fn read_sectors_vec(lba: u64, count: usize) -> Option<Vec<u8>> {
    let b = bounce();
    let cap = bounce_sectors();
    let mut out = Vec::with_capacity(count * 512);
    let mut left = count;
    let mut cur = lba;
    while left > 0 {
        let n = left.min(cap);
        if !read_into(cur, n, b) {
            return None;
        }
        unsafe {
            out.extend_from_slice(core::slice::from_raw_parts(alias(b) as *const u8, n * 512));
        }
        cur += n as u64;
        left -= n;
    }
    Some(out)
}

/// Parse and sanity-check the boot sector at `base`; `None` unless it looks
/// like a FAT16/FAT32 BPB with 512-byte sectors.
fn parse_volume(base: u64) -> Option<Fat> {
    let bs = read_sectors_vec(base, 1)?;
    let u16le = |o: usize| u16::from_le_bytes([bs[o], bs[o + 1]]) as usize;
    let u32le = |o: usize| u32::from_le_bytes([bs[o], bs[o + 1], bs[o + 2], bs[o + 3]]) as u64;
    let bps = u16le(0x0b);
    let spc = bs[0x0d] as usize;
    let reserved = u16le(0x0e) as u64;
    let nfats = bs[0x10] as usize;
    let root_entries = u16le(0x11);
    let tot16 = u16le(0x13) as u64;
    let fat16_size = u16le(0x16) as u64;
    let tot32 = u32le(0x20);
    let fat32_size = u32le(0x24);
    let root_cluster = u32le(0x2c) as u32;
    if bs[510] != 0x55 || bs[511] != 0xaa {
        return None;
    }
    if bps != 512 || spc == 0 || !spc.is_power_of_two() || spc > 128 {
        return None;
    }
    if reserved == 0 || nfats == 0 || nfats > 4 {
        return None;
    }
    let total = if tot16 != 0 { tot16 } else { tot32 };
    let (fat32, fat_sectors) = if fat16_size == 0 {
        (true, fat32_size)
    } else {
        (false, fat16_size)
    };
    if total == 0 || fat_sectors == 0 {
        return None;
    }
    let root_sectors = if fat32 {
        0
    } else {
        (root_entries * 32 + bps - 1) / bps
    };
    let fat_start = base + reserved;
    let root_start = fat_start + (nfats as u64) * fat_sectors;
    let data_start = root_start + root_sectors as u64;
    if base + total <= data_start {
        return None;
    }
    let clusters = ((base + total - data_start) / spc as u64) as u32;
    let fsinfo = u16le(0x30) as u64;
    let fsinfo_lba = if fat32 && fsinfo != 0 && fsinfo != 0xffff {
        Some(base + fsinfo)
    } else {
        None
    };
    Some(Fat {
        bytes_per_sector: bps,
        sectors_per_cluster: spc,
        base,
        fat_start,
        nfats,
        fat32,
        root_start,
        fat_sectors: fat_sectors as usize,
        root_sectors,
        data_start,
        root_cluster,
        clusters,
        fsinfo_lba,
    })
}

/// Parse LBA 0 and mount. Called once after ahci::init().
///
/// A volume is taken from MBR partition entry 1 only when that entry is sane:
/// bootable flag 0x00/0x80, a FAT type, non-zero start LBA and size, 0x55AA,
/// and a valid BPB at the start LBA. A bare FAT boot sector has arbitrary
/// bytes where the partition table would be (byte 450 may even read 0x06), so
/// anything else falls back to a bare BPB at LBA 0.
pub fn init() {
    let Some(bs) = read_sectors_vec(0, 1) else {
        print!("[os] fat: cannot read LBA 0\n");
        return;
    };
    let sig = bs[510] == 0x55 && bs[511] == 0xaa;

    // MBR partition entry 1: status at 446, type at 450, LBA at 454, size 458.
    const FAT_TYPES: [u8; 4] = [0x06, 0x0e, 0x0b, 0x0c];
    let status = bs[446];
    let ptype = bs[450];
    let start = u32::from_le_bytes([bs[454], bs[455], bs[456], bs[457]]) as u64;
    let psize = u32::from_le_bytes([bs[458], bs[459], bs[460], bs[461]]);
    let mbr_entry_ok = sig
        && (status == 0x00 || status == 0x80)
        && FAT_TYPES.contains(&ptype)
        && start != 0
        && psize != 0;

    let mut vol = None;
    if mbr_entry_ok {
        vol = parse_volume(start);
        if vol.is_some() {
            print!("[os] fat: MBR partition type {:#04x} at LBA {}\n", ptype, start);
        }
    }
    if vol.is_none() {
        vol = parse_volume(0);
        if vol.is_some() {
            print!("[os] fat: bare FAT volume (no partition table)\n");
        }
    }
    let Some(f) = vol else {
        print!(
            "[os] fat: no FAT filesystem found (type {:#04x}, sig {})\n",
            ptype, sig
        );
        return;
    };

    // Cache FAT 0 (tiny here: <= 64 KiB for FAT16).
    let Some(c) = read_sectors_vec(f.fat_start, f.fat_sectors) else {
        print!("[os] fat: cannot read FAT at LBA {}\n", f.fat_start);
        return;
    };
    let tag = if f.fat32 { "FAT32" } else { "FAT16" };
    print!(
        "[os] fat: {} mounted, {} clusters ({} KiB FAT)\n",
        tag,
        f.clusters,
        c.len() / 1024
    );
    unsafe {
        FAT_DIRTY = vec![false; f.fat_sectors];
        FAT_CACHE = c;
        FAT = Some(f);
    }
}

/// FAT entry for a cluster number.
fn fat_entry(cluster: u32) -> u32 {
    let c = cache();
    if fat().fat32 {
        let off = (cluster as usize) * 4;
        if off + 4 > c.len() {
            return 0x0fff_ffff;
        }
        u32::from_le_bytes([c[off], c[off + 1], c[off + 2], c[off + 3]]) & 0x0fff_ffff
    } else {
        let off = (cluster as usize) * 2;
        if off + 2 > c.len() {
            return 0xffff;
        }
        u16::from_le_bytes([c[off], c[off + 1]]) as u32
    }
}
/// End-of-chain test per FAT flavour.
fn is_eoc(v: u32) -> bool {
    if fat().fat32 {
        v >= 0x0fff_fff8
    } else {
        v >= 0xfff8
    }
}

/// LBA of the first sector of a cluster.
fn cluster_lba(cluster: u32) -> u64 {
    fat().data_start + (cluster as u64 - 2) * fat().sectors_per_cluster as u64
}

/// Read one cluster into a fresh heap Vec.
fn read_cluster(cluster: u32) -> Option<Vec<u8>> {
    read_sectors_vec(cluster_lba(cluster), fat().sectors_per_cluster)
}

/// Raw 32-byte directory entry.
type RawEntry = [u8; 32];

/// One 32-byte directory slot together with its position on disk.
struct Slot {
    lba: u64,
    off: usize,
    e: RawEntry,
}

/// A cluster number the filesystem can hold data in.
fn valid_cluster(c: u32) -> bool {
    c >= 2 && c < fat().clusters + 2 && !is_eoc(c)
}

/// Append the 32-byte slots of `raw` (sectors starting at `lba0`) to `out`.
fn push_slots(out: &mut Vec<Slot>, raw: &[u8], lba0: u64) {
    for (si, sec) in raw.chunks_exact(512).enumerate() {
        for (k, e) in sec.chunks_exact(32).enumerate() {
            let mut r = [0u8; 32];
            r.copy_from_slice(e);
            out.push(Slot {
                lba: lba0 + si as u64,
                off: k * 32,
                e: r,
            });
        }
    }
}

/// A FAT directory holds at most 65 536 entries; a longer slot list can only
/// come from a corrupted (cyclic or runaway) cluster chain.
const MAX_DIR_SLOTS: usize = 65_536;

/// Every 32-byte slot of a directory (None = root) in on-disk order,
/// including the 0x00 end marker and the free slots after it (`live_len`
/// tells where the used part ends). `None` when the directory cannot be read
/// or has more than `MAX_DIR_SLOTS` slots (a cyclic chain would otherwise
/// grow the list until the heap is exhausted).
fn dir_slots(dir_cluster: Option<u32>) -> Option<Vec<Slot>> {
    if !mounted() {
        return None; // not mounted: shell callers report this, never panic
    }
    let f = fat();
    let mut out = Vec::new();
    match dir_cluster {
        None if !f.fat32 => {
            // FAT16 fixed root region (chunked: may exceed one frame).
            let mut lba = f.root_start;
            let mut left = f.root_sectors;
            while left > 0 {
                let n = left.min(8);
                let raw = read_sectors_vec(lba, n)?;
                push_slots(&mut out, &raw, lba);
                lba += n as u64;
                left -= n;
            }
        }
        None => return dir_slots(Some(f.root_cluster)),
        Some(cl) => {
            let mut c = cl;
            let mut guard = 0;
            while valid_cluster(c) && guard < 1 << 20 {
                let data = read_cluster(c)?;
                push_slots(&mut out, &data, cluster_lba(c));
                if out.len() > MAX_DIR_SLOTS {
                    print!("[os] fat: directory chain too long (corrupted?)\n");
                    return None;
                }
                c = fat_entry(c);
                guard += 1;
            }
        }
    }
    Some(out)
}

/// Number of used slots: the index of the first 0x00 slot (it and everything
/// after it are free), or all of them in a full directory.
fn live_len(slots: &[Slot]) -> usize {
    slots.iter().position(|s| s.e[0] == 0x00).unwrap_or(slots.len())
}

/// "NAME    EXT" 8.3 display form: "NAME.EXT" (or "NAME", ".", "..").
fn entry_name(e: &RawEntry) -> String {
    if e[0] == b'.' {
        return if e[1] == b'.' { "..".into() } else { ".".into() };
    }
    let base: String = e[0..8]
        .iter()
        .filter(|&&b| b != b' ')
        .map(|&b| b as char)
        .collect();
    let ext: String = e[8..11]
        .iter()
        .filter(|&&b| b != b' ')
        .map(|&b| b as char)
        .collect();
    if ext.is_empty() {
        base
    } else {
        alloc::format!("{}.{}", base, ext)
    }
}

/// Match an input name against an 8.3 raw name (case-insensitive).
fn name_matches(input: &str, e: &RawEntry) -> bool {
    let (base, ext) = match input.split_once('.') {
        Some((b, x)) => (b.to_ascii_uppercase(), x.to_ascii_uppercase()),
        None => (input.to_ascii_uppercase(), String::new()),
    };
    let raw_base: Vec<u8> = e[0..8].iter().copied().filter(|&b| b != b' ').collect();
    let raw_ext: Vec<u8> = e[8..11].iter().copied().filter(|&b| b != b' ').collect();
    raw_base == base.as_bytes()
        && (ext.is_empty() && raw_ext.is_empty() || raw_ext == ext.as_bytes())
}

const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LFN: u8 = 0x0f;

/// True for directory metadata slots (volume label or LFN entry).
/// Callers skip these; deleted entries are filtered separately.
fn is_metadata(e: &RawEntry) -> bool {
    let attr = e[11];
    attr & ATTR_VOLUME_ID != 0 || attr & ATTR_LFN == ATTR_LFN
}

// ---------------------------------------------------------------------------
// Long file names (VFAT)
// ---------------------------------------------------------------------------
//
// A long name is stored in LFN entries (attribute 0x0F) placed right before
// its 8.3 entry, highest ordinal first: ordinal 0x40|N for the first, then
// N-1 .. 1. Each carries 13 UTF-16LE units and the checksum of the 8.3 name.
// Reading accepts a run only when the ordinals count down 1..N with the 0x40
// flag on the last one, every checksum matches and the name decodes to valid
// UTF-8 of at most 255 bytes (an unpaired surrogate makes the run invalid);
// any other run is ignored and the entry is shown under its 8.3 name. The NT
// lower-case flags in byte 12 are never honoured.

/// Offsets (within a 32-byte LFN entry) of its 13 UTF-16LE units.
const LFN_OFFS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
/// Most LFN entries of one name (20 x 13 = 260 >= 255 units).
const LFN_MAX_ENTRIES: usize = 20;

/// A live LFN entry (attribute 0x0F; deleted/end slots excluded).
fn is_lfn_entry(e: &RawEntry) -> bool {
    e[0] != 0x00 && e[0] != 0xe5 && e[11] & 0x3f == ATTR_LFN
}

/// Checksum of an 11-byte short name, as stored in every LFN entry.
fn lfn_checksum(short: &[u8]) -> u8 {
    let mut sum = 0u8;
    for &c in &short[..11] {
        sum = ((sum >> 1) | (sum << 7)).wrapping_add(c);
    }
    sum
}

/// The long name of the 8.3 entry at `slots[i]`, if a valid LFN run precedes
/// it (see the module notes above).
fn long_name(slots: &[Slot], i: usize) -> Option<String> {
    long_name_run(slots, i).map(|(s, _)| s)
}

/// Like `long_name`, also returning the number of LFN entries of the run
/// (the run occupies `slots[i - n..i]`).
fn long_name_run(slots: &[Slot], i: usize) -> Option<(String, usize)> {
    let sum = lfn_checksum(&slots[i].e[0..11]);
    let mut units: Vec<u16> = Vec::new();
    let mut expect = 1usize;
    let mut k = i;
    loop {
        if k == 0 || expect > LFN_MAX_ENTRIES {
            return None;
        }
        k -= 1;
        let e = &slots[k].e;
        if !is_lfn_entry(e) || e[13] != sum || e[26] != 0 || e[27] != 0 {
            return None;
        }
        if (e[0] & 0x3f) as usize != expect {
            return None;
        }
        for o in LFN_OFFS {
            units.push(u16::from_le_bytes([e[o], e[o + 1]]));
        }
        if e[0] & 0x40 != 0 {
            break;
        }
        expect += 1;
    }
    if let Some(end) = units.iter().position(|&u| u == 0) {
        units.truncate(end);
    }
    if units.is_empty() || units.len() > 255 {
        return None;
    }
    let mut s = String::new();
    for r in char::decode_utf16(units.iter().copied()) {
        s.push(r.ok()?); // an unpaired surrogate invalidates the run
    }
    if s.len() > 255 {
        return None;
    }
    Some((s, expect))
}

/// The name shown for `slots[i]`: its long name, else the 8.3 form.
fn display_name(slots: &[Slot], i: usize) -> String {
    if i > 0 && is_lfn_entry(&slots[i - 1].e) {
        if let Some(n) = long_name(slots, i) {
            return n;
        }
    }
    entry_name(&slots[i].e)
}

/// Index of the used slot named `name`: it matches the 8.3 name or the long
/// name, ASCII case-insensitively.
fn find_slot(slots: &[Slot], name: &str) -> Option<usize> {
    for i in 0..live_len(slots) {
        let e = &slots[i].e;
        if e[0] == 0xe5 || is_metadata(e) {
            continue;
        }
        if name_matches(name, e) {
            return Some(i);
        }
        if i > 0 && is_lfn_entry(&slots[i - 1].e) {
            if let Some(l) = long_name(slots, i) {
                if l.eq_ignore_ascii_case(name) {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// First cluster of an entry (FAT32 high word included).
fn entry_cluster(e: &RawEntry) -> u32 {
    let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
    let hi = if fat().fat32 {
        u16::from_le_bytes([e[20], e[21]]) as u32
    } else {
        0
    };
    (hi << 16) | lo
}

/// (name, size, is_dir) listing of a directory path: long names where valid,
/// otherwise the 8.3 form.
pub fn list(path: &str) -> Option<Vec<(String, u32, bool)>> {
    let slots = dir_slots(open_dir(path)?)?;
    let mut out = Vec::new();
    for i in 0..live_len(&slots) {
        let e = &slots[i].e;
        if is_metadata(e) || e[0] == 0xe5 {
            continue;
        }
        out.push((
            display_name(&slots, i),
            u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
            e[11] & ATTR_DIRECTORY != 0,
        ));
    }
    Some(out)
}

/// Resolve a path to its directory handle: None = fixed root (FAT16) or
/// the root cluster (FAT32); Some(cluster) = subdirectory.
fn open_dir(path: &str) -> Option<Option<u32>> {
    let mut cur: Option<u32> = None;
    for comp in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
        if comp == ".." {
            return None; // not needed for the shell; refuse politely
        }
        let slots = dir_slots(cur)?;
        let e = &slots[find_slot(&slots, comp)?].e;
        if e[11] & ATTR_DIRECTORY == 0 {
            return None;
        }
        cur = Some(entry_cluster(e));
    }
    Some(cur)
}

/// Size and kind of a path: `(size, is_dir)`. The root (`/`, `""`) is a
/// directory of size 0. None when the path does not exist.
pub fn stat(path: &str) -> Option<(u32, bool)> {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let Some((last, rest)) = comps.split_last() else {
        return Some((0, true)); // "/" always exists
    };
    let slots = dir_slots(open_dir(&rest.join("/"))?)?;
    let e = &slots[find_slot(&slots, last)?].e;
    Some((
        u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
        e[11] & ATTR_DIRECTORY != 0,
    ))
}

// ---------------------------------------------------------------------------
// Write support
// ---------------------------------------------------------------------------

const ATTR_ARCHIVE: u8 = 0x20;

/// Value that terminates a cluster chain in the cache.
fn eoc_value() -> u32 {
    if fat().fat32 {
        0x0fff_ffff
    } else {
        0xffff
    }
}

/// Set a FAT entry in the cache (FAT32 keeps the reserved top nibble) and
/// mark its sector dirty, keeping the sector's pre-image the first time.
/// Nothing reaches the disk before `flush_fat`.
fn set_fat_entry(cluster: u32, val: u32) {
    let fat32 = fat().fat32;
    let w = if fat32 { 4 } else { 2 };
    let off = cluster as usize * w;
    let c = cache_mut();
    if off + w > c.len() {
        return;
    }
    let sec = off / 512;
    if !snap_mut().iter().any(|(s, _)| *s == sec) {
        let mut pre = [0u8; 512];
        pre.copy_from_slice(&c[sec * 512..sec * 512 + 512]);
        snap_mut().push((sec, pre));
    }
    if fat32 {
        let old = u32::from_le_bytes([c[off], c[off + 1], c[off + 2], c[off + 3]]);
        let new = (old & 0xf000_0000) | (val & 0x0fff_ffff);
        c[off..off + 4].copy_from_slice(&new.to_le_bytes());
    } else {
        c[off..off + 2].copy_from_slice(&(val as u16).to_le_bytes());
    }
    dirty_mut()[sec] = true;
}

/// Allocate one free cluster, scanning from the hint with one wrap-around.
/// The cluster is marked end-of-chain; the caller links it from its
/// predecessor.
fn alloc_cluster() -> Option<u32> {
    let f = fat();
    let entries = cache().len() / if f.fat32 { 4 } else { 2 };
    let end = (f.clusters + 2).min(entries as u32);
    if end <= 2 {
        return None;
    }
    let hint = unsafe { NEXT_FREE };
    let start = if hint >= 2 && hint < end { hint } else { 2 };
    let mut c = start;
    loop {
        if fat_entry(c) == 0 {
            set_fat_entry(c, eoc_value());
            unsafe { NEXT_FREE = c + 1 };
            return Some(c);
        }
        c += 1;
        if c >= end {
            c = 2;
        }
        if c == start {
            return None;
        }
    }
}

/// Free every cluster of the chain starting at `first` (0 = empty file).
fn free_chain(first: u32) {
    let mut c = first;
    let mut guard = 0;
    while valid_cluster(c) && guard < 1 << 20 {
        let next = fat_entry(c);
        set_fat_entry(c, 0);
        if c < unsafe { NEXT_FREE } {
            unsafe { NEXT_FREE = c };
        }
        c = next;
        guard += 1;
    }
}

/// Last cluster of the chain starting at `first`.
fn chain_last(first: u32) -> Option<u32> {
    let mut c = first;
    let mut guard = 0;
    while valid_cluster(c) && guard < 1 << 20 {
        let next = fat_entry(c);
        if !valid_cluster(next) {
            return Some(c);
        }
        c = next;
        guard += 1;
    }
    None
}

/// Mark the FAT32 FSInfo free-count/next-free hints unknown (0xFFFFFFFF),
/// once per mount, before the first FAT write: a crash can then never leave a
/// stale hint next to a changed FAT. A missing or malformed FSInfo sector has
/// no hint to invalidate.
fn invalidate_fsinfo() -> Result<(), &'static str> {
    let Some(lba) = fat().fsinfo_lba else {
        return Ok(());
    };
    if unsafe { FSINFO_DONE } {
        return Ok(());
    }
    let b = bounce();
    if !ahci::read_lba(lba, 1, b) {
        return Err("fat: cannot read FSInfo");
    }
    let s = unsafe { core::slice::from_raw_parts_mut(alias(b), 512) };
    let lead = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
    let strc = u32::from_le_bytes([s[484], s[485], s[486], s[487]]);
    if lead == 0x4161_5252 && strc == 0x6141_7272 {
        s[488..496].fill(0xff);
        if !ahci::write_lba(lba, 1, b) {
            return Err("fat: cannot write FSInfo");
        }
    }
    unsafe { FSINFO_DONE = true };
    Ok(())
}

/// Write every dirty FAT-cache sector to ALL FAT copies (FSInfo first, see
/// `invalidate_fsinfo`). The device cache is not flushed here.
fn flush_fat() -> Result<(), &'static str> {
    invalidate_fsinfo()?;
    let f = fat();
    let b = bounce();
    let cap = bounce_sectors();
    let dirty = dirty_mut();
    let mut s = 0;
    while s < dirty.len() {
        if !dirty[s] {
            s += 1;
            continue;
        }
        let mut n = 1;
        while n < cap && s + n < dirty.len() && dirty[s + n] {
            n += 1;
        }
        unsafe {
            alias(b).copy_from_nonoverlapping(cache()[s * 512..].as_ptr(), n * 512);
        }
        for k in 0..f.nfats {
            let lba = f.fat_start + (k * f.fat_sectors + s) as u64;
            if !ahci::write_lba(lba, n, b) {
                return Err("fat: FAT write failed");
            }
        }
        dirty[s..s + n].fill(false);
        s += n;
    }
    Ok(())
}

/// The current FAT state (cache and, once flushed, disk) becomes the baseline
/// a later `rollback` returns to: drops the pre-images. Call it right after
/// the operation reached a point whose result is referenced from elsewhere
/// (a directory entry written), so a failure afterwards can only leak
/// clusters, never leave an entry pointing at freed ones.
fn checkpoint() {
    // Release the storage, not just the contents: a long-lived Vec placed in
    // the middle of the heap would fragment its free blocks and make the heap
    // grow on later runs.
    *snap_mut() = Vec::new();
}

/// Undo the FAT changes since the last checkpoint: restore every touched
/// sector in the cache from its pre-image and then, best effort, rewrite
/// those sectors to EVERY FAT copy: `flush_fat` may have written some
/// sectors, and the first copy before the others, when it failed. A pre-image
/// can hold changes that were never flushed (an earlier `write_at`; the
/// checkpoint drops pre-images without flushing), so a restored sector is
/// marked clean only once ALL its copies were rewritten; otherwise it stays
/// dirty and a later `flush_fat` writes it again. A copy that cannot be
/// rewritten is logged.
fn rollback() {
    let f = fat();
    let b = bounce();
    let snaps = core::mem::take(snap_mut());
    for (s, pre) in &snaps {
        cache_mut()[s * 512..(s + 1) * 512].copy_from_slice(pre);
        dirty_mut()[*s] = true;
    }
    for (s, pre) in &snaps {
        unsafe { alias(b).copy_from_nonoverlapping(pre.as_ptr(), 512) };
        let mut all = true;
        for k in 0..f.nfats {
            let lba = f.fat_start + (k * f.fat_sectors + s) as u64;
            if !ahci::write_lba(lba, 1, b) {
                print!("[os] fat: rollback could not restore FAT copy {} sector {}\n", k, s);
                all = false;
            }
        }
        if all {
            dirty_mut()[*s] = false;
        }
    }
    unsafe { NEXT_FREE = 2 };
}

/// Run one mutating operation; a failure rolls the FAT back to its state at
/// the last checkpoint.
fn transaction<T>(f: impl FnOnce() -> Result<T, &'static str>) -> Result<T, &'static str> {
    if !ahci::present() || !mounted() {
        return Err("fat: not mounted");
    }
    checkpoint();
    let r = f();
    if r.is_err() {
        rollback();
    } else {
        checkpoint();
    }
    r
}

/// Write `data` (zero-padded to whole clusters) into the clusters of `chain`,
/// merging physically adjacent clusters into commands of at most
/// `bounce_sectors()` (up to 256) sectors.
fn write_data(chain: &[u32], data: &[u8]) -> bool {
    let f = fat();
    let spc = f.sectors_per_cluster;
    let cbytes = spc * 512;
    let b = bounce();
    let cap = bounce_sectors();
    let mut i = 0;
    while i < chain.len() {
        let mut j = i + 1;
        while j < chain.len() && chain[j] == chain[j - 1] + 1 {
            j += 1;
        }
        let run_sectors = (j - i) * spc;
        let lba0 = cluster_lba(chain[i]);
        let byte0 = i * cbytes;
        let mut done = 0;
        while done < run_sectors {
            let n = (run_sectors - done).min(cap);
            let start = byte0 + done * 512;
            let avail = data.len().saturating_sub(start).min(n * 512);
            unsafe {
                alias(b).write_bytes(0, n * 512);
                if avail > 0 {
                    alias(b).copy_from_nonoverlapping(data[start..].as_ptr(), avail);
                }
            }
            if !ahci::write_lba(lba0 + done as u64, n, b) {
                return false;
            }
            done += n;
        }
        i = j;
    }
    true
}

/// Read-modify-write one 32-byte directory entry at (`lba`, `off`).
fn write_entry(lba: u64, off: usize, e: &RawEntry) -> Result<(), &'static str> {
    let b = bounce();
    if !ahci::read_lba(lba, 1, b) {
        return Err("fat: directory read failed");
    }
    unsafe { alias(b).add(off).copy_from_nonoverlapping(e.as_ptr(), 32) };
    if ahci::write_lba(lba, 1, b) {
        Ok(())
    } else {
        Err("fat: directory write failed")
    }
}

/// DOS (time, date) words for the current RTC time.
fn dos_stamp() -> (u16, u16) {
    let (y, mo, d, h, mi, s) = crate::rtc::now();
    let yy = y.saturating_sub(1980).min(127) as u16;
    let date = (yy << 9) | ((mo as u16 & 0xf) << 5) | (d as u16 & 0x1f);
    let time = ((h as u16 & 0x1f) << 11) | ((mi as u16 & 0x3f) << 5) | ((s as u16 / 2) & 0x1f);
    (time, date)
}

fn set_entry_cluster(e: &mut RawEntry, c: u32) {
    e[26..28].copy_from_slice(&(c as u16).to_le_bytes());
    if fat().fat32 {
        e[20..22].copy_from_slice(&((c >> 16) as u16).to_le_bytes());
    }
}

/// Stamp the modify time/date and last-access date, and set the size.
fn touch_entry(e: &mut RawEntry, size: u32) {
    let (t, d) = dos_stamp();
    e[18..20].copy_from_slice(&d.to_le_bytes());
    e[22..24].copy_from_slice(&t.to_le_bytes());
    e[24..26].copy_from_slice(&d.to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
}

/// A fresh entry: archive/directory attribute, create + modify stamps.
fn new_entry(name: [u8; 11], attr: u8, cluster: u32) -> RawEntry {
    let (t, d) = dos_stamp();
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(&name);
    e[11] = attr;
    e[14..16].copy_from_slice(&t.to_le_bytes());
    e[16..18].copy_from_slice(&d.to_le_bytes());
    e[18..20].copy_from_slice(&d.to_le_bytes());
    e[22..24].copy_from_slice(&t.to_le_bytes());
    e[24..26].copy_from_slice(&d.to_le_bytes());
    set_entry_cluster(&mut e, cluster);
    e
}

/// A short-name character, uppercased, or None when it is not allowed.
fn name_char(c: u8) -> Option<u8> {
    let u = c.to_ascii_uppercase();
    if u.is_ascii_uppercase() || u.is_ascii_digit() || b"!#$%&'()-@^_`{}~".contains(&u) {
        Some(u)
    } else {
        None
    }
}

/// Space-padded 11-byte 8.3 name for `name`, uppercased; None unless it is
/// 1-8 characters, optionally a dot and 1-3 more, all allowed in short names
/// (anything else needs a long name: see `plan_name`).
fn to_83(name: &str) -> Option<[u8; 11]> {
    let (base, ext) = match name.split_once('.') {
        Some((b, x)) => (b, x),
        None => (name, ""),
    };
    if base.is_empty()
        || base.len() > 8
        || ext.len() > 3
        || (name.contains('.') && ext.is_empty())
        || ext.contains('.')
    {
        return None;
    }
    let mut out = [b' '; 11];
    for (i, c) in base.bytes().enumerate() {
        out[i] = name_char(c)?;
    }
    for (i, c) in ext.bytes().enumerate() {
        out[8 + i] = name_char(c)?;
    }
    Some(out)
}

/// A looked-up path: its parent directory, last component, the parent's slots
/// and the index of the matching slot (None when the name does not exist).
struct Target {
    parent: Option<u32>,
    name: String,
    slots: Vec<Slot>,
    idx: Option<usize>,
}

fn resolve(path: &str) -> Result<Target, &'static str> {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let (name, rest) = comps.split_last().ok_or("fat: empty path")?;
    if comps.iter().any(|c| *c == "..") {
        return Err("fat: bad path");
    }
    let parent = open_dir(&rest.join("/")).ok_or("fat: no such directory")?;
    let slots = dir_slots(parent).ok_or("fat: cannot read directory")?;
    let idx = find_slot(&slots, name);
    Ok(Target {
        parent,
        name: String::from(*name),
        slots,
        idx,
    })
}

/// A character a new long name may contain: no control characters and none
/// of `\ / : * ? " < > |`.
fn long_char_ok(c: char) -> bool {
    !(c < ' ' || c == '\u{7f}' || "\\/:*?\"<>|".contains(c))
}

/// A creatable long name: 1-255 UTF-16 units and at most 255 UTF-8 bytes,
/// allowed characters only, no leading space, no trailing space or dot.
fn valid_long_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.encode_utf16().count() <= 255
        && name.chars().all(long_char_ok)
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && !name.ends_with('.')
}

/// Short-name character for the alias basis: upper-cased when valid in an
/// 8.3 name, `_` for everything else (`+ , ; = [ ]`, non-ASCII, ...).
fn alias_char(c: char) -> u8 {
    if c.is_ascii() {
        if let Some(u) = name_char(c as u8) {
            return u;
        }
    }
    b'_'
}

fn pack_short(base: &[u8], ext: &[u8]) -> [u8; 11] {
    let mut out = [b' '; 11];
    out[..base.len()].copy_from_slice(base);
    out[8..8 + ext.len()].copy_from_slice(ext);
    out
}

/// A short alias for `name` that no used slot of the directory has yet,
/// following the Microsoft scheme in spirit: leading dots/spaces dropped,
/// spaces and inner dots removed, the text after the last dot (3 characters)
/// is the extension, the rest the basis, all upper-cased with unusable
/// characters turned into `_`. `BASIS~N.EXT` with the first six basis
/// characters and N = 1..9; when those are all taken, two basis characters,
/// four hex digits of a hash of the long name and `~N` (the hash is salted
/// until a free alias turns up).
fn make_alias(name: &str, slots: &[Slot]) -> Result<[u8; 11], &'static str> {
    let trimmed = name.trim_start_matches(|c| c == '.' || c == ' ');
    let (base_src, ext_src) = match trimmed.rfind('.') {
        Some(p) => (&trimmed[..p], &trimmed[p + 1..]),
        None => (trimmed, ""),
    };
    let mut base: Vec<u8> = base_src
        .chars()
        .filter(|&c| c != ' ' && c != '.')
        .map(alias_char)
        .collect();
    if base.is_empty() {
        base.push(b'_');
    }
    let ext: Vec<u8> = ext_src
        .chars()
        .filter(|&c| c != ' ')
        .map(alias_char)
        .take(3)
        .collect();
    let live = live_len(slots);
    let taken = |short: &[u8; 11]| {
        slots[..live]
            .iter()
            .any(|s| s.e[0] != 0xe5 && s.e[11] & 0x3f != ATTR_LFN && s.e[..11] == short[..])
    };
    for n in 1..=9u8 {
        let mut b: Vec<u8> = base[..base.len().min(6)].to_vec();
        b.push(b'~');
        b.push(b'0' + n);
        let short = pack_short(&b, &ext);
        if !taken(&short) {
            return Ok(short);
        }
    }
    let mut h: u32 = 0x811c_9dc5; // FNV-1a of the long name
    for &c in name.as_bytes() {
        h = (h ^ c as u32).wrapping_mul(0x0100_0193);
    }
    for salt in 0..256u32 {
        let hv = h.wrapping_add(salt.wrapping_mul(0x9e37));
        let hex = (hv ^ (hv >> 16)) & 0xffff;
        for n in 1..=9u8 {
            let mut b: Vec<u8> = base[..base.len().min(2)].to_vec();
            for shift in [12, 8, 4, 0] {
                b.push(b"0123456789ABCDEF"[((hex >> shift) & 0xf) as usize]);
            }
            b.push(b'~');
            b.push(b'0' + n);
            let short = pack_short(&b, &ext);
            if !taken(&short) {
                return Ok(short);
            }
        }
    }
    Err("fat: no free short alias")
}

/// LFN entries for `name` (disk order: highest ordinal first), carrying the
/// checksum of `short`.
fn build_lfn(name: &str, short: &[u8; 11]) -> Vec<RawEntry> {
    let sum = lfn_checksum(short);
    let units: Vec<u16> = name.encode_utf16().collect();
    let n = (units.len() + 12) / 13;
    let mut out = Vec::with_capacity(n);
    for ord in (1..=n).rev() {
        let mut e = [0u8; 32];
        e[0] = ord as u8 | if ord == n { 0x40 } else { 0 };
        e[11] = ATTR_LFN;
        e[13] = sum;
        for (j, &o) in LFN_OFFS.iter().enumerate() {
            let idx = (ord - 1) * 13 + j;
            let u = if idx < units.len() {
                units[idx]
            } else if idx == units.len() {
                0x0000 // terminator
            } else {
                0xffff // padding
            };
            e[o..o + 2].copy_from_slice(&u.to_le_bytes());
        }
        out.push(e);
    }
    out
}

/// The on-disk names for a new entry called `name` in a directory with
/// `slots`: (short name, LFN entries). A name that is a valid 8.3 name when
/// case is ignored is stored upper-cased with no LFN; any other valid name
/// gets LFN entries and a generated unique alias.
fn plan_name(name: &str, slots: &[Slot]) -> Result<([u8; 11], Vec<RawEntry>), &'static str> {
    if let Some(short) = to_83(name) {
        return Ok((short, Vec::new()));
    }
    if !valid_long_name(name) {
        return Err("fat: invalid file name");
    }
    let short = make_alias(name, slots)?;
    let lfn = build_lfn(name, &short);
    Ok((short, lfn))
}

/// Where the slots of a new entry go (see `plan_slots`).
struct Placement {
    /// (lba, offset) of each slot, in directory order.
    pos: Vec<(u64, usize)>,
    /// A slot that must be zeroed after the entries so that the 0x00 end
    /// marker stays valid (stale bytes after the old marker).
    zero_next: Option<(u64, usize)>,
}

/// Find `need` consecutive free slots (0xE5, or at/after the 0x00 end marker),
/// extending the directory with zeroed clusters when the free run at its end
/// is too short (written to disk right away, before the FAT link can reach
/// them). A FAT16 fixed root cannot grow: error.
fn plan_slots(parent: Option<u32>, slots: &[Slot], need: usize) -> Result<Placement, &'static str> {
    let live = live_len(slots);
    let mut start = 0;
    let mut cnt = 0;
    for i in 0..slots.len() {
        if i >= live || slots[i].e[0] == 0xe5 {
            if cnt == 0 {
                start = i;
            }
            cnt += 1;
            if cnt == need {
                let pos = slots[start..=i].iter().map(|s| (s.lba, s.off)).collect();
                let zero_next = match slots.get(i + 1) {
                    Some(n) if i >= live && n.e[0] != 0x00 => Some((n.lba, n.off)),
                    _ => None,
                };
                return Ok(Placement { pos, zero_next });
            }
        } else {
            cnt = 0;
        }
    }
    let f = fat();
    let head = match parent {
        Some(c) => c,
        None if f.fat32 => f.root_cluster,
        None => return Err("fat: root directory full"),
    };
    let mut pos: Vec<(u64, usize)> = slots[slots.len() - cnt..]
        .iter()
        .map(|s| (s.lba, s.off))
        .collect();
    let mut last = chain_last(head).ok_or("fat: bad directory chain")?;
    while pos.len() < need {
        let new = alloc_cluster().ok_or("fat: disk full")?;
        set_fat_entry(last, new);
        if !write_data(&[new], &[]) {
            return Err("fat: disk write failed");
        }
        last = new;
        for s in 0..f.sectors_per_cluster {
            for k in 0..16 {
                pos.push((cluster_lba(new) + s as u64, k * 32));
            }
        }
    }
    pos.truncate(need);
    Ok(Placement {
        pos,
        zero_next: None,
    })
}

/// Write `ents` (LFN entries then the short entry) into the planned slots.
/// Sectors are written last to first, so the short entry lands before the LFN
/// entries: a crash in between leaves a plain file under its alias, never an
/// orphan LFN run. On failure the error carries whether any sector had been
/// written already (then the new entry may exist on disk and must not be
/// undone).
fn write_entries(pl: &Placement, ents: &[RawEntry]) -> Result<(), (&'static str, bool)> {
    let mut all: Vec<((u64, usize), RawEntry)> = Vec::with_capacity(ents.len() + 1);
    for (p, e) in pl.pos.iter().zip(ents) {
        all.push((*p, *e));
    }
    if let Some(p) = pl.zero_next {
        all.push((p, [0u8; 32]));
    }
    let b = bounce();
    let mut written = false;
    let mut i = all.len();
    while i > 0 {
        let lba = all[i - 1].0 .0;
        let mut j = i;
        while j > 0 && all[j - 1].0 .0 == lba {
            j -= 1;
        }
        if !ahci::read_lba(lba, 1, b) {
            return Err(("fat: directory read failed", written));
        }
        for (p, e) in &all[j..i] {
            unsafe { alias(b).add(p.1).copy_from_nonoverlapping(e.as_ptr(), 32) };
        }
        if !ahci::write_lba(lba, 1, b) {
            return Err(("fat: directory write failed", written));
        }
        written = true;
        i = j;
    }
    Ok(())
}

/// `write_entries` for the creating operations. Once the new entry (or part of
/// it) may be on disk, the FAT changes that back it become the baseline
/// (`checkpoint`): a later failure can then leak clusters but a rollback can
/// never free clusters a directory entry points at. A failure before anything
/// was written leaves the pre-images, so the rollback frees what was
/// allocated (directory growth, the new directory's cluster), on disk too.
fn place_entries(pl: &Placement, ents: &[RawEntry]) -> Result<(), &'static str> {
    match write_entries(pl, ents) {
        Ok(()) => {
            checkpoint();
            Ok(())
        }
        Err((msg, written)) => {
            if written {
                checkpoint();
            }
            Err(msg)
        }
    }
}

/// Mark slot `i` deleted (0xE5), together with the long-name slots right
/// before it.
fn mark_deleted(slots: &[Slot], i: usize) -> Result<(), &'static str> {
    let mut k = i;
    loop {
        let mut e = slots[k].e;
        e[0] = 0xe5;
        write_entry(slots[k].lba, slots[k].off, &e)?;
        if k > 0 && is_lfn_entry(&slots[k - 1].e) {
            k -= 1;
            continue;
        }
        return Ok(());
    }
}

/// `ahci::flush` as a `Result`.
fn device_flush() -> Result<(), &'static str> {
    if ahci::flush() {
        Ok(())
    } else {
        Err("fat: flush failed")
    }
}

// ---------------------------------------------------------------------------
// Streaming files
// ---------------------------------------------------------------------------
//
// An open file is a `Node` in a small registry, shared by every descriptor
// that has the same directory entry open (so they see one size and one chain),
// plus a per-descriptor `Cursor` that remembers the last cluster visited
// (sequential access walks the chain only once). Nothing here holds file data.
//
// What a concurrent reader sees: the node's LIVE size and chain, i.e. every
// byte any descriptor has written so far (written through to disk before the
// size moves), also before that descriptor closed. `stat`/`list` and the
// directory entry show the size as of the last `commit` (close of an fd of
// the file). `O_TRUNC` empties the node for everybody at once and keeps the
// old chain allocated (`pending_free`) until `commit` has written the entry
// that points at the new one. `unlink` of an open file removes the entry but
// the chain lives until the last `close` (readers and writers keep working).
//
// What a crash or I/O error in the middle of a write can leave: overwrites and
// appends write DATA in place before any metadata (a torn overwrite, a longer
// run of new data than the size in the entry says); clusters appended to an
// existing file are linked in the FAT cache and reach the disk with the next
// `flush_fat`, so the on-disk chain can then be longer than the entry's size
// (fsck.fat reports and fixes that); a truncating rewrite leaves the old file
// intact until `commit` (the new chain is leaked instead).

/// `open_file` error for a path that names a directory.
pub const ERR_IS_DIR: &str = "fat: is a directory";

/// One open directory entry.
struct Node {
    /// Position of the 8.3 entry (`dir lba`, offset): the identity of the file.
    lba: u64,
    off: usize,
    /// Live first cluster (0 = none) and size; differ from the entry on disk
    /// while `dirty`.
    first: u32,
    size: u32,
    /// Descriptors (open-file objects) using the node.
    opens: u32,
    /// The entry was deleted while the node was open: no entry update, and the
    /// chain is freed by the last `close`.
    unlinked: bool,
    /// `unlinked`, but the entry's removal failed part-way or was not flushed:
    /// the entry may still be on disk and point at this node's chains, so
    /// they are never freed (a leak instead of a dangling entry) and the
    /// node never writes the entry again (the slot may be reused).
    leaked: bool,
    /// `first`/`size` differ from the entry, or chains wait in `pending_free`.
    dirty: bool,
    /// Bumped whenever the chain is replaced (`O_TRUNC`): invalidates cursors.
    epoch: u32,
    /// First clusters of chains to free once `commit` wrote the entry.
    pending_free: Vec<u32>,
}

static mut NODES: Vec<Option<Node>> = Vec::new();

fn nodes() -> &'static mut Vec<Option<Node>> {
    unsafe { (&raw mut NODES).as_mut().unwrap() }
}

/// An open file (an index into the node registry; valid until `close`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileId(usize);

fn node(id: FileId) -> &'static mut Node {
    nodes()[id.0].as_mut().expect("fat: stale file id")
}

/// Live size of an open file.
pub fn size(id: FileId) -> u64 {
    node(id).size as u64
}

/// Per-descriptor chain position cache (the cluster holding file bytes
/// `idx * cluster_bytes ..`); `cl == 0` = nothing cached.
#[derive(Clone, Copy)]
pub struct Cursor {
    epoch: u32,
    idx: u32,
    cl: u32,
}

impl Cursor {
    pub const fn new() -> Cursor {
        Cursor {
            epoch: 0,
            idx: 0,
            cl: 0,
        }
    }
}

/// A position in a chain: cluster `cl` is the `idx`-th cluster of the file.
#[derive(Clone, Copy)]
struct Walk {
    idx: u32,
    cl: u32,
}

fn cbytes() -> usize {
    fat().sectors_per_cluster * 512
}

/// The live node of the (not unlinked) entry at (`lba`, `off`).
fn find_node(lba: u64, off: usize) -> Option<usize> {
    nodes()
        .iter()
        .position(|n| matches!(n, Some(n) if !n.unlinked && n.lba == lba && n.off == off))
}

/// Open the file `path` (`create`: make it when missing, as an empty file with
/// an 8.3 or long-name entry; `trunc`: empty it, see the notes above). A
/// directory (or the root) is an error (`ERR_IS_DIR` for a named directory).
/// Every successful call must be balanced by one `close`.
pub fn open_file(path: &str, create: bool, trunc: bool) -> Result<FileId, &'static str> {
    if !ahci::present() || !mounted() {
        return Err("fat: not mounted");
    }
    let t = resolve(path)?;
    let (lba, off, first, size) = match t.idx {
        Some(i) => {
            let slot = &t.slots[i];
            if slot.e[11] & ATTR_DIRECTORY != 0 {
                return Err(ERR_IS_DIR);
            }
            let e = &slot.e;
            (
                slot.lba,
                slot.off,
                entry_cluster(e),
                u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
            )
        }
        None => {
            if !create {
                return Err("fat: no such file");
            }
            let (lba, off) = transaction(|| {
                let (short, mut ents) = plan_name(&t.name, &t.slots)?;
                let pl = plan_slots(t.parent, &t.slots, ents.len() + 1)?;
                flush_fat()?;
                ents.push(new_entry(short, ATTR_ARCHIVE, 0));
                place_entries(&pl, &ents)?;
                device_flush()?;
                Ok(*pl.pos.last().expect("fat: no slot for a new entry"))
            })?;
            (lba, off, 0, 0)
        }
    };
    let idx = match find_node(lba, off) {
        Some(i) => i,
        None => {
            validate_chain(first, size)?;
            let n = Some(Node {
                lba,
                off,
                first,
                size,
                opens: 0,
                unlinked: false,
                leaked: false,
                dirty: false,
                epoch: 1,
                pending_free: Vec::new(),
            });
            match nodes().iter().position(|s| s.is_none()) {
                Some(i) => {
                    nodes()[i] = n;
                    i
                }
                None => {
                    nodes().push(n);
                    nodes().len() - 1
                }
            }
        }
    };
    let id = FileId(idx);
    let n = node(id);
    n.opens += 1;
    if trunc && (n.first != 0 || n.size != 0) {
        if valid_cluster(n.first) {
            n.pending_free.push(n.first);
        }
        n.first = 0;
        n.size = 0;
        n.epoch += 1;
        n.dirty = true;
    }
    Ok(id)
}

/// A file of `size` bytes must have a chain of at least ceil(size / cluster)
/// distinct clusters from `first`. The FAT is cached in memory, so walk it
/// once when the node is created (Brent's cycle detection, O(1) memory; the
/// walk goes on up to three times past that count, because Brent needs up to
/// that many steps to see a cycle that repeats a cluster inside it). A
/// corrupted chain (cycle, early end, no first cluster) is an error instead
/// of data served from repeated clusters.
fn validate_chain(first: u32, size: u32) -> Result<(), &'static str> {
    if size == 0 {
        return Ok(());
    }
    let cb = cbytes() as u64;
    let need = (size as u64 + cb - 1) / cb;
    if !valid_cluster(first) {
        return Err("fat: file has no cluster chain");
    }
    let limit = need * 3 + 3;
    let (mut cl, mut mark, mut power, mut lam, mut n) = (first, first, 1u64, 0u64, 1u64);
    while n < limit {
        let nx = fat_entry(cl);
        if !valid_cluster(nx) {
            break;
        }
        if nx == mark {
            return Err("fat: cyclic cluster chain");
        }
        cl = nx;
        n += 1;
        lam += 1;
        if lam == power {
            mark = cl;
            power *= 2;
            lam = 0;
        }
    }
    if n < need {
        return Err("fat: chain ends before the file does");
    }
    Ok(())
}

/// The cluster that holds chain index `idx`, walking from `cur` (when it is
/// valid for `epoch` and not past `idx`) or from `*first`. With `alloc`,
/// missing clusters are allocated and linked (an empty file gets its first
/// cluster, stored in `*first`); without it a short chain is an error.
fn locate(
    first: &mut u32,
    epoch: u32,
    cur: &Cursor,
    idx: u32,
    alloc: bool,
) -> Result<Walk, &'static str> {
    let mut w = if cur.cl != 0 && cur.epoch == epoch && cur.idx <= idx {
        Walk {
            idx: cur.idx,
            cl: cur.cl,
        }
    } else if valid_cluster(*first) {
        Walk { idx: 0, cl: *first }
    } else if alloc {
        let c = alloc_cluster().ok_or("fat: disk full")?;
        *first = c;
        Walk { idx: 0, cl: c }
    } else {
        return Err("fat: empty chain");
    };
    while w.idx < idx {
        w = chain_next(w, alloc)?;
    }
    Ok(w)
}

/// The cluster after `w`: the existing successor, or (with `alloc`) a new
/// cluster linked behind it.
fn chain_next(w: Walk, alloc: bool) -> Result<Walk, &'static str> {
    if w.idx + 1 >= fat().clusters {
        // More clusters than the volume has: a cycle in a corrupted chain.
        return Err("fat: chain longer than the volume");
    }
    let nx = fat_entry(w.cl);
    if valid_cluster(nx) {
        return Ok(Walk {
            idx: w.idx + 1,
            cl: nx,
        });
    }
    if !alloc {
        return Err("fat: chain ends before the file does");
    }
    let c = alloc_cluster().ok_or("fat: disk full")?;
    set_fat_entry(w.cl, c);
    Ok(Walk {
        idx: w.idx + 1,
        cl: c,
    })
}

/// Extend the run that starts at `w` (byte `in_cl` of its cluster) over
/// physically consecutive clusters while `goal` bytes are not covered:
/// (clusters in the run, last cluster of the run, a non-consecutive successor
/// already fetched, bytes the run holds from `in_cl`, at most `goal`).
fn build_run(
    w: Walk,
    in_cl: usize,
    goal: usize,
    alloc: bool,
) -> Result<(u32, Walk, Option<Walk>, usize), &'static str> {
    let cb = cbytes();
    let mut span = cb - in_cl;
    let mut rc = 1u32;
    let mut tail = w;
    let mut pending = None;
    while span < goal {
        let nw = chain_next(tail, alloc)?;
        if nw.cl == tail.cl + 1 {
            tail = nw;
            rc += 1;
            span += cb;
        } else {
            pending = Some(nw);
            break;
        }
    }
    Ok((rc, tail, pending, goal.min(span)))
}

/// Read up to `dst.len()` bytes at file offset `off` (a short count only at
/// the live end of the file, 0 at or past it). Reads sectors straight through
/// the bounce buffer, merging consecutive clusters into one command.
pub fn read_at(
    id: FileId,
    cur: &mut Cursor,
    off: u64,
    dst: &mut [u8],
) -> Result<usize, &'static str> {
    let (mut first, epoch, size) = {
        let n = node(id);
        (n.first, n.epoch, n.size as u64)
    };
    if off >= size || dst.is_empty() {
        return Ok(0);
    }
    let want = (dst.len() as u64).min(size - off) as usize;
    let cb = cbytes();
    let cap_bytes = bounce_sectors() * 512;
    let b = bounce();
    let mut w = locate(&mut first, epoch, cur, (off / cb as u64) as u32, false)?;
    let mut last = w;
    let mut done = 0usize;
    while done < want {
        let p = off + done as u64;
        let in_cl = (p % cb as u64) as usize;
        let sec_off = in_cl % 512;
        let goal = (want - done).min(cap_bytes - sec_off);
        let (rc, tail, pending, n) = build_run(w, in_cl, goal, false)?;
        let ns = (sec_off + n + 511) / 512;
        if !read_into(cluster_lba(w.cl) + (in_cl / 512) as u64, ns, b) {
            return Err("fat: data read failed");
        }
        unsafe {
            dst[done..done + n]
                .copy_from_slice(core::slice::from_raw_parts(alias(b).add(sec_off), n));
        }
        done += n;
        let np = in_cl + n;
        let kl = ((np - 1) / cb) as u32;
        last = Walk {
            idx: w.idx + kl,
            cl: w.cl + kl,
        };
        if done < want {
            let k = (np / cb) as u32;
            w = if k < rc {
                Walk {
                    idx: w.idx + k,
                    cl: w.cl + k,
                }
            } else {
                match pending {
                    Some(p) => p,
                    None => chain_next(tail, false)?,
                }
            };
        }
    }
    *cur = Cursor {
        epoch,
        idx: last.idx,
        cl: last.cl,
    };
    Ok(done)
}

/// Write all of `src` at file offset `off` (at most the live size: no holes),
/// allocating clusters at the end of the file as needed. DATA is written
/// through to disk; the FAT change stays in the cache and the new size and
/// first cluster in the node until `commit`. Partial first/last sectors are
/// read-modify-write (sectors with no valid old content are zero-padded
/// instead of read). On an error nothing but already overwritten in-place
/// data has changed (the FAT is rolled back, the node untouched).
pub fn write_at(
    id: FileId,
    cur: &mut Cursor,
    off: u64,
    src: &[u8],
) -> Result<(), &'static str> {
    if src.is_empty() {
        return Ok(());
    }
    let (first0, epoch, old_size) = {
        let n = node(id);
        (n.first, n.epoch, n.size as u64)
    };
    if off > old_size {
        return Err("fat: write past the end of the file");
    }
    let end = off + src.len() as u64;
    if end > u32::MAX as u64 {
        return Err("fat: file too large");
    }
    let cur0 = *cur;
    let (first, last) = transaction(|| {
        let mut first = first0;
        let cb = cbytes();
        let cap_bytes = bounce_sectors() * 512;
        let b = bounce();
        let mut w = locate(&mut first, epoch, &cur0, (off / cb as u64) as u32, true)?;
        let mut last = w;
        let mut done = 0usize;
        while done < src.len() {
            let p = off + done as u64;
            let in_cl = (p % cb as u64) as usize;
            let sec_off = in_cl % 512;
            let goal = (src.len() - done).min(cap_bytes - sec_off);
            let (rc, tail, pending, n) = build_run(w, in_cl, goal, true)?;
            let lba = cluster_lba(w.cl) + (in_cl / 512) as u64;
            let ns = (sec_off + n + 511) / 512;
            // Boundary sectors that are only partly covered keep their old
            // bytes when those are part of the file (offset < old size),
            // else they are zero-padded.
            let start_file = p - sec_off as u64;
            let first_partial = sec_off != 0;
            let last_partial = (sec_off + n) % 512 != 0;
            let fill = |k: usize, file_off: u64| -> Result<(), &'static str> {
                unsafe {
                    if file_off < old_size {
                        if !read_into(lba + k as u64, 1, b + (k * 512) as u64) {
                            return Err("fat: data read failed");
                        }
                    } else {
                        alias(b).add(k * 512).write_bytes(0, 512);
                    }
                }
                Ok(())
            };
            if first_partial || (ns == 1 && last_partial) {
                fill(0, start_file)?;
            }
            if ns > 1 && last_partial {
                fill(ns - 1, start_file + ((ns - 1) * 512) as u64)?;
            }
            unsafe {
                alias(b)
                    .add(sec_off)
                    .copy_from_nonoverlapping(src[done..].as_ptr(), n);
            }
            if !ahci::write_lba(lba, ns, b) {
                return Err("fat: data write failed");
            }
            done += n;
            let np = in_cl + n;
            let kl = ((np - 1) / cb) as u32;
            last = Walk {
                idx: w.idx + kl,
                cl: w.cl + kl,
            };
            if done < src.len() {
                let k = (np / cb) as u32;
                w = if k < rc {
                    Walk {
                        idx: w.idx + k,
                        cl: w.cl + k,
                    }
                } else {
                    match pending {
                        Some(p) => p,
                        None => chain_next(tail, true)?,
                    }
                };
            }
        }
        Ok((first, last))
    })?;
    let n = node(id);
    n.first = first;
    if end > n.size as u64 {
        n.size = end as u32;
    }
    n.dirty = true;
    *cur = Cursor {
        epoch,
        idx: last.idx,
        cl: last.cl,
    };
    Ok(())
}

/// Read-modify-write source: the 32-byte directory entry at (`lba`, `off`).
fn read_entry(lba: u64, off: usize) -> Result<RawEntry, &'static str> {
    let b = bounce();
    if !ahci::read_lba(lba, 1, b) {
        return Err("fat: directory read failed");
    }
    let mut e = [0u8; 32];
    unsafe { e.as_mut_ptr().copy_from_nonoverlapping(alias(b).add(off), 32) };
    Ok(e)
}

/// Make the file's state durable. Order, so that a failure leaks clusters but
/// never leaves the directory entry pointing at freed or reused ones: flush
/// the FAT copies (data was written before); write the directory entry (first
/// cluster, size, modify stamp); FLUSH CACHE; only then free the chains
/// truncation left behind and flush the FAT again; FLUSH CACHE. Every path
/// that wrote the FAT ends with a FLUSH CACHE (an unlinked file has no entry
/// but its FAT sectors are made durable too). Does nothing when nothing
/// changed. On an error the file stays dirty and the chains stay pending, so
/// a later `commit` or the last `close` retries; the error is reported by
/// this call. A `leaked` node has no entry that may be updated or chains that
/// may be freed: it only becomes clean.
pub fn commit(id: FileId) -> Result<(), &'static str> {
    let n = node(id);
    if !n.dirty {
        return Ok(());
    }
    n.dirty = false;
    if n.leaked {
        n.pending_free = Vec::new();
        return Ok(());
    }
    let (lba, off, first, size, unlinked) = (n.lba, n.off, n.first, n.size, n.unlinked);
    let old = core::mem::take(&mut n.pending_free);
    let r = transaction(|| {
        flush_fat()?;
        if !unlinked {
            let mut e = read_entry(lba, off)?;
            set_entry_cluster(&mut e, first);
            touch_entry(&mut e, size);
            e[11] |= ATTR_ARCHIVE;
            write_entry(lba, off, &e)?;
            // The entry now references the new chain: it is the baseline.
            checkpoint();
            device_flush()?;
        }
        let mut freed = false;
        for &c in &old {
            if valid_cluster(c) {
                free_chain(c);
                freed = true;
            }
        }
        if freed {
            flush_fat()?; // a failure here rolls back to "old chain allocated": a leak
            device_flush()?;
        } else if unlinked {
            device_flush()?; // the FAT sectors flush_fat wrote
        }
        Ok(())
    });
    if r.is_err() {
        let n = node(id);
        n.dirty = true;
        let mut pending = old;
        pending.append(&mut n.pending_free);
        n.pending_free = pending;
    }
    r
}

/// Drop one use of the file: `commit` it, and when it was the last use free
/// the chain of a file that was unlinked while open. Returns the first error.
pub fn close(id: FileId) -> Result<(), &'static str> {
    let r = commit(id);
    let n = node(id);
    n.opens -= 1;
    if n.opens > 0 {
        return r;
    }
    let n = nodes()[id.0].take().expect("fat: stale file id");
    if !n.unlinked || n.leaked {
        return r;
    }
    let r2 = transaction(|| {
        if valid_cluster(n.first) {
            free_chain(n.first);
        }
        for &c in &n.pending_free {
            if valid_cluster(c) {
                free_chain(c);
            }
        }
        flush_fat()?;
        device_flush()
    });
    r.and(r2)
}

/// Remove a file: mark the directory entry (and its LFN slots) deleted FIRST,
/// then free the chain and flush the FAT, so a failure leaks clusters instead
/// of leaving an entry that points at freed ones. Directories are refused
/// (use `rmdir`). A file that is open keeps its chain: the node is marked
/// `unlinked` and the last `close` frees it.
pub fn unlink(path: &str) -> Result<(), &'static str> {
    transaction(|| {
        let t = resolve(path)?;
        let i = t.idx.ok_or("fat: no such file")?;
        let e = &t.slots[i].e;
        if e[11] & ATTR_DIRECTORY != 0 {
            return Err("fat: is a directory");
        }
        let first = entry_cluster(e);
        let open = find_node(t.slots[i].lba, t.slots[i].off);
        // Remove the entry durably (0xE5, FLUSH) BEFORE an open node may free
        // the chain at its last close. If that fails the entry may or may not
        // be gone: the node is detached from it either way (never updated
        // again, its slot can be reused) and `leaked` keeps the chains
        // allocated.
        let removed = mark_deleted(&t.slots, i).and_then(|()| device_flush());
        if let Some(k) = open {
            let n = nodes()[k].as_mut().expect("fat: stale node");
            n.unlinked = true;
            n.leaked = removed.is_err();
        }
        removed?;
        if open.is_none() && valid_cluster(first) {
            free_chain(first);
            flush_fat()?;
            device_flush()?;
        }
        Ok(())
    })
}

/// Create a directory: one zeroed cluster holding `.` and `..`, then the
/// entry (attribute 0x10, with LFN entries and an alias for a long name) in
/// the parent. A failure after the FAT was flushed frees the new cluster (and
/// any directory growth) again, unless part of the entry reached the disk.
pub fn mkdir(path: &str) -> Result<(), &'static str> {
    transaction(|| {
        let t = resolve(path)?;
        if t.idx.is_some() {
            return Err("fat: already exists");
        }
        let (short, mut ents) = plan_name(&t.name, &t.slots)?;
        let c = alloc_cluster().ok_or("fat: disk full")?;
        let pl = plan_slots(t.parent, &t.slots, ents.len() + 1)?;
        // `..` of a first-level directory is cluster 0, FAT32 root included.
        let mut dot_name = [b' '; 11];
        dot_name[0] = b'.';
        let dot = new_entry(dot_name, ATTR_DIRECTORY, c);
        dot_name[1] = b'.';
        let dotdot = new_entry(dot_name, ATTR_DIRECTORY, t.parent.unwrap_or(0));
        let mut cl = vec![0u8; fat().sectors_per_cluster * 512];
        cl[0..32].copy_from_slice(&dot);
        cl[32..64].copy_from_slice(&dotdot);
        if !write_data(&[c], &cl) {
            return Err("fat: data write failed");
        }
        flush_fat()?;
        ents.push(new_entry(short, ATTR_DIRECTORY, c));
        place_entries(&pl, &ents)?;
        device_flush()
    })
}

/// True when the LFN slot `k` (of the first `live` slots) belongs to a valid
/// run that is followed by a live short entry. An orphaned run (its short
/// entry was deleted or never written, e.g. after a crash) is not content.
fn lfn_owned(slots: &[Slot], live: usize, k: usize) -> bool {
    let mut j = k + 1;
    while j < live && is_lfn_entry(&slots[j].e) {
        j += 1;
    }
    if j >= live {
        return false;
    }
    let e = &slots[j].e;
    if e[0] == 0xe5 || is_metadata(e) {
        return false;
    }
    matches!(long_name_run(slots, j), Some((_, n)) if j - n <= k)
}

/// Remove an empty directory (only `.`/`..`/deleted slots, plus orphaned LFN
/// slots). The entry is marked deleted first, then the chain freed (see
/// `unlink`). The root is not removable.
pub fn rmdir(path: &str) -> Result<(), &'static str> {
    transaction(|| {
        let t = resolve(path)?;
        let i = t.idx.ok_or("fat: no such directory")?;
        let e = &t.slots[i].e;
        if e[11] & ATTR_DIRECTORY == 0 {
            return Err("fat: not a directory");
        }
        let cluster = entry_cluster(e);
        if !valid_cluster(cluster) {
            return Err("fat: bad directory entry");
        }
        let inner = dir_slots(Some(cluster)).ok_or("fat: cannot read directory")?;
        let live = live_len(&inner);
        let busy = (0..live).any(|k| {
            let s = &inner[k].e;
            if s[0] == 0xe5 {
                return false;
            }
            if is_lfn_entry(s) {
                return lfn_owned(&inner, live, k);
            }
            let n = entry_name(s);
            n != "." && n != ".."
        });
        if busy {
            return Err("fat: directory not empty");
        }
        mark_deleted(&t.slots, i)?;
        device_flush()?;
        free_chain(cluster);
        flush_fat()?;
        device_flush()
    })
}
