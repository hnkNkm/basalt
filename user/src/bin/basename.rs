//! `basename NAME [SUFFIX]`: the final path component with SUFFIX removed.
//! See `basename_impl.rs` (shared with `dirname`).

#![no_std]
#![no_main]

#[path = "basename_impl.rs"]
mod basename_impl;

use core::ffi::c_char;

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    basename_impl::run(argc, argv)
}
