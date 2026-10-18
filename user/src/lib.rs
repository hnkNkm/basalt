//! Shared ring-3 syscall library (`ulib`) for the demo programs.
//!
//! ABI v2: `rax` = syscall number, `rdi`/`rsi`/`rdx` = arguments 1/2/3, return
//! value in `rax`. Errors come back as `u64::MAX` (-1), exposed here as a
//! negative `i64`. The constants live in `common` so the kernel and every user
//! binary share one definition.

#![no_std]

use core::arch::asm;

pub use common::{
    O_RDONLY, SEEK_CUR, SEEK_END, SEEK_SET, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO,
    SYS_BRK, SYS_CLOSE, SYS_EXIT, SYS_LSEEK, SYS_OPEN, SYS_READ, SYS_WRITE,
};

/// Raw `int 0x80` call. `unsafe`: the kernel may read or write memory behind
/// the pointer arguments; callers must uphold each syscall's buffer contract.
#[inline(always)]
pub unsafe fn raw_syscall(num: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    let ret: u64;
    asm!(
        "int 0x80",
        inlateout("rax") num => ret,
        in("rdi") arg1,
        in("rsi") arg2,
        in("rdx") arg3,
        options(nostack)
    );
    ret
}

/// Terminate the process. The kernel never returns from this call.
pub fn exit(code: u64) -> ! {
    unsafe { raw_syscall(SYS_EXIT, code, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

/// `write(fd, buf, len)`; returns bytes written or -1.
pub fn write(fd: u64, buf: &[u8]) -> i64 {
    unsafe { raw_syscall(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64) as i64 }
}

/// `read(fd, buf, len)`; returns bytes read, 0 at EOF, or -1.
pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 }
}

/// `open(path, flags)` for a NUL-terminated path. Returns a fd or -1.
///
/// Takes `&CStr` (`c"demo.txt"`) so no stack copy is needed: the freestanding
/// user target has no `memset`/`memcpy`, and a zeroed path buffer would pull
/// one in at link time.
pub fn open_cstr(path: &core::ffi::CStr, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_OPEN, path.as_ptr() as u64, flags, 0) as i64 }
}

/// `close(fd)`; 0 on success, -1 on error.
pub fn close(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_CLOSE, fd, 0, 0) as i64 }
}

/// `lseek(fd, offset, whence)`; returns the new offset or -1.
pub fn lseek(fd: u64, offset: u64, whence: u64) -> i64 {
    unsafe { raw_syscall(SYS_LSEEK, fd, offset, whence) as i64 }
}

/// `brk(addr)`: set the user heap break (0 queries). Returns the new
/// page-aligned break, or `u64::MAX` on invalid input.
pub fn brk(addr: u64) -> u64 {
    unsafe { raw_syscall(SYS_BRK, addr, 0, 0) }
}

/// Write a string to stdout; returns bytes written or -1.
pub fn puts(s: &str) -> i64 {
    write(STDOUT_FILENO, s.as_bytes())
}
