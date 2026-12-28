//! `mktemp [-d] [TEMPLATE]`: create a unique file (default `/tmp/tmp.XXXXXX`)
//! in tmpfs and print its name. The trailing run of `X`s in TEMPLATE is
//! replaced by `<pid-hex>-<attempt>`; with no `X` run the whole name is kept
//! and created as given. `-d` creates a directory instead. Files use
//! `O_WRONLY | O_CREAT | O_EXCL`, so creation is atomic and an existing name
//! fails before the next attempt is tried; directories rely on `mkdir`'s
//! exclusive existence check with the same retry. Fails with
//! `mktemp: cannot create` exit 1, usage 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{arg, close, exit, getpid, mkdir, open_cstr, puts, Line, O_CREAT, O_EXCL, O_WRONLY};

const PATH_MAX: usize = 256;
const MAX_ATTEMPTS: u64 = 100;

fn usage() -> ! {
    puts("usage: mktemp [-d] [TEMPLATE]\n");
    exit(2)
}

/// Build attempt `attempt`'s name: the template with its trailing `X` run
/// replaced by `<pid-hex>-<attempt>`. A template without a trailing `X` run
/// is used as given. Returns the name length, or None when it cannot fit.
fn build_name(name: &[u8], attempt: u64, out: &mut [u8; PATH_MAX]) -> Option<usize> {
    // The first byte after the trailing `X` run (0 = the name is all X).
    let cut = name.iter().rposition(|&b| b != b'X').map_or(0, |k| k + 1);
    if cut == name.len() {
        // No `X` run: the template is the name.
        if name.len() >= out.len() {
            return None;
        }
        out[..name.len()].copy_from_slice(name);
        return Some(name.len());
    }
    let prefix = &name[..cut];
    let pid = getpid() as u64;
    let mut digits = [0u8; 16];
    let mut k = digits.len();
    let mut v = pid;
    loop {
        k -= 1;
        digits[k] = b"0123456789abcdef"[(v % 16) as usize];
        v /= 16;
        if v == 0 {
            break;
        }
    }
    let dh = &digits[k..];
    let mut ad = [0u8; 20];
    let mut ak = ad.len();
    let mut av = attempt;
    loop {
        ak -= 1;
        ad[ak] = b'0' + (av % 10) as u8;
        av /= 10;
        if av == 0 {
            break;
        }
    }
    let ad = &ad[ak..];
    // Room for the suffix and the NUL `_start` appends.
    if prefix.len() + dh.len() + 1 + ad.len() >= out.len() {
        return None;
    }
    out[..prefix.len()].copy_from_slice(prefix);
    let mut n = prefix.len();
    out[n..n + dh.len()].copy_from_slice(dh);
    n += dh.len();
    out[n] = b'-';
    n += 1;
    out[n..n + ad.len()].copy_from_slice(ad);
    n += ad.len();
    Some(n)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut dir_mode = false;
    let mut next = 1usize;
    if next < argc && unsafe { arg(argv, next) }.to_bytes() == b"-d" {
        dir_mode = true;
        next += 1;
    }
    if argc - next > 1 {
        usage();
    }
    let template: &[u8] = if next < argc {
        unsafe { arg(argv, next) }.to_bytes()
    } else {
        b"/tmp/tmp.XXXXXX"
    };
    if template.is_empty() || template.len() >= PATH_MAX {
        ulib::puts("mktemp: template too long\n");
        exit(1)
    }
    let has_x = template
        .iter()
        .rposition(|&b| b != b'X')
        .map_or(0, |k| k + 1)
        != template.len();
    let attempts = if has_x { MAX_ATTEMPTS } else { 1 };
    let mut name = [0u8; PATH_MAX];
    let mut created = None;
    for attempt in 0..attempts {
        let Some(n) = build_name(template, attempt, &mut name) else {
            ulib::puts("mktemp: template too long\n");
            exit(1)
        };
        name[n] = 0;
        // SAFETY: `name` is NUL-terminated at `n`.
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(&name[..=n]) };
        let ok = if dir_mode {
            mkdir(path) >= 0
        } else {
            let fd = open_cstr(path, O_WRONLY | O_CREAT | O_EXCL);
            if fd >= 0 {
                close(fd as u64);
                true
            } else {
                false
            }
        };
        if ok {
            created = Some(n);
            break;
        }
    }
    let Some(n) = created else {
        ulib::puts("mktemp: cannot create\n");
        exit(1)
    };
    Line::new().bytes(&name[..n]).str("\n").flush();
    exit(0)
}
