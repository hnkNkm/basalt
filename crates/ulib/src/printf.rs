//! Shared `printf`-style formatting for the shell builtin, `printf.elf` and
//! `awk` (one engine, three consumers; the rlib is function-GC'd so unused
//! binaries do not grow).
//!
//! Supported conversions: `%s %c %d %i %u %x %X %%` plus the escapes
//! `\n \t \r \\` in the FORMAT string only (arguments are never escaped).
//! No width, precision or flags (documented limit). `%d`/`%i`/`%u` accept an
//! optional `+`/`-` sign and are rendered as signed/unsigned 64-bit; a
//! non-numeric argument is an error (strict, like `parse_i64_strict`).
//! Missing arguments expand empty (and 0 for numeric conversions); extra
//! arguments are ignored. The engine never allocates: output goes through
//! the `out` callback in bounded chunks.

/// One formatting error (reported by the caller with its own prefix).
#[derive(Clone, Copy, PartialEq)]
pub enum PrintfError {
    /// A `%` conversion letter this engine does not support.
    BadConversion,
    /// A numeric conversion whose argument is not a strict integer.
    InvalidNumber,
}

fn push_num(out: &mut dyn FnMut(&[u8]), neg: bool, mag: u64, upper: bool, base: u8) {
    let mut digits = [0u8; 20];
    let mut n = 0usize;
    let alpha: &[u8; 16] = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut v = mag;
    loop {
        digits[n] = alpha[(v % base as u64) as usize];
        n += 1;
        v /= base as u64;
        if v == 0 {
            break;
        }
    }
    let mut buf = [0u8; 22];
    let mut len = 0usize;
    if neg {
        buf[0] = b'-';
        len = 1;
    }
    while n > 0 {
        n -= 1;
        buf[len] = digits[n];
        len += 1;
    }
    out(&buf[..len]);
}

/// Parse a strict signed decimal (optional +/-, digits only).
fn parse_int(s: &[u8]) -> Option<i64> {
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

/// Format `fmt` with `args`, sending output through `out` in bounded pieces.
/// The format string consumes arguments left to right; one pass only (no
/// POSIX re-use of the format for extra arguments -- the caller loops).
pub fn format_write(
    fmt: &[u8],
    args: &[&[u8]],
    out: &mut dyn FnMut(&[u8]),
) -> Result<(), PrintfError> {
    let mut ai = 0usize;
    let mut i = 0usize;
    while i < fmt.len() {
        let b = fmt[i];
        if b == b'\\' && i + 1 < fmt.len() {
            match fmt[i + 1] {
                b'n' => out(b"\n"),
                b't' => out(b"\t"),
                b'r' => out(b"\r"),
                b'\\' => out(b"\\"),
                _ => {
                    out(b"\\");
                    out(&fmt[i + 1..i + 2]);
                }
            }
            i += 2;
            continue;
        }
        if b != b'%' {
            // Emit the run of literal bytes up to the next `\` or `%` whole.
            let start = i;
            while i < fmt.len() && fmt[i] != b'%' && fmt[i] != b'\\' {
                i += 1;
            }
            out(&fmt[start..i]);
            continue;
        }
        // `%` conversion.
        i += 1;
        if i >= fmt.len() {
            return Err(PrintfError::BadConversion);
        }
        let conv = fmt[i];
        i += 1;
        match conv {
            b'%' => out(b"%"),
            b's' => {
                let a = args.get(ai).copied().unwrap_or(&b""[..]);
                ai += 1;
                out(a);
            }
            b'c' => {
                let a = args.get(ai).copied().unwrap_or(&b""[..]);
                ai += 1;
                out(&a[..1.min(a.len())]);
            }
            b'd' | b'i' => {
                let a = args.get(ai).copied().unwrap_or(&b"0"[..]);
                ai += 1;
                let v = parse_int(a).ok_or(PrintfError::InvalidNumber)?;
                let (neg, mag) = if v < 0 {
                    (true, v.wrapping_neg() as u64)
                } else {
                    (false, v as u64)
                };
                push_num(out, neg, mag, false, 10);
            }
            b'u' => {
                let a = args.get(ai).copied().unwrap_or(&b"0"[..]);
                ai += 1;
                let v = parse_int(a).ok_or(PrintfError::InvalidNumber)?;
                push_num(out, false, v as u64, false, 10);
            }
            b'x' | b'X' => {
                let a = args.get(ai).copied().unwrap_or(&b"0"[..]);
                ai += 1;
                let v = parse_int(a).ok_or(PrintfError::InvalidNumber)?;
                push_num(out, false, v as u64, conv == b'X', 16);
            }
            _ => return Err(PrintfError::BadConversion),
        }
    }
    Ok(())
}
