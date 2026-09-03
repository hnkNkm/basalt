//! Ring-3 demo program: writes a greeting through the `int 0x80` syscall
//! interface (sys_write) and then exits (sys_exit).

#![no_std]
#![no_main]

use core::arch::asm;

const SYS_EXIT: u64 = 0;
const SYS_WRITE: u64 = 1;

#[inline(always)]
unsafe fn syscall(num: u64, arg1: u64, arg2: u64) -> u64 {
    let ret: u64;
    asm!(
        "int 0x80",
        inlateout("rax") num => ret,
        in("rdi") arg1,
        in("rsi") arg2,
        options(nostack, preserves_flags)
    );
    ret
}

static GREETING: &[u8] = b"hello from user mode\n";

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    unsafe {
        syscall(SYS_WRITE, GREETING.as_ptr() as u64, GREETING.len() as u64);
        syscall(SYS_EXIT, 0, 0);
    }
    loop {}
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
