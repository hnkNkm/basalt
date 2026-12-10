//! `cp [-r] <src> <dst>`: copy a file, or a directory tree with `-r`.
//! An existing directory `dst` receives the copy under `src`'s basename;
//! `cp a a` and `cp -r d d/inside` are refused before any destination is
//! opened or created. Errors print `cp: <path>: <reason>` and exit 1;
//! a partial failure leaves a partial destination and never removes the
//! source.

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::filetree::{copy_file, copy_tree};
use ulib::path::{join_user_arg, Path, SYSCALL_PATH_MAX};
use ulib::{arg, exit, puts, report, stat, Stat, KIND_DIR};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut recursive = false;
    let mut first = 1usize;
    if argc > 1 && unsafe { arg(argv, 1) }.to_bytes() == b"-r" {
        recursive = true;
        first = 2;
    }
    if argc != first + 2 {
        puts("usage: cp [-r] <src> <dst>\n");
        exit(2);
    }
    let src = unsafe { arg(argv, first) };
    let dst = unsafe { arg(argv, first + 1) };
    let (Some(sp), Some(mut dp)) = (Path::from_cstr(src), Path::from_cstr(dst)) else {
        report("cp", src, "cannot open");
        exit(1);
    };
    let mut st = Stat { size: 0, kind: 0 };
    if stat(src, &mut st) < 0 {
        report("cp", src, "not found");
        exit(1);
    }
    let src_is_dir = st.kind == KIND_DIR as u64;
    if src_is_dir && !recursive {
        report("cp", src, "is a directory");
        exit(1);
    }
    let mut dst_buf = [0u8; SYSCALL_PATH_MAX + 1];
    let mut dst_open: &CStr = dst;
    if stat(dst, &mut st) >= 0 && st.kind == KIND_DIR as u64 {
        let Some(target) = dp.join(sp.basename()) else {
            report("cp", dst, "cannot open");
            exit(1);
        };
        dp = target;
        let Some(user_target) = join_user_arg(dst, sp.basename(), &mut dst_buf) else {
            report("cp", dst, "path too long");
            exit(1);
        };
        dst_open = user_target;
    }
    if src_is_dir && (sp.same(&dp) || sp.is_ancestor_of(&dp)) {
        report("cp", src, "cannot copy into itself");
        exit(1);
    }
    if sp.same(&dp) {
        report("cp", src, "source and destination are the same file");
        exit(1);
    }
    if src_is_dir {
        exit(if copy_tree(&sp, src, &dp, dst_open, 0, "cp") {
            0
        } else {
            1
        })
    }
    exit(if copy_file(&sp, src, &dp, dst_open, "cp") {
        0
    } else {
        1
    })
}
