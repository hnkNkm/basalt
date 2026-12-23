//! Pure GPT (GUID Partition Table) helpers: IEEE CRC32, protective MBR and
//! primary-header validation, and partition-entry parsing. No disk or
//! allocator side effects beyond the `Vec` returned by `candidates`.
//!
//! The parser is deliberately strict about the structures the kernel relies
//! on: the protective MBR signature/type, `EFI PART` signature, revision 1.0,
//! header size, header CRC32 (computed with the CRC field zeroed), primary
//! header LBA 1, usable/backup/entry-array bounds (checked arithmetic, no
//! overflow), entry count/size limits, and the entries CRC32 over
//! `entry_count * entry_size` bytes. Corruption and malformed geometry return
//! a `gpt: ...` error instead of panicking.
//!
//! GUIDs are kept in their on-disk mixed-endian form (the first three fields
//! little-endian, the last two bytes as-is); `ESP_GUID` etc. below are the
//! on-disk encodings of the canonical UEFI strings.

use alloc::vec::Vec;

/// Sectors are fixed at 512 bytes throughout the kernel FAT path.
pub const SECTOR_BYTES: u64 = 512;
/// UEFI GPT revision 1.0 (`0x00010000`).
pub const REVISION_1_0: u32 = 0x0001_0000;
/// Minimum GPT header size (bytes).
pub const HEADER_MIN_SIZE: usize = 92;
/// Maximum GPT header size we read (one 512-byte sector).
pub const HEADER_MAX_SIZE: usize = 512;
/// Minimum partition entry size (bytes).
pub const MIN_ENTRY_SIZE: u32 = 128;
/// Largest partition entry size accepted (keeps the kernel's stack buffer and
/// boot-time parser bounded).
pub const MAX_ENTRY_SIZE: u32 = 4096;
/// Largest partition entry count accepted.
pub const MAX_ENTRY_COUNT: u32 = 1024;
/// Largest partition-entry array accepted (bytes), bounding boot-time I/O and
/// CRC work on corrupt/hostile tables.
pub const MAX_ENTRY_BYTES: u64 = 256 * 1024;
/// Sector limit of the kernel's LBA28 AHCI driver (128 GiB).
pub const LBA28_SECTORS: u64 = 1 << 28;

/// Standard IEEE 802.3 CRC32 (reflected polynomial `0xEDB88320`, initial and
/// final xor `0xFFFFFFFF`). `update` can be called repeatedly to hash data
/// that is not contiguous in memory (the kernel streams the partition-entry
/// array through its bounce buffer).
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    pub const fn new() -> Self {
        Crc32 { state: 0xffff_ffff }
    }

    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        self.state = crc;
    }

    pub fn finish(self) -> u32 {
        self.state ^ 0xffff_ffff
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

/// One-shot CRC32 over `data`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(data);
    c.finish()
}

/// A GUID in on-disk (UEFI mixed-endian) byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    /// Read a 16-byte GUID from the start of `bytes`.
    pub fn from_slice(bytes: &[u8]) -> Self {
        let mut g = [0u8; 16];
        g.copy_from_slice(&bytes[..16]);
        Guid(g)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    pub fn is_zero(&self) -> bool {
        self.0 == [0u8; 16]
    }
}

/// EFI System Partition: `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`, on-disk
/// mixed-endian (`28 73 2A C1 1F F8 D2 11 BA 4B ...`).
pub const ESP_GUID: Guid = Guid([
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
]);

/// Microsoft Basic Data: `EBD0A0A2-B9E5-4433-87C0-68B6B72699C7`.
pub const BASIC_DATA_GUID: Guid = Guid([
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
]);

/// Linux filesystem data: `0FC63DAF-8483-4772-8E79-3D69D8477DE4`.
pub const LINUX_FILESYSTEM_GUID: Guid = Guid([
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
]);

/// Partition types whose contents may hold a FAT volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionKind {
    EfiSystem,
    BasicData,
    LinuxFilesystem,
}

impl PartitionKind {
    /// Mount preference order: ESP first, then Basic Data, then Linux.
    pub const PRIORITY: [PartitionKind; 3] = [
        PartitionKind::EfiSystem,
        PartitionKind::BasicData,
        PartitionKind::LinuxFilesystem,
    ];

    /// Lower value = tried first.
    pub const fn priority(self) -> u8 {
        match self {
            PartitionKind::EfiSystem => 0,
            PartitionKind::BasicData => 1,
            PartitionKind::LinuxFilesystem => 2,
        }
    }

