//! `tar -cf ARCHIVE FILES...` / `tar -tf ARCHIVE` / `tar -xf ARCHIVE`:
//! minimal uncompressed ustar archive tool.
//!
//! Create (`-cf`): writes regular files and recursively directories (depth
//! cap 8) as ustar members. Directory names end in `/` and use typeflag `5`;
//! files use `0`. Headers carry name[100] (must be < 100 bytes, else
//! `tar: <path>: name too long`), octal mode (`0000644` files, `0000755`
//! dirs), uid/gid 0, size (octal 11 + NUL), mtime 0 (the kernel exposes no
//! portable file mtime), checksum, magic `ustar\0`, version `00`, and empty
//! uname/gname. Data is padded to 512 bytes and the archive ends with two
//! zero blocks. Paths are normalized lexically to relative archive names
//! (leading `/` and `.` components are dropped, `..` is resolved; a path that
//! escapes the root or names the root itself is rejected). No compression, no
//! symlinks, no long names/prefix, no mtime. Failed entries print
//! `tar: <path>: not found` / `cannot open` / `cannot read` / `too deep` /
//! `name too long` / `file too large` and the remaining entries continue;
//! archive write errors print `tar: <archive>: write error`; exit 1 if any
//! error occurred, else 0.
//!
//! List (`-tf`): prints each member name on its own line. Extract (`-xf`):
//! extracts into the current directory, creating directories (`mkdir`,
//! tolerating an existing directory) and regular files
//! (`O_WRONLY|O_CREAT|O_TRUNC`), consuming padding. Headers are validated
//! (magic, checksum, size) and extraction rejects absolute names, any `..`
//! component, names without a NUL within 100 bytes, and unsupported typeflags
//! (`tar: <archive>: unsupported entry type`) by exiting 1; a truncated or
//! corrupt archive prints `tar: <archive>: truncated archive` / `not a tar
//! archive` / `bad checksum` and exits 1. Bad usage exits 2. Data is copied
//! through a 4 KiB buffer; no whole-file buffers. Exit 0 on success, 1 on
//! error.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::alloc::vec::Vec;
use ulib::atomic::AtomicFile;
use ulib::path::{Path, SYSCALL_PATH_MAX};
use ulib::{
    arg, close, exit, getdents, mkdir, open_cstr, read, stat, write_all, DirEnt, Stat, KIND_DIR,
    O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY, STDERR_FILENO, STDOUT_FILENO,
};

const MAX_DEPTH: usize = 8;

fn arc_err(arc: &[u8], msg: &[u8]) -> ! {
    write_all(STDERR_FILENO, b"tar: ");
    write_all(STDERR_FILENO, arc);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
    exit(1)
}

fn path_err(path: &[u8], msg: &[u8]) {
    write_all(STDERR_FILENO, b"tar: ");
    write_all(STDERR_FILENO, path);
    write_all(STDERR_FILENO, b": ");
    write_all(STDERR_FILENO, msg);
    write_all(STDERR_FILENO, b"\n");
}

fn read_full(fd: u64, buf: &mut [u8]) -> i64 {
    let mut got = 0usize;
    while got < buf.len() {
        let n = read(fd, &mut buf[got..]);
        if n < 0 {
            return -1;
        }
        if n == 0 {
            break;
        }
        got += n as usize;
    }
    got as i64
}

/// Skip `n` bytes from `fd`; false on read error or premature EOF.
fn skip_bytes(fd: u64, mut n: u64) -> bool {
    let mut buf = [0u8; 4096];
    while n > 0 {
        let want = if n > buf.len() as u64 {
            buf.len()
        } else {
            n as usize
        };
        let r = read(fd, &mut buf[..want]);
        if r <= 0 {
            return false;
        }
        n -= r as u64;
    }
    true
}

fn write_zeros(fd: u64, mut n: usize, arc: &[u8]) -> bool {
    let z = [0u8; 512];
    while n > 0 {
        let c = if n > z.len() { z.len() } else { n };
        if !write_all(fd, &z[..c]) {
            arc_err(arc, b"write error");
        }
        n -= c;
    }
    true
}

