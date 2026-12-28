//! `kill [-SIG] <pid>`: send a signal to a process. `SIG` is a number or a
//! name (`HUP`, `INT`, `QUIT`, `KILL`, `USR1`, `TERM`, `CHLD`, with or
//! without a `SIG` prefix); the default is `KILL` (exit status 137).
//! `kill -0 <pid>` sends
//! nothing: it only checks that the process is live (exit 0, no output).
//! Prints
//! `kill: <pid>: no such process` and exits 1 when the kernel rejects the pid
//! or the signal, and `usage: kill [-SIG] <pid>` (exit 2) for bad arguments.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, exit, kill, puts, Line, SIGALRM, SIGCHLD, SIGCONT, SIGINT, SIGKILL, SIGPIPE, SIGQUIT,
    SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1, SIG_HUP,
};

fn usage() -> ! {
    puts("usage: kill [-SIG] <pid>\n");
    exit(2)
}

/// Decimal number, or `None` for anything else (including empty).
fn parse(a: &[u8]) -> Option<u64> {
    if a.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in a {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
    }
    Some(v)
}

/// Signal from `-N`, `-NAME` or `-SIGNAME` (without the dash).
fn parse_sig(a: &[u8]) -> Option<u64> {
    if let Some(n) = parse(a) {
        return Some(n);
    }
    let name = a.strip_prefix(b"SIG").unwrap_or(a);
    match name {
        b"HUP" => Some(SIG_HUP),
        b"INT" => Some(SIGINT),
        b"QUIT" => Some(SIGQUIT),
        b"KILL" => Some(SIGKILL),
        b"USR1" => Some(SIGUSR1),
        b"PIPE" => Some(SIGPIPE),
        b"ALRM" => Some(SIGALRM),
        b"TERM" => Some(SIGTERM),
        b"CHLD" => Some(SIGCHLD),
        b"CONT" => Some(SIGCONT),
        b"TSTP" => Some(SIGTSTP),
        b"TTIN" => Some(SIGTTIN),
        b"TTOU" => Some(SIGTTOU),
        _ => None,
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc != 2 && argc != 3 {
        usage();
    }
    let mut sig = SIGKILL;
    if argc == 3 {
        let s = unsafe { arg(argv, 1) }.to_bytes();
        match s.strip_prefix(b"-").and_then(parse_sig) {
            Some(v) => sig = v,
            None => usage(),
        }
    }
    let Some(pid) = parse(unsafe { arg(argv, argc - 1) }.to_bytes()) else {
        usage()
    };
    if kill(pid, sig) < 0 {
        Line::new()
            .str("kill: ")
            .num(pid)
            .str(": no such process\n")
            .flush();
        exit(1);
    }
    exit(0)
}