    /// Short label used in boot logs.
    pub const fn label(self) -> &'static str {
        match self {
            PartitionKind::EfiSystem => "ESP",
            PartitionKind::BasicData => "Basic Data",
            PartitionKind::LinuxFilesystem => "Linux filesystem",
        }
    }

    fn from_guid(guid: &Guid) -> Option<PartitionKind> {
        if *guid == ESP_GUID {
            Some(PartitionKind::EfiSystem)
        } else if *guid == BASIC_DATA_GUID {
            Some(PartitionKind::BasicData)
        } else if *guid == LINUX_FILESYSTEM_GUID {
            Some(PartitionKind::LinuxFilesystem)
        } else {
            None
        }
    }
}

/// The protective MBR partition entry (type `0xEE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectiveMbr {
    pub start_lba: u32,
    pub sectors: u32,
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// Parse the protective MBR at LBA 0: `0x55AA` signature and one partition
/// record of type `0xEE` starting at LBA 1 with non-zero length. `sectors`
/// may be `0xFFFFFFFF` (the spec's >2 TiB sentinel); otherwise it must end
/// within `disk_sectors` (checked, no overflow).
pub fn parse_protective_mbr(
    mbr: &[u8; 512],
    disk_sectors: u64,
) -> Result<ProtectiveMbr, &'static str> {
    if mbr[510] != 0x55 || mbr[511] != 0xaa {
        return Err("gpt: bad MBR signature");
    }
    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + (i + 1) * 16];
        if e[4] != 0xee {
            continue;
        }
        let status = e[0];
        if status != 0x00 && status != 0x80 {
            return Err("gpt: bad protective MBR status");
        }
        let start = le32(e, 8);
        let sectors = le32(e, 12);
        if start != 1 {
            return Err("gpt: protective MBR does not start at LBA 1");
        }
        if sectors == 0 {
            return Err("gpt: zero protective MBR size");
        }
        if sectors != u32::MAX {
            let end = (start as u64)
                .checked_add(sectors as u64)
                .ok_or("gpt: protective MBR overflow")?;
            if end > disk_sectors {
                return Err("gpt: protective MBR beyond disk");
            }
        }
        return Ok(ProtectiveMbr {
            start_lba: start,
            sectors,
        });
    }
    Err("gpt: no protective MBR entry")
}

/// Validated primary GPT header at LBA 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub revision: u32,
    pub header_size: u32,
    pub current_lba: u64,
    pub backup_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: Guid,
    pub entries_lba: u64,
    pub entry_count: u32,
    pub entry_size: u32,
    pub entries_crc32: u32,
}

impl Header {
    /// Total bytes covered by the partition-entry array (validated on parse).
    pub fn entries_bytes(&self) -> u64 {
        self.entry_count as u64 * self.entry_size as u64
    }

    /// Sectors covered by the partition-entry array.
    pub fn entries_sectors(&self) -> u64 {
        self.entries_bytes().div_ceil(SECTOR_BYTES)
    }
}

/// Validate the GPT header in the 512-byte sector read from LBA 1.
///
/// Checks the `EFI PART` signature, revision 1.0, header size 92..=512, the
/// header CRC32 over `header_size` bytes with the CRC field zeroed, current
/// LBA 1, backup LBA within the disk, a sane usable range before the backup
/// LBA, an entry array starting at LBA 2 or later and ending before the usable
/// area and the backup header, entry count/size limits, and the entry-array
/// extent against `disk_sectors` (all arithmetic checked).
pub fn parse_header(h: &[u8; 512], disk_sectors: u64) -> Result<Header, &'static str> {
    if &h[..8] != b"EFI PART" {
        return Err("gpt: bad header signature");
    }
    let revision = le32(h, 8);
    if revision != REVISION_1_0 {
        return Err("gpt: unsupported header revision");
    }
    let header_size = le32(h, 12) as usize;
    if !(HEADER_MIN_SIZE..=HEADER_MAX_SIZE).contains(&header_size) {
        return Err("gpt: bad header size");
    }
    let stored_crc = le32(h, 16);
    let mut crc = Crc32::new();
    crc.update(&h[..16]);
    crc.update(&[0u8; 4]);
    crc.update(&h[20..header_size]);
    if crc.finish() != stored_crc {
        return Err("gpt: bad header CRC32");
    }
    let current_lba = le64(h, 24);
    if current_lba != 1 {
        return Err("gpt: primary header is not at LBA 1");
    }
    let backup_lba = le64(h, 32);
    if backup_lba == 0 || backup_lba == current_lba || backup_lba >= disk_sectors {
        return Err("gpt: bad backup LBA");
    }
    let first_usable_lba = le64(h, 40);
    let last_usable_lba = le64(h, 48);
    if first_usable_lba < 2 || first_usable_lba > last_usable_lba {
        return Err("gpt: bad usable LBA range");
    }
    if last_usable_lba >= disk_sectors || last_usable_lba >= backup_lba {
        return Err("gpt: usable range beyond disk");
    }
    let disk_guid = Guid::from_slice(&h[56..72]);
    let entries_lba = le64(h, 72);
    let entry_count = le32(h, 80);
    let entry_size = le32(h, 84);
    let entries_crc32 = le32(h, 88);
    if entries_lba < 2 {
        return Err("gpt: bad partition entries LBA");
    }
    if entry_count == 0 || entry_count > MAX_ENTRY_COUNT {
        return Err("gpt: bad partition entry count");
    }
    if entry_size < MIN_ENTRY_SIZE
        || !entry_size.is_multiple_of(MIN_ENTRY_SIZE)
        || entry_size > MAX_ENTRY_SIZE
    {
        return Err("gpt: bad partition entry size");
    }
    let bytes = (entry_count as u64)
        .checked_mul(entry_size as u64)
        .ok_or("gpt: partition entry array overflow")?;
    if bytes > MAX_ENTRY_BYTES {
        return Err("gpt: partition entry array too large");
    }
    let sectors = bytes.div_ceil(SECTOR_BYTES);
    let entries_end = entries_lba
        .checked_add(sectors)
        .ok_or("gpt: partition entry array overflow")?;
    if entries_end > first_usable_lba {
        return Err("gpt: partition entry array overlaps usable area");
    }
    if entries_end > backup_lba {
        return Err("gpt: partition entry array beyond backup header");
    }
    Ok(Header {
        revision,
        header_size: header_size as u32,
        current_lba,
        backup_lba,
        first_usable_lba,
        last_usable_lba,
        disk_guid,
        entries_lba,
        entry_count,
        entry_size,
        entries_crc32,
    })
}

