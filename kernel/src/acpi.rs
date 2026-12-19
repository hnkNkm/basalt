//! Minimal ACPI table reader: RSDP -> XSDT/RSDT -> MADT and FADT.
//!
//! MADT parsing covers the interrupt setup: the local APIC base (type 5
//! override if present), the I/O APICs (type 1) and the interrupt source
//! overrides (type 2). The FADT pass finds FACP, reads PM1a_CNT_BLK /
//! PM1b_CNT_BLK (offsets 64/68) and scans the FADT DSDT for the `_S5_` NameOp
//! PackageOp (SLP_TYP_A/B) for ACPI S5 poweroff. If the DSDT/`_S5_` cannot be
//! parsed, SLP_TYP 0 is assumed once PM1a_CNT_BLK is valid (QEMU/OVMF's
//! value); without a valid PM1a block S5 is reported unavailable.
//!
//! Tables are read through the physmap, which only covers
//! `[0, round_up_2MiB(max_ram))`; a table above that (type 9/10 memory on
//! other machines) is not mapped, so every access goes through `table()`,
//! which bounds-checks against the physmap and returns `None` instead of
//! faulting. Every table that is read has its checksum verified.

use common::{BootInfo, PHYSMAP_BASE};
use core::cell::UnsafeCell;

pub const MAX_IOAPICS: usize = 4;
pub const MAX_OVERRIDES: usize = 16;
/// Most processors kept from the MADT (`percpu::MAX_CPUS`).
pub const MAX_CPUS: usize = crate::percpu::MAX_CPUS;

#[derive(Clone, Copy)]
pub struct IoApicInfo {
    pub id: u8,
    pub addr: u64,
    pub gsi_base: u32,
}

/// Interrupt source override (MADT type 2): ISA `source` IRQ is wired to
/// global system interrupt `gsi` with MPS INTI `flags` (bits 0-1 polarity,
/// bits 2-3 trigger; 0 = conforms to the bus default).
#[derive(Clone, Copy)]
pub struct Override {
    pub source: u8,
    pub gsi: u32,
    pub flags: u16,
}

pub struct Madt {
    pub lapic_addr: u64,
    pub ioapics: [IoApicInfo; MAX_IOAPICS],
    pub ioapic_count: usize,
    pub overrides: [Override; MAX_OVERRIDES],
    pub override_count: usize,
    /// Local APIC ids of the usable processors (MADT type 0 with the enabled
    /// flag, bit 0), in table order. Includes the boot CPU.
    pub cpus: [u8; MAX_CPUS],
    pub cpu_count: usize,
    /// Online-capable processors that are not enabled: not guaranteed ready
    /// at boot, so they are not started (counted for the log).
    pub cpus_ignored: usize,
}

const SDT_HEADER: usize = 36;
/// Sanity cap for one table (the real ones are a few KiB).
const MAX_TABLE: usize = 1 << 20;

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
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

fn checksum_ok(b: &[u8]) -> bool {
    b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0
}

/// `len` bytes at physical address `phys`, or `None` when the range is not
/// entirely inside the physmap (`limit` = first unmapped physical address).
fn phys_bytes(limit: u64, phys: u64, len: usize) -> Option<&'static [u8]> {
    let end = phys.checked_add(len as u64)?;
    if end > limit {
        return None;
    }
    // SAFETY: the range lies inside the physmap window (checked above), which
    // maps all RAM read/write for the kernel's whole lifetime.
    Some(unsafe { core::slice::from_raw_parts((PHYSMAP_BASE + phys) as *const u8, len) })
}

/// A complete, checksum-verified system description table at `phys`.
fn table(limit: u64, phys: u64) -> Result<&'static [u8], &'static str> {
    let hdr = phys_bytes(limit, phys, SDT_HEADER).ok_or("table outside the physmap")?;
    let len = le32(hdr, 4) as usize;
    if !(SDT_HEADER..=MAX_TABLE).contains(&len) {
        return Err("bad table length");
    }
    let full = phys_bytes(limit, phys, len).ok_or("table outside the physmap")?;
    if !checksum_ok(full) {
        return Err("table checksum");
    }
    Ok(full)
}

