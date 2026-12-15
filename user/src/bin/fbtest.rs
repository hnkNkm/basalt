//! P10 framebuffer smoke test: query the actual GOP mode, write a small
//! rectangle/pattern through the user mapping, and report serial markers.

#![no_std]
#![no_main]

use ulib::{exit, raw_syscall, FbInfo, Line, SYS_FB_INFO};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut info = FbInfo {
        addr: 0,
        size: 0,
        stride_px: 0,
        width: 0,
        height: 0,
        rshift: 0,
        gshift: 0,
        bshift: 0,
        bpp: 0,
    };
    let r = unsafe { raw_syscall(SYS_FB_INFO, &mut info as *mut FbInfo as u64, 0, 0) };
    if r != 0
        || info.addr == 0
        || info.width == 0
        || info.height == 0
        || info.stride_px < info.width as u64
        || info.bpp != 32
    {
        Line::new().str("fb: FAIL\n").flush();
        exit(1)
    }
    Line::new()
        .str("fb: ")
        .num(info.width as u64)
        .str("x")
        .num(info.height as u64)
        .str("\n")
        .flush();

    // A small 32x16 rectangle at (8, 8), with a checkerboard pattern so the
    // write is visible without assuming a particular pixel byte order.
    let base = info.addr as *mut u32;
    let stride = info.stride_px as usize;
    let mut y = 0u32;
    while y < 16 {
        let mut x = 0u32;
        while x < 32 {
            let v = if (x + y) & 1 == 0 {
                0x00ff_ffff
            } else {
                0x0000_0000
            };
            unsafe {
                base.add((8 + y) as usize * stride + (8 + x) as usize)
                    .write_volatile(v)
            };
            x += 1;
        }
        y += 1;
    }
    Line::new().str("fb: map ok\n").flush();
    exit(0)
}
