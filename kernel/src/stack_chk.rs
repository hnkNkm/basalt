//! Stack canary symbols for `-Z stack-protector=strong` (P15-A).
//!
//! Rust's stack protector emits references to `__stack_chk_guard` (loaded at
//! function entry) and `__stack_chk_fail` (called when the saved canary
//! changed). The custom no_std target has no runtime providing them, so the
//! kernel defines both here. The guard is a fixed non-secret value: this is a
//! single-user OS and the canary is a corruption tripwire, not a security
//! secret. `__stack_chk_fail` panics (the panic handler prints `KERNEL PANIC`
//! with a backtrace and halts), so a corrupted kernel stack stops the machine
//! instead of returning into damaged state.

/// Non-zero fixed canary value. Referenced by every instrumented function.
#[unsafe(no_mangle)]
pub static __stack_chk_guard: u64 = 0x0000_5a5a_dead_beef_cafe;

/// Called by the compiler's stack protector when a canary check fails.
#[unsafe(no_mangle)]
pub extern "C" fn __stack_chk_fail() -> ! {
    panic!("stack smashing detected");
}
