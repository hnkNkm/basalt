//! `df`: report root-FAT capacity from `SYS_FS_INFO` (bytes):
//! `Filesystem  Total  Used  Free` header and one `/` row, columns right
//! aligned. The free count is the in-memory FAT scan done by the syscall (no
//! tmpfs row). Failure prints `df: cannot read filesystem info` on stderr and
//! exits 1; unexpected arguments print `usage: df` and exit 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{exit, fs_info, write_all, FsInfo, Line, STDERR_FILENO};

fn digits(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 10 {
        v /= 10;
        n += 1;
    }
    n
}

fn left<'a>(line: &'a mut Line, s: &str, width: usize) -> &'a mut Line {
    line.str(s);
    let mut n = s.len();
    while n < width {
        line.str(" ");
        n += 1;
    }
    line
}

fn right_str<'a>(line: &'a mut Line, s: &str, width: usize) -> &'a mut Line {
    let mut pad = width.saturating_sub(s.len());
    while pad > 0 {
        line.str(" ");
        pad -= 1;
    }
    line.str(s)
}

fn right_num(line: &mut Line, v: u64, width: usize) -> &mut Line {
    let mut pad = width.saturating_sub(digits(v));
    while pad > 0 {
        line.str(" ");
        pad -= 1;
    }
    line.num(v)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, _argv: *const *const c_char) -> ! {
    if argc != 1 {
        write_all(STDERR_FILENO, b"usage: df\n");
        exit(2);
    }
    let mut info = FsInfo::default();
    if fs_info(&mut info) < 0 {
        write_all(STDERR_FILENO, b"df: cannot read filesystem info\n");
        exit(1);
    }
    let mut head = Line::new();
    left(&mut head, "Filesystem", 12);
    head.str(" ");
    right_str(&mut head, "Total", 12);
    head.str(" ");
    right_str(&mut head, "Used", 12);
    head.str(" ");
    right_str(&mut head, "Free", 12);
    head.str("\n").flush();
    let mut row = Line::new();
    left(&mut row, "/", 12);
    row.str(" ");
    right_num(&mut row, info.total_bytes, 12);
    row.str(" ");
    right_num(&mut row, info.used_bytes, 12);
    row.str(" ");
    right_num(&mut row, info.free_bytes, 12);
    row.str("\n").flush();
    exit(0)
}
