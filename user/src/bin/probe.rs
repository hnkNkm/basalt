//! Ring-3 leak probe: hand `write` pointers into the kernel image, the
//! physmap window and an unmapped user page. A hardened kernel rejects all of
//! them (return 0 or -1) without emitting a byte; any other return means
//! user-pointer translation leaked supervisor bytes (hence "LEAK").
#![no_std]
#![no_main]

use ulib::{
    exit, puts, raw_syscall, MMAP_BASE, MMAP_END, PROT_READ, PROT_WRITE, SIGUSR1, STDOUT_FILENO,
    SYS_CHDIR, SYS_EXEC, SYS_GETCWD, SYS_IOCTL, SYS_MMAP, SYS_MPROTECT, SYS_MUNMAP, SYS_SIGACTION,
    SYS_WRITE, TCGETS, TCSETS, TIOCGPGRP, TIOCGWINSZ, TIOCSPGRP,
};

static PROBE_OK: &str = "probe: no leak\n";
static PROBE_LEAK: &str = "probe: LEAK\n";

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Kernel text, physmap base, unmapped user address. One byte is enough:
    // a positive return means sys_write accepted a forbidden pointer.
    let bad = [0xffff_ffff_8010_0000u64, 0xffff_8000_0000_0000, 0xdead_0000];
    let mut leak = false;
    for &ptr in &bad {
        let ret = unsafe { raw_syscall(SYS_WRITE, STDOUT_FILENO, ptr, 1) };
        // 0 = old "nothing written" rejection, u64::MAX = ABI v2 error.
        if ret != 0 && ret != u64::MAX {
            leak = true;
        }
    }
    // ABI check (invariant 9): the memory syscalls reject kernel addresses
    // and anything outside the mmap window with -1 (they never touch a
    // pointer, but an accepted out-of-window address would map over the
    // image, heap, stack or kernel).
    let rw = PROT_READ | PROT_WRITE;
    let mut mm_bad = false;
    for &ptr in &bad {
        mm_bad |= unsafe { raw_syscall(SYS_MMAP, ptr, 4096, rw) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MUNMAP, ptr, 4096, 0) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MPROTECT, ptr, 4096, PROT_READ) } != u64::MAX;
    }
    for &ptr in &[
        0x40_0000u64,
        0x2000_0000,
        0x7fff_e000,
        MMAP_BASE - 4096,
        MMAP_END,
    ] {
        mm_bad |= unsafe { raw_syscall(SYS_MMAP, ptr, 4096, rw) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MUNMAP, ptr, 4096, 0) } != u64::MAX;
        mm_bad |= unsafe { raw_syscall(SYS_MPROTECT, ptr, 4096, PROT_READ) } != u64::MAX;
    }
    if mm_bad {
        puts("probe: mmap FAIL\n");
        exit(1);
    }
    // `exec`, `chdir` and `getcwd` take user pointers too (invariant 9).
    let mut path_bad = false;
    for &ptr in &bad {
        path_bad |= unsafe { raw_syscall(SYS_EXEC, ptr, 0, 0) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_CHDIR, ptr, 0, 0) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_GETCWD, ptr, 64, 0) } != u64::MAX;
    }
    // `sigaction` with a kernel handler or restorer (the first two pointers).
    for &ptr in &bad[..2] {
        path_bad |= unsafe { raw_syscall(SYS_SIGACTION, SIGUSR1, ptr, 0x40_0000) } != u64::MAX;
        path_bad |= unsafe { raw_syscall(SYS_SIGACTION, SIGUSR1, 0x40_0000, ptr) } != u64::MAX;
    }
    if path_bad {
        puts("probe: path FAIL\n");
        exit(1);
    }
    // `ioctl` termios/pgrp/winsize requests validate their user pointer before
    // any state change (fd 0 is the console input).
    let mut ioctl_bad = false;
    for &ptr in &bad {
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TCGETS, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TCSETS, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGPGRP, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCGWINSZ, ptr) } != u64::MAX;
        ioctl_bad |= unsafe { raw_syscall(SYS_IOCTL, 0, TIOCSPGRP, ptr) } != u64::MAX;
    }
    if ioctl_bad {
        puts("probe: ioctl FAIL\n");
        exit(1);
    }
    if leak {
        puts(PROBE_LEAK);
    } else {
        puts(PROBE_OK);
    }
    exit(0)
}
