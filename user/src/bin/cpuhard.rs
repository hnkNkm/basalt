//! CPU-hardening check (SMAP/UMIP). Two modes:
//!
//! - no argument: set RFLAGS.AC in ring 3, then make a normal `write`
//!   syscall in the same asm block. Interrupt gates do not clear AC, so the
//!   kernel's entry stub must (otherwise SMAP is effectively off while AC=1).
//!   The write must still succeed (the kernel reaches user memory only
//!   through the physmap) and the user's AC must survive the `iretq`.
//!   Prints `cpuhard: ac ok`.
//! - `cpuhard umip`: runs `sgdt` from ring 3. With CR4.UMIP set this raises
//!   #GP and the kernel kills the process (status 128 + 13 = 141); reaching
//!   the next line means UMIP is off.

#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::c_char;
use ulib::{arg, exit, puts, SYS_WRITE};

const RFLAGS_AC: u64 = 1 << 18;

/// Set AC, `write(1, msg)`, read back RFLAGS, clear AC again. Returns the
/// syscall result and the RFLAGS seen right after the syscall. Everything
/// between setting and clearing AC is this asm block, so no compiled code
/// runs with AC=1.
fn write_with_ac(msg: &[u8]) -> (u64, u64) {
    let ret: u64;
    let flags: u64;
    unsafe {
        asm!(
            "pushfq",
            "or qword ptr [rsp], {ac}",
            "popfq",
            "int 0x80",
            "pushfq",
            "pop {flags}",
            "pushfq",
            "btr qword ptr [rsp], 18",
            "popfq",
            ac = const RFLAGS_AC,
            flags = out(reg) flags,
            inlateout("rax") SYS_WRITE => ret,
            in("rdi") 1u64,
            in("rsi") msg.as_ptr() as u64,
            in("rdx") msg.len() as u64,
        );
    }
    (ret, flags)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc >= 2 && unsafe { arg(argv, 1) } == c"umip" {
        let mut buf = [0u8; 10];
        unsafe {
            asm!("sgdt [{}]", in(reg) buf.as_mut_ptr(), options(nostack));
        }
        // Only reached when UMIP is off: the kernel should have killed us.
        puts("cpuhard: umip FAIL (sgdt ran in ring 3)\n");
        exit(1);
    }

    let msg = b"cpuhard: ac ok\n";
    let (ret, flags) = write_with_ac(msg);
    if ret != msg.len() as u64 {
        puts("cpuhard: FAIL write with AC set\n");
        exit(1);
    }
    if flags & RFLAGS_AC == 0 {
        puts("cpuhard: FAIL user AC lost across the syscall\n");
        exit(1);
    }
    exit(0)
}
