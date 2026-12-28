//! `timeout SECONDS COMMAND [ARG...]`: run COMMAND, bounded by SECONDS.
//! On expiry the child is SIGKILLed, reaped and the exit status is 124
//! (GNU convention). Otherwise the child's status is passed through. A stop
//! is continued-waited until the deadline. The wait uses `wait_any` on the
//! child with the remaining milliseconds.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, exit, kill, puts, spawn_flags, wait_flags, wifstopped, WaitSpec, MAX_ARGC, SIGKILL,
    WAIT_ANY_CHILD,
};

const PATH_MAX: usize = 272;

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
    if argc < 3 {
        puts("usage: timeout SECONDS COMMAND [ARG...]\n");
        exit(2)
    }
    let secs = match parse_u64(unsafe { arg(argv, 1) }.to_bytes()) {
        Some(v) if (1..=86400).contains(&v) => v,
        _ => {
            ulib::puts("timeout: bad seconds\n");
            exit(2)
        }
    };
    // No job-control setup: the shell spawns this process foreground; the
    // bounded child inherits the group. A Ctrl-C reaches both (default
    // dispositions), which is the documented behavior.
    let word = unsafe { arg(argv, 2) };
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
                ulib::puts("timeout: command not found\n");
                exit(127)
            }
        }
    };
    let mut cargv: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
    let mut na = 0usize;
    let mut i = 2usize;
    while i < argc && na < MAX_ARGC {
        cargv[na] = unsafe { arg(argv, i) };
        na += 1;
        i += 1;
    }
    let pid = spawn_flags(path, &cargv[..na], 0);
    if pid < 0 {
        ulib::puts("timeout: cannot spawn\n");
        exit(1)
    }
    let deadline = ulib::uptime_ms() + secs * 1000;
    loop {
        let now = ulib::uptime_ms();
        if now >= deadline {
            let _ = kill(pid as u64, SIGKILL);
            let mut st = 0u64;
            let _ = wait_flags(pid as u64, Some(&mut st), 0);
            exit(124)
        }
        let entries = [WaitSpec {
            kind: WAIT_ANY_CHILD,
            id: pid as u64,
        }];
        let r = ulib::wait_any(&entries, deadline - now);
        if r == 0 {
            // The child is ready: reap or observe a stop/continue.
            let mut st = 0u64;
            let w = wait_flags(
                pid as u64,
                Some(&mut st),
                ulib::WUNTRACED | ulib::WCONTINUED,
            );
            if w == pid as i64 {
                if wifstopped(st) {
                    continue; // still alive; keep waiting out the deadline
                }
                exit(st)
            }
            continue;
        }
        if r == -2 {
            // Timeout: kill and reap.
            let _ = kill(pid as u64, SIGKILL);
            let mut st = 0u64;
            let _ = wait_flags(pid as u64, Some(&mut st), 0);
            exit(124)
        }
        continue;
    }
}
