//! Ring-3 leak probe: hand `write` pointers into the kernel image, the
//! physmap window and an unmapped user page. A hardened kernel rejects all of
//! them (return 0 or -1) without emitting a byte; any other return means
//! user-pointer translation leaked supervisor bytes (hence "LEAK").
#![no_std]
#![no_main]

use ulib::{exit, puts, raw_syscall, STDOUT_FILENO, SYS_WRITE};

static PROBE_OK: &str = "probe: no leak\n";
static PROBE_LEAK: &str = "probe: LEAK\n";

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Kernel text, physmap base, unmapped user address. One byte is enough:
    // a positive return means sys_write accepted a forbidden pointer.
    let bad = [
        0xffff_ffff_8010_0000u64,
        0xffff_8000_0000_0000,
        0xdead_0000,
    ];
    let mut leak = false;
    for &ptr in &bad {
        let ret = unsafe { raw_syscall(SYS_WRITE, STDOUT_FILENO, ptr, 1) };
        // 0 = old "nothing written" rejection, u64::MAX = ABI v2 error.
        if ret != 0 && ret != u64::MAX {
            leak = true;
        }
    }
    if leak {
        puts(PROBE_LEAK);
    } else {
        puts(PROBE_OK);
    }
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
