//! `date`: prints the wall clock as `date: YYYY-MM-DD HH:MM:SS` (UTC), the
//! same format as the kernel shell's `date`. `time()` returns Unix epoch
//! seconds; `civil_from_epoch` converts back with the kernel's own routines.

#![no_std]
#![no_main]

use core::ffi::c_char;

use ulib::{arg, civil_from_epoch, exit, puts, settime, time, Line};

fn parse_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(v)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 1 {
        if argc != 3 || unsafe { arg(argv, 1) }.to_bytes() != b"-s" {
            puts("date: usage: date [-s UNIX]\n");
            exit(2)
        }
        let Some(t) = parse_u64(unsafe { arg(argv, 2) }.to_bytes()) else {
            puts("date: -s: bad unix time\n");
            exit(2)
        };
        if settime(t) != 0 {
            puts("date: -s: cannot set time\n");
            exit(1)
        }
        Line::new().str("time: set ").num(t).str("\n").flush();
        exit(0)
    }
    let (y, mo, d, h, mi, s) = civil_from_epoch(time());
    Line::new()
        .str("date: ")
        .num_pad(y as u64, 4)
        .str("-")
        .num_pad(mo as u64, 2)
        .str("-")
        .num_pad(d as u64, 2)
        .str(" ")
        .num_pad(h as u64, 2)
        .str(":")
        .num_pad(mi as u64, 2)
        .str(":")
        .num_pad(s as u64, 2)
        .str("\n")
        .flush();
    exit(0)
}
