//! Pure FAT helpers: 8.3/LFN names, alias generation, directory-slot
//! inspection and BPB geometry. No disk or allocator side effects beyond the
//! `Vec`/`String` values returned.

use alloc::string::String;
use alloc::vec::Vec;

/// Raw 32-byte directory entry.
pub type RawEntry = [u8; 32];

/// One 32-byte directory slot together with its position on disk.
pub struct Slot {
    pub lba: u64,
    pub off: usize,
    pub e: RawEntry,
}

/// Directory entries with this attribute are LFN metadata.
pub const ATTR_LFN: u8 = 0x0f;

/// Number of used slots: the index of the first 0x00 slot (it and everything
/// after it are free), or all of them in a full directory.
pub fn live_len(slots: &[Slot]) -> usize {
    slots
        .iter()
        .position(|s| s.e[0] == 0x00)
        .unwrap_or(slots.len())
}

/// Offsets (within a 32-byte LFN entry) of its 13 UTF-16LE units.
const LFN_OFFS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
/// Most LFN entries of one name (20 x 13 = 260 >= 255 units).
const LFN_MAX_ENTRIES: usize = 20;

/// A live LFN entry (attribute 0x0F; deleted/end slots excluded).
pub fn is_lfn_entry(e: &RawEntry) -> bool {
    e[0] != 0x00 && e[0] != 0xe5 && e[11] & 0x3f == ATTR_LFN
}

/// Checksum of an 11-byte short name, as stored in every LFN entry.
fn lfn_checksum(short: &[u8]) -> u8 {
    let mut sum = 0u8;
    for &c in &short[..11] {
        sum = sum.rotate_right(1).wrapping_add(c);
    }
    sum
}

/// The long name of the 8.3 entry at `slots[i]`, if a valid LFN run precedes
/// it (see the module notes above).
pub fn long_name(slots: &[Slot], i: usize) -> Option<String> {
    long_name_run(slots, i).map(|(s, _)| s)
}

/// Like `long_name`, also returning the number of LFN entries of the run
/// (the run occupies `slots[i - n..i]`).
pub fn long_name_run(slots: &[Slot], i: usize) -> Option<(String, usize)> {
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
    let trimmed = name.trim_start_matches(['.', ' ']);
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
    let n = units.len().div_ceil(13);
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

/// Days in `month` (1..=12) of the proleptic Gregorian `year`.
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Earliest DOS-representable instant (1980-01-01 00:00:00 UTC).
pub const DOS_MIN_UNIX: u64 = 315_532_800;
/// Latest DOS-representable instant (2107-12-31 23:59:58 UTC).
pub const DOS_MAX_UNIX: u64 = 4_354_819_198;

/// Convert DOS (time, date) words from a directory entry to UTC Unix
/// seconds, or 0 when the date/time is zero or out of range (month 0/13+,
/// day 0/past the month, hour 24+, minute 60+, odd-second field 30/31).
pub fn dos_to_unix(time: u16, date: u16) -> u64 {
    let year = 1980 + i64::from((date >> 9) & 0x7f);
    let month = u32::from((date >> 5) & 0x0f);
    let day = u32::from(date & 0x1f);
    let hour = u32::from((time >> 11) & 0x1f);
    let minute = u32::from((time >> 5) & 0x3f);
    let sec_pair = u32::from(time & 0x1f);
    if date == 0
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || sec_pair > 29
    {
        return 0;
    }
    common::epoch_from_civil(year, month, day, hour, minute, sec_pair * 2)
}

/// Convert UTC Unix seconds to DOS (time, date) words, clamping to the
/// representable range 1980-01-01 00:00:00..2107-12-31 23:59:58 and
/// truncating odd seconds to 2-second granularity.
pub fn unix_to_dos(unix: u64) -> (u16, u16) {
    let t = unix.clamp(DOS_MIN_UNIX, DOS_MAX_UNIX);
    let (y, mo, d, h, mi, s) = common::civil_from_epoch(t);
    let yy = (y - 1980).clamp(0, 127) as u16;
    let date = (yy << 9) | ((mo as u16 & 0x0f) << 5) | (d as u16 & 0x1f);
    let time = ((h as u16 & 0x1f) << 11) | ((mi as u16 & 0x3f) << 5) | ((s as u16 / 2) & 0x1f);
    (time, date)
}

/// The on-disk names for a new entry called `name` in a directory with
/// `slots`: (short name, LFN entries). A name that is a valid 8.3 name when
/// case is ignored is stored upper-cased with no LFN; any other valid name
/// gets LFN entries and a generated unique alias.
pub fn plan_name(name: &str, slots: &[Slot]) -> Result<([u8; 11], Vec<RawEntry>), &'static str> {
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

/// Geometry read from a FAT16/FAT32 boot sector, including the absolute LBA
/// positions for a volume starting at `base`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub bytes_per_sector: usize,
    pub sectors_per_cluster: usize,
    pub base: u64,
    pub fat_start: u64,
    pub nfats: usize,
    pub fat32: bool,
    pub root_start: u64,
    pub fat_sectors: usize,
    pub root_sectors: usize,
    pub data_start: u64,
    pub root_cluster: u32,
    pub clusters: u32,
    pub fsinfo_lba: Option<u64>,
}

