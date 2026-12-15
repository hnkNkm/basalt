//! P10 input test: read the generic event ring after QEMU injects a PS/2
//! mouse move and button, accumulate relative deltas, and print markers.

#![no_std]
#![no_main]

use ulib::{
    exit, raw_syscall, sleep_ms, InputEvent, Line, INPUT_MOUSE, INPUT_MOUSE_BUTTON,
    INPUT_MOUSE_MOVE, INPUT_NONBLOCK, SYS_INPUT,
};

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut dx = 0i64;
    let mut dy = 0i64;
    let mut buttons = 0u32;
    let mut tries = 0;
    while tries < 200 && buttons == 0 {
        let mut ev = [InputEvent {
            kind: 0,
            code: 0,
            value: 0,
            aux: 0,
        }; 8];
        let n = unsafe {
            raw_syscall(
                SYS_INPUT,
                ev.as_mut_ptr() as u64,
                ev.len() as u64,
                INPUT_NONBLOCK,
            )
        } as i64;
        if n > 0 {
            for e in &ev[..n as usize] {
                if e.kind != INPUT_MOUSE {
                    continue;
                }
                if e.code == INPUT_MOUSE_MOVE {
                    dx += e.value as i64;
                    dy += e.aux as i64;
                } else if e.code == INPUT_MOUSE_BUTTON {
                    buttons = e.value as u32;
                }
            }
        } else {
            sleep_ms(5);
        }
        tries += 1;
    }
    if dx != 20 || dy != 10 || buttons != 1 {
        Line::new().str("input: FAIL\n").flush();
        exit(1)
    }
    Line::new().str("input: mouse 20 10 1\n").flush();
    Line::new().str("input: wait\n").flush();

    // Second phase: the queue is empty, so flags 0 must block as Wait::Input
    // and restart after the host injects one more move while still pressed.
    let mut ev = [InputEvent {
        kind: 0,
        code: 0,
        value: 0,
        aux: 0,
    }; 8];
    let n = unsafe { raw_syscall(SYS_INPUT, ev.as_mut_ptr() as u64, ev.len() as u64, 0) } as i64;
    if n != 1
        || ev[0].kind != INPUT_MOUSE
        || ev[0].code != INPUT_MOUSE_MOVE
        || ev[0].value != 7
        || ev[0].aux != 4
    {
        Line::new().str("input: blocking FAIL\n").flush();
        exit(1)
    }
    Line::new().str("input: blocking 7 4\n").flush();
    Line::new().str("input: ok\n").flush();
    exit(0)
}