/// Write `val` as zero-padded octal into `dst`, whose last byte becomes NUL.
/// Returns false when the value does not fit.
fn put_octal(dst: &mut [u8], val: u64) -> bool {
    if dst.is_empty() {
        return false;
    }
    let digits = dst.len() - 1;
    let mut v = val;
    let mut i = digits;
    while i > 0 {
        i -= 1;
        dst[i] = b'0' + (v & 7) as u8;
        v >>= 3;
    }
    if v != 0 {
        return false;
    }
    dst[digits] = 0;
    true
}

fn parse_octal(f: &[u8]) -> Option<u64> {
    let mut i = 0usize;
    while i < f.len() && f[i] == b' ' {
        i += 1;
    }
    let mut v = 0u64;
    let mut any = false;
    while i < f.len() && f[i].is_ascii_digit() {
        let d = f[i] - b'0';
        if d > 7 {
            return None;
        }
        if v > (u64::MAX >> 3) {
            return None;
        }
        v = (v << 3) | d as u64;
        any = true;
        i += 1;
    }
    if !any {
        return None;
    }
    while i < f.len() {
        if f[i] != 0 && f[i] != b' ' {
            return None;
        }
        i += 1;
    }
    Some(v)
}

fn set_checksum(hdr: &mut [u8; 512]) {
    let mut i = 148usize;
    while i < 156 {
        hdr[i] = b' ';
        i += 1;
    }
    let mut sum = 0u64;
    let mut k = 0usize;
    while k < 512 {
        sum += hdr[k] as u64;
        k += 1;
    }
    let mut digits = [0u8; 6];
    let mut v = sum;
    let mut j = 6usize;
    while j > 0 {
        j -= 1;
        digits[j] = b'0' + (v & 7) as u8;
        v >>= 3;
    }
    hdr[148..154].copy_from_slice(&digits);
    hdr[154] = 0;
    hdr[155] = b' ';
}

fn build_header(name: &[u8], is_dir: bool, size: u64) -> Option<[u8; 512]> {
    if name.len() >= 100 {
        return None;
    }
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name);
    if !put_octal(&mut h[100..108], if is_dir { 0o755 } else { 0o644 }) {
        return None;
    }
    if !put_octal(&mut h[108..116], 0) {
        return None;
    }
    if !put_octal(&mut h[116..124], 0) {
        return None;
    }
    if !put_octal(&mut h[124..136], size) {
        return None;
    }
    if !put_octal(&mut h[136..148], 0) {
        return None;
    }
    h[156] = if is_dir { b'5' } else { b'0' };
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    set_checksum(&mut h);
    Some(h)
}

/// Lexically normalize a user path into a relative archive name of < 100
/// bytes. Leading `/` and `.` components are dropped; `..` pops a component
/// (failure when it would escape the root). The root itself is rejected.
fn normalize_name(input: &[u8], out: &mut [u8; 100]) -> Result<usize, &'static str> {
    let mut tmp = [0u8; 256];
    let mut olen = 0usize;
    let mut i = 0usize;
    while i < input.len() {
        while i < input.len() && input[i] == b'/' {
            i += 1;
        }
        let s = i;
        while i < input.len() && input[i] != b'/' {
            i += 1;
        }
        let comp = &input[s..i];
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            if olen == 0 {
                return Err("path escapes root");
            }
            while olen > 0 && tmp[olen - 1] != b'/' {
                olen -= 1;
            }
            olen = olen.saturating_sub(1);
            continue;
        }
        if olen > 0 {
            if olen >= tmp.len() {
                return Err("name too long");
            }
            tmp[olen] = b'/';
            olen += 1;
        }
        if olen + comp.len() > tmp.len() {
            return Err("name too long");
        }
        tmp[olen..olen + comp.len()].copy_from_slice(comp);
        olen += comp.len();
    }
    if olen == 0 {
        return Err("cannot archive root");
    }
    if olen >= 100 {
        return Err("name too long");
    }
    out[..olen].copy_from_slice(&tmp[..olen]);
    Ok(olen)
}

