//! Process-group, console-tty and stop/continue regression. Numbered checks:
//!
//!  1. `setpgid(0, 0)` moves the caller to its own group and `getpgid(0)`/
//!     `getpgid(self)` name it; 2. an unknown pid/group is -1 for both;
//!  3. `tcsetpgrp` only accepts fd 0 and a group with an ALIVE member;
//!     `tcsetpgrp(0, 0)` is -1; `tcgetpgrp` on another fd is -1; the caller
//!     is the foreground group and can set itself again;
//!  4. a forked child moved into its own group by the parent can be stopped
//!     (`WUNTRACED` reports `STOP_TAG | SIGSTOP` exactly once), continued
//!     (`WCONTINUED` reports `CONT_TAG`), probed and killed as a group (137);
//!     a stopped child killed with SIGKILL still terminates and is reaped with
//!     137 (the A1 path: state flip first, the target kills itself); a
//!     reaped group can no longer be foregrounded or joined;
//!  5. a stopped child killed with SIGKILL terminates and is reaped with 137
//!     (the A1 path: state flip first, the target kills itself);
//!  6. `spawn` `SPAWN_PGID_NEW` gives the child its own group;
//!  7. `SPAWN_PGID_INHERIT` (0) keeps the parent's group;
//!  8. an unknown group is -1 with no slot consumed, and `wait_nohang(0)`
//!     with no children is -1;
//!  9. `SPAWN_PGID_NEW_FG` makes the child the console foreground, and a
//!     caller that ignores SIGTTOU can take it back though it is not the
//!     foreground group;
//! 10. an exit code with the wait tag bits set is masked: `exit(1<<63 | 7)`
//!     is reaped as status 7 and is not mistaken for a stop report;
//! 11. the caller is a group leader, so `setsid` is -1; `getsid(0)` and
//!     `getsid(self)` agree and an unknown pid is -1;
//! 12. a forked child (not a leader) creates its own session and exits 0
//!     only when `setsid` returns 0 and `getsid(0)` is its own pid.
//!
//! Mode `reader`: print `jobt: reader ready`, read one line from the console
//! and print `jobt: line <line>`. Run in the background it first stops on
//! SIGTTIN (it is not the foreground group); `fg` continues the restarted
//! read. Mode `tty`: call `tcsetpgrp(0, getpid())` with the default SIGTTOU
//! action (a background job stops there; `fg` continues and the restarted call
//! succeeds). Mode `ttylate`: `tty` after 500 ms, so a foreground wait already
//! waits when the background stop arrives and the shell must print the
//! deferred `[N] stopped` notice at its next prompt. Mode `orphan`: stop a
//! child, print `jobt: orphan stopped` and exit without reaping/killing it
//! (the kernel's A3 rule kills it).
//!
//! Prints `jobt: ok`, or `jobt: FAIL <n>` and exits 1.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, exit, fork, getpgid, getpid, getsid, kill, kill_group, read, setpgid, setsid, sig_ignore,
    sleep_ms, spawn_flags, tcgetpgrp, tcsetpgrp, wait, wait_flags, wait_nohang, wifcontinued,
    wifstopped, wstopsig, Line, SIGCONT, SIGKILL, SIGSTOP, SIGTTOU, SPAWN_PGID_INHERIT,
    SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG, STDIN_FILENO, WCONTINUED, WNOHANG, WUNTRACED,
};

fn fail(n: u64) -> ! {
    Line::new().str("jobt: FAIL ").num(n).str("\n").flush();
    exit(1)
}

/// Run one numbered check; stop at the first failure.
fn check(ok: bool, n: u64) {
    if !ok {
        fail(n);
    }
}

/// Long sleep used by the fork/spawn helpers (interrupted by a signal, then
/// repeated, so a continued process stays alive until it is killed).
fn idle_forever() -> ! {
    loop {
        sleep_ms(100_000);
    }
}