/// First unmapped physical address of the physmap alias: `bitmap_bytes * 8`
/// frames cover max_ram to within 7 frames; subtracting them can only shrink
/// the limit, so it never exceeds what the loader really mapped
/// (round_up_2MiB(max_ram)).
fn physmap_limit(bi: &BootInfo) -> u64 {
    let ram = (bi.bitmap_bytes * 8).saturating_sub(7) * common::PAGE_SIZE;
    (ram + 0x1f_ffff) & !0x1f_ffff
}

/// Locate and checksum-verify the RSDP and its root table (XSDT/RSDT).
/// Returns `(physmap_limit, root_table, wide)`.
fn root_table(bi: &BootInfo) -> Result<(u64, &'static [u8], bool), &'static str> {
    let limit = physmap_limit(bi);
    if bi.rsdp_addr == 0 {
        return Err("no rsdp");
    }
    let rsdp = phys_bytes(limit, bi.rsdp_addr, 20).ok_or("rsdp outside the physmap")?;
    if &rsdp[0..8] != b"RSD PTR " || !checksum_ok(rsdp) {
        return Err("bad rsdp");
    }
    let revision = rsdp[15];
    let (root_phys, wide) = if revision >= 2 {
        let ext = phys_bytes(limit, bi.rsdp_addr, 36).ok_or("rsdp outside the physmap")?;
        let len = le32(ext, 20) as usize;
        // The extended RSDP is at least its 36-byte header.
        if len < 36 {
            return Err("bad rsdp");
        }
        let full = phys_bytes(limit, bi.rsdp_addr, len).ok_or("rsdp outside the physmap")?;
        if !checksum_ok(full) {
            return Err("bad rsdp");
        }
        let xsdt = le64(ext, 24);
        if xsdt != 0 {
            (xsdt, true)
        } else {
            (le32(rsdp, 16) as u64, false)
        }
    } else {
        (le32(rsdp, 16) as u64, false)
    };
    if root_phys == 0 {
        return Err("no rsdt/xsdt");
    }
    let root = table(limit, root_phys)?;
    if &root[0..4] != if wide { b"XSDT" } else { b"RSDT" } {
        return Err("bad rsdt/xsdt signature");
    }
    Ok((limit, root, wide))
}

/// Locate and parse the MADT. `Err` carries a short reason for the
/// `[os] irq: pic/pit fallback (...)` line.
pub fn parse(bi: &BootInfo) -> Result<Madt, &'static str> {
    let (limit, root, wide) = root_table(bi)?;
    let stride = if wide { 8 } else { 4 };
    let mut madt: Option<&'static [u8]> = None;
    let mut off = SDT_HEADER;
    while off + stride <= root.len() {
        let addr = if wide {
            le64(root, off)
        } else {
            le32(root, off) as u64
        };
        off += stride;
        // Each table's checksum is verified; a broken table that is not the
        // MADT is simply skipped (it is none of our business).
        match table(limit, addr) {
            Ok(t) if &t[0..4] == b"APIC" => {
                if madt.is_none() {
                    madt = Some(t);
                }
            }
            Ok(_) => {}
            Err("table checksum") => {
                // Only the MADT's own checksum failure is fatal: probe the
                // signature without trusting the rest of the table.
                if let Some(h) = phys_bytes(limit, addr, 4) {
                    if h == b"APIC" {
                        return Err("madt checksum");
                    }
                }
            }
            Err(_) => {}
        }
    }
    let madt = madt.ok_or("no madt")?;
    parse_madt(madt)
}