fn add_entry(
    arc_fd: u64,
    arc_name: &[u8],
    open: &CStr,
    path: &Path,
    rel: &[u8],
    depth: usize,
) -> bool {
    if depth > MAX_DEPTH {
        path_err(open.to_bytes(), b"too deep");
        return false;
    }
    let mut st = Stat { size: 0, kind: 0 };
    if stat(open, &mut st) < 0 {
        path_err(open.to_bytes(), b"not found");
        return false;
    }
    if st.kind == KIND_DIR as u64 {
        if rel.len() + 1 >= 100 {
            path_err(open.to_bytes(), b"name too long");
            return false;
        }
        let mut dname = [0u8; 100];
        dname[..rel.len()].copy_from_slice(rel);
        dname[rel.len()] = b'/';
        let hdr = match build_header(&dname[..rel.len() + 1], true, 0) {
            Some(h) => h,
            None => {
                path_err(open.to_bytes(), b"name too long");
                return false;
            }
        };
        if !write_all(arc_fd, &hdr) {
            arc_err(arc_name, b"write error");
        }
        let dfd = open_cstr(open, O_RDONLY);
        if dfd < 0 {
            path_err(open.to_bytes(), b"cannot open");
            return false;
        }
        let dfd = dfd as u64;
        let mut entries: Vec<DirEnt> = Vec::new();
        let mut buf = [DirEnt::EMPTY; 4];
        let mut ok = true;
        loop {
            let n = getdents(dfd, &mut buf);
            if n < 0 {
                path_err(open.to_bytes(), b"cannot read");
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
        close(dfd);
        if !ok {
            return false;
        }
        for e in entries {
            let name = &e.name[..e.name_len as usize];
            let Some(child_path) = path.join(name) else {
                path_err(open.to_bytes(), b"path too long");
                ok = false;
                continue;
            };
            if child_path.as_bytes().len() > SYSCALL_PATH_MAX {
                path_err(open.to_bytes(), b"path too long");
                ok = false;
                continue;
            }
            let clen = rel.len() + 1 + name.len();
            if clen >= 100 {
                path_err(open.to_bytes(), b"name too long");
                ok = false;
                continue;
            }
            let mut child_rel = [0u8; 100];
            child_rel[..rel.len()].copy_from_slice(rel);
            child_rel[rel.len()] = b'/';
            child_rel[rel.len() + 1..clen].copy_from_slice(name);
            if !add_entry(
                arc_fd,
                arc_name,
                child_path.as_cstr(),
                &child_path,
                &child_rel[..clen],
                depth + 1,
            ) {
                ok = false;
            }
        }
        return ok;
    }

    // Regular file.
    if rel.len() >= 100 {
        path_err(open.to_bytes(), b"name too long");
        return false;
    }
    let size = st.size;
    let src = open_cstr(open, O_RDONLY);
    if src < 0 {
        path_err(open.to_bytes(), b"cannot open");
        return false;
    }
    let src = src as u64;
    let hdr = match build_header(rel, false, size) {
        Some(h) => h,
        None => {
            close(src);
            path_err(open.to_bytes(), b"file too large");
            return false;
        }
    };
    if !write_all(arc_fd, &hdr) {
        close(src);
        arc_err(arc_name, b"write error");
    }
    let mut ok = true;
    let mut remaining = size;
    let mut buf = [0u8; 4096];
    while remaining > 0 {
        let want = if remaining > buf.len() as u64 {
            buf.len()
        } else {
            remaining as usize
        };
        let n = read(src, &mut buf[..want]);
        if n <= 0 {
            path_err(open.to_bytes(), b"read error");
            ok = false;
            write_zeros(arc_fd, remaining as usize, arc_name);
            break;
        }
        if !write_all(arc_fd, &buf[..n as usize]) {
            close(src);
            arc_err(arc_name, b"write error");
        }
        remaining -= n as u64;
    }
    let pad = (512 - (size % 512)) % 512;
    if pad > 0 {
        write_zeros(arc_fd, pad as usize, arc_name);
    }
    close(src);
    ok
}

fn read_header(fd: u64, arc: &[u8], hdr: &mut [u8; 512]) -> bool {
    let got = read_full(fd, hdr);
    if got < 0 {
        arc_err(arc, b"read error");
    }
    if got == 0 {
        return false;
    }
    if got < 512 {
        arc_err(arc, b"truncated archive");
    }
    let mut all_zero = true;
    let mut i = 0usize;
    while i < 512 {
        if hdr[i] != 0 {
            all_zero = false;
            break;
        }
        i += 1;
    }
    if all_zero {
        return false;
    }
    if &hdr[257..262] != b"ustar" {
        arc_err(arc, b"not a tar archive");
    }
    let stored = match parse_octal(&hdr[148..156]) {
        Some(v) => v,
        None => arc_err(arc, b"bad checksum"),
    };
    let mut sum = 0u64;
    let mut k = 0usize;
    while k < 512 {
        let b = if (148..156).contains(&k) {
            b' '
        } else {
            hdr[k]
        };
        sum += b as u64;
        k += 1;
    }
    if sum != stored {
        arc_err(arc, b"bad checksum");
    }
    true
}

fn entry_name<'a>(hdr: &'a [u8; 512], arc: &[u8]) -> &'a [u8] {
    let mut n = 0usize;
    while n < 100 && hdr[n] != 0 {
        n += 1;
    }
    if n == 100 {
        arc_err(arc, b"name too long");
    }
    if n == 0 {
        arc_err(arc, b"invalid name");
    }
    &hdr[..n]
}

