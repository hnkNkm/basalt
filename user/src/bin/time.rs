//! `time COMMAND [ARG...]`: run COMMAND and report the elapsed wall time to
//! STDERR as `real <ms>ms` (one line, one write; stdout stays the
//! command's). The exit status is the command's. The millisecond count uses
//! `uptime_ms` before/after (10 ms tick granularity, like the boot shard's
//! sleep/uptime exception); the output shape is deterministic, the number is
//! not.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{arg, exit, puts, spawn_flags, uptime_ms, wait_flags, MAX_ARGC, STDERR_FILENO};

const PATH_MAX: usize = 272;

/// Copy of the standard command lookup (`PATH` then `/:/bin`, `.elf`
/// appended unless present or the word already ends in it).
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
        puts("usage: time COMMAND [ARG...]\n");
        exit(2)
    }
    // No job-control setup here: the shell spawns this process foreground
    // (SPAWN_PGID_NEW_FG) with fresh default dispositions; the child keeps
    // the inherited group and the tty discipline. A standalone `time`
    // (from the kernel shell) also works with the inherited defaults.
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
                ulib::puts("time: command not found\n");
                exit(127)
            }
        }
    };
    let mut cargv: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
    let mut na = 0usize;
    let mut i = 1usize;
    while i < argc && na < MAX_ARGC {
        cargv[na] = unsafe { arg(argv, i) };
        na += 1;
        i += 1;
    }
    let before = uptime_ms();
    let pid = spawn_flags(path, &cargv[..na], 0);
    if pid < 0 {
        ulib::puts("time: cannot spawn\n");
        exit(1)
    }
    let mut st = 0u64;
    let _ = wait_flags(pid as u64, Some(&mut st), 0);
    let after = uptime_ms();
    // One write so the line cannot interleave with the child's output.
    let mut digits = [0u8; 20];
    let mut v = after.saturating_sub(before);
    let mut k = digits.len();
    loop {
        k -= 1;
        digits[k] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let mut line = [0u8; 32];
    let mut len = 0usize;
    line[len..len + 5].copy_from_slice(b"real ");
    len += 5;
    line[len..len + (digits.len() - k)].copy_from_slice(&digits[k..]);
    len += digits.len() - k;
    line[len..len + 3].copy_from_slice(b"ms\n");
    len += 3;
    let _ = ulib::write_all(STDERR_FILENO, &line[..len]);
    exit(st)
}
