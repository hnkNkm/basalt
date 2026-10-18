//! Read-only FAT16/FAT32 over ahci::read_lba. Supports bare-FAT images
//! (BPB at LBA 0) and MBR partition table layouts. FAT cached in the heap.
//!
//! All disk reads bounce through one shared physical frame (alloc_frame);
//! results are copied out via the physmap alias. Sector-at-a-time reads
//! avoid any contiguity requirement on DMA buffers.

use crate::ahci;
use crate::frames::alloc_frame;
use crate::print;
use alloc::string::String;
use alloc::vec::Vec;
use common::PHYSMAP_BASE;

/// Cap for file reads (1 MiB).
const MAX_READ: usize = 1 << 20;

/// Drive layout info + cached FAT.
struct Fat {
    bytes_per_sector: usize,
    sectors_per_cluster: usize,
    fat_start: u64, // LBA of FAT 0
    fat32: bool,
    root_start: u64, // LBA of fixed root region (FAT16 only)
    fat_sectors: usize,
    root_sectors: usize,
    data_start: u64, // LBA of cluster 2
    root_cluster: u32, // FAT32 only
}

static mut FAT: Option<Fat> = None;
static mut FAT_CACHE: Vec<u8> = Vec::new();
static mut BOUNCE: u64 = 0; // shared DMA bounce frame (physical)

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

#[inline]
fn alias(phys: u64) -> *mut u8 {
    (PHYSMAP_BASE + phys) as *mut u8
}

/// The shared bounce frame; allocated on first use.
fn bounce() -> u64 {
    unsafe {
        if BOUNCE == 0 {
            BOUNCE = alloc_frame().expect("fat: out of frames for bounce buffer");
        }
        BOUNCE
    }
}

/// Read `count` sectors (max 8 = one 4 KiB frame) into `dest_phys`.
fn read_into(lba: u64, count: usize, dest_phys: u64) -> bool {
    debug_assert!(count <= 8);
    ahci::read_lba(lba, count, dest_phys)
}

