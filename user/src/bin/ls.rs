//! `ls [path]` (default `.`, the current directory): list a directory, one entry per line as the
//! name (the long file name where the entry has one, else the upper-case 8.3
//! name) padded to 12 columns, a space, then the size (files) or `<DIR>` (the
//! kernel shell's `ls` format; a longer name just pushes the size right). A
//! file path prints its own single entry: the name as the parent directory
//! lists it, and the size from `stat`. A missing path prints
//! `ls: <path>: not found` and exits 1. `.` and `..` are never listed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use core::ffi::CStr;
use ulib::{
    arg, close, exit, getdents, open_cstr, stat, write, DirEnt, Line, Stat, KIND_DIR, O_RDONLY,
    STDOUT_FILENO,
};

/// Name column width, as in the kernel shell's `{:<12}`.
const NAME_COL: usize = 12;

/// `NAME` padded to `NAME_COL`, then `<DIR>` or the size.
fn print_entry(name: &[u8], size: u64, is_dir: bool) {
    let mut line = Line::new();
    line.bytes(name);
    let mut n = name.len();
    while n < NAME_COL {
        line.str(" ");
        n += 1;
    }
    line.str(" ");
    if is_dir {
        line.str("<DIR>");
    } else {
        line.num(size);
    }
    line.str("\n").flush();
}

/// Print the single entry of the file `path` (size `size` from `stat`): the
/// name under which its parent directory lists it, found by an ASCII
/// case-insensitive comparison with the last path component. When the parent
/// does not list that name (the path used the 8.3 alias of a long name), the
/// component itself is printed upper-cased.
fn file_entry(path: &[u8], size: u64) {
    let mut start = 0;
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'/' {
            start = i + 1;
        }
        i += 1;
    }
    let base = &path[start..];

    let mut parent = [0u8; 258];
    if start == 0 {
        parent[0] = b'.'; // a bare name lives in the current directory
    } else {
        parent[..start].copy_from_slice(&path[..start]);
    }
    if let Ok(dir) = CStr::from_bytes_until_nul(&parent) {
        let fd = open_cstr(dir, O_RDONLY);
        if fd >= 0 {
            let mut ents = [DirEnt::EMPTY; 4];
            loop {
                let n = getdents(fd as u64, &mut ents);
                if n <= 0 {
                    break;
                }
                let mut k = 0;
                while k < n as usize {
                    if ents[k].name().eq_ignore_ascii_case(base) {
                        close(fd as u64);
                        print_entry(ents[k].name(), size, false);
                        return;
                    }
                    k += 1;
                }
            }
            close(fd as u64);
        }
    }
    let mut name = [0u8; 256];
    let n = base.len().min(255);
    let mut k = 0;
    while k < n {
        name[k] = base[k].to_ascii_uppercase();
        k += 1;
    }
    print_entry(&name[..n], size, false);
}

fn not_found(path: &CStr) -> ! {
    write(STDOUT_FILENO, b"ls: ");
    write(STDOUT_FILENO, path.to_bytes());
    write(STDOUT_FILENO, b": not found\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let path = if argc >= 2 {
        unsafe { arg(argv, 1) }
    } else {
        c"."
    };

    let mut st = Stat { size: 0, kind: 0 };
    if stat(path, &mut st) < 0 {
        not_found(path);
    }

    if st.kind != KIND_DIR as u64 {
        file_entry(path.to_bytes(), st.size);
        exit(0)
    }

    let fd = open_cstr(path, O_RDONLY);
    if fd < 0 {
        not_found(path);
    }
    let mut ents = [DirEnt::EMPTY; 4];
    loop {
        let n = getdents(fd as u64, &mut ents);
        if n < 0 {
            write(STDOUT_FILENO, b"ls: read error\n");
            close(fd as u64);
            exit(1);
        }
        if n == 0 {
            break;
        }
        let mut k = 0;
        while k < n as usize {
            let e = &ents[k];
            print_entry(e.name(), e.size as u64, e.kind == KIND_DIR);
            k += 1;
        }
    }
    close(fd as u64);
    exit(0)
}