fn parse_madt(t: &[u8]) -> Result<Madt, &'static str> {
    if t.len() < SDT_HEADER + 8 {
        return Err("short madt");
    }
    let mut m = Madt {
        lapic_addr: le32(t, SDT_HEADER) as u64,
        ioapics: [IoApicInfo {
            id: 0,
            addr: 0,
            gsi_base: 0,
        }; MAX_IOAPICS],
        ioapic_count: 0,
        overrides: [Override {
            source: 0,
            gsi: 0,
            flags: 0,
        }; MAX_OVERRIDES],
        override_count: 0,
        cpus: [0; MAX_CPUS],
        cpu_count: 0,
        cpus_ignored: 0,
    };
    let mut off = SDT_HEADER + 8;
    while off + 2 <= t.len() {
        let ty = t[off];
        let len = t[off + 1] as usize;
        if len < 2 || off + len > t.len() {
            return Err("bad madt entry");
        }
        let e = &t[off..off + len];
        match ty {
            // I/O APIC: id, reserved, address, GSI base.
            1 if len >= 12 => {
                if m.ioapic_count < MAX_IOAPICS {
                    m.ioapics[m.ioapic_count] = IoApicInfo {
                        id: e[2],
                        addr: le32(e, 4) as u64,
                        gsi_base: le32(e, 8),
                    };
                    m.ioapic_count += 1;
                }
            }
            // Interrupt source override: bus, source IRQ, GSI, flags.
            2 if len >= 10 => {
                if m.override_count < MAX_OVERRIDES {
                    m.overrides[m.override_count] = Override {
                        source: e[3],
                        gsi: le32(e, 4),
                        flags: le16(e, 8),
                    };
                    m.override_count += 1;
                }
            }
            // Processor local APIC: ACPI id, APIC id, flags (bit 0 enabled,
            // bit 1 online-capable). Only enabled processors are started: an
            // online-capable one is not guaranteed ready at boot. x2APIC
            // entries (type 9) are not used: the kernel runs the LAPIC in
            // xAPIC mode.
            0 if len >= 8 => {
                let flags = le32(e, 4);
                if flags & 1 != 0 {
                    if m.cpu_count < MAX_CPUS {
                        m.cpus[m.cpu_count] = e[3];
                        m.cpu_count += 1;
                    }
                } else if flags & 2 != 0 {
                    m.cpus_ignored += 1;
                }
            }
            // Local APIC address override: 64-bit base.
            5 if len >= 12 => m.lapic_addr = le64(e, 4),
            _ => {}
        }
        off += len;
    }
    if m.lapic_addr == 0 {
        return Err("madt has no lapic address");
    }
    if m.ioapic_count == 0 {
        return Err("madt has no ioapic");
    }
    Ok(m)
}

impl Madt {
    /// ISA IRQ `irq` -> (GSI, MPS flags): an override if the MADT has one,
    /// otherwise identity with flags 0 (bus default: edge, active high).
    pub fn isa_route(&self, irq: u8) -> (u32, u16) {
        self.overrides[..self.override_count]
            .iter()
            .find(|o| o.source == irq)
            .map(|o| (o.gsi, o.flags))
            .unwrap_or((irq as u32, 0))
    }
}

/// First FADT (FACP) in the root table. Its checksum is verified like every
/// other table; a corrupt FACP is an error, not silently skipped.
fn find_fadt(limit: u64, root: &'static [u8], wide: bool) -> Result<&'static [u8], &'static str> {
    let stride = if wide { 8 } else { 4 };
    let mut off = SDT_HEADER;
    while off + stride <= root.len() {
        let addr = if wide {
            le64(root, off)
        } else {
            le32(root, off) as u64
        };
        off += stride;
        match table(limit, addr) {
            Ok(t) if &t[0..4] == b"FACP" => return Ok(t),
            Ok(_) => {}
            Err("table checksum") => {
                if let Some(h) = phys_bytes(limit, addr, 4) {
                    if h == b"FACP" {
                        return Err("fadt checksum");
                    }
                }
            }
            Err(_) => {}
        }
    }
    Err("no fadt")
}

/// Decoded S5 poweroff information from the FADT and DSDT `_S5_`.
#[derive(Clone, Copy)]
struct PowerInfo {
    pm1a_cnt: u16,
    pm1b_cnt: u16,
    slp_typ_a: u8,
    slp_typ_b: u8,
    /// The DSDT `_S5_` parse failed and SLP_TYP 0 was assumed.
    fallback: bool,
    ok: bool,
    reason: &'static str,
}

const POWER_EMPTY: PowerInfo = PowerInfo {
    pm1a_cnt: 0,
    pm1b_cnt: 0,
    slp_typ_a: 0,
    slp_typ_b: 0,
    fallback: false,
    ok: false,
    reason: "",
};