/// A background/foreground console reader: one line, then exit.
fn reader() -> ! {
    Line::new().str("jobt: reader ready\n").flush();
    let mut buf = [0u8; 128];
    loop {
        let n = read(STDIN_FILENO, &mut buf);
        if n > 0 {
            Line::new()
                .str("jobt: line ")
                .bytes(&buf[..n as usize])
                .flush();
            exit(0)
        }
        if n < 0 {
            // SIGTTIN blocked/ignored (or no foreground group): report it.
            fail(90);
        }
    }
}

/// Leave a stopped child behind: the parent exits without killing it, so the
/// kernel's A3 rule (a stopped child/group orphaned by an exit gets SIGKILL)
/// is what finishes it. Prints one line and exits 0.
fn orphan() -> ! {
    let kid = fork();
    if kid == 0 {
        let _ = setpgid(0, 0);
        idle_forever();
    }
    if kid <= 0 {
        fail(92);
    }
    let kid = kid as u64;
    if setpgid(kid, kid) != 0 || kill(kid, SIGSTOP) != 0 {
        fail(92);
    }
    let mut st = 0u64;
    if wait_flags(kid, Some(&mut st), WUNTRACED) != kid as i64 || !wifstopped(st) {
        fail(92);
    }
    Line::new().str("jobt: orphan stopped\n").flush();
    exit(0)
}

