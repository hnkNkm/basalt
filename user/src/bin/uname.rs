//! `uname [-a] [-s] [-m] [-r]`: system identification. `-s` (default) prints
//! `basalt`, `-m` prints `x86_64`, `-r` prints the kernel version line from
//! `/proc/version` (the same string as the kernel shell's `version`), `-a`
//! prints `basalt x86_64 <version>`. Exit 0; usage 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, close, exit, open_cstr, puts, read, O_RDONLY};

fn usage() -> ! {
    puts("usage: uname [-a|-s|-m|-r]\n");
    exit(2)
}

/// The `/proc/version` line (the kernel's version string).
fn version_line(out: &mut [u8]) -> usize {
    let fd = open_cstr(c"/proc/version", O_RDONLY);
    if fd < 0 {
        return 0;
    }
    let mut total = 0usize;
    while total < out.len() {
        let n = read(fd as u64, &mut out[total..]);
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    close(fd as u64);
    // Trim a trailing newline, if any.
    while total > 0 && out[total - 1] == b'\n' {
        total -= 1;
    }
    total
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mut all = false;
    let mut kernel = false; // -s
    let mut machine = false; // -m
    let mut release = false; // -r
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { arg(argv, i) }.to_bytes();
        match a {
            b"-a" | b"-all" => all = true,
            b"-s" | b"-kernel-name" => kernel = true,
            b"-m" | b"-processor" | b"-hardware-platform" => machine = true,
            b"-r" | b"-release" => release = true,
            _ => usage(),
        }
        i += 1;
    }
    let mut vbuf = [0u8; 96];
    if all || kernel || machine || release {
        let vlen = version_line(&mut vbuf);
        if all {
            ulib::puts("basalt x86_64 ");
            ulib::write_all(ulib::STDOUT_FILENO, &vbuf[..vlen]);
            ulib::puts("\n");
        } else if kernel {
            ulib::puts("basalt\n");
        } else if machine {
            ulib::puts("x86_64\n");
        } else {
            ulib::write_all(ulib::STDOUT_FILENO, &vbuf[..vlen]);
            ulib::puts("\n");
        }
    } else {
        ulib::puts("basalt\n");
    }
    exit(0)
}