fn check_name(name: &[u8], arc: &[u8]) {
    if name[0] == b'/' {
        arc_err(arc, b"absolute path in archive");
    }
    let mut start = 0usize;
    let mut i = 0usize;
    loop {
        if i == name.len() || name[i] == b'/' {
            if &name[start..i] == b".." {
                arc_err(arc, b"path escapes archive");
            }
            if i == name.len() {
                break;
            }
            start = i + 1;
        }
        i += 1;
    }
}

fn span(size: u64, pad: u64, arc: &[u8]) -> u64 {
    match size.checked_add(pad) {
        Some(t) => t,
        None => arc_err(arc, b"bad size"),
    }
}

fn list_archive(fd: u64, arc: &[u8]) -> ! {
    let mut hdr = [0u8; 512];
    while read_header(fd, arc, &mut hdr) {
        let name = entry_name(&hdr, arc);
        if !write_all(STDOUT_FILENO, name) || !write_all(STDOUT_FILENO, b"\n") {
            close(fd);
            exit(1);
        }
        let size = match parse_octal(&hdr[124..136]) {
            Some(s) => s,
            None => arc_err(arc, b"bad size"),
        };
        let pad = (512 - (size % 512)) % 512;
        if !skip_bytes(fd, span(size, pad, arc)) {
            arc_err(arc, b"truncated archive");
        }
    }
    close(fd);
    exit(0)
}

