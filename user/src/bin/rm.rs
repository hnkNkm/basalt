//! `rm <file>...`: remove files. `rm: <f>: not found` / `is a directory` /
//! `cannot remove`; it goes on with the remaining files and exits 1 at the end
//! if any failed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, puts, report, stat, unlink, Stat, KIND_DIR};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        puts("usage: rm <file>...\n");
        exit(2);
    }
    let mut status = 0;
    let mut i = 1;
    while i < argc {
        let f = unsafe { arg(argv, i) };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(f, &mut st) < 0 {
            report("rm", f, "not found");
            status = 1;
        } else if st.kind == KIND_DIR as u64 {
            report("rm", f, "is a directory");
            status = 1;
        } else if unlink(f) < 0 {
            report("rm", f, "cannot remove");
            status = 1;
        }
        i += 1;
    }
    exit(status)
}
