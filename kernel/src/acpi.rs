//! Minimal ACPI table reader: RSDP -> XSDT/RSDT -> MADT.
//!
//! Only what the interrupt setup needs is parsed: the local APIC base
//! (type 5 override if present), the I/O APICs (type 1) and the interrupt
//! source overrides (type 2). Tables are read through the physmap, which only
//! covers `[0, round_up_2MiB(max_ram))`; a table above that (type 9/10 memory
//! on other machines) is not mapped, so every access goes through `table()`,
//! which bounds-checks against the physmap and returns `None` instead of
//! faulting. Every table that is read has its checksum verified.

use common::{BootInfo, PHYSMAP_BASE};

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

/// Locate and parse the MADT. `Err` carries a short reason for the
/// `[os] irq: pic/pit fallback (...)` line.
pub fn parse(bi: &BootInfo) -> Result<Madt, &'static str> {
    // `bitmap_bytes * 8` frames cover max_ram to within 7 frames; subtracting
    // them can only shrink the limit, so it never exceeds what the loader
    // really mapped (round_up_2MiB(max_ram)).
    let ram = (bi.bitmap_bytes * 8).saturating_sub(7) * common::PAGE_SIZE;
    let limit = (ram + 0x1f_ffff) & !0x1f_ffff;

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
            Err(e) if e == "table checksum" => {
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
