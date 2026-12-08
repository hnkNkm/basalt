//! Signal regression. Numbered checks:
//!
//!  1. a SIGUSR1 handler runs on `kill(self, USR1)` (before `kill` returns)
//!     and execution continues;
//!  2. a SIGINT handler catches `kill(self, INT)`;
//!  3. ignoring SIGTERM keeps the process alive after `kill(self, TERM)`;
//!  4. a child with the default SIGTERM action (here `sleep.elf`, blocked)
//!     ends with status 143;
//!  5. `sigaction` of SIGKILL is -1, and `kill(child, 9)` gives status 137;
//!  6. a child blocked in `read` on an empty pipe gets SIGUSR1: its handler
//!     runs, the read restarts, and after the parent writes it completes
//!     (status 0);
//!  7. a SIGCHLD handler in the parent runs when a child exits;
//!  8. a forged `sigreturn` frame with a kernel `rip` kills the child with
//!     status 139 (`SIGFRAME_STATUS`), never the kernel;
//!  9. `sigaction` with a kernel-address handler or restorer, or a real
//!     handler with restorer 0/1, is -1;
//! 10. a handler can make syscalls (it `write`s a message);
//! 11. a forged frame with a kernel `cs` -> 139; 12. a `sigreturn` whose
//!     `rsp` is unmapped -> 139; 13. a valid forged frame is accepted (the
//!     child jumps to a function and exits 0).
//!
//! Prints `sigt: in handler` once and `sig: ok`, or `sig: FAIL <n>` (exit 1).
//! The same binary is its own helper: `sigt.elf exit0`, `read`, `badrip`,
//! `badcs`, `badsp`, `okjmp`. `sigt int` installs a SIGINT handler, prints
//! `sigt: waiting`, sleeps, and on Ctrl-C prints `sigt: caught SIGINT` and
//! exits 0 (the handler survives the default action 130).

#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::{c_char, CStr};
use core::sync::atomic::{AtomicU64, Ordering};
use ulib::{
    arg, close, dup, dup2, exit, getpid, kill, pipe, puts, read, sig_default, sig_ignore,
    sigaction, sigaction_raw, sleep_ms, spawn, wait, write, Line, SigFrame, SIGCHLD, SIGINT,
    SIGKILL, SIGTERM, SIGUSR1, STDIN_FILENO, SYS_SIGRETURN,
};

const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;
const UNMAPPED_PTR: u64 = 0x6000_0000;
/// User selectors (`gdt.rs`: user code 0x18, user data 0x20, both RPL 3).
const USER_CS: u64 = 0x1b;
const USER_SS: u64 = 0x23;

static USR1_RUNS: AtomicU64 = AtomicU64::new(0);
static INT_RUNS: AtomicU64 = AtomicU64::new(0);
static CHLD_RUNS: AtomicU64 = AtomicU64::new(0);
static WROTE: AtomicU64 = AtomicU64::new(0);

const HANDLER_MSG: &[u8] = b"sigt: in handler\n";

extern "C" fn on_usr1_loud(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
    // A handler may make syscalls.
    WROTE.store(write(1, HANDLER_MSG) as u64, Ordering::SeqCst);
}

