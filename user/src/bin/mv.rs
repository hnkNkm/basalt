//! `mv <src> <dst>`: move a file or directory tree. `rename` is tried first
//! for both files and directories (FAT handles same-directory and
//! cross-directory moves, including directory renames with their `..` fixup;
//! tmpfs renames files), which is atomic and needs no copy; when rename
//! refuses (a mount crossing, a tmpfs directory) it falls back to copy +
//! unlink/remove. The copy happens before the
//! source is removed, so a copy failure leaves the source in place; a
//! failure while removing after a successful copy leaves both (or a partial
//! source). An existing directory `dst` receives the result under `src`'s
//! basename. Success prints `mv: copy+unlink ok` (compatibility marker, also
//! used for the rename fast path).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::filetree::{copy_file, copy_tree, remove_tree};
use ulib::path::{join_user_arg, Path, SYSCALL_PATH_MAX};
use ulib::{
    arg, exit, hold_mark, puts, rename, report, stat, unlink, Stat, KIND_DIR, RENAME_REPLACE,
};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 3 {
        puts("usage: mv <src> <dst>\n");
        exit(2);
    }
    let src = unsafe { arg(argv, 1) };
    let dst = unsafe { arg(argv, 2) };
    let (Some(sp), Some(mut dp)) = (Path::from_cstr(src), Path::from_cstr(dst)) else {
        report("mv", src, "cannot open");
        exit(1);
    };
    let mut st = Stat { size: 0, kind: 0 };
    if stat(src, &mut st) < 0 {
        report("mv", src, "not found");
        exit(1);
    }
    let src_is_dir = st.kind == KIND_DIR as u64;
    if sp.as_bytes() == b"/" {
        report("mv", src, "refusing to move the root");
        exit(1);
    }
    let mut dst_buf = [0u8; SYSCALL_PATH_MAX + 1];
    let mut dst_open: &CStr = dst;
    if stat(dst, &mut st) >= 0 && st.kind == KIND_DIR as u64 {
        let Some(target) = dp.join(sp.basename()) else {
            report("mv", dst, "cannot open");
            exit(1);
        };
        dp = target;
        let Some(user_target) = join_user_arg(dst, sp.basename(), &mut dst_buf) else {
            report("mv", dst, "path too long");
            exit(1);
        };
        dst_open = user_target;
    }
    if sp.same(&dp) {
        puts("mv: copy+unlink ok\n");
        exit(0);
    }
    if src_is_dir && sp.is_ancestor_of(&dp) {
        report("mv", src, "cannot move into itself");
        exit(1);
    }
    hold_mark("mv: before-rename");
    if rename(src, dst_open, RENAME_REPLACE) >= 0 {
        // FAT moves files and directories (cross-directory included, with the
        // `..` fixup); tmpfs renames files. Keep the compatibility marker the
        // tests grep for.
        hold_mark("mv: renamed");
        puts("mv: copy+unlink ok\n");
        exit(0);
    }
    // A mount crossing or a tmpfs directory cannot rename: keep the
    // copy + unlink/remove fallback with its old error behavior.
    if src_is_dir {
        if !copy_tree(&sp, src, &dp, dst_open, 0, "mv") {
            exit(1);
        }
        if !remove_tree(&sp, src, 0, "mv") {
            exit(1);
        }
    } else {
        if !copy_file(&sp, src, &dp, dst_open, "mv") {
            exit(1);
        }
        if unlink(src) < 0 {
            report("mv", src, "cannot remove");
            exit(1);
        }
    }
    puts("mv: copy+unlink ok\n");
    exit(0)
}
