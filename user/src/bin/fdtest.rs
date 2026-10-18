//! Ring-3 fd table regression: FAT snapshot read/seek/close semantics and the
//! error paths (bad flags, missing files, std fds that are not readable,
//! writable or seekable). Prints `fdtest: ok`, or `fdtest: FAIL <n>` naming
//! the first failed check, then exits.
#![no_std]
#![no_main]

use ulib::{
    close, exit, lseek, open_cstr, read, write, O_RDONLY, SEEK_CUR, SEEK_END, SEEK_SET,
    STDIN_FILENO, STDOUT_FILENO,
};

/// Any flag other than `O_RDONLY` must be rejected by `SYS_OPEN`.
const BAD_FLAGS: u64 = 2;

fn fail(check: u32) -> ! {
    // Allocation-free and memcpy-free: build the message byte by byte.
    let mut line = [0u8; 32];
    let prefix = b"fdtest: FAIL ";
    let mut i = 0;
    while i < prefix.len() {
        line[i] = prefix[i];
        i += 1;
    }
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v = check;
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        line[i] = digits[n];
        i += 1;
    }
    line[i] = b'\n';
    write(STDOUT_FILENO, &line[..i]);
    exit(1)
}

fn check(cond: bool, n: u32) {
    if !cond {
        fail(n);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut buf = [0u8; 4];

    let fd = open_cstr(c"demo.txt", O_RDONLY);
    check(fd >= 3, 1);
    let fd = fd as u64;

    check(read(fd, &mut buf) == 4, 2);
    check(buf == *b"hell", 3);

    check(lseek(fd, 0, SEEK_SET) == 0, 4);
    check(read(fd, &mut buf) == 4, 5);
    check(buf == *b"hell", 6);

    let end = lseek(fd, 0, SEEK_END);
    check(end > 0, 7);
    check(lseek(fd, 0, SEEK_CUR) == end, 8);
    check(read(fd, &mut buf) == 0, 9);
    check(lseek(fd, end as u64 + 1, SEEK_SET) == -1, 10);

    check(close(fd) == 0, 11);
    check(close(fd) == -1, 12);
    check(open_cstr(c"no-such-file", O_RDONLY) == -1, 13);
    check(open_cstr(c"demo.txt", BAD_FLAGS) == -1, 14);

    check(read(STDOUT_FILENO, &mut buf) == -1, 15);
    check(write(STDIN_FILENO, b"x") == -1, 16);
    check(lseek(STDIN_FILENO, 0, SEEK_SET) == -1, 17);

    write(STDOUT_FILENO, b"fdtest: ok\n");
    exit(0)
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
