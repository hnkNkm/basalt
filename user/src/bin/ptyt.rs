//! P10/P11 PTY regression: two system-wide pairs, bad out pointers, both
//! pairs open then a third refused, cooked default termios, TCSETS raw/restore
//! round trip, canonical master -> slave line with echo back to the master,
//! slave -> master output, EOF in both close orders, pair reuse, ISIG Ctrl-C,
//! and a shell running on the pty slave.
//!
//! A fork'ed watchdog kills the process after 2 s so a broken blocking read
//! cannot hang the shard.
//!
//! Prints `pty: ok` (exit 0), or `pty: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use common::SYS_PTY_OPEN;
use core::sync::atomic::{AtomicI64, Ordering};
use ulib::{
    close, dup2, exec, exit, fork, getpid, kill, pipe, raw_syscall, read, setsid, sleep_ms, tcgets,
    tcsetpgrp, tcsets, tiocsctty, wait, write, Line, Termios, ISIG, SIGKILL, VMIN, VTIME,
};

const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;
const UNMAPPED_PTR: u64 = 0x6000_0000;

static WATCHDOG: AtomicI64 = AtomicI64::new(0);

fn fail(n: u32) -> ! {
    let wd = WATCHDOG.load(Ordering::SeqCst);
    if wd > 0 {
        let _ = kill(wd as u64, SIGKILL);
    }
    Line::new()
        .str("pty: FAIL ")
        .num(n as u64)
        .str("\n")
        .flush();
    exit(1)
}

fn check(ok: bool, n: u32) {
    if !ok {
        fail(n)
    }
}

