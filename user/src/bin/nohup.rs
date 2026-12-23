//! `nohup COMMAND [ARG...]`: ignore SIGHUP (a kernel-tracked signal that
//! survives `exec`) and replace this process with COMMAND (resolved through
//! PATH). No `nohup.out` redirection (a documented limit): the command
//! inherits this process's stdout. `exec` keeps SIG_IGN dispositions, so the
//! ignored SIGHUP persists in the new image.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{arg, exec, exit, puts, sig_ignore, MAX_ARGC, SIG_HUP};

const PATH_MAX: usize = 272;

/// The standard command lookup (PATH then `/:/bin`, `.elf` appended).
fn find_cmd(word: &[u8], out: &mut [u8; PATH_MAX]) -> Option<usize> {
    let ext = word.len() >= 4 && word[word.len() - 4..] == *b".elf";
    if word.is_empty() {
        return None;
    }
    let mut path = [0u8; 256];
    let plen = match ulib::env_get(c"PATH", &mut path) {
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
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
        let mut st = ulib::Stat { size: 0, kind: 0 };
        if ulib::stat(path, &mut st) == 0 && st.kind == ulib::KIND_FILE as u64 {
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
        puts("usage: nohup COMMAND [ARG...]\n");
        exit(2)
    }
    let _ = sig_ignore(SIG_HUP);
    let word = unsafe { arg(argv, 1) };
    let w = word.to_bytes();
    let mut pathbuf = [0u8; PATH_MAX];
    let path: &CStr = if w.contains(&b'/') {
        let ext = w.len() >= 4 && w[w.len() - 4..] == *b".elf";
        pathbuf[..w.len()].copy_from_slice(w);
        let mut n = w.len();
        pathbuf[n] = 0;
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&pathbuf[..=n]) };
        let mut st = ulib::Stat { size: 0, kind: 0 };
        if !ext && ulib::stat(p, &mut st) < 0 {
            pathbuf[n..n + 4].copy_from_slice(b".elf");
            n += 4;
            pathbuf[n] = 0;
        }
        unsafe { CStr::from_bytes_with_nul_unchecked(&pathbuf[..=n]) }
    } else {
        match find_cmd(w, &mut pathbuf) {
            Some(n) => unsafe { CStr::from_bytes_with_nul_unchecked(&pathbuf[..=n]) },
            None => {
                ulib::puts("nohup: command not found\n");
                exit(127)
            }
        }
    };
    // argv for the new image: [word, arg2, ...].
    let mut cargv: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
    let mut na = 0usize;
    let mut i = 1usize;
    while i < argc && na < cargv.len() {
        cargv[na] = unsafe { arg(argv, i) };
        na += 1;
        i += 1;
    }
    let _ = exec(path, &cargv[..na]);
    // exec returns only on failure.
    ulib::puts("nohup: cannot exec\n");
    exit(1)
}
