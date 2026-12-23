//! `env`: run a command in a modified environment, or list it.
//!
//! `env` (no arguments) lists the process environment (`SYS_ENV_DUMP`, one
//! `NAME=value` per line, slot order). `env NAME=value... COMMAND [ARG...]`
//! applies the assignments through `SYS_ENV_SET` (an empty value deletes),
//! resolves COMMAND through the kernel PATH (`env_get("PATH")`, the
//! historical `/:/bin` fallback) and `spawn`s it, waiting for its status.
//! No `-i` (a documented limit; the environment is inherited and modified,
//! never cleared).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, env_dump, env_get, env_set, exit, puts, spawn_flags, stat, wait_flags, ENV_MAX,
    ENV_NAME_MAX, ENV_VALUE_MAX, MAX_ARGC, STDOUT_FILENO,
};

fn usage() -> ! {
    puts("usage: env [NAME=value...] COMMAND [ARG...]\n");
    exit(2)
}

/// Copy of the shell's command lookup for a word without `/`: the exported
/// kernel `PATH` (':'-separated) when set, else `/` then `/bin`, `.elf`
/// appended unless the word already ends in it.
fn find_cmd(word: &[u8], out: &mut [u8; 272]) -> Option<usize> {
    let ext = word.len() >= 4 && word[word.len() - 4..] == *b".elf";
    if word.is_empty() {
        return None;
    }
    let mut path = [0u8; ENV_VALUE_MAX];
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
        let path = unsafe { CStr::from_bytes_with_nul_unchecked(&out[..=n]) };
        let mut st = ulib::Stat { size: 0, kind: 0 };
        if stat(path, &mut st) == 0 && st.kind == ulib::KIND_FILE as u64 {
            return Some(n);
        }
        d += 1;
    }
    None
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc == 1 {
        // List the environment.
        let mut buf = [0u8; ENV_NAME_MAX + ENV_VALUE_MAX + 1];
        let mut idx = 0u64;
        while idx < ENV_MAX as u64 {
            let n = env_dump(idx, &mut buf);
            if n <= 0 {
                break;
            }
            ulib::write_all(STDOUT_FILENO, &buf[..n as usize]);
            ulib::write_all(STDOUT_FILENO, b"\n");
            idx += 1;
        }
        exit(0)
    }
    // NAME=value... assignments first; the first argument without `=` (or
    // with `=` before any name character, like `BAD`) starts the command.
    let mut first_cmd = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        let Some(eq) = a.iter().position(|&b| b == b'=') else {
            first_cmd = i;
            break;
        };
        let name = &a[..eq];
        let value = &a[eq + 1..];
        if name.is_empty() || name.contains(&b'=') || name.len() >= ENV_NAME_MAX {
            puts("env: bad NAME=value\n");
            exit(1);
        }
        let mut nbuf = [0u8; ENV_NAME_MAX + 1];
        nbuf[..name.len()].copy_from_slice(name);
        let mut vbuf = [0u8; ENV_VALUE_MAX + 1];
        vbuf[..value.len()].copy_from_slice(value);
        // SAFETY: both buffers are NUL-terminated by the zero fill.
        let n = unsafe { CStr::from_bytes_with_nul_unchecked(&nbuf[..=name.len()]) };
        let v = unsafe { CStr::from_bytes_with_nul_unchecked(&vbuf[..=value.len()]) };
        if env_set(n, v) < 0 {
            ulib::puts("env: cannot set variable\n");
            exit(1);
        }
        first_cmd = i + 1;
        i += 1;
    }
    if first_cmd >= argc && argc > 1 {
        // Only assignments: the environment is modified and the process
        // exits 0 (like POSIX env).
        exit(0)
    }
    if first_cmd == 0 || first_cmd >= argc {
        usage();
    }
    // Resolve and spawn the command with the remaining argv.
    let word = unsafe { arg(argv, first_cmd) };
    let mut path = [0u8; 272];
    if word.to_bytes().contains(&b'/') {
        // A path is used as given, with `.elf` appended unless it ends in it
        // or exists without it.
        let w = word.to_bytes();
        let ext = w.len() >= 4 && w[w.len() - 4..] == *b".elf";
        let mut n = w.len();
        path[..w.len()].copy_from_slice(w);
        path[n] = 0;
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
        let mut st = ulib::Stat { size: 0, kind: 0 };
        if !ext && stat(p, &mut st) < 0 {
            path[n..n + 4].copy_from_slice(b".elf");
            n += 4;
            path[n] = 0;
        }
        let p = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
        let mut cargv: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
        let mut na = 0usize;
        let mut k = first_cmd;
        while k < argc && na < MAX_ARGC {
            cargv[na] = unsafe { arg(argv, k) };
            na += 1;
            k += 1;
        }
        let pid = spawn_flags(p, &cargv[..na], 0);
        if pid < 0 {
            ulib::puts("env: cannot spawn\n");
            exit(1);
        }
        let mut st2 = 0u64;
        let r = wait_flags(pid as u64, Some(&mut st2), 0);
        exit(if r == pid as i64 { st2 } else { 1 })
    }
    match find_cmd(word.to_bytes(), &mut path) {
        Some(n) => {
            // SAFETY: `find_cmd` wrote a NUL at `path[n]`.
            let p = unsafe { CStr::from_bytes_with_nul_unchecked(&path[..=n]) };
            let mut cargv: [&CStr; MAX_ARGC] = [c""; MAX_ARGC];
            let mut na = 0usize;
            let mut k = first_cmd;
            while k < argc && na < MAX_ARGC {
                cargv[na] = unsafe { arg(argv, k) };
                na += 1;
                k += 1;
            }
            let pid = spawn_flags(p, &cargv[..na], 0);
            if pid < 0 {
                ulib::puts("env: cannot spawn\n");
                exit(1);
            }
            let mut st2 = 0u64;
            let r = wait_flags(pid as u64, Some(&mut st2), 0);
            exit(if r == pid as i64 { st2 } else { 1 })
        }
        None => {
            ulib::puts("env: command not found\n");
            exit(127)
        }
    }
}
