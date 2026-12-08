//! `mkdir <dir>...`: create directories (8.3 or long file names, existing parent).
//! `mkdir: <d>: already exists` / `cannot create`; exits 1 if any failed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, mkdir, puts, report, stat, Stat};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc < 2 {
        puts("usage: mkdir <dir>...\n");
        exit(2);
    }
    let mut status = 0;
    let mut i = 1;
    while i < argc {
        let d = unsafe { arg(argv, i) };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(d, &mut st) == 0 {
            report("mkdir", d, "already exists");
            status = 1;
        } else if mkdir(d) < 0 {
            report("mkdir", d, "cannot create");
            status = 1;
        }
        i += 1;
    }
    exit(status)
}
