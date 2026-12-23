//! `touch <path>...`: create each file if it does not exist and update the
//! mtime of existing regular files where supported (`SYS_UTIME`: FAT with
//! 2-second UTC DOS granularity, tmpfs exact). Each path is opened with
//! `O_WRONLY | O_CREAT` and NO `O_TRUNC`, so an existing file's contents and
//! size are left untouched; missing files are created empty. Opening an
//! existing directory fails (the fd layer refuses write opens of
//! directories), reported like any other failed create. Opening a device
//! succeeds and its unsupported `utime` is ignored. Errors print
//! `touch: <path>: cannot create` on stderr, the remaining arguments are
//! still processed, and the exit status is 1. A missing operand prints usage
//! on stderr and exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, close, exit, open_cstr, time, utime, write_all, O_CREAT, O_WRONLY, STDERR_FILENO};

fn error(path: &[u8]) {
    write_all(STDERR_FILENO, b"touch: ");
    write_all(STDERR_FILENO, path);
    write_all(STDERR_FILENO, b": cannot create\n");
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        write_all(STDERR_FILENO, b"usage: touch <path>...\n");
        exit(2);
    }
    let mut status = 0;
    let mut i = 1;
    while i < argc {
        let p = unsafe { arg(argv, i) };
        let fd = open_cstr(p, O_WRONLY | O_CREAT);
        if fd < 0 || close(fd as u64) < 0 {
            error(p.to_bytes());
            status = 1;
        } else {
            // Filesystems without timestamps (devfs/procfs) reject utime;
            // touch is still successful because create/open succeeded.
            let _ = utime(p, time());
        }
        i += 1;
    }
    exit(status)
}