/// BKL-protected after boot (written once in `init_power`, read by `poweroff`).
struct PowerCell(UnsafeCell<PowerInfo>);
unsafe impl Sync for PowerCell {}
static POWER: PowerCell = PowerCell(UnsafeCell::new(POWER_EMPTY));

fn power_info() -> *mut PowerInfo {
    POWER.0.get()
}

/// Parse FADT/DSDT at boot (silent; failures are reported by `poweroff`).
pub fn init_power(bi: &BootInfo) {
    let info = match parse_power(bi) {
        Ok(info) => info,
        Err(reason) => PowerInfo {
            ok: false,
            reason,
            ..POWER_EMPTY
        },
    };
    // SAFETY: called once during boot with the BKL held, before any reader.
    unsafe {
        *power_info() = info;
    }
}

fn parse_power(bi: &BootInfo) -> Result<PowerInfo, &'static str> {
    let (limit, root, wide) = root_table(bi)?;
    let fadt = find_fadt(limit, root, wide)?;
    // PM1a_CNT_BLK (offset 64) and PM1b_CNT_BLK (offset 68) are 4-byte
    // fields; the fixed FADT ends at offset 72.
    if fadt.len() < 72 {
        return Err("short fadt");
    }
    let pm1a = le32(fadt, 64);
    let pm1b = le32(fadt, 68);
    if pm1a == 0 || pm1a > 0xfffe {
        return Err("no pm1a cnt block");
    }
    if pm1b > 0xfffe {
        return Err("bad pm1b cnt block");
    }
    // X_DSDT (64-bit) at offset 140 supersedes DSDT (offset 40) when the
    // FADT is long enough to contain it (offset 140 + 8 bytes).
    let x_dsdt = if fadt.len() >= 148 {
        le64(fadt, 140)
    } else {
        0
    };
    let dsdt_phys = if x_dsdt != 0 {
        x_dsdt
    } else {
        le32(fadt, 40) as u64
    };
    let mut info = PowerInfo {
        pm1a_cnt: pm1a as u16,
        pm1b_cnt: pm1b as u16,
        slp_typ_a: 0,
        slp_typ_b: 0,
        fallback: true,
        ok: true,
        reason: "",
    };
    if dsdt_phys == 0 {
        return Ok(info);
    }
    if let Ok(dsdt) = table(limit, dsdt_phys) {
        if &dsdt[0..4] == b"DSDT" {
            if let Some((a, b)) = scan_s5(dsdt) {
                if a <= 7 && b <= 7 {
                    info.slp_typ_a = a;
                    info.slp_typ_b = b;
                    info.fallback = false;
                }
            }
        }
    }
    Ok(info)
}

/// Minimal AML scan for `NameOp _S5_ PackageOp`: returns (SLP_TYP_A,
/// SLP_TYP_B) from the first two integer elements (Zero/One/Byte/Word/DWord).
/// Root-prefixed (`08 5C _S5_`) names are accepted too.
fn scan_s5(t: &[u8]) -> Option<(u8, u8)> {
    let mut i = SDT_HEADER;
    while i + 4 <= t.len() {
        if &t[i..i + 4] == b"_S5_" {
            let named =
                (i >= 1 && t[i - 1] == 0x08) || (i >= 2 && t[i - 2] == 0x08 && t[i - 1] == 0x5c);
            let pkg = i + 4;
            if named && pkg < t.len() && t[pkg] == 0x12 {
                if let Some(pair) = parse_s5_package(t, pkg) {
                    return Some(pair);
                }
            }
        }
        i += 1;
    }
    None
}

/// AML PkgLength at `at`: returns `(length, encoded_bytes)`. The length
/// includes the PkgLength bytes themselves.
fn decode_pkglen(t: &[u8], at: usize) -> Option<(usize, usize)> {
    let b0 = *t.get(at)?;
    let extra = (b0 >> 6) as usize;
    if extra == 0 {
        return Some(((b0 & 0x3f) as usize, 1));
    }
    if at + 1 + extra > t.len() {
        return None;
    }
    let mut val = (b0 & 0x0f) as usize;
    let mut k = 0;
    while k < extra {
        val |= (*t.get(at + 1 + k)? as usize) << (4 + 8 * k);
        k += 1;
    }
    Some((val, 1 + extra))
}

