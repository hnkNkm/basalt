//! Ring-3 demand-paging demo: extend the heap with `brk`, then touch one byte
//! in each of two deliberately unmapped pages. Each first touch page-faults;
//! the kernel maps a zeroed page and re-executes the store. Prints `heap: ok`
//! only if both pages read back correctly.

#![no_std]
#![no_main]

use ulib::{brk, exit, puts};

const HEAP_GROW: u64 = 0x2000;

fn fail() -> ! {
    puts("heap: FAIL\n");
    exit(1)
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let base = brk(0);
    if base == u64::MAX || base & 0xfff != 0 {
        fail();
    }
    // Out-of-window requests must be rejected without moving the break.
    if brk(u64::MAX) != u64::MAX || brk(0x1000) != u64::MAX {
        fail();
    }
    let new = brk(base + HEAP_GROW);
    if new != base + HEAP_GROW {
        fail();
    }

    let page0 = base as *mut u8;
    let page1 = (base + 0x1000) as *mut u8;
    unsafe {
        // Neither page is mapped by brk itself: both stores fault and are
        // resolved by demand paging.
        core::ptr::write_volatile(page0, 0x5a);
        core::ptr::write_volatile(page1, 0xa5);
        if core::ptr::read_volatile(page0) != 0x5a
            || core::ptr::read_volatile(page1) != 0xa5
        {
            fail();
        }
    }
    puts("heap: ok\n");
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
