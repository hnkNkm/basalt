//! Ring-3 leak probe: hand `sys_write` pointers into the kernel image, the
//! physmap window and an unmapped user page. A hardened kernel rejects all
//! of them with a nonzero return; any success means user-pointer translation
//! leaked supervisor bytes (printed by the kernel, hence "LEAK").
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

static PROBE_OK: &[u8] = b"probe: no leak\n";
static PROBE_LEAK: &[u8] = b"probe: LEAK\n";

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Kernel text, physmap base, unmapped user address. One byte is enough:
    // any nonzero return means sys_write accepted a forbidden pointer.
    let bad = [
        0xffff_ffff_8010_0000u64,
        0xffff_8000_0000_0000,
        0xdead_0000,
    ];
    let mut leak = false;
    for &ptr in &bad {
        if unsafe { syscall(SYS_WRITE, ptr, 1) } != 0 {
            leak = true;
        }
    }
    let msg = if leak { PROBE_LEAK } else { PROBE_OK };
    unsafe {
        syscall(SYS_WRITE, msg.as_ptr() as u64, msg.len() as u64);
        syscall(SYS_EXIT, 0, 0);
    }
    loop {}
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
