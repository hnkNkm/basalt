//! CMOS RTC driver: real-time clock readout via ports 0x70/0x71.
//!
//! Waits out the update-in-progress flag, reads the time-of-day + date
//! registers twice for consistency, and decodes BCD (QEMU/OVMF default).

use crate::port::{io_wait, Port};

const CMOS_ADDR: Port = Port(0x70);
const CMOS_DATA: Port = Port(0x71);

const REG_SEC: u8 = 0x00;
const REG_MIN: u8 = 0x02;
const REG_HOUR: u8 = 0x04;
const REG_DAY: u8 = 0x07;
const REG_MON: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_A: u8 = 0x0a;
const REG_B: u8 = 0x0b;

#[inline]
fn read_reg(reg: u8) -> u8 {
    CMOS_ADDR.outb(reg & 0x7f);
    io_wait();
    CMOS_DATA.inb()
}

/// Update-in-progress: register A bit 7.
#[inline]
fn update_in_progress() -> bool {
    read_reg(REG_A) & 0x80 != 0
}

fn decode(val: u8, bcd: bool) -> u32 {
    if bcd {
        ((val & 0x0f) + (val >> 4) * 10) as u32
    } else {
        val as u32
    }
}

/// Read one consistent snapshot of the RTC registers.
fn snapshot() -> (u32, u32, u32, u32, u32, u32) {
    while update_in_progress() {}
    let sec = read_reg(REG_SEC);
    let min = read_reg(REG_MIN);
    let hour = read_reg(REG_HOUR);
    let day = read_reg(REG_DAY);
    let mon = read_reg(REG_MON);
    let year = read_reg(REG_YEAR);
    let b = read_reg(REG_B);
    let bcd = b & 0x04 == 0;
    // 12-hour mode: bit 7 of the raw hour = PM; convert to 0-23.
    let mut hour = decode(hour & 0x7f, bcd);
    if b & 0x02 == 0 {
        if hour == 12 {
            hour = 0;
        }
        if hour < 12 && read_reg(REG_HOUR) & 0x80 != 0 {
            hour += 12;
        }
    }
    (
        2000 + decode(year, bcd),
        decode(mon, bcd),
        decode(day, bcd),
        hour,
        decode(min, bcd),
        decode(sec, bcd),
    )
}

/// Wall clock as Unix epoch seconds. The RTC is assumed to hold UTC (QEMU's
/// default); there is no timezone handling.
pub fn unix_time() -> u64 {
    let (y, mo, d, h, mi, s) = now();
    common::epoch_from_civil(y as i64, mo, d, h, mi, s)
}

/// Current time: (year, month, day, hour, minute, second). Year is 20xx.
pub fn now() -> (u32, u32, u32, u32, u32, u32) {
    let mut a = snapshot();
    loop {
        let b = snapshot();
        if a == b {
            return b;
        }
        a = b;
    }
}
