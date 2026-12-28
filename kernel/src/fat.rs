//! FAT16/FAT32 over `ahci::{read,write}_lba`: mount, lookup, streaming file
//! I/O (`open_file`/`read_at`/`write_at`/`commit`/`close`), long file names,
//! plus write support (create/truncate, unlink, mkdir, rmdir).
//! Supports bare-FAT images (BPB at LBA 0), MBR partition layouts and GPT
//! volumes (protective MBR + primary GPT header at LBA 1, ESP/Basic
//! Data/Linux filesystem type GUIDs; backup GPT is validated only as bounds,
//! not used as a fallback when the primary is corrupt). FAT 0 is cached in
//! the heap.
//!
//! All disk transfers bounce through one shared physical buffer (up to 16
//! consecutive frames = 128 sectors, at least one frame = 8 sectors); results
//! are copied via the physmap alias. File data is never held in the heap:
//! `read_at`/`write_at` move at most one bounce buffer per AHCI command and
//! merge physically consecutive clusters into one command, so memory use does
//! not depend on the file size (a file is limited by FAT: a `u32` size and the
//! free clusters).
//!
//! Write model (BKL held, every operation runs to completion with IF=0 in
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
use kcore::fat::{
    is_lfn_entry, live_len, long_name, long_name_run, parse_bpb, plan_name, RawEntry, Slot,
    ATTR_LFN,
};
use kcore::gpt;

/// Drive layout info.
struct Fat {
    sectors_per_cluster: usize,
    fat_start: u64, // LBA of FAT 0
    nfats: usize,
    fat32: bool,
    root_start: u64, // LBA of fixed root region (FAT16 only)
    fat_sectors: usize,
    root_sectors: usize,
    data_start: u64,   // LBA of cluster 2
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
    unsafe {
        (&raw const FAT)
            .as_ref()
            .unwrap()
            .as_ref()
            .expect("fat: not mounted")
    }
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

/// Most frames of the bounce buffer: 16 frames = 64 KiB = 128 sectors.
const BOUNCE_MAX_FRAMES: usize = 16;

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

/// Capacity of the bounce buffer in sectors (8..=128).
fn bounce_sectors() -> usize {
    bounce();
    unsafe { BOUNCE_SECTORS }
}

/// Read `count` sectors (at most `bounce_sectors()`) into `dest_phys`.
fn read_into(lba: u64, count: usize, dest_phys: u64) -> bool {
    ahci::read_lba(lba, count, dest_phys)
}

/// Read one sector through the shared bounce buffer into `out`.
fn read_sector(lba: u64, out: &mut [u8; 512]) -> bool {
    let b = bounce();
    if !read_into(lba, 1, b) {
        return false;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(alias(b) as *const u8, out.as_mut_ptr(), 512);
    }
    true
}

/// True when any MBR partition record carries the protective GPT type 0xEE.
fn mbr_has_protective_entry(mbr: &[u8; 512]) -> bool {
    (0..4).any(|i| mbr[446 + i * 16 + 4] == 0xee)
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
    let raw = read_sectors_vec(base, 1)?;
    let mut bs = [0u8; 512];
    bs.copy_from_slice(&raw[..512]);
    let g = parse_bpb(&bs, base).ok()?;
    Some(Fat {
        sectors_per_cluster: g.sectors_per_cluster,
        fat_start: g.fat_start,
        nfats: g.nfats,
        fat32: g.fat32,
        root_start: g.root_start,
        fat_sectors: g.fat_sectors,
        root_sectors: g.root_sectors,
        data_start: g.data_start,
        root_cluster: g.root_cluster,
        clusters: g.clusters,
        fsinfo_lba: g.fsinfo_lba,
    })
}

/// Validate the GPT partition-entry array CRC32 without buffering it: the
/// entries stream through the shared bounce buffer in chunks (no heap).
fn gpt_entries_crc(hdr: &gpt::Header) -> Result<(), &'static str> {
    let total = hdr.entries_bytes();
    let buf = bounce();
    let cap = bounce_sectors() * 512;
    let mut crc = gpt::Crc32::new();
    let mut lba = hdr.entries_lba;
    let mut left = total;
    while left > 0 {
        let n = left.min(cap as u64) as usize;
        let sectors = n.div_ceil(512);
        if !read_into(lba, sectors, buf) {
            return Err("gpt: cannot read partition entries");
        }
        let data = unsafe { core::slice::from_raw_parts(alias(buf) as *const u8, n) };
        crc.update(data);
        lba += sectors as u64;
        left -= n as u64;
    }
    if crc.finish() == hdr.entries_crc32 {
        Ok(())
    } else {
        Err("gpt: bad entries CRC32")
    }
}