/// Parse and sanity-check a 512-byte FAT boot sector starting at `base`.
pub fn parse_bpb(bs: &[u8; 512], base: u64) -> Result<Geometry, &'static str> {
    let u16le = |o: usize| u16::from_le_bytes([bs[o], bs[o + 1]]) as usize;
    let u32le = |o: usize| u32::from_le_bytes([bs[o], bs[o + 1], bs[o + 2], bs[o + 3]]) as u64;
    if bs[510] != 0x55 || bs[511] != 0xaa {
        return Err("bad boot signature");
    }
    let bps = u16le(0x0b);
    if bps != 512 {
        return Err("sector size is not 512");
    }
    let spc = bs[0x0d] as usize;
    if spc == 0 || !spc.is_power_of_two() || spc > 128 {
        return Err("bad sectors per cluster");
    }
    let reserved = u16le(0x0e) as u64;
    if reserved == 0 {
        return Err("no reserved sectors");
    }
    let nfats = bs[0x10] as usize;
    if nfats == 0 || nfats > 4 {
        return Err("bad FAT count");
    }
    let root_entries = u16le(0x11);
    let tot16 = u16le(0x13) as u64;
    let fat16_size = u16le(0x16) as u64;
    let tot32 = u32le(0x20);
    let fat32_size = u32le(0x24);
    let root_cluster = u32le(0x2c) as u32;
    let total = if tot16 != 0 { tot16 } else { tot32 };
    if total == 0 {
        return Err("zero total sectors");
    }
    let (fat32, fat_sectors) = if fat16_size == 0 {
        (true, fat32_size)
    } else {
        (false, fat16_size)
    };
    if fat_sectors == 0 {
        return Err("zero FAT size");
    }
    let root_sectors = if fat32 {
        0
    } else {
        (root_entries * 32).div_ceil(bps)
    };
    let fat_start = base.checked_add(reserved).ok_or("FAT start overflow")?;
    let root_start = fat_start
        .checked_add(
            (nfats as u64)
                .checked_mul(fat_sectors)
                .ok_or("FAT size overflow")?,
        )
        .ok_or("root start overflow")?;
    let data_start = root_start
        .checked_add(root_sectors as u64)
        .ok_or("data start overflow")?;
    let volume_end = base.checked_add(total).ok_or("volume end overflow")?;
    if volume_end <= data_start {
        return Err("no data clusters");
    }
    let clusters = ((volume_end - data_start) / spc as u64) as u32;
    let fsinfo = u16le(0x30) as u64;
    let fsinfo_lba = if fat32 && fsinfo != 0 && fsinfo != 0xffff {
        Some(base + fsinfo)
    } else {
        None
    };
    Ok(Geometry {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(e: RawEntry) -> Slot {
        Slot { lba: 0, off: 0, e }
    }

    fn short(name: &str) -> [u8; 11] {
        to_83(name).unwrap()
    }

    fn long_slots(name: &str) -> (Vec<Slot>, [u8; 11]) {
        let s = short("LONG-F~1.TXT");
        let mut slots: Vec<Slot> = build_lfn(name, &s).into_iter().map(slot).collect();
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&s);
        e[11] = 0x20;
        slots.push(slot(e));
        (slots, s)
    }

    #[test]
    fn lfn_checksum_matches_mtools_alias() {
        // Root LFN entry for long-file-name.txt in build/os.img (byte 13):
        // LONG-F~1TXT -> 208. Extracted with a Python scan of the FAT16 root
        // directory and independently recomputed by the loop above.
        assert_eq!(lfn_checksum(b"LONG-F~1TXT"), 208);
    }

    #[test]
    fn build_lfn_round_trips_ascii_255_and_non_ascii() {
        for name in ["long-file-name.txt", &"a".repeat(255), "café-日本語"] {
            let (slots, short) = long_slots(name);
            assert_eq!(
                long_name_run(&slots, slots.len() - 1),
                Some((name.to_string(), slots.len() - 1))
            );
            assert_eq!(long_name(&slots, slots.len() - 1), Some(name.to_string()));
            assert_eq!(lfn_checksum(&short), slots[0].e[13]);
        }
    }

    #[test]
    fn invalid_lfn_runs_fall_back() {
        let (mut slots, _) = long_slots("a-long-name.txt");
        let last = slots.len() - 1;
        // Wrong ordinal order.
        slots.swap(0, 1);
        assert!(long_name_run(&slots, last).is_none());

        // Bad checksum.
        let (mut slots, _) = long_slots("a-long-name.txt");
        slots[0].e[13] ^= 1;
        assert!(long_name_run(&slots, last).is_none());

        // Unpaired surrogate.
        let (mut slots, _) = long_slots("A");
        slots[0].e[1..3].copy_from_slice(&0xd800u16.to_le_bytes());
        slots[0].e[3..5].copy_from_slice(&0u16.to_le_bytes());
        assert!(long_name_run(&slots, 1).is_none());
    }

    #[test]
    fn to_83_accepts_and_rejects() {
        assert_eq!(to_83("foo.txt").unwrap(), *b"FOO     TXT");
        assert_eq!(to_83("A").unwrap(), *b"A          ");
        assert_eq!(to_83("abc123.ext").unwrap(), *b"ABC123  EXT");
        for bad in [
            "",
            ".txt",
            "toolongname.txt",
            "a.toolong",
            "a.",
            "a..b",
            "a b.txt",
            "a/b",
            "é.txt",
        ] {
            assert!(to_83(bad).is_none(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn valid_long_name_rejects_every_forbidden_shape() {
        for c in [
            '\\', '/', ':', '*', '?', '"', '<', '>', '|', '\u{1}', '\u{7f}',
        ] {
            assert!(
                !valid_long_name(&format!("a{c}b")),
                "{c:?} must be rejected"
            );
        }
        assert!(!valid_long_name(" leading"));
        assert!(!valid_long_name("trailing "));
        assert!(!valid_long_name("trailing."));
        assert!(!valid_long_name(""));
        assert!(!valid_long_name(&"a".repeat(256)));
        assert!(!valid_long_name(&"😀".repeat(128))); // 256 UTF-16 units, 512 bytes
        assert!(valid_long_name("café-日本語"));
        assert!(valid_long_name(&"a".repeat(255)));
    }

    #[test]
    fn make_alias_uses_numeric_then_hash_and_never_collides() {
        let mut slots = Vec::new();
        for n in 1..=9 {
            let s = short(&format!("BASIS~{n}.EXT"));
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(&s);
            e[11] = 0x20;
            slots.push(slot(e));
        }
        let alias = make_alias("BASIS.EXT", &slots).unwrap();
        for s in &slots {
            assert_ne!(alias, s.e[..11]);
        }
        assert_eq!(&alias[8..11], b"EXT");
        assert_eq!(alias[6], b'~');

        let free = make_alias("BASIS.EXT", &[]).unwrap();
        assert_eq!(free, short("BASIS~1.EXT"));
    }

    #[test]
    fn plan_name_short_long_and_invalid() {
        let (s, lfn) = plan_name("FOO.TXT", &[]).unwrap();
        assert_eq!(s, short("FOO.TXT"));
        assert!(lfn.is_empty());

        let (_, lfn) = plan_name("a-long-name.txt", &[]).unwrap();
        assert!(!lfn.is_empty());

        assert!(plan_name("bad/name", &[]).is_err());
        assert!(plan_name("", &[]).is_err());
    }

    #[test]
    fn dos_timestamp_round_trip_and_invalid() {
        // 1980-01-01 00:00:00 is the DOS epoch; 2000-01-01 00:00:00 is the
        // Y2K leap-rule anchor; 2024-02-29 12:34:56 is a leap day.
        let cases = [
            (DOS_MIN_UNIX, 0, 0x0021), // date = 1980-01-01: yy 0, mo 1, d 1
            (946_684_800, 0, ((20u16) << 9) | (1 << 5) | 1),
            (
                1_709_210_096,
                ((12u16 << 11) | (34 << 5) | 28),
                (44 << 9) | (2 << 5) | 29,
            ),
            (
                DOS_MAX_UNIX,
                ((23u16 << 11) | (59 << 5) | 29),
                (127 << 9) | (12 << 5) | 31,
            ),
        ];
        for (unix, want_time, want_date) in cases {
            let (t, d) = unix_to_dos(unix);
            assert_eq!((t, d), (want_time, want_date), "unix {unix}");
            assert_eq!(dos_to_unix(t, d), unix, "unix {unix}");
        }
        // Odd seconds truncate to 2-second DOS granularity.
        let (t, d) = unix_to_dos(1_709_210_097);
        assert_eq!(dos_to_unix(t, d), 1_709_210_096);
        // Out-of-range input clamps to the representable endpoints.
        assert_eq!(unix_to_dos(0), unix_to_dos(DOS_MIN_UNIX));
        assert_eq!(unix_to_dos(u64::MAX), unix_to_dos(DOS_MAX_UNIX));
        // Zero/malformed DOS stamps are unknown (0), not epoch 1980.
        assert_eq!(dos_to_unix(0, 0), 0);
        assert_eq!(dos_to_unix(0, 0x0021), DOS_MIN_UNIX);
        assert_eq!(dos_to_unix(0, 1), 0); // month 0
        assert_eq!(dos_to_unix(0, (13 << 5) | 1), 0); // month 13
        assert_eq!(dos_to_unix(0, (2 << 5) | 30), 0); // Feb 30
        assert_eq!(dos_to_unix(0, (2 << 9) | (2 << 5) | 29), 0); // 1982-02-29
        assert_eq!(dos_to_unix(23 << 11, 0x0021), DOS_MIN_UNIX + 23 * 3600);
        assert_eq!(dos_to_unix(24 << 11, 0x0021), 0);
        assert_eq!(dos_to_unix(60 << 5, 0x0021), 0);
        assert_eq!(dos_to_unix(30, 0x0021), 0);
    }

    fn fat16_bpb() -> [u8; 512] {
        let mut b = [0u8; 512];
        b[0x0b..0x0d].copy_from_slice(&512u16.to_le_bytes());
        b[0x0d] = 4;
        b[0x0e..0x10].copy_from_slice(&1u16.to_le_bytes());
        b[0x10] = 2;
        b[0x11..0x13].copy_from_slice(&512u16.to_le_bytes());
        b[0x13..0x15].copy_from_slice(&4096u16.to_le_bytes());
        b[0x16..0x18].copy_from_slice(&16u16.to_le_bytes());
        b[510] = 0x55;
        b[511] = 0xaa;
        b
    }

    #[test]
    fn bpb_geometry_fat16() {
        let g = parse_bpb(&fat16_bpb(), 0).unwrap();
        assert_eq!(g.bytes_per_sector, 512);
        assert_eq!(g.sectors_per_cluster, 4);
        assert_eq!(g.nfats, 2);
        assert_eq!(g.fat_sectors, 16);
        assert_eq!(g.root_sectors, 32);
        assert_eq!(g.fat_start, 1);
        assert_eq!(g.root_start, 33);
        assert_eq!(g.data_start, 65);
        assert!(!g.fat32);
        assert_eq!(g.clusters, (4096 - 65) / 4);
        assert_eq!(g.fsinfo_lba, None);
    }

    #[test]
    fn bpb_geometry_fat32_and_base() {
        let mut b = fat16_bpb();
        b[0x16..0x18].copy_from_slice(&0u16.to_le_bytes());
        b[0x24..0x28].copy_from_slice(&32u32.to_le_bytes());
        b[0x20..0x24].copy_from_slice(&8192u32.to_le_bytes());
        b[0x2c..0x30].copy_from_slice(&2u32.to_le_bytes());
        b[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
        let g = parse_bpb(&b, 2048).unwrap();
        assert!(g.fat32);
        assert_eq!(g.root_sectors, 0);
        assert_eq!(g.fat_start, 2049);
        assert_eq!(g.root_start, 2049 + 64);
        assert_eq!(g.data_start, g.root_start);
        assert_eq!(g.root_cluster, 2);
        assert_eq!(g.fsinfo_lba, Some(2049));
    }

    #[test]
    fn bpb_rejects_malformed_values() {
        let cases: &[(usize, &[u8], &str)] = &[
            (510, &[0], "signature"),
            (0x0b, &[0x00, 0x04], "sector size"),
            (0x0d, &[0], "cluster"),
            (0x0d, &[3], "cluster"),
            (0x0d, &[129], "cluster"),
            (0x0e, &[0, 0], "reserved"),
            (0x10, &[0], "FAT count"),
            (0x10, &[5], "FAT count"),
            (0x13, &[0, 0], "total"),
            (0x16, &[0, 0], "FAT size"),
        ];
        for &(off, bytes, _what) in cases {
            let mut b = fat16_bpb();
            b[off..off + bytes.len()].copy_from_slice(bytes);
            assert!(
                parse_bpb(&b, 0).is_err(),
                "offset {off:#x} must be rejected"
            );
        }
        // total sectors so small that data_start >= volume end
        let mut b = fat16_bpb();
        b[0x13..0x15].copy_from_slice(&10u16.to_le_bytes());
        assert!(parse_bpb(&b, 0).is_err());
    }
}
