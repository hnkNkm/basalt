//! `du [path]`: recursively sum the sizes of files below `path` (default
//! `.`) and print `<total_bytes> <path>` on stdout. Uses `stat`/`getdents`
//! (`SYS_STAT` + `SYS_GETDENTS`), snapshots one directory at a time and caps
//! recursion at depth 8 like `find` (filesystem order, no sorting). Works on
//! FAT and tmpfs (directory entries report size 0). Errors print
//! `du: <path>: <reason>` on stderr and make the exit status 1; usage exits 2.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::alloc::vec::Vec;
use ulib::path::{Path, SYSCALL_PATH_MAX};
use ulib::{
    arg, close, exit, getdents, open_cstr, stat, write_all, DirEnt, Line, Stat, KIND_DIR, O_RDONLY,
    STDERR_FILENO,
};

const MAX_DEPTH: usize = 8;

fn error(path: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"du: ");
    write_all(STDERR_FILENO, path);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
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

fn walk(path: &Path, open: &CStr, display: &[u8], depth: usize, status: &mut i32) -> u64 {
    if depth > MAX_DEPTH {
        error(display, b"too deep");
        *status = 1;
        return 0;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(open, &mut st) < 0 {
        error(display, b"not found");
        *status = 1;
        return 0;
    }
    if st.kind != KIND_DIR as u64 {
        return st.size;
    }
    let fd = open_cstr(open, O_RDONLY);
    if fd < 0 {
        error(display, b"cannot open");
        *status = 1;
        return 0;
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
        for e in &buf[..n as usize] {
            entries.push(*e);
        }
    }
    close(fd);
    if !ok {
        return 0;
    }
    let mut total = 0u64;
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
        total = total.saturating_add(walk(
            &child_path,
            child_path.as_cstr(),
            &disp[..dlen],
            depth + 1,
            status,
        ));
    }
    total
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc > 2 {
        write_all(STDERR_FILENO, b"usage: du [path]\n");
        exit(2);
    }
    let argp = if argc == 2 {
        unsafe { arg(argv, 1) }
    } else {
        c"."
    };
    let raw = argp.to_bytes();
    if raw.len() > 512 {
        error(raw, b"path too long");
        exit(1);
    }
    let mut dlen = raw.len();
    while dlen > 1 && raw[dlen - 1] == b'/' {
        dlen -= 1;
    }
    let Some(path) = Path::from_cstr(argp) else {
        error(&raw[..dlen], b"path too long");
        exit(1);
    };
    let mut st = Stat { size: 0, kind: 0 };
    if stat(argp, &mut st) < 0 {
        error(&raw[..dlen], b"not found");
        exit(1);
    }
    let mut status = 0i32;
    let total = walk(&path, argp, &raw[..dlen], 0, &mut status);
    Line::new()
        .num(total)
        .str(" ")
        .bytes(&raw[..dlen])
        .str("\n")
        .flush();
    exit(if status != 0 { 1 } else { 0 })
}