/// At most this many matching FAT partitions are remembered per GPT priority
/// pass (only their parsed fields; no heap allocation).
const MAX_GPT_CANDIDATES: usize = 8;

/// Stream the GPT entry array looking for `want` partitions with a valid FAT
/// BPB. Entries are read sequentially through the bounce buffer into a 4 KiB
/// stack buffer (`gpt::MAX_ENTRY_SIZE`), so no heap is used and the stack
/// stays a few KiB. The first candidates (up to `MAX_GPT_CANDIDATES`) are
/// tried in on-disk order; a candidate with an invalid BPB falls through to
/// the next.
fn gpt_try_kind(
    hdr: &gpt::Header,
    disk_sectors: u64,
    want: gpt::PartitionKind,
) -> Result<Option<(gpt::Partition, Fat)>, &'static str> {
    let esize = hdr.entry_size as usize;
    let total = hdr.entries_bytes();
    let mut cands = [None; MAX_GPT_CANDIDATES];
    let mut ncands = 0usize;
    let buf = bounce();
    let cap = bounce_sectors() * 512;
    let mut ebytes = [0u8; gpt::MAX_ENTRY_SIZE as usize];
    let mut fill = 0usize;
    let mut lba = hdr.entries_lba;
    let mut left = total;
    while left > 0 {
        let want_bytes = left.min(cap as u64) as usize;
        let sectors = want_bytes.div_ceil(512);
        if !read_into(lba, sectors, buf) {
            return Err("gpt: cannot read partition entries");
        }
        let chunk = want_bytes.min(sectors * 512);
        let src = unsafe { core::slice::from_raw_parts(alias(buf) as *const u8, chunk) };
        let mut p = 0usize;
        while p < chunk && left > 0 {
            let take = (esize - fill).min(chunk - p);
            ebytes[fill..fill + take].copy_from_slice(&src[p..p + take]);
            fill += take;
            p += take;
            left -= take as u64;
            if fill == esize {
                if let Ok(Some(part)) = gpt::parse_partition(&ebytes[..esize], hdr, disk_sectors) {
                    if part.kind == want && ncands < MAX_GPT_CANDIDATES {
                        cands[ncands] = Some(part);
                        ncands += 1;
                    }
                }
                fill = 0;
            }
        }
        lba += sectors as u64;
    }
    for c in cands.iter().flatten() {
        if let Some(f) = parse_volume(c.first_lba) {
            return Ok(Some((*c, f)));
        }
    }
    Ok(None)
}

