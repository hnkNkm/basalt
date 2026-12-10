//! `rm [-r] <file>...`: remove files, or directory trees with `-r`.
//! `-r /` is refused; mount points are not identified by the VFS, so `rm -r`
//! is a plain recursive walk and must not be pointed at `/dev` or `/proc`
//! by convention. Errors print `rm: <path>: <reason>`; remaining paths are
//! still processed and the exit status is 1 if any failed.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::filetree::remove_tree;
use ulib::path::Path;
use ulib::{arg, exit, puts, report, stat, unlink, Stat, KIND_DIR};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut recursive = false;
    let mut first = 1usize;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-r" {
        recursive = true;
        first = 2;
    }
    if argc <= first {
        puts(if recursive {
            "usage: rm [-r] <file>...\n"
        } else {
            "usage: rm <file>...\n"
        });
        exit(2);
    }
    let mut status = 0;
    let mut i = first;
    while i < argc {
        let f = unsafe { arg(argv, i) };
        let mut st = Stat { size: 0, kind: 0 };
        if stat(f, &mut st) < 0 {
            report("rm", f, "not found");
            status = 1;
        } else if recursive {
            let Some(path) = Path::from_cstr(f) else {
                report("rm", f, "cannot remove");
                status = 1;
                i += 1;
                continue;
            };
            if path.as_bytes() == b"/" {
                report("rm", f, "refusing to remove the root");
                status = 1;
            } else if !remove_tree(&path, f, 0, "rm") {
                status = 1;
            }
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