fn extract_archive(fd: u64, arc: &[u8]) -> ! {
    let mut hdr = [0u8; 512];
    let mut ok = true;
    while read_header(fd, arc, &mut hdr) {
        let name = entry_name(&hdr, arc);
        check_name(name, arc);
        let size = match parse_octal(&hdr[124..136]) {
            Some(s) => s,
            None => arc_err(arc, b"bad size"),
        };
        let pad = (512 - (size % 512)) % 512;
        let typeflag = hdr[156];
        if typeflag == b'5' {
            let mut nlen = name.len();
            while nlen > 0 && name[nlen - 1] == b'/' {
                nlen -= 1;
            }
            if nlen == 0 {
                arc_err(arc, b"invalid name");
            }
            let mut pb = [0u8; 101];
            pb[..nlen].copy_from_slice(&name[..nlen]);
            pb[nlen] = 0;
            let path = match CStr::from_bytes_with_nul(&pb[..=nlen]) {
                Ok(p) => p,
                Err(_) => arc_err(arc, b"invalid name"),
            };
            if mkdir(path) < 0 {
                let mut st = Stat { size: 0, kind: 0 };
                if !(stat(path, &mut st) >= 0 && st.kind == KIND_DIR as u64) {
                    path_err(&name[..nlen], b"cannot create directory");
                    ok = false;
                }
            }
            if !skip_bytes(fd, span(size, pad, arc)) {
                arc_err(arc, b"truncated archive");
            }
        } else if typeflag == b'0' || typeflag == 0 {
            if name[name.len() - 1] == b'/' {
                arc_err(arc, b"invalid name");
            }
            let mut pb = [0u8; 101];
            pb[..name.len()].copy_from_slice(name);
            pb[name.len()] = 0;
            let path = match CStr::from_bytes_with_nul(&pb[..=name.len()]) {
                Ok(p) => p,
                Err(_) => arc_err(arc, b"invalid name"),
            };
            let af = match AtomicFile::create(path) {
                Ok(af) => af,
                Err(_) => {
                    path_err(name, b"cannot create");
                    ok = false;
                    if !skip_bytes(fd, span(size, pad, arc)) {
                        arc_err(arc, b"truncated archive");
                    }
                    continue;
                }
            };
            let outfd = af.fd();
            let mut remaining = size;
            let mut buf = [0u8; 4096];
            let mut wok = true;
            while remaining > 0 {
                let want = if remaining > buf.len() as u64 {
                    buf.len()
                } else {
                    remaining as usize
                };
                let r = read(fd, &mut buf[..want]);
                if r <= 0 {
                    af.abort();
                    arc_err(arc, b"truncated archive");
                }
                if wok && !write_all(outfd, &buf[..r as usize]) {
                    path_err(name, b"write error");
                    ok = false;
                    wok = false;
                }
                remaining -= r as u64;
            }
            if pad > 0 && !skip_bytes(fd, pad) {
                af.abort();
                arc_err(arc, b"truncated archive");
            }
            if !wok {
                af.abort();
            } else if af.commit(path).is_err() {
                path_err(name, b"write error");
                ok = false;
            }
        } else {
            arc_err(arc, b"unsupported entry type");
        }
    }
    close(fd);
    exit(if ok { 0 } else { 1 })
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 3 {
        write_all(
            STDERR_FILENO,
            b"usage: tar -cf ARCHIVE FILES... | tar -tf ARCHIVE | tar -xf ARCHIVE\n",
        );
        exit(2);
    }
    let mode = unsafe { arg(argv, 1) };
    let arc = unsafe { arg(argv, 2) };
    let arc_b = arc.to_bytes();
    if mode.to_bytes() == b"-tf" || mode.to_bytes() == b"-xf" {
        if argc != 3 {
            write_all(STDERR_FILENO, b"usage: tar -tf ARCHIVE | tar -xf ARCHIVE\n");
            exit(2);
        }
        let fd = open_cstr(arc, O_RDONLY);
        if fd < 0 {
            path_err(arc_b, b"cannot open");
            exit(1);
        }
        if mode.to_bytes() == b"-tf" {
            list_archive(fd as u64, arc_b)
        } else {
            extract_archive(fd as u64, arc_b)
        }
    } else if mode.to_bytes() == b"-cf" {
        let fd = open_cstr(arc, O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 {
            path_err(arc_b, b"cannot create");
            exit(1);
        }
        let fd = fd as u64;
        let mut ok = true;
        let mut i = 3usize;
        while i < argc {
            let a = unsafe { arg(argv, i) };
            let mut rel = [0u8; 100];
            let rel_len = match normalize_name(a.to_bytes(), &mut rel) {
                Ok(n) => n,
                Err(msg) => {
                    path_err(a.to_bytes(), msg.as_bytes());
                    ok = false;
                    i += 1;
                    continue;
                }
            };
            let Some(path) = Path::from_cstr(a) else {
                path_err(a.to_bytes(), b"path too long");
                ok = false;
                i += 1;
                continue;
            };
            if !add_entry(fd, arc_b, a, &path, &rel[..rel_len], 0) {
                ok = false;
            }
            i += 1;
        }
        write_zeros(fd, 1024, arc_b);
        if close(fd) < 0 {
            path_err(arc_b, b"write error");
            ok = false;
        }
        exit(if ok { 0 } else { 1 })
    } else {
        write_all(
            STDERR_FILENO,
            b"usage: tar -cf ARCHIVE FILES... | tar -tf ARCHIVE | tar -xf ARCHIVE\n",
        );
        exit(2);
    }
}
