//! `find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]`: walk
//! directories recursively and print matching paths.
//!
//! Paths default to `.` when none are given. Each path is printed (prefixed
//! by the argument as given, e.g. `./a`, `/tmp/a`), then its children in
//! filesystem order (no sorting). `-name PATTERN` keeps only entries whose
//! basename matches PATTERN, where `*` matches any run of UTF-8 units and `?`
//! matches one UTF-8 scalar / malformed unit (no character classes, no path
//! separators; the pattern is matched against the basename only). Directories
//! are descended without
//! holding their fd across recursion (each directory is snapshotted into a
//! small `Vec<DirEnt>` first); nesting is capped at depth 8 below each root
//! (`find: <path>: too deep`). Filesystem errors print `find: <path>:
//! not found` / `cannot open` / `cannot read` / `path too long` on stderr and
//! make the final exit status 1; otherwise 0. Bad usage (missing -name
//! argument) exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::alloc::vec::Vec;
use ulib::path::{Path, SYSCALL_PATH_MAX};
use ulib::{
    arg, close, exit, getdents, open_cstr, parse_num, stat, utf8_unit_len, write_all, DirEnt, Stat,
    KIND_DIR, KIND_FILE, O_RDONLY, STDERR_FILENO, STDOUT_FILENO,
};

const MAX_DEPTH: usize = 8;

