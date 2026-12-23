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
//!     child jumps to a function and exits 0);
//! 14. a blocked SIGUSR1 stays pending (`kill(self)` runs no handler, and a
//!     timed 150 ms sleep is not cut short); `SIG_UNBLOCK` delivers it before
//!     the call returns; 15. `SIG_SETMASK` returns the old mask and `SIG_BLOCK`
//!     with an empty set queries; 16. SIGKILL is dropped from every applied
//!     set and a child that blocks every supported signal still dies of
//!     SIGKILL (137); 17. a child that blocks SIGTERM survives `kill(TERM)`
//!     (still alive, not reaped) and dies 143 only when it unblocks; 18. a
//!     blocked SIGUSR1 does not wake a child: a timed sleep with the signal
//!     pending and blocked is not cut short, the handler runs only after the
//!     child unblocks (never inside the read) and reads keep working; 19. a bad `how` or an unsupported set bit is -1 and changes
//!     nothing; 20. `fork` copies the mask (pending is cleared); 21. `exec`
//!     keeps the mask (the new image queries it); 22. a signal posted inside
//!     its own handler stays pending until `sigreturn` and never nests;
//! 23. a `spawn` child starts with an EMPTY mask even when the parent has a
//!     signal blocked (the helper reports its mask from the new process);
//! 24. SIGHUP's default action terminates with 129.
//! 25. SIGPIPE: a pipe write with no reader runs the handler once and
//!     returns -1; ignored SIGPIPE returns -1 without another handler run;
//!     with the default disposition the writer dies with 141.
//! 26. `alarm(seconds)` returns the previous remaining seconds, 0 cancels,
//!     and `u32::MAX` bounds are clamped safely.
//! 27. an armed 1 s alarm fires once (handler runs, a long sleep is cut
//!     short), a canceled alarm never fires, and the handler is not entered
//!     while SIGALRM is blocked (it runs on unblock); an ignored SIGALRM
//!     leaves the process alive.
//! 28. a read blocked on an empty pipe restarts after the SIGALRM handler
//!     and sees the byte written afterwards.
//! 29. a child with the default SIGALRM disposition dies with 142.
//! 30. `fork` does not inherit the parent's alarm (the child's alarm(0) is 0
//!     and the parent's is still armed).
//! 31. SIGQUIT is supported: a sleeping child dies of the default action
//!     with 131, a handler runs before `kill` returns, and `SIG_IGN` drops
//!     it.
//!
//! Prints `sigt: in handler` once and `sig: ok`, or `sig: FAIL <n>` (exit 1).
//! The same binary is its own helper: `sigt.elf exit0`, `read`, `badrip`,
//! `badcs`, `badsp`, `okjmp`, `blockall`, `blockterm`, `blockread`,
//! `alarmread`, `alarmdefault`, `alarmignore`, `alarmblock` and
//! `mask <mask>`, `mask0`. `sigt int` installs a SIGINT handler, prints
//! `sigt: waiting`, sleeps, and on Ctrl-C prints `sigt: caught SIGINT` and
//! exits 0 (the handler survives the default action 130).

