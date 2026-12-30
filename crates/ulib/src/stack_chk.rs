//! Stack canary symbols for `-Z stack-protector=strong` (P15-A).
//!
//! Every ring-3 binary built for `x86_64-user` is compiled with the stack
//! protector, so the shared runtime supplies the two symbols the compiler
//! emits: `__stack_chk_guard` (a fixed non-zero value in `.rodata`) and
//! `__stack_chk_fail` (report on stderr and exit with status 101, matching the
//! Rust panic convention). The message is fixed (no formatting/allocation) and
//! the function has no array or address-taken local, so it is not itself
//! instrumented and cannot recurse.

use crate::{exit, write, STDERR_FILENO};

/// Non-zero fixed canary value. Not a secret: this is a single-user OS and the
/// canary only detects accidental/overflow writes to the saved frame state.
#[unsafe(no_mangle)]
pub static __stack_chk_guard: u64 = 0x0000_5a5a_dead_beef_cafe;

/// Called by the compiler's stack protector when a canary check fails.
#[unsafe(no_mangle)]
pub extern "C" fn __stack_chk_fail() -> ! {
    let _ = write(STDERR_FILENO, b"stack smashing detected\n");
    exit(101)
}