fn parse_s5_package(t: &[u8], pkg: usize) -> Option<(u8, u8)> {
    let len_at = pkg + 1;
    let (pkg_len, len_bytes) = decode_pkglen(t, len_at)?;
    let end = len_at.checked_add(pkg_len)?;
    if end > t.len() {
        return None;
    }
    let mut q = len_at + len_bytes;
    if q >= end {
        return None;
    }
    let count = t[q] as usize;
    q += 1;
    if count < 2 {
        return None;
    }
    let mut vals = [0u8; 2];
    let mut got = 0;
    while got < 2 {
        if q >= end {
            return None;
        }
        let op = t[q];
        q += 1;
        let v: u32 = match op {
            0x00 => 0,
            0x01 => 1,
            0x0a => {
                if q >= end {
                    return None;
                }
                let v = t[q] as u32;
                q += 1;
                v
            }
            0x0b => {
                if q + 1 >= end {
                    return None;
                }
                let v = le16(t, q) as u32;
                q += 2;
                v
            }
            0x0c => {
                if q + 3 >= end {
                    return None;
                }
                let v = le32(t, q);
                q += 4;
                v
            }
            _ => return None,
        };
        // SLP_TYP occupies PM1_CNT bits 12..10 (3 bits); reject larger data.
        if v > 7 {
            return None;
        }
        vals[got] = v as u8;
        got += 1;
    }
    Some((vals[0], vals[1]))
}

/// Write ACPI S5 (SLP_TYP << 10 | SLP_EN) to PM1a (and PM1b when present),
/// then wait a bounded time for firmware to cut power. Never returns on
/// success; `Err` means S5 is unavailable or the firmware did not power off.
/// Must be called from syscall/kernel-shell context under the BKL, never IRQ.
pub fn poweroff() -> Result<(), &'static str> {
    // SAFETY: `POWER` is written once at boot under the BKL and only read
    // here in kernel context under the BKL.
    let info = unsafe { *power_info() };
    if !info.ok {
        crate::print!("[os] poweroff: acpi S5 unavailable ({})\n", info.reason);
        return Err("ACPI poweroff not supported");
    }
    if info.pm1b_cnt == 0 {
        crate::print!(
            "[os] poweroff: acpi S5 (pm1a {:#x}, slp_typ {})\n",
            info.pm1a_cnt,
            info.slp_typ_a
        );
    } else {
        crate::print!(
            "[os] poweroff: acpi S5 (pm1a {:#x}, slp_typ {}, pm1b {:#x}, slp_typ_b {})\n",
            info.pm1a_cnt,
            info.slp_typ_a,
            info.pm1b_cnt,
            info.slp_typ_b
        );
    }
    if info.fallback {
        crate::print!("[os] poweroff: dsdt _S5_ parse failed, using slp_typ 0\n");
    }
    crate::irq::disable_interrupts();
    let pm1a = ((info.slp_typ_a as u16) << 10) | (1 << 13);
    crate::port::Port(info.pm1a_cnt).outw(pm1a);
    if info.pm1b_cnt != 0 {
        let pm1b = ((info.slp_typ_b as u16) << 10) | (1 << 13);
        crate::port::Port(info.pm1b_cnt).outw(pm1b);
    }
    // Bounded delay so a broken/unsupported firmware does not hang forever.
    for _ in 0..5_000_000u32 {
        crate::port::io_wait();
        core::hint::spin_loop();
    }
    crate::print!("[os] poweroff: acpi S5 did not cut power\n");
    Err("ACPI poweroff did not complete")
}

pub fn log(m: &Madt) {
    crate::print!(
        "[os] acpi: madt lapic {:#x}, {} ioapic",
        m.lapic_addr,
        m.ioapic_count
    );
    for io in &m.ioapics[..m.ioapic_count] {
        crate::print!(" (id {} {:#x} gsi base {})", io.id, io.addr, io.gsi_base);
    }
    crate::print!(", {} overrides", m.override_count);
    for o in &m.overrides[..m.override_count] {
        crate::print!(" [irq{}->gsi{} flags {:#x}]", o.source, o.gsi, o.flags);
    }
    crate::print!("\n");
}