/// Read `count` sectors into a fresh heap Vec (bounce + copy).
fn read_sectors_vec(lba: u64, count: usize) -> Option<Vec<u8>> {
    let b = bounce();
    let mut out = Vec::with_capacity(count * 512);
    let mut left = count;
    let mut cur = lba;
    while left > 0 {
        let n = left.min(8);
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

/// Parse LBA 0 and mount. Called once after ahci::init().
pub fn init() {
    let Some(bs) = read_sectors_vec(0, 1) else {
        print!("[os] fat: cannot read LBA 0\n");
        return;
    };
    let sig = bs[510] == 0x55 && bs[511] == 0xaa;

    // MBR partition entry 1: status at 446, type at 450, LBA at 454.
    const FAT_TYPES: [u8; 4] = [0x06, 0x0e, 0x0b, 0x0c];
    let ptype = bs[450];
    let mut base = 0u64;
    if FAT_TYPES.contains(&ptype) {
        base = u32::from_le_bytes([bs[454], bs[455], bs[456], bs[457]]) as u64;
        print!("[os] fat: MBR partition type {:#04x} at LBA {}\n", ptype, base);
    } else if sig && (bs[0] == 0xeb || bs[0] == 0xe9) {
        print!("[os] fat: bare FAT volume (no partition table)\n");
    } else {
        print!(
            "[os] fat: no FAT filesystem found (type {:#04x}, sig {})\n",
            ptype, sig
        );
        return;
    }

    // Re-read the actual boot sector at the volume base.
    let Some(bs) = read_sectors_vec(base, 1) else {
        print!("[os] fat: cannot read boot sector at LBA {}\n", base);
        return;
    };
    let u16le = |o: usize| u16::from_le_bytes([bs[o], bs[o + 1]]) as usize;
    let bps = u16le(0x0b);
    let spc = bs[0x0d] as usize;
    let reserved = u16le(0x0e) as u64;
    let nfats = bs[0x10] as usize;
    let root_entries = u16le(0x11);
    let tot16 = u16le(0x13) as u64;
    let fat16_size = u16le(0x16) as u64;
    let tot32 =
        u32::from_le_bytes([bs[0x20], bs[0x21], bs[0x22], bs[0x23]]) as u64;
    let fat32_size =
        u32::from_le_bytes([bs[0x24], bs[0x25], bs[0x26], bs[0x27]]) as u64;
    let root_cluster =
        u32::from_le_bytes([bs[0x2c], bs[0x2d], bs[0x2e], bs[0x2f]]);

    if bps != 512 {
        print!("[os] fat: unsupported sector size {} (want 512)\n", bps);
        return;
    }
    let total = if tot16 != 0 { tot16 } else { tot32 };
    let (fat32, fat_sectors) = if fat16_size == 0 {
        (true, fat32_size)
    } else {
        (false, fat16_size)
    };
    let root_sectors = if fat32 {
        0
    } else {
        (root_entries * 32 + bps - 1) / bps
    };
    let fat_start = base + reserved;
    let root_start = fat_start + (nfats as u64) * fat_sectors;
    let data_start = root_start + root_sectors as u64;
    let clusters = (base + total).saturating_sub(data_start) / spc as u64;
    let f = Fat {
        bytes_per_sector: bps,
        sectors_per_cluster: spc,
        fat_start,
        fat_sectors: fat_sectors as usize,
        fat32,
        root_start,
        root_sectors,
        data_start,
        root_cluster,
    };
    // Cache FAT 0 (tiny here: <= 64 KiB for FAT16).
    let Some(c) = read_sectors_vec(f.fat_start, f.fat_sectors) else {
        print!("[os] fat: cannot read FAT at LBA {}\n", f.fat_start);
        return;
    };
    let tag = if fat32 { "FAT32" } else { "FAT16" };
    print!(
        "[os] fat: {} mounted, {} clusters ({} KiB FAT)\n",
        tag,
        clusters,
        c.len() / 1024
    );
    unsafe {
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

/// Walk a directory (None = root) and return its raw entries, stopping at 0x00.
fn dir_entries(dir_cluster: Option<u32>) -> Option<Vec<RawEntry>> {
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
                for e in raw.chunks_exact(32) {
                    if e[0] == 0x00 {
                        return Some(out);
                    }
                    let mut r = [0u8; 32];
                    r.copy_from_slice(e);
                    out.push(r);
                }
                lba += n as u64;
                left -= n;
            }
        }
        None => return dir_entries(Some(f.root_cluster)),
        Some(cl) => {
            let mut c = cl;
            let mut guard = 0;
            while !is_eoc(c) && c >= 2 && guard < 1 << 20 {
                let data = read_cluster(c)?;
                for e in data.chunks_exact(32) {
                    if e[0] == 0x00 {
                        return Some(out);
                    }
                    let mut r = [0u8; 32];
                    r.copy_from_slice(e);
                    out.push(r);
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

/// (name, size, is_dir) listing of a directory path.
pub fn list(path: &str) -> Option<Vec<(String, u32, bool)>> {
    let entries = dir_entries(open_dir(path)?)?;
    let mut out = Vec::new();
    for e in &entries {
        if is_metadata(e) || e[0] == 0xe5 {
            continue;
        }
        out.push((
            entry_name(e),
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
        let entries = dir_entries(cur)?;
        let e = entries.iter().find(|e| {
            !is_metadata(e) && e[0] != 0xe5 && name_matches(comp, e)
        })?;
        if e[11] & ATTR_DIRECTORY == 0 {
            return None;
        }
        cur = Some(entry_cluster(e));
    }
    Some(cur)
}

/// Does the path exist (file or directory)?
pub fn exists(path: &str) -> bool {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let Some((last, rest)) = comps.split_last() else {
        return true; // "/" always exists
    };
    match open_dir(&rest.join("/")) {
        Some(dir) => dir_entries(dir).is_some_and(|es| {
            es.iter().any(|e| !is_metadata(e) && e[0] != 0xe5 && name_matches(last, e))
        }),
        None => false,
    }
}

/// Read a file into the heap, capped at MAX_READ bytes.
pub fn read_file(path: &str) -> Option<Vec<u8>> {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let (name, rest) = comps.split_last()?;
    let dir = open_dir(&rest.join("/"))?;
    let entries = dir_entries(dir)?;
    let e = entries.iter().find(|e| {
        !is_metadata(e) && e[0] != 0xe5 && name_matches(name, e)
    })?;
    if e[11] & ATTR_DIRECTORY != 0 {
        return None;
    }
    let size =
        u32::from_le_bytes([e[28], e[29], e[30], e[31]]) as usize;
    let size = size.min(MAX_READ);
    let mut c = entry_cluster(e);
    let mut out = Vec::with_capacity(size);
    let mut guard = 0;
    while out.len() < size && !is_eoc(c) && c >= 2 && guard < 1 << 20 {
        let data = read_cluster(c)?;
        let take = (size - out.len()).min(data.len());
        out.extend_from_slice(&data[..take]);
        c = fat_entry(c);
        guard += 1;
    }
    Some(out)
}