fn error(path: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"find: ");
    write_all(STDERR_FILENO, path);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn glob_match(pat: &[u8], name: &[u8]) -> bool {
    let mut p = 0usize;
    let mut n = 0usize;
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while n < name.len() {
        if p < pat.len() && pat[p] == b'?' {
            p += 1;
            n += utf8_unit_len(&name[n..]);
        } else if p < pat.len() && pat[p] == name[n] {
            p += 1;
            n += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star = Some(p);
            p += 1;
            mark = n;
        } else if let Some(sp) = star {
            p = sp + 1;
            if mark >= name.len() {
                return false;
            }
            mark += utf8_unit_len(&name[mark..]);
            n = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

fn basename(display: &[u8]) -> &[u8] {
    let mut end = display.len();
    while end > 1 && display[end - 1] == b'/' {
        end -= 1;
    }
    let mut i = end;
    while i > 0 && display[i - 1] != b'/' {
        i -= 1;
    }
    &display[i..end]
}

/// `parent/name` into `out`; avoids `//` when parent is `/`.
fn join_display(parent: &[u8], name: &[u8], out: &mut [u8; 512]) -> Option<usize> {
    let mut plen = parent.len();
    while plen > 1 && parent[plen - 1] == b'/' {
        plen -= 1;
    }
    if plen == 1 && parent[0] == b'/' {
        let need = 1 + name.len();
        if need > out.len() {
            return None;
        }
        out[0] = b'/';
        out[1..need].copy_from_slice(name);
        return Some(need);
    }
    let need = plen + 1 + name.len();
    if need > out.len() {
        return None;
    }
    out[..plen].copy_from_slice(&parent[..plen]);
    out[plen] = b'/';
    out[plen + 1..need].copy_from_slice(name);
    Some(need)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    path: &Path,
    open: &CStr,
    display: &[u8],
    pattern: Option<&[u8]>,
    type_filter: Option<u64>,
    maxdepth: Option<u64>,
    depth: usize,
    status: &mut i32,
) {
    if let Some(m) = maxdepth {
        if depth as u64 > m {
            return;
        }
    }
    if depth > MAX_DEPTH {
        error(display, b"too deep");
        *status = 1;
        return;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(open, &mut st) < 0 {
        error(display, b"not found");
        *status = 1;
        return;
    }
    let type_ok = type_filter.is_none_or(|t| st.kind == t);
    if type_ok
        && pattern.is_none_or(|pat| glob_match(pat, basename(display)))
        && (!write_all(STDOUT_FILENO, display) || !write_all(STDOUT_FILENO, b"\n"))
    {
        *status = 1;
    }
    if st.kind != KIND_DIR as u64 {
        return;
    }
    if maxdepth == Some(depth as u64) {
        return;
    }
    let fd = open_cstr(open, O_RDONLY);
    if fd < 0 {
        error(display, b"cannot open");
        *status = 1;
        return;
    }
    let fd = fd as u64;
    let mut entries: Vec<DirEnt> = Vec::new();
    let mut buf = [DirEnt::EMPTY; 4];
    let mut ok = true;
    loop {
        let n = getdents(fd, &mut buf);
        if n < 0 {
            error(display, b"cannot read");
            *status = 1;
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        let mut k = 0usize;
        while k < n as usize {
            entries.push(buf[k]);
            k += 1;
        }
    }
    close(fd);
    if !ok {
        return;
    }
    for e in entries {
        let name = &e.name[..e.name_len as usize];
        let Some(child_path) = path.join(name) else {
            error(display, b"path too long");
            *status = 1;
            continue;
        };
        let mut disp = [0u8; 512];
        let Some(dlen) = join_display(display, name, &mut disp) else {
            error(display, b"path too long");
            *status = 1;
            continue;
        };
        if child_path.as_bytes().len() > SYSCALL_PATH_MAX {
            error(&disp[..dlen], b"path too long");
            *status = 1;
            continue;
        }
        walk(
            &child_path,
            child_path.as_cstr(),
            &disp[..dlen],
            pattern,
            type_filter,
            maxdepth,
            depth + 1,
            status,
        );
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut pattern: Option<&CStr> = None;
    let mut type_filter: Option<u64> = None;
    let mut maxdepth: Option<u64> = None;
    let mut paths: [Option<&CStr>; 16] = [None; 16];
    let mut npaths = 0usize;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        if a.to_bytes() == b"-name" {
            if i + 1 >= argc {
                write_all(
                    STDERR_FILENO,
                    b"usage: find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]\n",
                );
                exit(2);
            }
            i += 1;
            pattern = Some(unsafe { arg(argv, i) });
        } else if a.to_bytes() == b"-type" {
            if i + 1 >= argc {
                write_all(
                    STDERR_FILENO,
                    b"usage: find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]\n",
                );
                exit(2);
            }
            i += 1;
            let v = unsafe { arg(argv, i) }.to_bytes();
            type_filter = match v {
                b"f" => Some(KIND_FILE as u64),
                b"d" => Some(KIND_DIR as u64),
                _ => {
                    write_all(
                        STDERR_FILENO,
                        b"usage: find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]\n",
                    );
                    exit(2);
                }
            };
        } else if a.to_bytes() == b"-maxdepth" {
            if i + 1 >= argc {
                write_all(
                    STDERR_FILENO,
                    b"usage: find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]\n",
                );
                exit(2);
            }
            i += 1;
            let v = unsafe { arg(argv, i) }.to_bytes();
            match parse_num(v, u64::MAX) {
                Some(n) => maxdepth = Some(n),
                None => {
                    write_all(
                        STDERR_FILENO,
                        b"usage: find [path...] [-name PATTERN] [-type f|d] [-maxdepth N]\n",
                    );
                    exit(2);
                }
            }
        } else if a.to_bytes() == b"--" {
            i += 1;
            while i < argc {
                if npaths == paths.len() {
                    write_all(STDERR_FILENO, b"find: too many paths\n");
                    exit(2);
                }
                paths[npaths] = Some(unsafe { arg(argv, i) });
                npaths += 1;
                i += 1;
            }
            break;
        } else {
            if npaths == paths.len() {
                write_all(STDERR_FILENO, b"find: too many paths\n");
                exit(2);
            }
            paths[npaths] = Some(a);
            npaths += 1;
        }
        i += 1;
    }
    if npaths == 0 {
        paths[0] = Some(c".");
        npaths = 1;
    }
    let pat = pattern.map(|p| p.to_bytes());
    let mut status = 0i32;
    let mut k = 0usize;
    while k < npaths {
        let argp = match paths[k] {
            Some(p) => p,
            None => {
                k += 1;
                continue;
            }
        };
        let mut disp = [0u8; 512];
        let raw = argp.to_bytes();
        if raw.len() > disp.len() {
            error(raw, b"path too long");
            status = 1;
            k += 1;
            continue;
        }
        let mut dlen = raw.len();
        while dlen > 1 && raw[dlen - 1] == b'/' {
            dlen -= 1;
        }
        disp[..dlen].copy_from_slice(&raw[..dlen]);
        let Some(path) = Path::from_cstr(argp) else {
            error(&disp[..dlen], b"path too long");
            status = 1;
            k += 1;
            continue;
        };
        walk(
            &path,
            argp,
            &disp[..dlen],
            pat,
            type_filter,
            maxdepth,
            0,
            &mut status,
        );
        k += 1;
    }
    exit(if status != 0 { 1 } else { 0 })
}
