//! Shared recursive copy/remove helpers for `cp -r`, `mv`, and `rm -r`.
//!
//! The helpers are deliberately private to `ulib`: they use a 4 KiB copy
//! buffer, snapshot one directory's names at a time into a `Vec<DirEnt>` (no
//! fd and no kernel buffer is held across recursion), and cap recursion at
//! [`MAX_DEPTH`]. They never remove a source on a copy failure, and a failed
//! traversal leaves a partial destination/source as documented by the tools.

use crate::alloc::vec::Vec;
use crate::path::Path;
use crate::{
    close, getdents, mkdir, open_cstr, read, report, rmdir, stat, unlink, write_all, DirEnt, Stat,
    KIND_DIR, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY,
};

/// Maximum nesting below the tool's root argument (root itself is depth 0).
pub const MAX_DEPTH: usize = 8;

pub fn copy_file(src: &Path, dst: &Path, prog: &str) -> bool {
    let from = open_cstr(src.as_cstr(), O_RDONLY);
    if from < 0 {
        report(prog, src.as_cstr(), "cannot open");
        return false;
    }
    let to = open_cstr(dst.as_cstr(), O_WRONLY | O_CREAT | O_TRUNC);
    if to < 0 {
        report(prog, dst.as_cstr(), "cannot open");
        close(from as u64);
        return false;
    }
    let (from, to) = (from as u64, to as u64);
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
    if close(to) < 0 && ok {
        report(prog, dst.as_cstr(), "write error");
        ok = false;
    }
    ok
}

fn snapshot(dir: &Path, prog: &str) -> Option<Vec<DirEnt>> {
    let fd = open_cstr(dir.as_cstr(), O_RDONLY);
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

pub fn copy_tree(src: &Path, dst: &Path, depth: usize, prog: &str) -> bool {
    if depth > MAX_DEPTH {
        report(prog, src.as_cstr(), "too deep");
        return false;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(src.as_cstr(), &mut st) < 0 {
        report(prog, src.as_cstr(), "not found");
        return false;
    }
    if st.kind != KIND_DIR as u64 {
        report(prog, src.as_cstr(), "is not a directory");
        return false;
    }
    if stat(dst.as_cstr(), &mut st) < 0 {
        if mkdir(dst.as_cstr()) < 0 {
            report(prog, dst.as_cstr(), "cannot create");
            return false;
        }
    } else if st.kind != KIND_DIR as u64 {
        report(prog, dst.as_cstr(), "is a file");
        return false;
    }
    let Some(entries) = snapshot(src, prog) else {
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
            if !copy_tree(&child_src, &child_dst, depth + 1, prog) {
                ok = false;
            }
        } else if !copy_file(&child_src, &child_dst, prog) {
            ok = false;
        }
    }
    ok
}

pub fn remove_tree(path: &Path, depth: usize, prog: &str) -> bool {
    if depth > MAX_DEPTH {
        report(prog, path.as_cstr(), "too deep");
        return false;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(path.as_cstr(), &mut st) < 0 {
        report(prog, path.as_cstr(), "not found");
        return false;
    }
    if st.kind != KIND_DIR as u64 {
        if unlink(path.as_cstr()) < 0 {
            report(prog, path.as_cstr(), "cannot remove");
            return false;
        }
        return true;
    }
    let Some(entries) = snapshot(path, prog) else {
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
        if !remove_tree(&child, depth + 1, prog) {
            ok = false;
        }
    }
    if rmdir(path.as_cstr()) < 0 {
        report(prog, path.as_cstr(), "cannot remove");
        ok = false;
    }
    ok
}
