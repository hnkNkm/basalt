//! Ring-3 crash demo: dereference a null pointer to raise a page fault from
//! ring 3. The kernel should kill this process ("process: fault" on serial)
//! and return to a working shell instead of halting.

#![no_std]
#![no_main]

#[allow(clippy::zero_ptr, clippy::empty_loop)] // deliberate null fault, then halt
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Address 0 is never mapped in the user space (only segments, the user
    // stack and the framebuffer are), so this read page-faults with U=1.
    let p = 0usize as *const u64;
    unsafe {
        core::ptr::read_volatile(p);
    }
    loop {}
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