/// `tcsetpgrp(0, getpid())` with the default SIGTTOU action: a background job
/// stops at the call; `fg` continues it and the restarted call succeeds.
fn tty_check(delay_ms: u64) -> ! {
    let me = getpid() as u64;
    Line::new().str("jobt: tty ready\n").flush();
    sleep_ms(delay_ms);
    if tcsetpgrp(STDIN_FILENO, me) != 0 {
        fail(91);
    }
    Line::new().str("jobt: tty ok\n").flush();
    exit(0)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mode = if argc >= 2 {
        unsafe { arg(argv, 1) }.to_bytes()
    } else {
        b""
    };
    if mode == b"reader" {
        reader();
    }
    if mode == b"tty" {
        tty_check(0);
    }
    if mode == b"ttylate" {
        tty_check(500);
    }
    if mode == b"orphan" {
        orphan();
    }

    let me = getpid() as u64;
    // (1) The caller owns a group that is its own pid.
    check(setpgid(0, 0) == 0, 1);
    check(getpgid(0) == me as i64 && getpgid(me) == me as i64, 1);
    // (2) Unknown targets are refused; so is moving an unknown pid.
    check(getpgid(me + 10_000) == -1, 2);
    check(setpgid(me + 10_000, 0) == -1, 2);
    // (3) Only fd 0 is the console; only an existing group can be foreground.
    check(tcgetpgrp(0) == me as i64, 3);
    check(tcsetpgrp(0, me) == 0, 3);
    check(tcsetpgrp(1, me) == -1 && tcgetpgrp(1) == -1, 3);
    check(tcsetpgrp(0, me + 10_000) == -1, 3);
    check(tcsetpgrp(0, 0) == -1, 3);

    // (4) A child in its own group: stop report once, continue report, kill.
    let kid = fork();
    if kid == 0 {
        idle_forever();
    }
    if kid <= 0 {
        fail(4);
    }
    let kid = kid as u64;
    check(setpgid(kid, kid) == 0 && getpgid(kid) == kid as i64, 4);
    check(kill(kid, SIGSTOP) == 0, 4);
    let mut st = 0u64;
    check(wait_flags(kid, Some(&mut st), WUNTRACED) == kid as i64, 4);
    check(wifstopped(st) && wstopsig(st) == SIGSTOP, 4);
    check(wait_flags(kid, Some(&mut st), WNOHANG | WUNTRACED) == 0, 4);
    check(kill(kid, SIGCONT) == 0, 4);
    check(wait_flags(kid, Some(&mut st), WCONTINUED) == kid as i64, 4);
    check(wifcontinued(st), 4);
    check(kill_group(kid, 0) == 0, 4);
    check(kill_group(kid, SIGKILL) == 0, 4);
    check(wait(kid, Some(&mut st)) == kid as i64 && st == 137, 4);
    check(kill_group(kid, 0) == -1, 4);
    // The reaped group is gone: no tty hand-over and no spawn join.
    check(tcsetpgrp(0, kid) == -1, 4);
    check(spawn_flags(c"/sleep.elf", &[c"/sleep.elf"], kid) == -1, 4);

    // (4b) SIGKILL of a STOPPED child: made Runnable, kills itself, 137.
    let stopped = fork();
    if stopped == 0 {
        idle_forever();
    }
    if stopped <= 0 {
        fail(5);
    }
    let stopped = stopped as u64;
    check(setpgid(stopped, stopped) == 0, 5);
    check(kill(stopped, SIGSTOP) == 0, 5);
    st = 0;
    check(
        wait_flags(stopped, Some(&mut st), WUNTRACED) == stopped as i64,
        5,
    );
    check(wifstopped(st) && wstopsig(st) == SIGSTOP, 5);
    check(kill(stopped, SIGKILL) == 0, 5);
    st = 0;
    check(
        wait(stopped, Some(&mut st)) == stopped as i64 && st == 137,
        5,
    );

    // (5) spawn `r10`: a new group, the caller's group, an unknown group.
    let c = spawn_flags(c"/sleep.elf", &[c"/sleep.elf", c"100000"], SPAWN_PGID_NEW);
    check(c > 0 && getpgid(c as u64) == c, 6);
    check(kill(c as u64, SIGKILL) == 0, 6);
    let mut cst = 0u64;
    check(wait(c as u64, Some(&mut cst)) == c && cst == 137, 6);
    let d = spawn_flags(
        c"/sleep.elf",
        &[c"/sleep.elf", c"100000"],
        SPAWN_PGID_INHERIT,
    );
    check(d > 0, 7);
    check(getpgid(d as u64) == me as i64, 7);
    check(kill(d as u64, SIGKILL) == 0, 7);
    cst = 0;
    check(wait(d as u64, Some(&mut cst)) == d && cst == 137, 7);
    check(
        spawn_flags(c"/sleep.elf", &[c"/sleep.elf"], 0x1234_5678) == -1,
        8,
    );
    check(wait_nohang(0, None) == -1, 8);

    // (5b) SPAWN_PGID_NEW_FG really changes the console foreground; with
    // SIGTTOU ignored a non-foreground caller may take it back (A4).
    check(sig_ignore(SIGTTOU) == 0, 9);
    let fg = spawn_flags(
        c"/sleep.elf",
        &[c"/sleep.elf", c"100000"],
        SPAWN_PGID_NEW_FG,
    );
    check(fg > 0, 9);
    let fg = fg as u64;
    check(tcgetpgrp(0) == fg as i64, 9);
    check(tcsetpgrp(0, me) == 0, 9);
    check(tcgetpgrp(0) == me as i64, 9);
    check(kill(fg, SIGKILL) == 0, 9);
    check(wait(fg, Some(&mut cst)) == fg as i64 && cst == 137, 9);

    // (6) Exit codes are 62-bit: the wait tag bits are masked at exit, so a
    // program cannot forge a stop report.
    let tagged = fork();
    if tagged == 0 {
        exit((1u64 << 63) | 7);
    }
    check(tagged > 0, 10);
    cst = 0;
    check(
        wait(tagged as u64, Some(&mut cst)) == tagged && cst == 7 && !wifstopped(cst),
        10,
    );

    // (7) Session ledger: the caller is a group leader, so `setsid` fails;
    // `getsid(0)`/`getsid(self)` agree and an unknown pid is -1.
    check(setsid() == -1, 11);
    check(
        getsid(0) >= 0 && getsid(0) == getsid(me) && getsid(me + 10_000) == -1,
        11,
    );

    // (8) A forked child (not a leader) starts its own session; its exit
    // status proves `sid = pgid = pid` without racing the parent.
    let sess = fork();
    if sess == 0 {
        exit(if setsid() == 0 && getsid(0) == getpid() {
            0
        } else {
            1
        });
    }
    check(sess > 0, 12);
    let mut sess_st = 0u64;
    check(
        wait(sess as u64, Some(&mut sess_st)) == sess && sess_st == 0,
        12,
    );

    Line::new().str("jobt: ok\n").flush();
    exit(0)
}