/// Validate the protective MBR, primary GPT header and entries CRC32, then
/// find the first mountable FAT partition in preference order: EFI System
/// Partition, Microsoft Basic Data, Linux filesystem data.
fn gpt_mount(
    mbr: &[u8; 512],
    lba1: &[u8; 512],
    lba1_ok: bool,
    disk_sectors: u64,
) -> Result<Option<(gpt::Partition, Fat)>, &'static str> {
    gpt::parse_protective_mbr(mbr, disk_sectors)?;
    if !lba1_ok {
        return Err("gpt: cannot read header at LBA 1");
    }
    let hdr = gpt::parse_header(lba1, disk_sectors)?;
    gpt_entries_crc(&hdr)?;
    for kind in gpt::PartitionKind::PRIORITY {
        if let Some(found) = gpt_try_kind(&hdr, disk_sectors, kind)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Parse LBA 0 and mount. Called once after ahci::init().
///
/// GPT is probed first when LBA 0 has a protective MBR entry (type 0xEE) or
/// LBA 1 carries the `EFI PART` signature: the protective MBR, primary header
/// and entry-array CRC32 are validated against the disk's IDENTIFY sector
/// count, and the first valid FAT partition is preferred in the order ESP,
/// Basic Data, Linux filesystem. A corrupt GPT logs its reason and falls back
/// to the legacy MBR/bare probing below.
///
/// A volume is taken from MBR partition entry 1 only when that entry is sane:
/// bootable flag 0x00/0x80, a FAT type, non-zero start LBA and size, 0x55AA,
/// and a valid BPB at the start LBA. A bare FAT boot sector has arbitrary
/// bytes where the partition table would be (byte 450 may even read 0x06), so
/// anything else falls back to a bare BPB at LBA 0.
pub fn init() {
    let mut bs = [0u8; 512];
    if !read_sector(0, &mut bs) {
        print!("[os] fat: cannot read LBA 0\n");
        return;
    }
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
    let mut lba1 = [0u8; 512];
    let lba1_ok = read_sector(1, &mut lba1);
    let gpt_hint = sig && mbr_has_protective_entry(&bs);
    let gpt_sig = lba1_ok && &lba1[..8] == b"EFI PART";
    if gpt_hint || gpt_sig {
        match gpt_mount(&bs, &lba1, lba1_ok, ahci::sectors()) {
            Ok(Some((part, f))) => {
                print!(
                    "[os] fat: GPT partition {} at LBA {} ({} sectors)\n",
                    part.kind.label(),
                    part.first_lba,
                    part.sectors
                );
                vol = Some(f);
            }
            Ok(None) => print!("[os] fat: GPT has no FAT partition\n"),
            Err(e) => print!("[os] fat: GPT invalid ({})\n", e),
        }
    }
    if vol.is_none() {
        let mut fallback = None;
        if mbr_entry_ok {
            fallback = parse_volume(start);
            if fallback.is_some() {
                print!(
                    "[os] fat: MBR partition type {:#04x} at LBA {}\n",
                    ptype, start
                );
            }
        }
        if fallback.is_none() {
            fallback = parse_volume(0);
            if fallback.is_some() {
                print!("[os] fat: bare FAT volume (no partition table)\n");
            }
        }
        vol = fallback;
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

/// A cluster number the filesystem can hold data in.
fn valid_cluster(c: u32) -> bool {
    c >= 2 && c < fat().clusters + 2 && !is_eoc(c)
}

/// Append the 32-byte slots of `raw` (sectors starting at `lba0`) to `out`.
fn push_slots(out: &mut Vec<Slot>, raw: &[u8], lba0: u64) {
    for (si, sec) in raw.as_chunks::<512>().0.iter().enumerate() {
        for (k, e) in sec.as_chunks::<32>().0.iter().enumerate() {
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

/// "NAME    EXT" 8.3 display form: "NAME.EXT" (or "NAME", ".", "..").
fn entry_name(e: &RawEntry) -> String {
    if e[0] == b'.' {
        return if e[1] == b'.' {
            "..".into()
        } else {
            ".".into()
        };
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

/// Modification time (UTC Unix seconds) stored in a 32-byte entry; 0 when
/// the DOS date is zero or malformed.
fn entry_mtime(e: &RawEntry) -> u64 {
    let time = u16::from_le_bytes([e[22], e[23]]);
    let date = u16::from_le_bytes([e[18], e[19]]);
    kcore::fat::dos_to_unix(time, date)
}

/// Size, kind and modify time of a path: `(size, is_dir, mtime)`. The root
/// (`/`, `""`) is a directory of size 0 with no timestamp. None when the
/// path does not exist.
pub fn statx(path: &str) -> Option<(u32, bool, u64)> {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let Some((last, rest)) = comps.split_last() else {
        return Some((0, true, 0)); // "/" always exists, no root entry stamp
    };
    let slots = dir_slots(open_dir(&rest.join("/"))?)?;
    let e = &slots[find_slot(&slots, last)?].e;
    Some((
        u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
        e[11] & ATTR_DIRECTORY != 0,
        entry_mtime(e),
    ))
}

/// Set a regular file's modify/access timestamp. The DOS time is stored with
/// 2-second granularity and clamped to 1980..2107; the directory entry update
/// runs in a FAT transaction and ends with FLUSH CACHE. Directories, the root
/// and missing paths fail.
pub fn utime(path: &str, unix_secs: u64) -> Result<(), &'static str> {
    transaction(|| {
        let t = resolve(path)?;
        let i = t.idx.ok_or("fat: no such file")?;
        let e = &t.slots[i].e;
        if e[11] & ATTR_DIRECTORY != 0 {
            return Err("fat: is a directory");
        }
        let (time, date) = kcore::fat::unix_to_dos(unix_secs);
        let mut ent = t.slots[i].e;
        ent[18..20].copy_from_slice(&date.to_le_bytes()); // modify date
        ent[22..24].copy_from_slice(&time.to_le_bytes()); // modify time
        ent[24..26].copy_from_slice(&date.to_le_bytes()); // last access date
        write_entry(t.slots[i].lba, t.slots[i].off, &ent)?;
        device_flush()
    })
}

/// Root-FAT capacity and free space in bytes: `(total, free, used)`. Free
/// clusters are counted by scanning the in-memory FAT cache (cluster entry 0
/// is free); `used = total - free` includes reserved/bad clusters. None when
/// no FAT volume is mounted.
pub fn fs_info() -> Option<(u64, u64, u64)> {
    if !mounted() {
        return None;
    }
    let f = fat();
    let cluster_bytes = f.sectors_per_cluster as u64 * 512;
    let total = u64::from(f.clusters) * cluster_bytes;
    let mut free_clusters: u64 = 0;
    let end = f.clusters.saturating_add(2);
    let mut c = 2u32;
    while c < end {
        if fat_entry(c) == 0 {
            free_clusters += 1;
        }
        c += 1;
    }
    let free = free_clusters * cluster_bytes;
    Some((total, free, total - free))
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
                print!(
                    "[os] fat: rollback could not restore FAT copy {} sector {}\n",
                    k, s
                );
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
    if comps.contains(&"..") {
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
    /// A truncated tail: `(last kept cluster, first freed cluster)`. After
    /// `commit` writes the smaller entry and flushes it, the kept cluster is
    /// terminated and the tail chain is freed.
    pending_cut: Option<(u32, u32)>,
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

/// Size, kind and modify time of an open file, read from its directory entry
/// (the last committed size/mtime, matching `statx(path)`). An unlinked (or
/// leaked) open file has no usable entry: report its live size and mtime 0.
/// None when the directory sector cannot be read.
pub fn statx_id(id: FileId) -> Option<(u64, bool, u64)> {
    let n = node(id);
    if n.unlinked || n.leaked {
        return Some((n.size as u64, false, 0));
    }
    let mut sec = [0u8; 512];
    if !read_sector(n.lba, &mut sec) {
        return None;
    }
    let mut e = [0u8; 32];
    e.copy_from_slice(sec.get(n.off..n.off + 32)?);
    Some((
        u32::from_le_bytes([e[28], e[29], e[30], e[31]]) as u64,
        false,
        entry_mtime(&e),
    ))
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
/// an 8.3 or long-name entry; `trunc`: empty it, see the notes above; `excl`:
/// fail when the path already exists, checked before `trunc` and in the same
/// BKL-atomic operation as creation). A directory (or the root) is an error
/// (`ERR_IS_DIR` for a named directory). Every successful call must be
/// balanced by one `close`.
pub fn open_file(
    path: &str,
    create: bool,
    trunc: bool,
    excl: bool,
) -> Result<FileId, &'static str> {
    if !ahci::present() || !mounted() {
        return Err("fat: not mounted");
    }
    let t = resolve(path)?;
    let (lba, off, first, size) = match t.idx {
        Some(i) => {
            if excl {
                return Err("fat: already exists");
            }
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
                pending_cut: None,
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
    let need = (size as u64).div_ceil(cb);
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
        let ns = (sec_off + n).div_ceil(512);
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
pub fn write_at(id: FileId, cur: &mut Cursor, off: u64, src: &[u8]) -> Result<(), &'static str> {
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
            let ns = (sec_off + n).div_ceil(512);
            // Boundary sectors that are only partly covered keep their old
            // bytes when those are part of the file (offset < old size),
            // else they are zero-padded.
            let start_file = p - sec_off as u64;
            let first_partial = sec_off != 0;
            let last_partial = !(sec_off + n).is_multiple_of(512);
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
    unsafe {
        e.as_mut_ptr()
            .copy_from_nonoverlapping(alias(b).add(off), 32)
    };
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
        n.pending_cut = None;
        return Ok(());
    }
    let (lba, off, first, size, unlinked) = (n.lba, n.off, n.first, n.size, n.unlinked);
    let old = core::mem::take(&mut n.pending_free);
    let old_cut = n.pending_cut.take();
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
        if let Some((last, tail)) = old_cut {
            if valid_cluster(last) && valid_cluster(tail) {
                set_fat_entry(last, eoc_value());
                free_chain(tail);
                freed = true;
            }
        }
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
        if old_cut.is_some() {
            n.pending_cut = old_cut;
        }
    }
    r
}

/// Flush the FAT cache and the AHCI write cache after committing `id`. Used
/// by `SYS_FSYNC`; `commit` already performs the entry/FAT ordering.
pub fn fsync(id: FileId) -> Result<(), &'static str> {
    commit(id)?;
    transaction(|| {
        flush_fat()?;
        device_flush()
    })
}

/// Zero the bytes in `[off, end)` of the file chain starting at `first`
/// (the chain must already cover every cluster through `end - 1`). The first
/// partial sector is read-modify-written so bytes before `off` stay intact;
/// remaining sectors are written as zeros. Data reaches disk before any FAT
/// or directory metadata references it.
fn zero_range(first: &mut u32, epoch: u32, off: u64, end: u64) -> Result<(), &'static str> {
    if off >= end {
        return Ok(());
    }
    let cb = cbytes() as u64;
    let start_idx = off / cb;
    let end_idx = (end - 1) / cb;
    let mut cur = Cursor::new();
    let mut idx = start_idx;
    while idx <= end_idx {
        let w = locate(first, epoch, &cur, idx as u32, false)?;
        let start_in = if idx == start_idx {
            (off % cb) as usize
        } else {
            0
        };
        let spc = fat().sectors_per_cluster;
        let lba0 = cluster_lba(w.cl);
        let b = bounce();
        let cap = bounce_sectors();
        let mut s = start_in / 512;
        let in_sec = start_in % 512;
        if in_sec != 0 {
            if !ahci::read_lba(lba0 + s as u64, 1, b) {
                return Err("fat: data read failed");
            }
            // SAFETY: bounce buffer covers this sector; zero only the tail.
            unsafe { alias(b).add(in_sec).write_bytes(0, 512 - in_sec) };
            if !ahci::write_lba(lba0 + s as u64, 1, b) {
                return Err("fat: data write failed");
            }
            s += 1;
        }
        while s < spc {
            let n = (spc - s).min(cap);
            // SAFETY: bounce buffer covers n sectors.
            unsafe { alias(b).write_bytes(0, n * 512) };
            if !ahci::write_lba(lba0 + s as u64, n, b) {
                return Err("fat: data write failed");
            }
            s += n;
        }
        cur = Cursor {
            epoch,
            idx: w.idx,
            cl: w.cl,
        };
        if idx == end_idx {
            break;
        }
        idx += 1;
    }
    Ok(())
}

/// Change the live size of an open FAT file. Shrinking parks the tail chain
/// in `pending_cut` (cut and freed by `commit` only after the smaller entry
/// is durable); growing allocates/extends the chain and zero-fills the new
/// bytes on disk before the node is marked dirty. The caller commits (`commit`
/// or the fd's `fsync`/close path). On failure the node is unchanged (except
/// a prior dirty state was committed first).
pub fn truncate_id(id: FileId, len: u64) -> Result<(), &'static str> {
    if len > u32::MAX as u64 {
        return Err("fat: file too large");
    }
    if !ahci::present() || !mounted() {
        return Err("fat: not mounted");
    }
    let need_commit = {
        let n = node(id);
        if n.leaked {
            return Err("fat: leaked file");
        }
        n.dirty || !n.pending_free.is_empty() || n.pending_cut.is_some()
    };
    if need_commit {
        commit(id)?;
    }
    let new_len = len as u32;
    let (old_size, old_first, epoch) = {
        let n = node(id);
        (n.size, n.first, n.epoch)
    };
    if new_len == old_size {
        return Ok(());
    }
    let cb = cbytes() as u64;
    if new_len < old_size {
        if new_len == 0 {
            let n = node(id);
            if valid_cluster(n.first) {
                n.pending_free.push(n.first);
            }
            n.first = 0;
            n.size = 0;
            n.epoch = n.epoch.wrapping_add(1);
            n.dirty = true;
        } else {
            let keep = (new_len as u64).div_ceil(cb);
            let last_idx = (keep - 1) as u32;
            let mut first = old_first;
            let w = locate(&mut first, epoch, &Cursor::new(), last_idx, false)?;
            let next = fat_entry(w.cl);
            let n = node(id);
            if valid_cluster(next) {
                n.pending_cut = Some((w.cl, next));
            }
            n.size = new_len;
            n.epoch = n.epoch.wrapping_add(1);
            n.dirty = true;
        }
        return Ok(());
    }
    let new_clusters = (new_len as u64).div_ceil(cb);
    let first = transaction(|| {
        let mut first = old_first;
        let mut w = if valid_cluster(first) {
            locate(&mut first, epoch, &Cursor::new(), 0, false)?
        } else {
            if old_size != 0 {
                return Err("fat: file has no cluster chain");
            }
            let c = alloc_cluster().ok_or("fat: disk full")?;
            first = c;
            Walk { idx: 0, cl: c }
        };
        while u64::from(w.idx) + 1 < new_clusters {
            w = chain_next(w, true)?;
        }
        let end = new_clusters * cb;
        zero_range(&mut first, epoch, u64::from(old_size), end)?;
        Ok(first)
    })?;
    let n = node(id);
    n.first = first;
    n.size = new_len;
    n.epoch = n.epoch.wrapping_add(1);
    n.dirty = true;
    Ok(())
}

/// `SYS_TRUNCATE` for a FAT path. Opens the file node, applies the new size
/// and commits it (the node is closed afterwards).
pub fn truncate(path: &str, len: u64) -> Result<(), &'static str> {
    if len > u32::MAX as u64 {
        return Err("fat: file too large");
    }
    let id = open_file(path, false, false, false)?;
    let r = truncate_id(id, len);
    let c = close(id);
    match r {
        Ok(()) => c,
        Err(e) => {
            let _ = c;
            Err(e)
        }
    }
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
/// True when the directory `dir` is `cluster` itself or lies below it (a
/// destination parent inside the directory being moved would orphan the
/// directory entry being created). Walked through the `..` entries, bounded
/// by the volume's cluster count; parent cluster 0 is the root, which ends
/// the walk. `Err` on an unreadable or cyclic chain (the caller refuses the
/// rename).
fn dir_is_within(dir: Option<u32>, cluster: u32) -> Result<bool, &'static str> {
    if dir == Some(cluster) {
        return Ok(true);
    }
    let mut cur = dir;
    let mut steps = 0u32;
    while let Some(c) = cur {
        if c == cluster {
            return Ok(true);
        }
        steps += 1;
        if steps > fat().clusters {
            return Err("fat: directory chain too long");
        }
        let slots = dir_slots(Some(c)).ok_or("fat: cannot read directory")?;
        let Some(dotdot) = slots.iter().find(|s| &s.e[0..2] == b"..") else {
            return Err("fat: directory has no ..");
        };
        let parent = entry_cluster(&dotdot.e);
        cur = if valid_cluster(parent) {
            Some(parent)
        } else {
            None
        };
    }
    Ok(false)
}

/// Move every open node keyed by an entry position after a rename. The
/// directory entry identity is the (lba, offset) pair, so an open file must
/// follow its slot or later `commit`/`find_node` would look at the old one.
fn retarget_nodes(old_lba: u64, old_off: usize, new_lba: u64, new_off: usize) {
    for n in nodes().iter_mut().flatten() {
        if !n.unlinked && n.lba == old_lba && n.off == old_off {
            n.lba = new_lba;
            n.off = new_off;
        }
    }
}

/// The short entry plus its contiguous LFN slots, right before it.
fn entry_run(slots: &[Slot], i: usize) -> Vec<usize> {
    let mut run = vec![i];
    let mut k = i;
    while k > 0 && is_lfn_entry(&slots[k - 1].e) {
        k -= 1;
        run.push(k);
    }
    run
}

/// Read-modify-write exactly one 512-byte directory sector, applying every
/// 32-byte entry at once. The caller has checked that all positions belong to
/// `lba`; this is the P9 rename atomicity unit.
fn write_rename_sector(lba: u64, edits: &[(usize, RawEntry)]) -> Result<(), &'static str> {
    let b = bounce();
    if !ahci::read_lba(lba, 1, b) {
        return Err("fat: directory read failed");
    }
    for (off, e) in edits {
        if *off > 512 - 32 {
            return Err("fat: bad directory entry offset");
        }
        unsafe { alias(b).add(*off).copy_from_nonoverlapping(e.as_ptr(), 32) };
    }
    if ahci::write_lba(lba, 1, b) {
        Ok(())
    } else {
        Err("fat: directory write failed")
    }
}

/// Rename a file or directory inside the FAT volume. Files: a same-directory
/// rename rewrites one sector when the old source entries and the new/updated
/// target entries share it (same-sector fast path); a cross-directory move
/// always uses create-new -> flush -> delete-old -> flush (the two parents'
/// entries cannot share a sector), so a crash between the writes can leave
/// two names on one chain, which the editor's recovery sweep resolves. The
/// target's old chain is freed only after the directory switch is durable; a
/// failure never frees the source chain (and the editor keeps its buffer).
/// Directories rename in the same parent like a plain file rename; across
/// parents the moved directory's `..` entry is rewritten to the new parent
/// (cluster 0 for the root) after the switch is durable. An existing
/// destination is always refused for a directory source (no replace), and a
/// destination parent inside the directory being moved is refused first.
/// Open nodes follow the new (lba, off) of a moved file entry; directory
/// entries hold no open nodes, and the entries INSIDE a moved directory keep
/// their positions (only the parent's reference moves).
pub fn rename(src: &str, dst: &str, replace: bool) -> Result<(), &'static str> {
    transaction(|| {
        let s = resolve(src)?;
        let si = s.idx.ok_or("fat: no such file")?;
        let se = s.slots[si].e;
        let src_is_dir = se[11] & ATTR_DIRECTORY != 0;
        let d = resolve(dst)?;
        if d.idx == Some(si) {
            // FAT is case-insensitive: `rename a A` resolves to the same entry.
            return Ok(());
        }
        let same_dir = s.parent == d.parent;

        // ---- Directory source ----
        if src_is_dir {
            let src_first = entry_cluster(&se);
            if !valid_cluster(src_first) {
                return Err("fat: bad directory entry");
            }
            // The root renames nothing (`resolve("/")` fails earlier); a
            // destination parent inside the moved tree would orphan the new
            // entry, so refuse it before anything is written.
            if dir_is_within(d.parent, src_first)? {
                return Err("fat: cannot move into itself");
            }
            if d.idx.is_some() {
                return Err("fat: already exists");
            }
            if same_dir {
                // Same parent: reuse the plain file-rename path below (the
                // entry keeps its directory attribute, first cluster and
                // `.`; only the name changes).
                rename_plain(&s, si, &d, se)
            } else {
                rename_dir_across(&s, si, &d, se, src_first)
            }
        } else if same_dir {
            // ---- File source, same directory ----
            rename_file_same_dir(&s, si, &d, se, replace)
        } else {
            // ---- File source, different directories ----
            rename_file_across(&s, si, &d, se, replace)
        }
    })
}

/// Same-directory FILE rename: same-sector fast path or the
/// create-new -> flush -> delete-old -> flush slow path, and the explicit
/// replace of an existing target (open source/target refused).
fn rename_file_same_dir(
    s: &Target,
    si: usize,
    d: &Target,
    se: RawEntry,
    replace: bool,
) -> Result<(), &'static str> {
    if let Some(di) = d.idx {
        if !replace {
            return Err("fat: already exists");
        }
        let de = d.slots[di].e;
        if de[11] & ATTR_DIRECTORY != 0 {
            return Err("fat: is a directory");
        }
        if find_node(s.slots[si].lba, s.slots[si].off).is_some()
            || find_node(d.slots[di].lba, d.slots[di].off).is_some()
        {
            return Err("fat: file is open");
        }
        let old_first = entry_cluster(&de);
        let new_first = entry_cluster(&se);
        // Keep the target's short name (and therefore its LFN checksum),
        // replacing the rest with the source file's metadata.
        let mut ent = de;
        ent[11..32].copy_from_slice(&se[11..32]);
        let run = entry_run(&s.slots, si);
        if run.iter().all(|&k| s.slots[k].lba == d.slots[di].lba) {
            let mut edits = Vec::with_capacity(1 + run.len());
            edits.push((d.slots[di].off, ent));
            for k in run {
                let mut old = s.slots[k].e;
                old[0] = 0xe5;
                edits.push((s.slots[k].off, old));
            }
            write_rename_sector(d.slots[di].lba, &edits)?;
        } else {
            // Slow path across sectors: the target is rewritten first and
            // the source deleted second. A crash between the two leaves
            // two names on one chain; recovery resolves that window.
            write_entry(d.slots[di].lba, d.slots[di].off, &ent)?;
            device_flush()?;
            mark_deleted(&s.slots, si)?;
        }
        device_flush()?;
        if valid_cluster(old_first) && old_first != new_first {
            free_chain(old_first);
            flush_fat()?;
            device_flush()?;
        }
        return Ok(());
    }
    rename_plain(s, si, d, se)
}

/// Cross-directory FILE rename: the new entry is created in the destination
/// parent (LFN alias checked there), flushed, and only then is the source
/// entry deleted and flushed; the crash window is the same two-names-on-one-
/// chain the recovery sweep resolves. An existing destination is refused
/// without `replace` and refused outright when it is a directory or open;
/// a plain (non-replacing) move of an OPEN source is allowed (the node
/// follows the new entry).
fn rename_file_across(
    s: &Target,
    si: usize,
    d: &Target,
    se: RawEntry,
    replace: bool,
) -> Result<(), &'static str> {
    let mut old_first = 0u32;
    if let Some(di) = d.idx {
        if !replace {
            return Err("fat: already exists");
        }
        let de = d.slots[di].e;
        if de[11] & ATTR_DIRECTORY != 0 {
            return Err("fat: is a directory");
        }
        if find_node(s.slots[si].lba, s.slots[si].off).is_some()
            || find_node(d.slots[di].lba, d.slots[di].off).is_some()
        {
            return Err("fat: file is open");
        }
        old_first = entry_cluster(&de);
    }
    // The new name's LFN alias is planned against the DESTINATION slots.
    let (short, mut ents) = plan_name(&d.name, &d.slots)?;
    let pl = plan_slots(d.parent, &d.slots, ents.len() + 1)?;
    let mut newent = se;
    newent[0..11].copy_from_slice(&short);
    ents.push(newent);
    // Flush the destination directory's growth (if any) before the entry
    // that refers to the new slots is durable.
    flush_fat()?;
    place_entries(&pl, &ents)?;
    device_flush()?;
    // Replace: rewrite the old destination entry with the source metadata,
    // then delete the source. The old destination chain is freed only after
    // both switches are durable.
    if let Some(di) = d.idx {
        let de = d.slots[di].e;
        let mut ent = de;
        ent[11..32].copy_from_slice(&se[11..32]);
        write_entry(d.slots[di].lba, d.slots[di].off, &ent)?;
        device_flush()?;
    }
    mark_deleted(&s.slots, si).and_then(|()| device_flush())?;
    let newpos = pl.pos[ents.len() - 1];
    retarget_nodes(s.slots[si].lba, s.slots[si].off, newpos.0, newpos.1);
    // Replace: the old destination chain is freed only now, after both
    // directory switches are durable.
    if d.idx.is_some() && valid_cluster(old_first) && old_first != entry_cluster(&se) {
        free_chain(old_first);
        flush_fat()?;
        device_flush()?;
    }
    Ok(())
}

/// Cross-parent DIRECTORY rename: create the new entry in the destination
/// parent, flush, delete the old entry, flush, then rewrite the moved
/// directory's `..` entry to the new parent (cluster 0 for the root) and
/// flush again. A crash between the deletes leaves the directory reachable
/// from both parents (the recovery sweep resolves duplicate names); between
/// the delete and the `..` fixup the `..` still names the old parent, which
/// fsck reports and fixes without structural damage.
fn rename_dir_across(
    s: &Target,
    si: usize,
    d: &Target,
    se: RawEntry,
    src_first: u32,
) -> Result<(), &'static str> {
    let (short, mut ents) = plan_name(&d.name, &d.slots)?;
    let pl = plan_slots(d.parent, &d.slots, ents.len() + 1)?;
    let mut newent = se;
    newent[0..11].copy_from_slice(&short);
    ents.push(newent);
    flush_fat()?;
    place_entries(&pl, &ents)?;
    device_flush()?;
    mark_deleted(&s.slots, si).and_then(|()| device_flush())?;
    // `..` fixup: slot 1 of the moved directory's first cluster.
    let dd_lba = cluster_lba(src_first);
    let mut dd = read_entry(dd_lba, 32)?;
    if &dd[0..2] != b".." {
        return Err("fat: directory has no ..");
    }
    set_entry_cluster(&mut dd, d.parent.unwrap_or(0));
    write_entry(dd_lba, 32, &dd)?;
    device_flush()
}

