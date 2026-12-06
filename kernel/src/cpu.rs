//! CPU hardening features: SMEP, SMAP and UMIP.
//!
//! Detection is CPUID leaf 7, subleaf 0 (EBX bit 7 = SMEP, EBX bit 20 =
//! SMAP, ECX bit 2 = UMIP). Each supported feature is switched on in CR4 and
//! the result is logged once. Effects, given that no kernel or shared mapping
//! carries the USER bit (see AGENTS.md "CPU hardening"):
//!
//! - SMEP: ring 0 never fetches instructions from a user page.
//! - SMAP: ring 0 never reads/writes a user page directly (the kernel only
//!   reaches user memory through the physmap alias) unless RFLAGS.AC is set;
//!   the IDT stub clears AC on every entry, so it is always clear in the kernel.
//! - UMIP: ring 3 `sgdt`/`sidt`/`sldt`/`smsw`/`str` raise #GP instead of
//!   leaking descriptor-table addresses.

use core::arch::asm;
use core::arch::x86_64::__cpuid_count;

const CR4_UMIP: u64 = 1 << 11;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;

const EBX_SMEP: u32 = 1 << 7;
const EBX_SMAP: u32 = 1 << 20;
const ECX_UMIP: u32 = 1 << 2;

/// Enable every supported hardening feature and log one `[os] cpu:` line.
/// Call once, with the kernel CR3 active and before the first user process.
pub fn init() {
    // SAFETY: CPUID is always available in long mode; leaf 7 is only read
    // when the maximum basic leaf covers it.
    let (ebx, ecx) = unsafe {
        if __cpuid_count(0, 0).eax >= 7 {
            let r = __cpuid_count(7, 0);
            (r.ebx, r.ecx)
        } else {
            (0, 0)
        }
    };
    let smep = ebx & EBX_SMEP != 0;
    let smap = ebx & EBX_SMAP != 0;
    let umip = ecx & ECX_UMIP != 0;

    let mut want = 0u64;
    if smep {
        want |= CR4_SMEP;
    }
    if smap {
        want |= CR4_SMAP;
    }
    if umip {
        want |= CR4_UMIP;
    }
    if want != 0 {
        // SAFETY: only bits whose CPUID feature flag is set are turned on,
        // so the write cannot fault; the kernel never touches user memory
        // directly, so SMAP/SMEP change no existing kernel behaviour.
        unsafe {
            let cr4: u64;
            asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
            asm!("mov cr4, {}", in(reg) cr4 | want, options(nostack, preserves_flags));
        }
    }

    let onoff = |b: bool| if b { "on" } else { "off" };
    crate::print!(
        "[os] cpu: smep {}, smap {}, umip {}\n",
        onoff(smep),
        onoff(smap),
        onoff(umip)
    );
}