/// Verify the partition-entry array CRC32 over `entry_count * entry_size`
/// bytes. `entries` may contain trailing bytes.
pub fn check_entries_crc(hdr: &Header, entries: &[u8]) -> Result<(), &'static str> {
    let n = hdr.entries_bytes() as usize;
    if entries.len() < n {
        return Err("gpt: short partition entry array");
    }
    if crc32(&entries[..n]) != hdr.entries_crc32 {
        return Err("gpt: bad entries CRC32");
    }
    Ok(())
}

/// One validated FAT-bearing GPT partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    pub kind: PartitionKind,
    pub type_guid: Guid,
    pub unique_guid: Guid,
    pub first_lba: u64,
    pub last_lba: u64,
    /// Inclusive sector count: `last_lba - first_lba + 1`.
    pub sectors: u64,
    pub attributes: u64,
}

/// Parse one partition entry (the first 128 bytes are the defined fields;
/// extra `entry_size` bytes are ignored). Returns `Ok(None)` for an empty
/// type GUID or a type that cannot hold FAT; malformed geometry for a
/// recognized FAT type is an error:
/// - `first_lba == 0` or `last_lba < first_lba` or `last_lba + 1` overflow;
/// - outside `[first_usable_lba, last_usable_lba]`;
/// - past the disk (`last_lba + 1 > disk_sectors`);
/// - past the kernel AHCI LBA28 limit (`last_lba + 1 > 1 << 28`).
pub fn parse_partition(
    entry: &[u8],
    hdr: &Header,
    disk_sectors: u64,
) -> Result<Option<Partition>, &'static str> {
    if entry.len() < 128 {
        return Err("gpt: short partition entry");
    }
    let type_guid = Guid::from_slice(&entry[0..16]);
    if type_guid.is_zero() {
        return Ok(None);
    }
    let Some(kind) = PartitionKind::from_guid(&type_guid) else {
        return Ok(None);
    };
    let unique_guid = Guid::from_slice(&entry[16..32]);
    let first_lba = le64(entry, 32);
    let last_lba = le64(entry, 40);
    let attributes = le64(entry, 48);
    if first_lba == 0 {
        return Err("gpt: partition starts at LBA 0");
    }
    if last_lba < first_lba {
        return Err("gpt: partition ends before start");
    }
    let end = last_lba
        .checked_add(1)
        .ok_or("gpt: partition LBA overflow")?;
    if first_lba < hdr.first_usable_lba || last_lba > hdr.last_usable_lba {
        return Err("gpt: partition outside usable range");
    }
    if end > disk_sectors {
        return Err("gpt: partition beyond disk");
    }
    if end > LBA28_SECTORS {
        return Err("gpt: partition beyond LBA28");
    }
    Ok(Some(Partition {
        kind,
        type_guid,
        unique_guid,
        first_lba,
        last_lba,
        sectors: end - first_lba,
        attributes,
    }))
}

