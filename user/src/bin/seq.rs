//! `seq LAST` / `seq FIRST LAST` / `seq FIRST INC LAST`: print integers from
//! FIRST to LAST (default FIRST 1, INC 1 or -1 implied by the direction when
//! FIRST > LAST with two arguments). i64 only, no floating point. At most
//! 100000 lines (`seq: too many`, exit 1). Usage exit 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, puts, Line};

const MAX_LINES: u64 = 100_000;

fn usage() -> ! {
    puts("usage: seq [FIRST [INC]] LAST\n");
    exit(2)
}

/// Strict signed decimal i64 (optional +/-).
fn parse_i64(s: &[u8]) -> Option<i64> {
    if s.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let mut neg = false;
    if s[0] == b'+' || s[0] == b'-' {
        neg = s[0] == b'-';
        i = 1;
        if i == s.len() {
            return None;
        }
    }
    let mut mag: u64 = 0;
    while i < s.len() {
        let d = s[i].wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        mag = mag.checked_mul(10)?.checked_add(d as u64)?;
        i += 1;
    }
    if neg {
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else if mag <= i64::MAX as u64 {
            Some(-(mag as i64))
        } else {
            None
        }
    } else if mag <= i64::MAX as u64 {
        Some(mag as i64)
    } else {
        None
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if !(2..=4).contains(&argc) {
        usage();
    }
    let mut nums = [0i64; 3];
    let mut n = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        match parse_i64(a) {
            Some(v) => nums[n] = v,
            None => {
                ulib::puts("seq: invalid number\n");
                exit(1)
            }
        }
        n += 1;
        i += 1;
    }
    let (first, inc, last) = match n {
        1 => (1i64, 1i64, nums[0]),
        2 => {
            let inc = if nums[0] <= nums[1] { 1i64 } else { -1i64 };
            (nums[0], inc, nums[1])
        }
        _ => (nums[0], nums[1], nums[2]),
    };
    if inc == 0 {
        ulib::puts("seq: zero increment\n");
        exit(1)
    }
    // Count without iterating (avoid overflow on the comparison walk).
    let count = if inc > 0 {
        // first + k*inc <= last
        if last < first {
            0
        } else {
            let span = (last - first) as u64;
            span / inc as u64 + 1
        }
    } else if first < last {
        0
    } else {
        let span = (first - last) as u64;
        span / (inc.wrapping_neg() as u64) + 1
    };
    if count > MAX_LINES {
        ulib::puts("seq: too many\n");
        exit(1)
    }
    let mut v = first;
    let mut printed: u64 = 0;
    loop {
        if (inc > 0 && v > last) || (inc < 0 && v < last) {
            break;
        }
        Line::new().num(v as u64).str("\n").flush();
        printed += 1;
        v = match v.checked_add(inc) {
            Some(x) => x,
            None => break,
        };
    }
    let _ = printed;
    exit(0)
}