/// A rename whose destination does not exist (or a same-parent directory
/// rename): all new LFN/short slots and the old name's slots must still be in
/// one sector, so one write creates the new name and deletes the old one
/// without a shared-chain window.
fn rename_plain(s: &Target, si: usize, d: &Target, se: RawEntry) -> Result<(), &'static str> {
    let (short, mut ents) = plan_name(&d.name, &s.slots)?;
    let pl = plan_slots(s.parent, &s.slots, ents.len() + 1)?;
    let mut newent = se;
    newent[0..11].copy_from_slice(&short);
    ents.push(newent);
    let run = entry_run(&s.slots, si);
    let mut lba = run
        .first()
        .map(|&k| s.slots[k].lba)
        .ok_or("fat: bad rename source")?;
    for &k in &run {
        if s.slots[k].lba != lba {
            lba = 0;
            break;
        }
    }
    for &(l, _) in pl.pos.iter().take(ents.len()) {
        if l != lba {
            lba = 0;
        }
    }
    if let Some((l, _)) = pl.zero_next {
        if l != lba {
            lba = 0;
        }
    }
    if lba == 0 {
        // Slow path across sectors: create the new name first, flush it,
        // then delete the old name. A crash between the two leaves both
        // names on one chain; recovery resolves that window.
        place_entries(&pl, &ents)?;
        device_flush()?;
        mark_deleted(&s.slots, si).and_then(|()| device_flush())?;
    } else {
        let mut edits = Vec::with_capacity(ents.len() + run.len() + 1);
        for ((_l, off), e) in pl.pos.iter().zip(&ents) {
            edits.push((*off, *e));
        }
        for k in run {
            let mut old = s.slots[k].e;
            old[0] = 0xe5;
            edits.push((s.slots[k].off, old));
        }
        if let Some((_, off)) = pl.zero_next {
            edits.push((off, [0u8; 32]));
        }
        write_rename_sector(lba, &edits)?;
        device_flush()?;
    }
    let newpos = pl.pos[ents.len() - 1];
    retarget_nodes(s.slots[si].lba, s.slots[si].off, newpos.0, newpos.1);
    Ok(())
}

/// Flush every live dirty file node, then remaining FAT cache sectors and the
/// AHCI write cache. A failed node commit remains dirty for a retry.
pub fn sync() -> Result<(), &'static str> {
    if !mounted() || !ahci::present() {
        return Ok(());
    }
    let mut ids = Vec::new();
    for (i, n) in nodes().iter().enumerate() {
        if let Some(n) = n {
            if n.dirty {
                ids.push(FileId(i));
            }
        }
    }
    for id in ids {
        commit(id)?;
    }
    transaction(|| {
        flush_fat()?;
        device_flush()
    })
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
