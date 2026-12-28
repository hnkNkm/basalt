//! `dd if=IN of=OUT [bs=N] [count=N] [skip=N] [seek=N]`: copy count blocks
//! of bs bytes (default 512) from IN (default stdin) to OUT (default
//! stdout), skipping seek blocks in the input and seeking seek blocks in
//! the output. `bs` may be up to 1 MiB (one bounded heap allocation held for
//! the run); count up to 1,000,000. `skip`/`seek` are block counts, not
//! bytes. No `conv=` options (documented limit). Reports `<in> bytes in,
//! <out> bytes out` on stderr, exit 0; an open/read/write error exits 1;
//! unknown operands are usage (2).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, close, exit, lseek, open_cstr, puts, read, write_all, O_CREAT, O_RDONLY, O_TRUNC,
    O_WRONLY, SEEK_SET, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
};

const MAX_BS: u64 = 1024 * 1024;
const MAX_COUNT: u64 = 1_000_000;

fn usage() -> ! {
    puts("usage: dd if=IN of=OUT [bs=N] [count=N] [skip=N] [seek=N]\n");
    exit(2)
}

/// Strict decimal u64.
fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(v)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut inpath = [0u8; 256];
    let mut inpath_len = 0usize;
    let mut outpath = [0u8; 256];
    let mut outpath_len = 0usize;
    let mut bs: u64 = 512;
    let mut count: u64 = u64::MAX; // all of the input
    let mut skip: u64 = 0;
    let mut seek: u64 = 0;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        let (key, value) = match a.iter().position(|&b| b == b'=') {
            Some(k) => (&a[..k], &a[k + 1..]),
            None => usage(),
        };
        let num = |v: &[u8]| -> u64 {
            parse_u64(v).unwrap_or_else(|| {
                puts("dd: bad number\n");
                exit(2)
            })
        };
        match key {
            b"if" => {
                if value.len() >= inpath.len() {
                    puts("dd: path too long\n");
                    exit(1)
                }
                inpath[..value.len()].copy_from_slice(value);
                inpath_len = value.len();
            }
            b"of" => {
                if value.len() >= outpath.len() {
                    puts("dd: path too long\n");
                    exit(1)
                }
                outpath[..value.len()].copy_from_slice(value);
                outpath_len = value.len();
            }
            b"bs" => {
                bs = num(value);
                if bs == 0 || bs > MAX_BS {
                    puts("dd: bad bs\n");
                    exit(2)
                }
            }
            b"count" => {
                count = num(value);
                if count > MAX_COUNT {
                    puts("dd: bad count\n");
                    exit(2)
                }
            }
            b"skip" => skip = num(value),
            b"seek" => seek = num(value),
            _ => usage(),
        }
        i += 1;
    }
    // SAFETY (both): NUL-terminated by the zero fill.
    let input = if inpath_len > 0 {
        inpath[inpath_len] = 0;
        Some(unsafe { CStr::from_bytes_with_nul_unchecked(&inpath[..=inpath_len]) })
    } else {
        None
    };
    let output = if outpath_len > 0 {
        outpath[outpath_len] = 0;
        Some(unsafe { CStr::from_bytes_with_nul_unchecked(&outpath[..=outpath_len]) })
    } else {
        None
    };
    let in_fd = match input {
        Some(p) => {
            let fd = open_cstr(p, O_RDONLY);
            if fd < 0 {
                puts("dd: cannot open input\n");
                exit(1)
            }
            fd as u64
        }
        None => STDIN_FILENO,
    };
    let out_fd = match output {
        Some(p) => {
            let fd = open_cstr(p, O_WRONLY | O_CREAT | O_TRUNC);
            if fd < 0 {
                puts("dd: cannot open output\n");
                exit(1)
            }
            fd as u64
        }
        None => STDOUT_FILENO,
    };
    // skip/seek are block counts.
    if skip > 0 {
        let off = skip.saturating_mul(bs);
        if off > 0 && lseek(in_fd, off, SEEK_SET) < 0 {
            // A pipe cannot seek: read and discard instead.
            let mut junk = [0u8; 4096];
            let mut left = off;
            while left > 0 {
                let want = left.min(junk.len() as u64) as usize;
                let n = read(in_fd, &mut junk[..want]);
                if n <= 0 {
                    break;
                }
                left -= n as u64;
            }
        }
    }
    if seek > 0 {
        let off = seek.saturating_mul(bs);
        if off > 0 && lseek(out_fd, off, SEEK_SET) < 0 {
            // Not seekable (stdout pipe): error out rather than corrupt.
            puts("dd: cannot seek output\n");
            exit(1)
        }
    }
    // One bounded buffer for the run (a single heap allocation of `bs`
    // bytes, held until exit frees it with the address space).
    let mut buf = ulib::alloc::vec![0u8; bs as usize];
    let mut in_bytes: u64 = 0;
    let mut out_bytes: u64 = 0;
    let mut blocks: u64 = 0;
    let mut ok = true;
    while blocks < count {
        let want = buf.len();
        let mut got = 0usize;
        while got < want {
            let n = read(in_fd, &mut buf[got..]);
            if n < 0 {
                puts("dd: read error\n");
                ok = false;
                break;
            }
            if n == 0 {
                break;
            }
            got += n as usize;
        }
        if got == 0 || !ok {
            break;
        }
        in_bytes += got as u64;
        // One write per block; a pipe takes at most a chunk per call.
        if !write_all(out_fd, &buf[..got]) {
            puts("dd: write error\n");
            ok = false;
            break;
        }
        out_bytes += got as u64;
        blocks += 1;
        if got < want {
            break; // a short read means EOF
        }
    }
    if output.is_some() {
        close(out_fd);
    }
    if input.is_some() {
        close(in_fd);
    }
    let mut line = [0u8; 64];
    let mut len = 0usize;
    let mut push = |chunk: &[u8]| {
        if len + chunk.len() <= line.len() {
            line[len..len + chunk.len()].copy_from_slice(chunk);
            len += chunk.len();
        }
    };
    let mut digits = [0u8; 20];
    let mut put_num = |v: u64, push: &mut dyn FnMut(&[u8])| {
        let mut d = digits.len();
        let mut x = v;
        loop {
            d -= 1;
            digits[d] = b'0' + (x % 10) as u8;
            x /= 10;
            if x == 0 {
                break;
            }
        }
        push(&digits[d..]);
    };
    put_num(in_bytes, &mut push);
    push(b" bytes in, ");
    put_num(out_bytes, &mut push);
    push(b" bytes out\n");
    let _ = write_all(STDERR_FILENO, &line[..len]);
    exit(if ok { 0 } else { 1 })
}
