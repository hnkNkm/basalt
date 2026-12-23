//! Shared recursive copy/remove helpers for `cp -r`, `mv`, and `rm -r`.
//!
//! The helpers are deliberately private to `ulib`: they use a 4 KiB copy
//! buffer, snapshot one directory's names at a time into a `Vec<DirEnt>` (no
//! fd and no kernel buffer is held across recursion), and cap recursion at
//! [`MAX_DEPTH`]. They never remove a source on a copy failure, and a failed
//! traversal leaves a partial destination/source as documented by the tools.
//!
//! Each operation takes both a [`Path`] (for comparisons/display) and the
//! `CStr` actually passed to the syscall. The top-level caller passes the
//! original user argument (so a short relative path in a cwd longer than 255
//! bytes still works); recursive children pass their normalized absolute
//! path and are checked against the kernel's 255-byte input limit.

use crate::alloc::vec::Vec;
use crate::atomic::AtomicFile;
use crate::path::{Path, SYSCALL_PATH_MAX};
use crate::{
    close, getdents, mkdir, open_cstr, read, report, rmdir, stat, unlink, write_all, DirEnt, Stat,
    KIND_DIR, O_RDONLY,
};
use core::ffi::CStr;

/// Maximum nesting below the tool's root argument (root itself is depth 0).
pub const MAX_DEPTH: usize = 8;

fn open_path_ok(p: &CStr, display: &Path, prog: &str) -> bool {
    if p.to_bytes().len() > SYSCALL_PATH_MAX {
        report(prog, display.as_cstr(), "path too long");
        return false;
    }
    true
}

pub fn copy_file(src: &Path, src_open: &CStr, dst: &Path, dst_open: &CStr, prog: &str) -> bool {
    if !open_path_ok(src_open, src, prog) || !open_path_ok(dst_open, dst, prog) {
        return false;
    }
    let from = open_cstr(src_open, O_RDONLY);
    if from < 0 {
        report(prog, src.as_cstr(), "cannot open");
        return false;
    }
    // Copy into a temp in the destination directory and commit with
    // close/sync/rename/sync so a failed copy never destroys an existing dst.
    let af = match AtomicFile::create(dst_open) {
        Ok(af) => af,
        Err(_) => {
            report(prog, dst.as_cstr(), "cannot open");
            close(from as u64);
            return false;
        }
    };
    let from = from as u64;
    let to = af.fd();
    let mut buf = [0u8; 4096];
    let mut ok = true;
    loop {
        let n = read(from, &mut buf);
        if n < 0 {
            report(prog, src.as_cstr(), "read error");
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        if !write_all(to, &buf[..n as usize]) {
            report(prog, dst.as_cstr(), "write error");
            ok = false;
            break;
        }
    }
    close(from);
    if !ok {
        af.abort();
        return false;
    }
    if af.commit(dst_open).is_err() {
        report(prog, dst.as_cstr(), "write error");
        return false;
    }
    true
}

fn snapshot(dir: &Path, open: &CStr, prog: &str) -> Option<Vec<DirEnt>> {
    let fd = open_cstr(open, O_RDONLY);
    if fd < 0 {
        report(prog, dir.as_cstr(), "cannot open");
        return None;
    }
    let fd = fd as u64;
    let mut out: Vec<DirEnt> = Vec::new();
    let mut buf = [DirEnt::EMPTY; 4];
    let mut ok = true;
    loop {
        let n = getdents(fd, &mut buf);
        if n < 0 {
            report(prog, dir.as_cstr(), "cannot read");
            ok = false;
            break;
        }
        if n == 0 {
            break;
        }
        for e in &buf[..n as usize] {
            out.push(*e);
        }
    }
    close(fd);
    if ok {
        Some(out)
    } else {
        None
    }
}

pub fn copy_tree(
    src: &Path,
    src_open: &CStr,
    dst: &Path,
    dst_open: &CStr,
    depth: usize,
    prog: &str,
) -> bool {
    if depth > MAX_DEPTH {
        report(prog, src.as_cstr(), "too deep");
        return false;
    }
    if !open_path_ok(src_open, src, prog) || !open_path_ok(dst_open, dst, prog) {
        return false;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(src_open, &mut st) < 0 {
        report(prog, src.as_cstr(), "not found");
        return false;
    }
    if st.kind != KIND_DIR as u64 {
        report(prog, src.as_cstr(), "is not a directory");
        return false;
    }
    if stat(dst_open, &mut st) < 0 {
        if mkdir(dst_open) < 0 {
            report(prog, dst.as_cstr(), "cannot create");
            return false;
        }
    } else if st.kind != KIND_DIR as u64 {
        report(prog, dst.as_cstr(), "is a file");
        return false;
    }
    let Some(entries) = snapshot(src, src_open, prog) else {
        return false;
    };
    let mut ok = true;
    for e in entries {
        let name = &e.name[..e.name_len as usize];
        let Some(child_src) = src.join(name) else {
            report(prog, src.as_cstr(), "path too long");
            ok = false;
            continue;
        };
        let Some(child_dst) = dst.join(name) else {
            report(prog, dst.as_cstr(), "path too long");
            ok = false;
            continue;
        };
        if e.kind == KIND_DIR {
            if !copy_tree(
                &child_src,
                child_src.as_cstr(),
                &child_dst,
                child_dst.as_cstr(),
                depth + 1,
                prog,
            ) {
                ok = false;
            }
        } else if !copy_file(
            &child_src,
            child_src.as_cstr(),
            &child_dst,
            child_dst.as_cstr(),
            prog,
        ) {
            ok = false;
        }
    }
    ok
}

pub fn remove_tree(path: &Path, open: &CStr, depth: usize, prog: &str) -> bool {
    if depth > MAX_DEPTH {
        report(prog, path.as_cstr(), "too deep");
        return false;
    }
    if !open_path_ok(open, path, prog) {
        return false;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(open, &mut st) < 0 {
        report(prog, path.as_cstr(), "not found");
        return false;
    }
    if st.kind != KIND_DIR as u64 {
        if unlink(open) < 0 {
            report(prog, path.as_cstr(), "cannot remove");
            return false;
        }
        return true;
    }
    let Some(entries) = snapshot(path, open, prog) else {
        return false;
    };
    let mut ok = true;
    for e in entries {
        let name = &e.name[..e.name_len as usize];
        let Some(child) = path.join(name) else {
            report(prog, path.as_cstr(), "path too long");
            ok = false;
            continue;
        };
        if !remove_tree(&child, child.as_cstr(), depth + 1, prog) {
            ok = false;
        }
    }
    if rmdir(open) < 0 {
        report(prog, path.as_cstr(), "cannot remove");
        ok = false;
    }
    ok
}
