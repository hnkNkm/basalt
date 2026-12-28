//! Minimal external SDK program: prints argc/argv, pid/ppid and checks
//! getrandom. Built as an independent Cargo project depending on `ulib`.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, exit, getpid, getppid, getrandom, puts, Line};

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    puts("hello-sdk: start\n");
    Line::new()
        .str("hello-sdk: argc=")
        .num(argc as u64)
        .str("\n")
        .flush();
    let mut i = 0;
    while i < argc {
        let a = unsafe { arg(argv, i) };
        Line::new()
            .str("hello-sdk: argv[")
            .num(i as u64)
            .str("]=")
            .bytes(a.to_bytes())
            .str("\n")
            .flush();
        i += 1;
    }
    Line::new()
        .str("hello-sdk: pid=")
        .num(getpid() as u64)
        .str(" ppid=")
        .num(getppid() as u64)
        .str("\n")
        .flush();
    let mut rnd = [0u8; 16];
    if getrandom(&mut rnd) == rnd.len() as i64 {
        puts("hello-sdk: getrandom ok\n");
    } else {
        puts("hello-sdk: getrandom FAIL\n");
        exit(1);
    }
    puts("hello-sdk: done\n");
    exit(0)
}