fn pty_open(out: *mut u64) -> i64 {
    unsafe { raw_syscall(SYS_PTY_OPEN, out as u64, 0, 0) as i64 }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Read master output until `marker` shows up (bounded by the caller's
/// watchdog when the pty is wedged).
fn read_until(fd: u64, marker: &[u8], buf: &mut [u8; 512]) -> bool {
    let mut n = 0usize;
    while n < buf.len() {
        let r = read(fd, &mut buf[n..]);
        if r <= 0 {
            return false;
        }
        n += r as usize;
        if contains(&buf[..n], marker) {
            return true;
        }
    }
    false
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    // Bad out pointers before the sole pair exists.
    check(pty_open(core::ptr::null_mut()) == -1, 1);
    check(pty_open(KERNEL_PTR as *mut u64) == -1, 2);
    check(pty_open(UNMAPPED_PTR as *mut u64) == -1, 3);

    // Two pairs may be open; the third is refused.
    let mut fds = [0u64; 2];
    check(pty_open(fds.as_mut_ptr()) == 0, 4);
    let master = fds[0];
    let slave = fds[1];
    check(master >= 3 && slave >= 3 && master != slave, 5);
    let mut pair2 = [0u64; 2];
    check(pty_open(pair2.as_mut_ptr()) == 0, 6);
    let (pair2m, pair2s) = (pair2[0], pair2[1]);
    let mut pair3 = [0u64; 2];
    check(pty_open(pair3.as_mut_ptr()) == -1, 60);

    // Watchdog: close the PTY copies, then kill the parent if it hangs.
    let parent = ulib::getpid();
    let wd = fork();
    check(wd >= 0, 7);
    if wd == 0 {
        let _ = close(master);
        let _ = close(slave);
        let _ = close(pair2m);
        let _ = close(pair2s);
        sleep_ms(2000);
        let _ = kill(parent as u64, SIGKILL);
        exit(0)
    }
    WATCHDOG.store(wd, Ordering::SeqCst);

    // Default termios on the slave is cooked; raw (VMIN=1) round trips.
    let mut orig = Termios::new();
    check(tcgets(slave, &mut orig) == 0, 10);
    check(orig == Termios::new(), 11);
    let mut raw = orig;
    raw.lflag = ISIG;
    raw.cc[VMIN] = 1;
    raw.cc[VTIME] = 0;
    check(tcsets(slave, &raw) == 0, 12);
    let mut got = Termios::new();
    check(tcgets(slave, &mut got) == 0 && got == raw, 13);
    check(tcsets(slave, &orig) == 0, 14);
    check(tcgets(slave, &mut got) == 0 && got == orig, 15);

    // Master write "hi\n": the slave reads the canonical line, and the
    // default ECHO puts the same bytes back on the master read side.
    check(write(master, b"hi\n") == 3, 16);
    let mut buf = [0u8; 64];
    let n = read(slave, &mut buf);
    check(n == 3 && &buf[..3] == b"hi\n", 17);
    let mut echo = [0u8; 16];
    let mut en = 0usize;
    while en < 8 {
        let r = read(master, &mut echo[en..]);
        if r <= 0 {
            break;
        }
        en += r as usize;
        if echo[..en].contains(&b'\n') {
            break;
        }
    }
    check(
        (en == 3 && &echo[..3] == b"hi\n") || (en == 4 && &echo[..4] == b"hi\r\n"),
        18,
    );

    // Slave write "out\n" appears verbatim on the master side.
    check(write(slave, b"out\n") == 4, 19);
    let mut out = [0u8; 16];
    let mut on = 0usize;
    while on < 4 {
        let r = read(master, &mut out[on..]);
        check(r > 0, 20);
        on += r as usize;
    }
    check(on == 4 && &out[..4] == b"out\n", 21);

    // Close slave -> the master reads EOF; close master frees the pair.
    check(close(slave) == 0, 22);
    let mut eb = [0u8; 4];
    check(read(master, &mut eb) == 0, 23);
    check(close(master) == 0, 24);

    // A fresh open succeeds: close master -> the slave reads EOF.
    let mut f2 = [0u64; 2];
    check(pty_open(f2.as_mut_ptr()) == 0, 25);
    check(f2[0] >= 3 && f2[1] >= 3 && f2[0] != f2[1], 26);
    let m2 = f2[0];
    let s2 = f2[1];
    check(close(m2) == 0, 27);
    check(read(s2, &mut eb) == 0, 28);
    check(close(s2) == 0, 29);

    // The pair is released again after both ends close.
    let mut f3 = [0u64; 2];
    check(pty_open(f3.as_mut_ptr()) == 0, 30);
    check(close(f3[0]) == 0, 31);
    check(close(f3[1]) == 0, 32);
    // Free the second pair opened at the top; both pair slots are now free.
    check(close(pair2m) == 0 && close(pair2s) == 0, 61);

    // Reap the watchdog (SIGKILL status = 128 + 9).
    WATCHDOG.store(0, Ordering::SeqCst);
    check(kill(wd as u64, SIGKILL) == 0, 33);
    let mut wst = 0u64;
    check(wait(wd as u64, Some(&mut wst)) == wd && wst == 137, 34);

    // ISIG Ctrl-C: a session leader on the pty slave becomes foreground and
    // blocks in read; writing 0x03 to the master posts SIGINT to that group.
    let mut sig_fds = [0u64; 2];
    check(pty_open(sig_fds.as_mut_ptr()) == 0, 35);
    let (sm, ss) = (sig_fds[0], sig_fds[1]);
    let Some((pr, pw)) = pipe() else { fail(36) };
    let sigkid = fork();
    check(sigkid >= 0, 36);
    if sigkid == 0 {
        let _ = close(pr);
        if setsid() != 0 {
            exit(1)
        }
        if tiocsctty(ss) != 0 {
            exit(2)
        }
        let _ = close(sm);
        if tcsetpgrp(ss, getpid() as u64) < 0 {
            exit(3)
        }
        if write(pw, &[1]) != 1 {
            exit(4)
        }
        let _ = close(pw);
        let mut b = [0u8; 1];
        let _ = read(ss, &mut b);
        exit(0)
    }
    let _ = close(pw);
    let mut sync = [0u8; 1];
    check(read(pr, &mut sync) == 1 && sync[0] == 1, 37);
    let _ = close(pr);
    check(write(sm, &[0x03]) == 1, 38);
    let mut cst = 0u64;
    check(
        wait(sigkid as u64, Some(&mut cst)) == sigkid && cst == 130,
        39,
    );
    check(close(sm) == 0 && close(ss) == 0, 40);

    // Shell on the pty slave: run sh.elf as a session leader with the slave
    // on fds 0/1/2, run an external command (`hello`) through spawn
    // SPAWN_PGID_NEW_FG on the pty, then exit cleanly.
    let mut sh_fds = [0u64; 2];
    check(pty_open(sh_fds.as_mut_ptr()) == 0, 41);
    let (shm, shs) = (sh_fds[0], sh_fds[1]);
    let parent = getpid();
    let wd2 = fork();
    check(wd2 >= 0, 42);
    if wd2 == 0 {
        let _ = close(shm);
        let _ = close(shs);
        sleep_ms(3000);
        let _ = kill(parent as u64, SIGKILL);
        exit(0)
    }
    WATCHDOG.store(wd2, Ordering::SeqCst);
    let sh = fork();
    check(sh >= 0, 43);
    if sh == 0 {
        if setsid() != 0 {
            exit(1)
        }
        if tiocsctty(shs) != 0 {
            exit(2)
        }
        if dup2(shs, 0) < 0 || dup2(shs, 1) < 0 || dup2(shs, 2) < 0 {
            exit(3)
        }
        let mut fd = 3u64;
        while fd < 64 {
            let _ = close(fd);
            fd += 1;
        }
        if tcsetpgrp(0, getpid() as u64) < 0 {
            exit(4)
        }
        let _ = exec(c"/sh.elf", &[c"/sh.elf"]);
        exit(5)
    }
    check(write(shm, b"hello\n") == 6, 44);
    let mut log = [0u8; 512];
    check(read_until(shm, b"hello from user mode", &mut log), 45);
    check(write(shm, b"exit\n") == 5, 46);
    let mut sst = 0u64;
    check(wait(sh as u64, Some(&mut sst)) == sh && sst == 0, 47);
    WATCHDOG.store(0, Ordering::SeqCst);
    check(kill(wd2 as u64, SIGKILL) == 0, 48);
    let mut w2st = 0u64;
    check(wait(wd2 as u64, Some(&mut w2st)) == wd2 && w2st == 137, 49);
    check(close(shm) == 0 && close(shs) == 0, 50);
    let mut f6 = [0u64; 2];
    check(pty_open(f6.as_mut_ptr()) == 0, 51);
    check(close(f6[0]) == 0 && close(f6[1]) == 0, 52);

    Line::new().str("pty: ok\n").flush();
    exit(0)
}
