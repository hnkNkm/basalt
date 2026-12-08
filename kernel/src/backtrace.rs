//! Bounded, fault-proof frame-pointer walks for panic and exception dumps.
//!
//! A walk never trusts a frame pointer by itself. The starting stack pointer
//! selects one of the known kernel stack windows (the boot stack, any slot's
//! always-mapped kernel stack, any CPU's idle/#DF stack); every later `rbp`
//! must stay 8-byte aligned and strictly increasing inside that same window
//! before it is read. A corrupt chain stops the walk instead of faulting.
//!
//! Output is serial (always) plus the framebuffer when its lock is free:
//! `  bt #N 0xADDR` for kernel frames, `  ubt #N 0xADDR` for user frames.
//! No allocation and no locking: this runs on an AP, while BKL panic spinners
//! are halted, and with a console lock possibly held by the faulting code.

use common::{BOOT_STACK_SIZE, BOOT_STACK_TOP};

/// A deliberately small bound: enough for the shell/syscall call chain.
const MAX_FRAMES: usize = 24;

type Range = (u64, u64);

fn inside(r: Range, addr: u64) -> bool {
    addr >= r.0 && addr < r.1
}

fn frame_ok(r: Range, rbp: u64) -> bool {
    rbp & 7 == 0
        && rbp >= r.0
        && rbp
            .checked_add(16)
            .map(|end| end <= r.1)
            .unwrap_or(false)
}

/// The stack window containing `anchor` (the current rsp or the interrupt
/// frame's address). Including every slot/CPU range is only for the lookup;
/// the anchor proves which stack is live, and the walk stays inside it.
fn stack_containing(anchor: u64) -> Option<Range> {
    let boot = (
        BOOT_STACK_TOP - BOOT_STACK_SIZE,
        BOOT_STACK_TOP,
    );
    if inside(boot, anchor) {
        return Some(boot);
    }
    for i in 0..crate::percpu::MAX_CPUS {
        let r = crate::percpu::idle_stack_range(i);
        if inside(r, anchor) {
            return Some(r);
        }
        let r = crate::percpu::df_stack_range(i);
        if inside(r, anchor) {
            return Some(r);
        }
    }
    let df = crate::process::df_stack_range();
    if inside(df, anchor) {
        return Some(df);
    }
    for i in 0..crate::process::MAX_PROCS {
        let r = crate::process::kernel_stack_range(i);
        if inside(r, anchor) {
            return Some(r);
        }
    }
    None
}

#[inline(never)]
fn read_u64(addr: u64) -> u64 {
    // SAFETY: every caller checks the address and the next 8 bytes against a
    // known mapped stack window before this point.
    unsafe { core::ptr::read_volatile(addr as *const u64) }
}

fn emit(kind: &str, n: usize, addr: u64) {
    crate::print::print_args_try(format_args!("  {} #{} {:#x}\n", kind, n, addr));
}

/// Walk a kernel frame chain. `start_rip` is the faulting instruction when
/// this is an exception; for a panic the return address of the panic handler
/// becomes frame #0. `anchor` is the current rsp/frame address, used only to
/// select the stack window.
#[inline(never)]
pub fn kernel(start_rip: Option<u64>, rbp: u64, anchor: u64) {
    let Some(r) = stack_containing(anchor) else {
        return;
    };
    let mut n = 0usize;
    if let Some(rip) = start_rip {
        emit("bt", n, rip);
        n += 1;
    }
    let mut cur = rbp;
    while n < MAX_FRAMES {
        if !frame_ok(r, cur) {
            break;
        }
        let ret = read_u64(cur + 8);
        if ret == 0 {
            break;
        }
        emit("bt", n, ret);
        n += 1;
        let next = read_u64(cur);
        if !frame_ok(r, next) || next <= cur {
            break;
        }
        cur = next;
    }
}

/// Walk a ring-3 frame chain through `copy_from_user` (never a raw user
/// dereference). The faulting RIP is `ubt #0`; every caller return address is
/// checked against the user stack window and read through the kernel's
/// user-copy validator.
#[inline(never)]
pub fn user(rip: u64, rbp: u64) {
    emit("ubt", 0, rip);
    let (lo, hi) = crate::process::user_stack_range();
    let mut n = 1usize;
    let mut cur = rbp;
    while n < MAX_FRAMES {
        if cur < lo
            || cur & 7 != 0
            || cur.checked_add(16).map(|end| end > hi).unwrap_or(true)
        {
            break;
        }
        let mut buf = [0u8; 16];
        if crate::process::copy_from_user(&mut buf, cur).is_err() {
            break;
        }
        let mut next_b = [0u8; 8];
        let mut ret_b = [0u8; 8];
        next_b.copy_from_slice(&buf[..8]);
        ret_b.copy_from_slice(&buf[8..]);
        let next = u64::from_le_bytes(next_b);
        let ret = u64::from_le_bytes(ret_b);
        if ret == 0 {
            break;
        }
        emit("ubt", n, ret);
        n += 1;
        if next <= cur || next & 7 != 0 {
            break;
        }
        cur = next;
    }
}
