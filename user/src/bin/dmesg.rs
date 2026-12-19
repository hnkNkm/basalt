//! `dmesg`: print the kernel diagnostic log ring via `/proc/dmesg`.
//!
//! No options (`-c` is not supported: procfs is a read-only snapshot of the
//! ring). Output is streamed in 1 KiB chunks; errors print
//! `dmesg: /proc/dmesg: cannot read` on stderr and exit 1; extra arguments
//! print `dmesg: usage: dmesg` and exit 2.
#![no_std]
#![no_main]
use core::ffi::c_char;
use ulib::{close, exit, open_cstr, read, write_all, O_RDONLY, STDERR_FILENO, STDOUT_FILENO};

fn fail() -> ! {
    let _ = write_all(STDERR_FILENO, b"dmesg: /proc/dmesg: cannot read\n");
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, _argv: *const *const c_char) -> ! {
    if argc > 1 {
        let _ = write_all(STDERR_FILENO, b"dmesg: usage: dmesg\n");
        exit(2);
    }
    let fd = open_cstr(c"/proc/dmesg", O_RDONLY);
    if fd < 0 {
        fail();
    }
    let mut buf = [0u8; 1024];
    loop {
        let n = read(fd as u64, &mut buf);
        if n < 0 {
            let _ = close(fd as u64);
            fail();
        }
        if n == 0 {
            break;
        }
        if !write_all(STDOUT_FILENO, &buf[..n as usize]) {
            let _ = close(fd as u64);
            exit(1);
        }
    }
    let _ = close(fd as u64);
    exit(0)
}
