//! `rmdir <dir>...`: remove empty directories. `rmdir: <d>: not found` /
//! `not a directory` / `directory not empty`; exits 1 if any failed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, puts, report, rmdir, stat, Stat, KIND_DIR};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        puts("usage: rmdir <dir>...\n");
        exit(2);
    }
    let mut status = 0;
    let mut i = 1;
    while i < argc {
        let d = unsafe { arg(argv, i) };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(d, &mut st) < 0 {
            report("rmdir", d, "not found");
            status = 1;
        } else if st.kind != KIND_DIR as u64 {
            report("rmdir", d, "not a directory");
            status = 1;
        } else if rmdir(d) < 0 {
            report("rmdir", d, "directory not empty");
            status = 1;
        }
        i += 1;
    }
    exit(status)
}