#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::{c_char, CStr};
use core::sync::atomic::{AtomicU64, Ordering};
use ulib::{
    alarm, arg, close, dup, dup2, exec, exit, fork, getpid, kill, pipe, puts, read, sig_bit,
    sig_default, sig_ignore, sigaction, sigaction_raw, sigprocmask, sleep_ms, spawn, uptime_ms,
    wait, wait_nohang, write, Line, SigFrame, SIGALRM, SIGCHLD, SIGINT, SIGKILL, SIGPIPE, SIGQUIT,
    SIGTERM, SIGUSR1, SIG_BLOCK, SIG_HUP, SIG_SETMASK, SIG_UNBLOCK, STDIN_FILENO, STDOUT_FILENO,
    SYS_SIGRETURN,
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
/// A handler ran while the process was inside `sleep_ms` / `read` (checks 14
/// and 18): a blocked signal must never be delivered there.
static IN_SLEEP: AtomicU64 = AtomicU64::new(0);
static IN_READ: AtomicU64 = AtomicU64::new(0);
static EARLY: AtomicU64 = AtomicU64::new(0);
/// Handler nesting depth and its high-water mark (check 22).
static DEPTH: AtomicU64 = AtomicU64::new(0);
static MAXD: AtomicU64 = AtomicU64::new(0);
/// SIGPIPE handler count (check 25) and SIGALRM handler count (checks 27-28).
static PIPE_RUNS: AtomicU64 = AtomicU64::new(0);
static ALRM_RUNS: AtomicU64 = AtomicU64::new(0);
/// SIGQUIT handler count (check 31).
static QUIT_RUNS: AtomicU64 = AtomicU64::new(0);

const HANDLER_MSG: &[u8] = b"sigt: in handler\n";

extern "C" fn on_usr1_loud(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
    // A handler may make syscalls.
    WROTE.store(write(1, HANDLER_MSG) as u64, Ordering::SeqCst);
}

extern "C" fn on_usr1_quiet(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
}

/// SIGUSR1 handler that flags a delivery while the process was inside a
/// blocked system call.
extern "C" fn on_usr1_early(_sig: u64) {
    USR1_RUNS.fetch_add(1, Ordering::SeqCst);
    if IN_SLEEP.load(Ordering::SeqCst) != 0 || IN_READ.load(Ordering::SeqCst) != 0 {
        EARLY.store(1, Ordering::SeqCst);
    }
}

/// SIGUSR1 handler that posts itself once: the second signal must stay pending
/// until `sigreturn` (the handler is blocked), so it runs in a fresh frame and
/// the depth never exceeds 1.
extern "C" fn on_usr1_nested(_sig: u64) {
    let depth = DEPTH.fetch_add(1, Ordering::SeqCst) + 1;
    if depth > MAXD.load(Ordering::SeqCst) {
        MAXD.store(depth, Ordering::SeqCst);
    }
    let n = USR1_RUNS.fetch_add(1, Ordering::SeqCst) + 1;
    if n == 1 {
        kill(getpid() as u64, SIGUSR1);
    }
    DEPTH.fetch_sub(1, Ordering::SeqCst);
}

extern "C" fn on_int(_sig: u64) {
    INT_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_pipe(_sig: u64) {
    PIPE_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_quit(_sig: u64) {
    QUIT_RUNS.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn on_alrm(_sig: u64) {
    ALRM_RUNS.fetch_add(1, Ordering::SeqCst);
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

/// `helper(mode)` with the child's fd 1 = `out_w` and fd 0 = `in_r` (the only
/// fds `spawn` passes on). The parent's own 0/1 are restored before it
/// returns.
fn helper_stdio(mode: &CStr, out_w: u64, in_r: u64) -> i64 {
    let saved_out = dup(STDOUT_FILENO);
    let saved_in = dup(STDIN_FILENO);
    if saved_out < 0 || saved_in < 0 {
        return -1;
    }
    let pid = if dup2(out_w, STDOUT_FILENO) == STDOUT_FILENO as i64
        && dup2(in_r, STDIN_FILENO) == STDIN_FILENO as i64
    {
        helper(mode)
    } else {
        -1
    };
    dup2(saved_out as u64, STDOUT_FILENO);
    dup2(saved_in as u64, STDIN_FILENO);
    close(saved_out as u64);
    close(saved_in as u64);
    pid
}

/// Parse a decimal argument.
fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    for &c in s {
        let d = c.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(d as u64)?;
    }
    Some(v)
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
            b"blockall" => {
                // Every supported signal, SIGKILL included: the kernel drops
                // SIGKILL, so SIGKILL still ends this process.
                let all = sig_bit(SIG_HUP)
                    | sig_bit(SIGINT)
                    | sig_bit(SIGKILL)
                    | sig_bit(SIGUSR1)
                    | sig_bit(SIGTERM)
                    | sig_bit(SIGCHLD);
                check(sigprocmask(SIG_SETMASK, all) >= 0, 16);
                sleep_ms(100_000);
                exit(1);
            }
            b"blockterm" => {
                check(sigprocmask(SIG_BLOCK, sig_bit(SIGTERM)) == 0, 17);
                check(write(STDOUT_FILENO, b"r") == 1, 17);
                let mut b = [0u8; 1];
                check(read(STDIN_FILENO, &mut b) == 1, 17);
                // The pending SIGTERM is delivered at this syscall's exit.
                check(sigprocmask(SIG_UNBLOCK, sig_bit(SIGTERM)) >= 0, 17);
                exit(1); // not reached
            }
            b"alarmread" => {
                check(sigaction(SIGALRM, on_alrm) == 0, 28);
                check(alarm(1) == 0, 28);
                check(write(STDOUT_FILENO, b"r") == 1, 28);
                let mut b = [0u8; 1];
                let n = read(STDIN_FILENO, &mut b);
                let ok = n == 1 && b[0] == b'x' && ALRM_RUNS.load(Ordering::SeqCst) == 1;
                exit(if ok { 0 } else { 1 });
            }
            b"alarmdefault" => {
                check(alarm(1) == 0, 29);
                sleep_ms(3000);
                exit(0);
            }
            b"alarmignore" => {
                check(sig_ignore(SIGALRM) == 0, 29);
                check(alarm(1) == 0, 29);
                sleep_ms(1100);
                exit(if alarm(0) == 0 { 0 } else { 1 });
            }
            b"alarmblock" => {
                check(sigaction(SIGALRM, on_alrm) == 0, 29);
                check(sigprocmask(SIG_BLOCK, sig_bit(SIGALRM)) == 0, 29);
                check(alarm(1) == 0, 29);
                sleep_ms(1100);
                check(ALRM_RUNS.load(Ordering::SeqCst) == 0, 29);
                let prev = sigprocmask(SIG_UNBLOCK, sig_bit(SIGALRM));
                check(prev == sig_bit(SIGALRM) as i64, 29);
                exit(if ALRM_RUNS.load(Ordering::SeqCst) == 1 {
                    0
                } else {
                    1
                });
            }
            b"blockread" => {
                check(sigaction(SIGUSR1, on_usr1_early) == 0, 18);
                check(sigprocmask(SIG_BLOCK, sig_bit(SIGUSR1)) == 0, 18);
                check(write(STDOUT_FILENO, b"r") == 1, 18);
                // Time a sleep with the signal blocked and about to be
                // pending: a wake without delivery would shorten it, which the
                // read-restart path alone would hide.
                IN_SLEEP.store(1, Ordering::SeqCst);
                let t0 = uptime_ms();
                sleep_ms(150);
                let t1 = uptime_ms();
                IN_SLEEP.store(0, Ordering::SeqCst);
                check(t1.wrapping_sub(t0) >= 150, 18);
                let mut b = [0u8; 1];
                IN_READ.store(1, Ordering::SeqCst);
                let n1 = read(STDIN_FILENO, &mut b);
                IN_READ.store(0, Ordering::SeqCst);
                check(n1 == 1 && b[0] == b'x', 18);
                check(
                    sigprocmask(SIG_UNBLOCK, sig_bit(SIGUSR1)) == sig_bit(SIGUSR1) as i64,
                    18,
                );
                check(USR1_RUNS.load(Ordering::SeqCst) == 1, 18);
                let ok = read(STDIN_FILENO, &mut b) == 1
                    && b[0] == b'y'
                    && EARLY.load(Ordering::SeqCst) == 0;
                exit(if ok { 0 } else { 1 });
            }
            b"mask0" => {
                // Helper for check 23: a fresh `spawn` child must see no
                // blocked signals.
                exit(if sigprocmask(SIG_BLOCK, 0) == 0 { 0 } else { 1 });
            }
            b"mask" => {
                // Helper for check 21: report the mask the new image sees.
                if argc < 3 {
                    exit(2);
                }
                let Some(want) = parse_u64(unsafe { arg(argv, 2) }.to_bytes()) else {
                    exit(2);
                };
                exit(if sigprocmask(SIG_BLOCK, 0) == want as i64 {
                    0
                } else {
                    1
                });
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
    check(sigaction_raw(4, ok_restorer, ok_restorer) == -1, 9); // not a supported signal
                                                                // Signal 3 (SIGQUIT) is supported now: a valid handler/restorer works.
    check(sigaction_raw(SIGQUIT, ok_restorer, ok_restorer) == 0, 9);
    check(sig_ignore(SIGQUIT) == 0, 9);
    check(sig_default(SIGQUIT) == 0, 9);

    // 14: a blocked signal stays pending across `kill(self)` and a sleep (it
    // does not preempt the sleep), and `SIG_UNBLOCK` delivers it before the
    // call returns to user code.
    check(sigaction(SIGUSR1, on_usr1_early) == 0, 14);
    USR1_RUNS.store(0, Ordering::SeqCst);
    EARLY.store(0, Ordering::SeqCst);
    let usr1 = sig_bit(SIGUSR1);
    check(sigprocmask(SIG_BLOCK, usr1) == 0, 14);
    check(kill(getpid() as u64, SIGUSR1) == 0, 14);
    check(USR1_RUNS.load(Ordering::SeqCst) == 0, 14);
    IN_SLEEP.store(1, Ordering::SeqCst);
    let t0 = uptime_ms();
    sleep_ms(150);
    let t1 = uptime_ms();
    IN_SLEEP.store(0, Ordering::SeqCst);
    // A wrong wake is invisible to the handler flags (delivery still respects
    // the mask), so the time proves the blocked signal did not end the sleep.
    check(t1.wrapping_sub(t0) >= 150, 14);
    check(USR1_RUNS.load(Ordering::SeqCst) == 0, 14);
    check(sigprocmask(SIG_BLOCK, 0) == usr1 as i64, 14); // the mask still has USR1
    check(USR1_RUNS.load(Ordering::SeqCst) == 0, 14);
    check(sigprocmask(SIG_UNBLOCK, usr1) == usr1 as i64, 14);
    check(USR1_RUNS.load(Ordering::SeqCst) == 1, 14);
    check(EARLY.load(Ordering::SeqCst) == 0, 14);

    // 15: `SIG_SETMASK` replaces the mask and returns the old one; `SIG_BLOCK`
    // with an empty set is the query form.
    let intbit = sig_bit(SIGINT);
    check(sigprocmask(SIG_SETMASK, intbit) == 0, 15);
    check(sigprocmask(SIG_BLOCK, 0) == intbit as i64, 15);
    check(sigprocmask(SIG_SETMASK, 0) == intbit as i64, 15);
    check(sigprocmask(SIG_BLOCK, 0) == 0, 15);

    // 19: a bad `how` and a set bit naming no supported signal are -1 and
    // change nothing. SIGQUIT (signal 3) is supported: blocking and
    // unblocking its bit works, bit 4 names no supported signal.
    check(sigprocmask(3, 0) == -1, 19);
    check(sigprocmask(SIG_BLOCK, sig_bit(SIGQUIT)) == 0, 19);
    check(sigprocmask(SIG_BLOCK, 0) == sig_bit(SIGQUIT) as i64, 19);
    check(
        sigprocmask(SIG_UNBLOCK, sig_bit(SIGQUIT)) == sig_bit(SIGQUIT) as i64,
        19,
    );
    check(sigprocmask(SIG_BLOCK, 0) == 0, 19);
    check(sigprocmask(SIG_BLOCK, sig_bit(4)) == -1, 19);
    check(sigprocmask(SIG_BLOCK, 0) == 0, 19);

    // 16: SIGKILL is silently dropped from every applied set, and a child
    // that blocks every supported signal still dies of SIGKILL (137).
    let all = usr1 | intbit | sig_bit(SIGKILL) | sig_bit(SIGTERM) | sig_bit(SIGCHLD);
    let nokill = all & !sig_bit(SIGKILL);
    check(sigprocmask(SIG_SETMASK, all) == 0, 16);
    check(sigprocmask(SIG_BLOCK, 0) == nokill as i64, 16);
    check(sigprocmask(SIG_SETMASK, 0) == nokill as i64, 16);
    let kid = helper(c"blockall");
    check(kid > 0, 16);
    sleep_ms(100);
    check(kill(kid as u64, SIGKILL) == 0, 16);
    check(status_of(kid) == 137, 16);

    // 17: a child that blocks SIGTERM survives `kill(TERM)` (alive, not
    // reaped) and dies 143 only when it unblocks.
    let Some((rr, rw)) = pipe() else { fail(17) };
    let Some((ir, iw)) = pipe() else { fail(17) };
    let kid = helper_stdio(c"blockterm", rw, ir);
    close(rw);
    close(ir);
    check(kid > 0, 17);
    let mut b = [0u8; 1];
    check(read(rr, &mut b) == 1 && b[0] == b'r', 17);
    check(kill(kid as u64, SIGTERM) == 0, 17);
    sleep_ms(100);
    check(kill(kid as u64, 0) == 0, 17); // the blocked TERM did not end it
    check(wait_nohang(kid as u64, None) == 0, 17); // nor was it reaped
    check(write(iw, b"g") == 1, 17);
    check(status_of(kid) == 143, 17);
    close(rr);
    close(iw);

    // 18: a blocked SIGUSR1 does not wake a child blocked in `read`; the
    // helper flags a handler that ran inside the read, so a wrong wake is
    // visible in its exit status even though the read itself restarts.
    let Some((rr, rw)) = pipe() else { fail(18) };
    let Some((ir, iw)) = pipe() else { fail(18) };
    let kid = helper_stdio(c"blockread", rw, ir);
    close(rw);
    close(ir);
    check(kid > 0, 18);
    check(read(rr, &mut b) == 1 && b[0] == b'r', 18);
    // The child is in its timed 150 ms sleep now: post while it sleeps, then
    // write once the sleep is over and the read is blocked.
    sleep_ms(50);
    check(kill(kid as u64, SIGUSR1) == 0, 18);
    sleep_ms(100); // a wake here would have shortened the sleep; it did not
    check(kill(kid as u64, 0) == 0, 18);
    check(write(iw, b"x") == 1, 18);
    sleep_ms(100); // read returns; the child unblocks and the handler runs
    check(write(iw, b"y") == 1, 18);
    check(status_of(kid) == 0, 18);
    close(rr);
    close(iw);

    // 20: `fork` copies the blocked mask (pending signals are cleared).
    check(sigprocmask(SIG_SETMASK, usr1) == 0, 20);
    let kid = fork();
    check(kid >= 0, 20);
    if kid == 0 {
        exit(if sigprocmask(SIG_BLOCK, 0) == usr1 as i64 {
            0
        } else {
            1
        });
    }
    check(status_of(kid) == 0, 20);
    check(sigprocmask(SIG_BLOCK, 0) == usr1 as i64, 20); // parent unchanged
    check(sigprocmask(SIG_SETMASK, 0) == usr1 as i64, 20);

    // 21: `exec` keeps the mask: the new image queries it from the helper.
    let want = usr1 | intbit;
    check(want == 1028, 21); // bit 2 (SIGINT) | bit 10 (SIGUSR1)
    check(sigprocmask(SIG_SETMASK, want) == 0, 21);
    let kid = fork();
    check(kid >= 0, 21);
    if kid == 0 {
        exec(c"/sigt.elf", &[c"sigt.elf", c"mask", c"1028"]);
        exit(99);
    }
    check(status_of(kid) == 0, 21);
    check(sigprocmask(SIG_SETMASK, 0) == want as i64, 21);

    // 22: a signal posted inside its own handler is blocked there, so it is
    // delivered only after `sigreturn` and the handlers never nest.
    check(sigaction(SIGUSR1, on_usr1_nested) == 0, 22);
    USR1_RUNS.store(0, Ordering::SeqCst);
    DEPTH.store(0, Ordering::SeqCst);
    MAXD.store(0, Ordering::SeqCst);
    check(kill(getpid() as u64, SIGUSR1) == 0, 22);
    check(USR1_RUNS.load(Ordering::SeqCst) == 2, 22);
    check(MAXD.load(Ordering::SeqCst) == 1, 22);

    // 23: `spawn` starts the child with an empty mask, unlike `fork` (20).
    check(sigprocmask(SIG_SETMASK, usr1) == 0, 23);
    let kid = helper(c"mask0");
    check(kid > 0 && status_of(kid) == 0, 23);
    check(sigprocmask(SIG_SETMASK, 0) == usr1 as i64, 23);

    // 24: SIGHUP is a supported default-terminate signal (129).
    let kid = fork();
    check(kid >= 0, 24);
    if kid == 0 {
        sleep_ms(100_000);
        exit(0);
    }
    check(kill(kid as u64, SIG_HUP) == 0, 24);
    check(status_of(kid) == 129, 24);

    // 25: SIGPIPE on a pipe write with no reader: the handler runs once and
    // the write returns -1; ignored SIGPIPE returns -1 silently; the default
    // disposition terminates a forked writer with 141.
    check(sigaction(SIGPIPE, on_pipe) == 0, 25);
    PIPE_RUNS.store(0, Ordering::SeqCst);
    let Some((pr, pw)) = pipe() else { fail(25) };
    check(close(pr) == 0, 25);
    check(write(pw, b"x") == -1, 25);
    check(PIPE_RUNS.load(Ordering::SeqCst) == 1, 25);
    check(sig_ignore(SIGPIPE) == 0, 25);
    check(write(pw, b"x") == -1, 25);
    check(PIPE_RUNS.load(Ordering::SeqCst) == 1, 25);
    let kid = fork();
    check(kid >= 0, 25);
    if kid == 0 {
        check(sig_default(SIGPIPE) == 0, 25);
        let n = write(pw, b"x");
        exit(if n == -1 { 0 } else { 1 });
    }
    check(status_of(kid) == 141, 25);
    check(close(pw) == 0, 25);
    check(sig_default(SIGPIPE) == 0, 25);

    // 26: alarm remaining seconds, replacement and 0-cancel.
    check(alarm(0) == 0, 26);
    check(alarm(5) == 0, 26);
    check(alarm(0) == 5, 26);
    check(alarm(0) == 0, 26);
    check(alarm(5) == 0, 26);
    sleep_ms(300);
    let rem = alarm(0);
    check((3..=5).contains(&rem), 26);

    // 30: fork clears the child's alarm while the parent's stays armed.
    check(alarm(5) == 0, 30);
    let kid = fork();
    check(kid >= 0, 30);
    if kid == 0 {
        exit(if alarm(0) == 0 { 0 } else { 1 });
    }
    let st = status_of(kid);
    let prem = alarm(0);
    check(st == 0, 30);
    check((4..=5).contains(&prem), 30);

    // 27-29: installer handler, helper processes, a real 1 s alarm and a
    // long sleep interrupted by it. The helpers' 1 s alarms run concurrently
    // so the whole block costs about one second.
    check(sigaction(SIGALRM, on_alrm) == 0, 27);
    // The child-exit SIGCHLD handler left installed above would interrupt the
    // timed sleep before the alarm deadline (default SIGCHLD is ignored and
    // wait() still reaps).
    check(sig_default(SIGCHLD) == 0, 27);
    ALRM_RUNS.store(0, Ordering::SeqCst);
    let Some((rdr, rdw)) = pipe() else { fail(28) };
    let Some((inr, inw)) = pipe() else { fail(28) };
    let read_kid = helper_stdio(c"alarmread", rdw, inr);
    check(close(rdw) == 0 && close(inr) == 0, 28);
    check(read_kid > 0, 28);
    let mut rb = [0u8; 1];
    check(read(rdr, &mut rb) == 1 && rb[0] == b'r', 28);
    let default_kid = helper(c"alarmdefault");
    check(default_kid > 0, 29);
    let ignore_kid = helper(c"alarmignore");
    check(ignore_kid > 0, 29);
    let block_kid = helper(c"alarmblock");
    check(block_kid > 0, 29);
    // Cancel an earlier 1 s alarm: the real alarm below is the only one.
    check(alarm(1) == 0, 27);
    check(alarm(0) == 1, 27);
    check(alarm(1) == 0, 27);
    let t0 = uptime_ms();
    sleep_ms(100_000);
    let t1 = uptime_ms();
    let elapsed = t1.wrapping_sub(t0);
    check(ALRM_RUNS.load(Ordering::SeqCst) == 1, 27);
    check((900..=3000).contains(&elapsed), 27);
    check(alarm(0) == 0, 27);
    check(write(inw, b"x") == 1, 28);
    check(status_of(read_kid) == 0, 28);
    check(status_of(default_kid) == 142, 29);
    check(status_of(ignore_kid) == 0, 29);
    check(status_of(block_kid) == 0, 29);
    check(close(inw) == 0 && close(rdr) == 0, 28);

    // 31: SIGQUIT is a supported signal: a sleeping child dies of the
    // default action with 131, a handler runs before `kill` returns, and
    // `SIG_IGN` drops it.
    let kid = fork();
    check(kid >= 0, 31);
    if kid == 0 {
        sleep_ms(100_000);
        exit(0);
    }
    check(kill(kid as u64, SIGQUIT) == 0, 31);
    check(status_of(kid) == 131, 31);
    check(sigaction(SIGQUIT, on_quit) == 0, 31);
    QUIT_RUNS.store(0, Ordering::SeqCst);
    check(kill(getpid() as u64, SIGQUIT) == 0, 31);
    check(QUIT_RUNS.load(Ordering::SeqCst) == 1, 31);
    check(sig_ignore(SIGQUIT) == 0, 31);
    check(kill(getpid() as u64, SIGQUIT) == 0, 31);
    check(QUIT_RUNS.load(Ordering::SeqCst) == 1, 31);
    check(sig_default(SIGQUIT) == 0, 31);

    puts("sig: ok\n");
    exit(0)
}
