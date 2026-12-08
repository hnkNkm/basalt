//! I/O APIC: redirection-table programming (indirect register window).
//!
//! Every I/O APIC from the MADT is mapped (one page each from `IOAPIC_VA`,
//! uncached) and all its redirection entries are masked; then individual ISA
//! IRQs are routed to a vector with fixed delivery and a physical destination.

use crate::acpi::{Madt, MAX_IOAPICS};
use crate::paging::{self, NX, PCD, PRESENT, WRITABLE};

/// Kernel virtual address of the first I/O APIC register page; the next ones
/// follow at 4 KiB steps.
pub const IOAPIC_VA: u64 = 0xffff_ffff_d000_1000;

const REG_IOREGSEL: u64 = 0x00;
const REG_IOWIN: u64 = 0x10;
const IOAPICVER: u32 = 1;
const IOREDTBL: u32 = 0x10;

const RED_MASKED: u32 = 1 << 16;
const RED_LEVEL: u32 = 1 << 15;
const RED_ACTIVE_LOW: u32 = 1 << 13;

#[derive(Clone, Copy)]
struct Chip {
    va: u64,
    gsi_base: u32,
    /// Number of redirection entries.
    pins: u32,
}

fn read(c: &Chip, reg: u32) -> u32 {
    // SAFETY: `c.va` is a mapped I/O APIC register page.
    unsafe {
        core::ptr::write_volatile((c.va + REG_IOREGSEL) as *mut u32, reg);
        core::ptr::read_volatile((c.va + REG_IOWIN) as *const u32)
    }
}

fn write(c: &Chip, reg: u32, v: u32) {
    // SAFETY: see `read`.
    unsafe {
        core::ptr::write_volatile((c.va + REG_IOREGSEL) as *mut u32, reg);
        core::ptr::write_volatile((c.va + REG_IOWIN) as *mut u32, v);
    }
}

/// An ISA IRQ routed through the I/O APIC: programmed masked by `route_isa`,
/// live after `Chips::unmask`.
pub struct Route {
    chip: usize,
    low: u32,
    pub gsi: u32,
    pub pin: u32,
    pub ioapic_id: u8,
    pub vector: u32,
    pub active_low: bool,
    pub level: bool,
}

/// Mapped and masked I/O APICs.
pub struct Chips {
    chips: [Chip; MAX_IOAPICS],
    count: usize,
}

/// Map every I/O APIC and mask all of its redirection entries.
pub fn init(madt: &Madt) -> Result<Chips, &'static str> {
    let mut chips = Chips {
        chips: [Chip {
            va: 0,
            gsi_base: 0,
            pins: 0,
        }; MAX_IOAPICS],
        count: 0,
    };
    for (i, io) in madt.ioapics[..madt.ioapic_count].iter().enumerate() {
        let va = IOAPIC_VA + i as u64 * 0x1000;
        // SAFETY: kernel CR3 is active (init time); the VA is unused.
        unsafe {
            paging::map_page(va, io.addr & !0xfff, PRESENT | WRITABLE | PCD | NX)
                .map_err(|_| "cannot map the ioapic page")?;
        }
        let mut c = Chip {
            va,
            gsi_base: io.gsi_base,
            pins: 0,
        };
        c.pins = ((read(&c, IOAPICVER) >> 16) & 0xff) + 1;
        for pin in 0..c.pins {
            write(&c, IOREDTBL + 2 * pin, RED_MASKED);
        }
        chips.chips[i] = c;
        chips.count += 1;
        crate::print!(
            "[os] ioapic: id {} at {:#x}, gsi {}..{}, all entries masked\n",
            io.id,
            io.addr,
            c.gsi_base,
            c.gsi_base + c.pins - 1
        );
    }
    Ok(chips)
}

impl Chips {
    /// Route ISA IRQ `irq` to `vector` (fixed delivery, physical destination
    /// `dest_apic_id`), honouring the MADT override's polarity and trigger.
    /// The entry is written masked, so a bad MADT is detected before anything
    /// is switched over; `unmask` makes it live.
    pub fn route_isa(
        &self,
        madt: &Madt,
        irq: u8,
        vector: u32,
        dest_apic_id: u8,
    ) -> Result<Route, &'static str> {
        let (gsi, flags) = madt.isa_route(irq);
        let idx = self.chips[..self.count]
            .iter()
            .position(|c| gsi >= c.gsi_base && gsi < c.gsi_base + c.pins)
            .ok_or("no ioapic covers the gsi")?;
        let c = &self.chips[idx];
        let pin = gsi - c.gsi_base;
        // MPS INTI flags: polarity bits 0-1 (3 = active low), trigger bits
        // 2-3 (3 = level); 0 and 1 mean the ISA default (active high, edge).
        let active_low = flags & 3 == 3;
        let level = (flags >> 2) & 3 == 3;
        let mut low = vector;
        if active_low {
            low |= RED_ACTIVE_LOW;
        }
        if level {
            low |= RED_LEVEL;
        }
        write(c, IOREDTBL + 2 * pin + 1, (dest_apic_id as u32) << 24);
        write(c, IOREDTBL + 2 * pin, low | RED_MASKED);
        Ok(Route {
            chip: idx,
            low,
            gsi,
            pin,
            ioapic_id: madt.ioapics[idx].id,
            vector,
            active_low,
            level,
        })
    }

    /// Enable a route written by `route_isa`.
    pub fn unmask(&self, r: &Route) {
        write(&self.chips[r.chip], IOREDTBL + 2 * r.pin, r.low);
    }
}
