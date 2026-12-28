//! `which NAME...`: print the full path of each command found through the
//! exported kernel `PATH` (`SYS_ENV_GET "PATH"`, ':'-separated) or the
//! historical `/`, `/bin` default when PATH is unset or empty. A word with
//! `/` is used as a path (with `.elf` appended unless it already ends in
//! `.elf` or names an existing file); other words get `.elf` appended.
//! Found names print one path per line on stdout; a missing name prints
//! `which: <name>: not found` on stderr and makes the exit status 1. No
//! arguments prints usage and exits 2. The lookup mirrors the shell's
//! `find_cmd`; shell builtins and functions are not visible to an external
//! process (documented limit).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{arg, env_get, exit, stat, write_all, Stat, KIND_FILE, STDERR_FILENO, STDOUT_FILENO};

const PATH_BUF: usize = 272;

fn usage() -> ! {
    write_all(STDERR_FILENO, b"usage: which NAME...\n");
    exit(2)
}

fn is_file(p: &CStr) -> bool {
    let mut st = Stat { size: 0, kind: 0 };
    stat(p, &mut st) == 0 && st.kind == KIND_FILE as u64
}

/// Resolve `word` like the shell's `find_cmd`: a word with `/` is a path
/// (with `.elf` appended unless it ends in `.elf` or exists as a file);
/// otherwise search the exported PATH (or `/`, `/bin` when PATH is unset).
fn find_cmd(word: &[u8], out: &mut [u8; PATH_BUF]) -> Option<usize> {
    if word.is_empty() {
        return None;
    }
    let ext = word.len() >= 4 && word[word.len() - 4..] == *b".elf";
    if word.contains(&b'/') {
        if word.len() + 5 >= out.len() {
            return None;
        }
        let mut n = word.len();
        out[..n].copy_from_slice(word);
        out[n] = 0;
        // SAFETY: out[n] is NUL and the slice has no other NULs.
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
        if !ext && !is_file(p) {
            out[n..n + 4].copy_from_slice(b".elf");
            n += 4;
            out[n] = 0;
        }
        // SAFETY: as above.
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
        return if is_file(p) { Some(n) } else { None };
    }
    let mut path = [0u8; 256];
    let plen = match env_get(c"PATH", &mut path) {
        n if n >= 0 => n as usize,
        _ => 0,
    };
    let mut segs: [&[u8]; 16] = [&b""[..]; 16];
    let mut nsegs = 0usize;
    if plen > 0 {
        let p = &path[..plen];
        let mut i = 0usize;
        while i <= p.len() && nsegs < segs.len() {
            let end = p[i..]
                .iter()
                .position(|&b| b == b':')
                .map(|k| i + k)
                .unwrap_or(p.len());
            if end > i {
                segs[nsegs] = &p[i..end];
                nsegs += 1;
            }
            i = end + 1;
        }
    } else {
        segs[0] = b"/";
        segs[1] = b"/bin";
        nsegs = 2;
    }
    let mut d = 0usize;
    while d < nsegs {
        let dir = segs[d];
        if dir.len() + word.len() + 5 >= out.len() {
            d += 1;
            continue;
        }
        let mut n = dir.len();
        out[..dir.len()].copy_from_slice(dir);
        if dir[dir.len() - 1] != b'/' {
            out[n] = b'/';
            n += 1;
        }
        out[n..n + word.len()].copy_from_slice(word);
        n += word.len();
        if !ext {
            out[n..n + 4].copy_from_slice(b".elf");
            n += 4;
        }
        out[n] = 0;
        // SAFETY: out[n] is NUL and the slice has no other NULs.
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
        if is_file(p) {
            return Some(n);
        }
        d += 1;
    }
    None
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        usage();
    }
    let mut status = 0u64;
    let mut i = 1usize;
    while i < argc {
        let name = unsafe { arg(argv, i) }.to_bytes();
        let mut out = [0u8; PATH_BUF];
        match find_cmd(name, &mut out) {
            Some(n) => {
                write_all(STDOUT_FILENO, &out[..n]);
                write_all(STDOUT_FILENO, b"\n");
            }
            None => {
                write_all(STDERR_FILENO, b"which: ");
                write_all(STDERR_FILENO, name);
                write_all(STDERR_FILENO, b": not found\n");
                status = 1;
            }
        }
        i += 1;
    }
    exit(status)
}
