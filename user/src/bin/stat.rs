//! `stat <path>`: print extended metadata from `SYS_STATX`:
//! `path:`, `kind: file|dir`, `size: N` and `mtime: YYYY-MM-DD HH:MM:SS (unix
//! N)` (UTC; 0/1970-01-01 is the no-timestamp value used by devfs/procfs and
//! the FAT root). A missing path prints `stat: <path>: not found` and exits 1;
//! bad usage prints `usage: stat <path>` and exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, report, statx, write_all, Line, Statx, KIND_DIR, STDERR_FILENO};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 2 {
        write_all(STDERR_FILENO, b"usage: stat <path>\n");
        exit(2);
    }
    let path = unsafe { arg(argv, 1) };
    let mut sx = Statx::default();
    if statx(path, &mut sx) < 0 {
        report("stat", path, "not found");
        exit(1);
    }
    Line::new()
        .str("path: ")
        .bytes(path.to_bytes())
        .str("\n")
        .flush();
    Line::new()
        .str("kind: ")
        .str(if sx.kind == KIND_DIR as u64 {
            "dir"
        } else {
            "file"
        })
        .str("\n")
        .flush();
    Line::new().str("size: ").num(sx.size).str("\n").flush();
    Line::new()
        .str("mtime: ")
        .utc_datetime(sx.mtime, true)
        .str(" (")
        .num(sx.mtime)
        .str(")\n")
        .flush();
    exit(0)
}