extern "C" fn on_usr1_quiet(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_int(_sig: u64) {
    INT_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_chld(_sig: u64) {
    CHLD_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_int_exit(_sig: u64) {
    puts("sigt: caught SIGINT\n");
    exit(0)
}

extern "C" fn jumped() -> ! {
    exit(0)
}

fn fail(n: u32) -> ! {
    Line::new()
        .str("sig: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(cond: bool, n: u32) {
    if !cond {
        fail(n);
    }
}

/// `wait` for `pid` and return its exit status (`u64::MAX` if `wait` failed).
fn status_of(pid: i64) -> u64 {
    let mut st = 0u64;
    if pid <= 0 || wait(pid as u64, Some(&mut st)) != pid {
        return u64::MAX;
    }
    st
}

/// Spawn this binary in helper `mode` (absolute path: the cwd is inherited).
fn helper(mode: &CStr) -> i64 {
    spawn(c"/sigt.elf", &[c"sigt.elf", mode])
}

/// Call `sigreturn` with the user `rsp` set to `rsp` (the kernel reads the
/// frame body there). Never returns: the kernel kills the process, or, for a
/// valid frame, resumes elsewhere.
fn sigreturn_at(rsp: u64) -> ! {
    unsafe {
        asm!(
            "mov rsp, {sp}",
            "mov eax, {nr}",
            "int 0x80",
            sp = in(reg) rsp,
            nr = const SYS_SIGRETURN,
            options(noreturn)
        )
    }
}

/// A forged frame body (`regs` is where `sigreturn` reads from).
fn forged(rip: u64, cs: u64, rsp: u64) -> SigFrame {
    SigFrame {
        ret: 0,
        regs: [0; 15],
        rip,
        cs,
        rflags: 0x202,
        rsp,
        ss: USER_SS,
        signo: SIGUSR1,
        old_mask: 0,
        reserved: 0,
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc >= 2 {
        let mode = unsafe { arg(argv, 1) }.to_bytes();
        let here = {
            let x = 0u64;
            &x as *const u64 as u64 & !0xf
        };
        match mode {
            b"int" => {
                check(sigaction(SIGINT, on_int_exit) == 0, 20);
                puts("sigt: waiting\n");
                sleep_ms(100_000);
                exit(1); // not reached: the handler exits
            }
            b"exit0" => exit(0),
            b"read" => {
                check(sigaction(SIGUSR1, on_usr1_quiet) == 0, 21);
                let mut b = [0u8; 1];
                let n = read(STDIN_FILENO, &mut b);
                exit(
                    if n == 1 && b[0] == b'x' && USR1_RUNS.load(Ordering::SeqCst) == 1 {
                        0
                    } else {
                        1
                    },
                );
            }
            b"badrip" => {
                let f = forged(KERNEL_PTR, USER_CS, here);
                sigreturn_at(&f.regs as *const _ as u64)
            }
            b"badcs" => {
                let f = forged(jumped as *const () as usize as u64, 0x08, here);
                sigreturn_at(&f.regs as *const _ as u64)
            }
            b"badsp" => sigreturn_at(UNMAPPED_PTR),
            b"okjmp" => {
                let f = forged(jumped as *const () as usize as u64, USER_CS, here);
                sigreturn_at(&f.regs as *const _ as u64)
            }
            _ => exit(2),
        }
    }

    // 1, 10: SIGUSR1 handler, run before `kill` returns; it makes a syscall.
    check(sigaction(SIGUSR1, on_usr1_loud) == 0, 1);
    check(kill(getpid() as u64, SIGUSR1) == 0, 1);
    check(USR1_RUNS.load(Ordering::SeqCst) == 1, 1);
    check(WROTE.load(Ordering::SeqCst) == HANDLER_MSG.len() as u64, 10);
    // The handler is not blocked after `sigreturn`: it runs again (a quiet
    // handler this time, so the serial log shows `sigt: in handler` once).
    check(sigaction(SIGUSR1, on_usr1_quiet) == 0, 1);
    check(
        kill(getpid() as u64, SIGUSR1) == 0 && USR1_RUNS.load(Ordering::SeqCst) == 2,
        1,
    );

    // 2: SIGINT handler.
    check(sigaction(SIGINT, on_int) == 0, 2);
    check(
        kill(getpid() as u64, SIGINT) == 0 && INT_RUNS.load(Ordering::SeqCst) == 1,
        2,
    );

    // 3: ignored SIGTERM, then the default again.
    check(sig_ignore(SIGTERM) == 0, 3);
    check(kill(getpid() as u64, SIGTERM) == 0, 3);
    check(sig_default(SIGTERM) == 0, 3);

    // 4: default SIGTERM ends a blocked child with status 143.
    let sleeper = spawn(c"/sleep.elf", &[c"sleep.elf", c"100000"]);
    check(sleeper > 0, 4);
    sleep_ms(50);
    check(kill(sleeper as u64, SIGTERM) == 0, 4);
    check(status_of(sleeper) == 143, 4);

    // 5: SIGKILL cannot be caught or ignored; kill(child, 9) gives 137.
    check(
        sigaction(SIGKILL, on_int) == -1 && sig_ignore(SIGKILL) == -1,
        5,
    );
    let sleeper = spawn(c"/sleep.elf", &[c"sleep.elf", c"100000"]);
    check(sleeper > 0, 5);
    sleep_ms(50);
    check(kill(sleeper as u64, SIGKILL) == 0, 5);
    check(status_of(sleeper) == 137, 5);

    // 6: a child blocked in `read` on an empty pipe gets SIGUSR1; the read
    // restarts after the handler and completes once the parent writes.
    let Some((r, w)) = pipe() else { fail(6) };
    let saved = dup(STDIN_FILENO);
    check(
        saved >= 0 && dup2(r, STDIN_FILENO) == STDIN_FILENO as i64,
        6,
    );
    let reader = helper(c"read");
    dup2(saved as u64, STDIN_FILENO);
    close(saved as u64);
    close(r);
    check(reader > 0, 6);
    sleep_ms(100); // let it block in `read`
    check(kill(reader as u64, SIGUSR1) == 0, 6);
    sleep_ms(100); // handler runs, the read restarts and blocks again
    check(write(w, b"x") == 1, 6);
    check(status_of(reader) == 0, 6);
    close(w);

    // 7: SIGCHLD handler in the parent.
    check(sigaction(SIGCHLD, on_chld) == 0, 7);
    let child = helper(c"exit0");
    check(child > 0 && status_of(child) == 0, 7);
    check(CHLD_RUNS.load(Ordering::SeqCst) >= 1, 7);

    // 8, 11, 12: refused frames kill the child with 139; 13: a valid forged
    // frame is accepted.
    check(status_of(helper(c"badrip")) == 139, 8);
    check(status_of(helper(c"badcs")) == 139, 11);
    check(status_of(helper(c"badsp")) == 139, 12);
    check(status_of(helper(c"okjmp")) == 0, 13);

    // 9: bad handler/restorer addresses.
    let ok_restorer = on_int as *const () as usize as u64;
    check(sigaction_raw(SIGUSR1, KERNEL_PTR, ok_restorer) == -1, 9);
    check(sigaction_raw(SIGUSR1, ok_restorer, KERNEL_PTR) == -1, 9);
    check(sigaction_raw(SIGUSR1, ok_restorer, 0) == -1, 9);
    check(sigaction_raw(3, ok_restorer, ok_restorer) == -1, 9); // not a supported signal

    puts("sig: ok\n");
    exit(0)
}