/// Parse and verify a complete entry array, returning the valid FAT-bearing
/// partitions in mount preference order (ESP, then Basic Data, then Linux;
/// equal kinds keep on-disk order). The entries CRC32 is checked first; empty
/// and unknown-type entries, and partitions with malformed bounds, are
/// skipped.
pub fn candidates(
    entries: &[u8],
    hdr: &Header,
    disk_sectors: u64,
) -> Result<Vec<Partition>, &'static str> {
    check_entries_crc(hdr, entries)?;
    let esize = hdr.entry_size as usize;
    let count = hdr.entry_count as usize;
    let mut out = Vec::new();
    for i in 0..count {
        let off = i * esize;
        if let Ok(Some(p)) = parse_partition(&entries[off..off + 128], hdr, disk_sectors) {
            out.push(p);
        }
    }
    out.sort_by_key(|p| (p.kind.priority(), p.first_lba));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(b: &mut [u8], o: usize, v: u32) {
        b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn put_u64(b: &mut [u8], o: usize, v: u64) {
        b[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn mbr_with_entry(status: u8, ptype: u8, start: u32, size: u32) -> [u8; 512] {
        let mut m = [0u8; 512];
        m[446] = status;
        m[450] = ptype;
        put_u32(&mut m, 454, start);
        put_u32(&mut m, 458, size);
        m[510] = 0x55;
        m[511] = 0xaa;
        m
    }

    const DISK_SECTORS: u64 = 86_016;
    const FIRST_USABLE: u64 = 34;

    fn last_usable(disk: u64) -> u64 {
        disk - 34
    }

    fn raw_header(
        disk_sectors: u64,
        entries_lba: u64,
        count: u32,
        entry_size: u32,
        entries_crc: u32,
        header_size: usize,
    ) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..8].copy_from_slice(b"EFI PART");
        put_u32(&mut h, 8, REVISION_1_0);
        put_u32(&mut h, 12, header_size as u32);
        put_u64(&mut h, 24, 1);
        put_u64(&mut h, 32, disk_sectors - 1);
        put_u64(&mut h, 40, FIRST_USABLE);
        put_u64(&mut h, 48, last_usable(disk_sectors));
        h[56..72].copy_from_slice(&[0x10; 16]);
        put_u64(&mut h, 72, entries_lba);
        put_u32(&mut h, 80, count);
        put_u32(&mut h, 84, entry_size);
        put_u32(&mut h, 88, entries_crc);
        // Extended header bytes (when header_size > 92) are covered by CRC.
        h[HEADER_MIN_SIZE..header_size].fill(0xa5);
        let crc = crc32(&h[..header_size]);
        put_u32(&mut h, 16, crc);
        h
    }

    fn entry(type_guid: Guid, unique: Guid, first: u64, last: u64, attrs: u64) -> [u8; 128] {
        let mut e = [0u8; 128];
        e[..16].copy_from_slice(type_guid.as_bytes());
        e[16..32].copy_from_slice(unique.as_bytes());
        put_u64(&mut e, 32, first);
        put_u64(&mut e, 40, last);
        put_u64(&mut e, 48, attrs);
        e
    }

    fn entries_blob(esize: usize, parts: &[(usize, [u8; 128])]) -> Vec<u8> {
        let mut blob = vec![0u8; esize];
        for (idx, e) in parts {
            if blob.len() < (idx + 1) * esize {
                blob.resize((idx + 1) * esize, 0);
            }
            blob[idx * esize..idx * esize + 128].copy_from_slice(e);
        }
        blob
    }

    fn valid_header(esize: u32, count: u32, entries: &[u8]) -> Header {
        let crc = crc32(entries);
        let h = raw_header(DISK_SECTORS, 2, count, esize, crc, 92);
        parse_header(&h, DISK_SECTORS).unwrap()
    }

    #[test]
    fn crc32_known_vectors_and_streaming() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"hello"), 0x3610_a686);
        let mut c = Crc32::new();
        c.update(b"1234");
        c.update(b"56789");
        assert_eq!(c.finish(), 0xcbf4_3926);
        let mut c = Crc32::default();
        c.update(b"hello");
        assert_eq!(c.finish(), 0x3610_a686);
    }

    #[test]
    fn guid_constants_use_mixed_endian_and_match_entries() {
        assert_eq!(
            ESP_GUID.as_bytes(),
            &[
                0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
                0xc9, 0x3b
            ]
        );
        assert_eq!(
            BASIC_DATA_GUID.as_bytes(),
            &[
                0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26,
                0x99, 0xc7
            ]
        );
        assert_eq!(
            LINUX_FILESYSTEM_GUID.as_bytes(),
            &[
                0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47,
                0x7d, 0xe4
            ]
        );
        let esize = 128u32;
        let esp = entry(ESP_GUID, Guid([7; 16]), 2048, 8192, 0);
        let entries = entries_blob(esize as usize, &[(0, esp)]);
        let hdr = valid_header(esize, 1, &entries);
        let p = parse_partition(&entries, &hdr, DISK_SECTORS)
            .unwrap()
            .unwrap();
        assert_eq!(p.kind, PartitionKind::EfiSystem);
        assert_eq!(p.type_guid, ESP_GUID);
        assert_eq!(p.unique_guid, Guid([7; 16]));
        assert_eq!(p.first_lba, 2048);
        assert_eq!(p.last_lba, 8192);
        assert_eq!(p.sectors, 8192 - 2048 + 1);

        // The same GUID stored big-endian (unswapped fields) must not match.
        let mut wrong = esp;
        wrong[..16].copy_from_slice(&[
            0xc1, 0x2a, 0x73, 0x28, 0xf8, 0x1f, 0x11, 0xd2, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ]);
        assert_eq!(parse_partition(&wrong, &hdr, DISK_SECTORS).unwrap(), None);
        assert_eq!(PartitionKind::EfiSystem.label(), "ESP");
        assert!(PartitionKind::EfiSystem.priority() < PartitionKind::BasicData.priority());
        assert!(PartitionKind::BasicData.priority() < PartitionKind::LinuxFilesystem.priority());
    }

    #[test]
    fn protective_mbr_parsing_and_rejections() {
        let good = mbr_with_entry(0x00, 0xee, 1, (DISK_SECTORS - 1) as u32);
        assert_eq!(
            parse_protective_mbr(&good, DISK_SECTORS).unwrap(),
            ProtectiveMbr {
                start_lba: 1,
                sectors: (DISK_SECTORS - 1) as u32
            }
        );
        // Any of the four records may carry the protective entry.
        let mut second = [0u8; 512];
        second[510] = 0x55;
        second[511] = 0xaa;
        second[446 + 16] = 0x80;
        second[446 + 16 + 4] = 0xee;
        put_u32(&mut second, 446 + 16 + 8, 1);
        put_u32(&mut second, 446 + 16 + 12, u32::MAX);
        assert_eq!(
            parse_protective_mbr(&second, DISK_SECTORS).unwrap().sectors,
            u32::MAX
        );

        let mut bad = good;
        bad[510] = 0;
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: bad MBR signature"
        );
        let bad = mbr_with_entry(0x00, 0x0c, 1, 100);
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: no protective MBR entry"
        );
        let bad = mbr_with_entry(0x00, 0xee, 2, 100);
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: protective MBR does not start at LBA 1"
        );
        let bad = mbr_with_entry(0x00, 0xee, 1, 0);
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: zero protective MBR size"
        );
        let bad = mbr_with_entry(0x00, 0xee, 1, (DISK_SECTORS + 10) as u32);
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: protective MBR beyond disk"
        );
        let bad = mbr_with_entry(0x01, 0xee, 1, 100);
        assert_eq!(
            parse_protective_mbr(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: bad protective MBR status"
        );
    }

    #[test]
    fn header_parsing_accepts_valid_and_checks_fields() {
        let entries = vec![0u8; 128 * 128];
        let crc = crc32(&entries);
        let h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        let hdr = parse_header(&h, DISK_SECTORS).unwrap();
        assert_eq!(hdr.revision, REVISION_1_0);
        assert_eq!(hdr.header_size, 92);
        assert_eq!(hdr.current_lba, 1);
        assert_eq!(hdr.backup_lba, DISK_SECTORS - 1);
        assert_eq!(hdr.first_usable_lba, FIRST_USABLE);
        assert_eq!(hdr.last_usable_lba, last_usable(DISK_SECTORS));
        assert_eq!(hdr.disk_guid, Guid([0x10; 16]));
        assert_eq!(hdr.entries_lba, 2);
        assert_eq!(hdr.entry_count, 128);
        assert_eq!(hdr.entry_size, 128);
        assert_eq!(hdr.entries_crc32, crc);
        assert_eq!(hdr.entries_bytes(), 128 * 128);
        assert_eq!(hdr.entries_sectors(), 32);

        // Larger header with meaningful bytes after byte 92 covered by CRC.
        let long = raw_header(DISK_SECTORS, 2, 128, 128, crc, 96);
        assert_eq!(parse_header(&long, DISK_SECTORS).unwrap().header_size, 96);
        let mut badlong = long;
        badlong[93] ^= 1;
        assert_eq!(
            parse_header(&badlong, DISK_SECTORS).unwrap_err(),
            "gpt: bad header CRC32"
        );

        let mut bad = h;
        bad[20] ^= 1; // reserved byte is inside the CRC-covered header
        assert_eq!(
            parse_header(&bad, DISK_SECTORS).unwrap_err(),
            "gpt: bad header CRC32"
        );

        let bad = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        let mut corrupt = bad;
        corrupt[0] = b'X';
        assert_eq!(
            parse_header(&corrupt, DISK_SECTORS).unwrap_err(),
            "gpt: bad header signature"
        );

        let mut revision = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u32(&mut revision, 8, 0x0001_0001);
        // Recompute CRC so only the revision check fails.
        put_u32(&mut revision, 16, 0);
        let rc = crc32(&revision[..92]);
        put_u32(&mut revision, 16, rc);
        assert_eq!(
            parse_header(&revision, DISK_SECTORS).unwrap_err(),
            "gpt: unsupported header revision"
        );

        for size in [0u32, 91, 513] {
            let h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
            let mut h = h;
            put_u32(&mut h, 12, size);
            put_u32(&mut h, 16, 0);
            let c = crc32(&h[..92]);
            put_u32(&mut h, 16, c);
            assert_eq!(
                parse_header(&h, DISK_SECTORS).unwrap_err(),
                "gpt: bad header size",
                "size {size}"
            );
        }
    }

    #[test]
    fn header_rejects_bad_bounds_and_entry_geometry() {
        let entries = vec![0u8; 128 * 128];
        let crc = crc32(&entries);
        let reseal = |h: &mut [u8; 512]| {
            put_u32(h, 16, 0);
            let c = crc32(&h[..92]);
            put_u32(h, 16, c);
        };

        let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u64(&mut h, 24, 2);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: primary header is not at LBA 1"
        );

        for backup in [0u64, 1, DISK_SECTORS] {
            let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
            put_u64(&mut h, 32, backup);
            reseal(&mut h);
            assert_eq!(
                parse_header(&h, DISK_SECTORS).unwrap_err(),
                "gpt: bad backup LBA"
            );
        }

        let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u64(&mut h, 40, 1);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: bad usable LBA range"
        );

        let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u64(&mut h, 40, 100);
        put_u64(&mut h, 48, 50);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: bad usable LBA range"
        );

        let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u64(&mut h, 48, DISK_SECTORS);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: usable range beyond disk"
        );

        let mut h = raw_header(DISK_SECTORS, 2, 128, 128, crc, 92);
        put_u64(&mut h, 72, 1);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: bad partition entries LBA"
        );

        for count in [0u32, MAX_ENTRY_COUNT + 1] {
            let h = raw_header(DISK_SECTORS, 2, count, 128, crc, 92);
            assert_eq!(
                parse_header(&h, DISK_SECTORS).unwrap_err(),
                "gpt: bad partition entry count"
            );
        }
        for size in [0u32, 64, 100, 129, MAX_ENTRY_SIZE + 128] {
            let h = raw_header(DISK_SECTORS, 2, 128, size, 0, 92);
            assert_eq!(
                parse_header(&h, DISK_SECTORS).unwrap_err(),
                "gpt: bad partition entry size",
                "size {size}"
            );
        }

        // Entry array overlapping the usable area (first_usable = 34, entries
        // 32 sectors at 2 -> ends at 34; start at 3 -> ends at 35).
        let mut h = raw_header(DISK_SECTORS, 3, 128, 128, crc, 92);
        put_u64(&mut h, 40, 34);
        reseal(&mut h);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: partition entry array overlaps usable area"
        );

        // Huge entry array: 1024 entries x 128 bytes = 128 KiB, at LBA 2 ends
        // far past first_usable (and past 256 KiB cap when entry_size 512).
        let h = raw_header(DISK_SECTORS, 2, MAX_ENTRY_COUNT, 512, crc, 92);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: partition entry array too large"
        );

        // Entry array past backup/disk (disk too small).
        let small = 64u64;
        let h = raw_header(small, 2, 128, 128, crc, 92);
        assert!(parse_header(&h, small).is_err());

        // Entry count * entry size overflow must not panic (u32 * u32 fits
        // u64, so the cap catches it; header CRC stays valid).
        let h = raw_header(DISK_SECTORS, 2, u32::MAX, u32::MAX, 0, 92);
        assert_eq!(
            parse_header(&h, DISK_SECTORS).unwrap_err(),
            "gpt: bad partition entry count"
        );
    }

    #[test]
    fn entries_crc_validates_count_times_size() {
        let esize = 128u32;
        let entries = entries_blob(
            esize as usize,
            &[(0, entry(ESP_GUID, Guid([1; 16]), 2048, 8192, 0))],
        );
        let mut blob = entries.clone();
        blob.resize(128 * 128, 0);
        let hdr = valid_header(esize, 128, &blob);
        check_entries_crc(&hdr, &blob).unwrap();
        let mut corrupt = blob.clone();
        corrupt[128 * 2 + 40] ^= 1; // last byte of entry 2's range field
        assert_eq!(
            check_entries_crc(&hdr, &corrupt).unwrap_err(),
            "gpt: bad entries CRC32"
        );
        assert_eq!(
            check_entries_crc(&hdr, &blob[..100]).unwrap_err(),
            "gpt: short partition entry array"
        );

        // CRC covers only count*entry_size bytes: trailing garbage is ignored.
        let mut padded = blob.clone();
        padded.extend_from_slice(&[0xff; 512]);
        check_entries_crc(&hdr, &padded).unwrap();
    }

    #[test]
    fn partition_bounds_and_empty_unknown_entries() {
        let esize = 128u32;
        let good = entry(ESP_GUID, Guid([1; 16]), 2048, 8192, 0x8000_0000_0000_0001);
        let blob = entries_blob(esize as usize, &[(0, good)]);
        let hdr = valid_header(esize, 1, &blob);
        let p = parse_partition(&blob[..128], &hdr, DISK_SECTORS)
            .unwrap()
            .unwrap();
        assert_eq!(p.sectors, 8192 - 2048 + 1);
        assert_eq!(p.attributes, 0x8000_0000_0000_0001);

        // Empty type GUID and unknown types are skipped.
        let empty = entry(Guid([0; 16]), Guid([2; 16]), 2048, 8192, 0);
        assert_eq!(parse_partition(&empty, &hdr, DISK_SECTORS).unwrap(), None);
        let unknown_type = Guid([0x99; 16]);
        let unknown = entry(unknown_type, Guid([2; 16]), 2048, 8192, 0);
        assert_eq!(parse_partition(&unknown, &hdr, DISK_SECTORS).unwrap(), None);

        let cases: &[(u64, u64, &str)] = &[
            (0, 2048, "gpt: partition starts at LBA 0"),
            (3000, 2048, "gpt: partition ends before start"),
            (u64::MAX, u64::MAX, "gpt: partition LBA overflow"),
            (2048, u64::MAX, "gpt: partition LBA overflow"),
            (2, 2048, "gpt: partition outside usable range"),
            (
                2048,
                last_usable(DISK_SECTORS) + 1,
                "gpt: partition outside usable range",
            ),
        ];
        for &(first, last, want) in cases {
            let e = entry(ESP_GUID, Guid([3; 16]), first, last, 0);
            assert_eq!(
                parse_partition(&e, &hdr, DISK_SECTORS).unwrap_err(),
                want,
                "{first}..{last}"
            );
        }
        assert_eq!(
            parse_partition(&blob[..127], &hdr, DISK_SECTORS).unwrap_err(),
            "gpt: short partition entry"
        );

        // Beyond the disk when the header's usable range extends further.
        let extra = entry(ESP_GUID, Guid([3; 16]), 2048, 100_000, 0);
        let err = parse_partition(&extra, &hdr, DISK_SECTORS).unwrap_err();
        assert_eq!(err, "gpt: partition outside usable range");
        let mut big_hdr = hdr;
        big_hdr.last_usable_lba = 100_000;
        assert_eq!(
            parse_partition(&extra, &big_hdr, DISK_SECTORS).unwrap_err(),
            "gpt: partition beyond disk"
        );

        // Beyond the kernel AHCI LBA28 window (128 GiB = 1 << 28 sectors).
        let huge_disk = 1u64 << 29;
        let huge_last = LBA28_SECTORS; // end = LBA28_SECTORS + 1
        let huge = entry(ESP_GUID, Guid([4; 16]), 100_000, huge_last, 0);
        let mut huge_hdr = hdr;
        huge_hdr.first_usable_lba = FIRST_USABLE;
        huge_hdr.last_usable_lba = huge_disk - 34;
        assert_eq!(
            parse_partition(&huge, &huge_hdr, huge_disk).unwrap_err(),
            "gpt: partition beyond LBA28"
        );
        // Exactly up to LBA28-1 is accepted.
        let ok = entry(ESP_GUID, Guid([4; 16]), 100_000, LBA28_SECTORS - 1, 0);
        assert_eq!(
            parse_partition(&ok, &huge_hdr, huge_disk)
                .unwrap()
                .unwrap()
                .sectors,
            LBA28_SECTORS - 100_000
        );
    }

    #[test]
    fn candidates_prefer_esp_then_basic_then_linux() {
        let esize = 128usize;
        let linux = entry(LINUX_FILESYSTEM_GUID, Guid([9; 16]), 30_000, 40_000, 0);
        let basic_a = entry(BASIC_DATA_GUID, Guid([8; 16]), 20_000, 25_000, 0);
        let esp = entry(ESP_GUID, Guid([7; 16]), 2048, 10_000, 0);
        let basic_b = entry(BASIC_DATA_GUID, Guid([6; 16]), 12_000, 15_000, 0);
        let empty = entry(Guid([0; 16]), Guid([5; 16]), 2048, 3000, 0);
        let blob = entries_blob(
            esize,
            &[(0, basic_a), (1, empty), (2, linux), (3, esp), (4, basic_b)],
        );
        let hdr = valid_header(esize as u32, 5, &blob);
        let list = candidates(&blob, &hdr, DISK_SECTORS).unwrap();
        let kinds: Vec<PartitionKind> = list.iter().map(|p| p.kind).collect();
        assert_eq!(
            kinds,
            vec![
                PartitionKind::EfiSystem,
                PartitionKind::BasicData,
                PartitionKind::BasicData,
                PartitionKind::LinuxFilesystem
            ]
        );
        assert_eq!(list[0].first_lba, 2048);
        assert_eq!(list[1].first_lba, 12_000);
        assert_eq!(list[2].first_lba, 20_000);
        assert_eq!(list[3].first_lba, 30_000);

        // An out-of-bounds recognized partition is skipped, not fatal.
        let bad = entry(ESP_GUID, Guid([1; 16]), 0, 10, 0);
        let blob = entries_blob(esize, &[(0, bad), (1, esp)]);
        let hdr = valid_header(esize as u32, 2, &blob);
        let list = candidates(&blob, &hdr, DISK_SECTORS).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].first_lba, 2048);
    }

    #[test]
    fn entry_size_above_128_uses_correct_stride() {
        for esize in [256usize, 384, 512, 1024] {
            let count = 6usize;
            // Filler unique GUIDs and a single ESP entry at index 5.
            let mut parts = Vec::new();
            for i in 0..count - 1 {
                // Unknown type with recognizable unique GUID bytes.
                let e = entry(
                    Guid([0x40 + i as u8; 16]),
                    Guid([i as u8 + 1; 16]),
                    2048,
                    4096,
                    0,
                );
                parts.push((i, e));
            }
            let esp = entry(ESP_GUID, Guid([0xaa; 16]), 5000, 6000, 0);
            parts.push((5, esp));
            let blob = entries_blob(esize, &parts);
            assert_eq!(blob.len(), count * esize);
            let hdr = valid_header(esize as u32, count as u32, &blob);
            let list = candidates(&blob, &hdr, DISK_SECTORS).unwrap();
            assert_eq!(list.len(), 1, "esize {esize}");
            assert_eq!(list[0].kind, PartitionKind::EfiSystem);
            assert_eq!(list[0].unique_guid, Guid([0xaa; 16]));
            assert_eq!(list[0].first_lba, 5000);
            assert_eq!(list[0].sectors, 1001);
            // Trailing bytes in a larger entry do not affect parsing.
            let mut at = blob[5 * esize..6 * esize].to_vec();
            at[128..].fill(0x77);
            assert_eq!(
                parse_partition(&at, &hdr, DISK_SECTORS)
                    .unwrap()
                    .unwrap()
                    .first_lba,
                5000
            );
        }
    }

    #[test]
    fn malformed_entry_array_does_not_panic() {
        let esize = 128u32;
        let blob = vec![0u8; 127];
        let hdr = Header {
            revision: REVISION_1_0,
            header_size: 92,
            current_lba: 1,
            backup_lba: 99,
            first_usable_lba: 34,
            last_usable_lba: 60,
            disk_guid: Guid([0; 16]),
            entries_lba: 2,
            entry_count: 1,
            entry_size: esize,
            entries_crc32: crc32(&[0u8; 128]),
        };
        assert_eq!(
            candidates(&blob, &hdr, DISK_SECTORS).unwrap_err(),
            "gpt: short partition entry array"
        );
        // Empty array with count 0 is rejected when parsing a header, but a
        // hand-built Header with zero entries yields no candidates.
        let mut empty_hdr = hdr;
        empty_hdr.entry_count = 0;
        empty_hdr.entries_crc32 = crc32(b"");
        assert!(candidates(&[], &empty_hdr, DISK_SECTORS)
            .unwrap()
            .is_empty());
        // Calling helpers with small slices must not panic.
        assert!(parse_partition(&[], &hdr, DISK_SECTORS).is_err());
    }
}
