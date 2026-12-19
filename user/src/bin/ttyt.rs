//! Tty/session regression: session ledger, `termios`, `canon`, `raw`,
//! `rawtime`, `rawbytes`, `ctty` and `hup` modes.
//!
//! Mode `raw`: a raw tty (`ICANON|ISIG` clear, `ECHO` on, `VMIN=4`) reads
//! `z`, `<`, ESC and Ctrl-C as four data bytes (the last two are not signals).
//! The kernel echoes them; the program then prints each value and restores the
//! original attributes. It fails if Ctrl-C kills it or ESC is dropped.
//!
//! Mode `rawtime`: `VMIN=0, VTIME=2` with no input returns 0 after the
//! timeout and prints `ttyt: timeout`. Mode `rawbytes`: `VMIN=4` returns after
//! four typed bytes and prints `ttyt: rawbytes <bytes>`.
//!
//! Mode `session`:
//!  1. `getsid(0)` names the caller's own session (the boot session is 0) and
//!     `getsid(getpid())` agrees;
//!  2. an unknown pid is -1;
//!  3. `setsid` fails for a process-group leader (this program is spawned
//!     with its own group);
//!  4. a forked child (not a leader) creates its own session: `setsid` = 0,
//!     `getsid(0)` = its pid; the parent sees that sid while the child is a
//!     Zombie and then reaps it.
//!
//! Every documented mode prints one line per check and ends `ttyt: <mode> ok`
//! or `ttyt: <mode> FAIL <n>` (exit 1). An unknown argument prints
//! `ttyt: <mode>: not yet` and exits 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, fork, getpid, getsid, kill, open_cstr, pipe, read, setsid, sig_ignore,
    sigaction, tcgets, tcsetpgrp, tcsets, tiocnotty, tiocsctty, uptime_ms, wait, write, yield_now,
    Line, Termios, ECHO, ECHOE, ICANON, ISIG, O_RDONLY, SIGTTOU, SIG_HUP, VEOF, VERASE, VKILL,
    VMIN, VTIME,
};

fn fail(n: u64) -> ! {
    Line::new()
        .str("ttyt: session FAIL ")
        .num(n)
        .str("\n")
        .flush();
    exit(1)
}

fn check(ok: bool, n: u64) {
    if !ok {
        fail(n);
    }
}

fn session() -> ! {
    let me = getpid() as u64;
    let sid = getsid(0);
    check(sid >= 0 && sid == getsid(me), 1);
    Line::new()
        .str("ttyt: session self ")
        .num(sid as u64)
        .str("\n")
        .flush();

    check(getsid(me + 10_000) == -1, 2);
    Line::new().str("ttyt: session unknown ok\n").flush();

    check(setsid() == -1, 3);
    Line::new().str("ttyt: session leader ok\n").flush();

    // The child has the parent's group (pgid = parent pid) but its own pid,
    // so it is not a leader and may create a session. The pipe proves setsid
    // ran before the parent inspects the sid; kill(...,0) then waits until
    // the child is a Zombie (not alive) so getsid still finds it.
    let (pr, pw) = match pipe() {
        Some(p) => p,
        None => fail(4),
    };
    let kid = fork();
    if kid == 0 {
        close(pr);
        let ok = setsid() == 0 && getsid(0) == getpid();
        write(pw, &[ok as u8]);
        exit(if ok { 0 } else { 1 })
    }
    check(kid > 0, 4);
    close(pw);
    let kid = kid as u64;
    let mut ready = [0u8; 1];
    let n = read(pr, &mut ready);
    close(pr);
    check(n == 1 && ready[0] == 1, 4);

    let mut tries = 0;
    while kill(kid, 0) == 0 && tries < 100_000 {
        yield_now();
        tries += 1;
    }
    check(kill(kid, 0) == -1, 5);
    check(getsid(kid) == kid as i64, 5);
    Line::new()
        .str("ttyt: session child ")
        .num(kid)
        .str("\n")
        .flush();

    let mut st = 0u64;
    check(wait(kid, Some(&mut st)) == kid as i64 && st == 0, 6);
    Line::new().str("ttyt: session ok\n").flush();
    exit(0)
}

fn termios_fail(orig: &Termios, n: u64) -> ! {
    let _ = tcsets(0, orig);
    Line::new()
        .str("ttyt: termios FAIL ")
        .num(n)
        .str("\n")
        .flush();
    exit(1)
}

/// Step-2 gate: enable canonical line editing with ECHO/ECHOE, let the host
/// type one line (erase included), verify the kernel returns it with the
/// newline, restore the original attributes, and print the edited line.
fn termios() -> ! {
    let mut orig = Termios::new();
    if tcgets(0, &mut orig) != 0 {
        Line::new().str("ttyt: termios FAIL 1\n").flush();
        exit(1)
    }
    if tcsets(0, &orig) != 0 {
        Line::new().str("ttyt: termios FAIL 2\n").flush();
        exit(1)
    }
    let mut t = orig;
    t.lflag |= ICANON | ECHO | ECHOE;
    t.cc[VERASE] = 0x08;
    t.cc[VKILL] = 0x15;
    t.cc[VEOF] = 0x04;
    if tcsets(0, &t) != 0 {
        termios_fail(&orig, 3)
    }
    Line::new().str("ttyt: termios ready\n").flush();

    let mut buf = [0u8; 128];
    let n = read(0, &mut buf);
    if tcsets(0, &orig) != 0 {
        termios_fail(&orig, 4)
    }
    if n <= 0 || buf[(n - 1) as usize] != b'\n' {
        termios_fail(&orig, 5)
    }
    Line::new()
        .str("ttyt: termios line ")
        .bytes(&buf[..(n - 1) as usize])
        .str("\n")
        .flush();
    Line::new().str("ttyt: termios ok\n").flush();
    exit(0)
}

fn canon_fail(orig: &Termios, n: u64) -> ! {
    let _ = tcsets(0, orig);
    Line::new()
        .str("ttyt: canon FAIL ")
        .num(n)
        .str("\n")
        .flush();
    exit(1)
}

/// Step-3 gate: the console default is already cooked, so entering canonical
/// mode explicitly and reading one line proves the kernel (not sh) echoes.
fn canon() -> ! {
    let mut orig = Termios::new();
    if tcgets(0, &mut orig) != 0 {
        Line::new().str("ttyt: canon FAIL 1\n").flush();
        exit(1)
    }
    let mut t = orig;
    t.lflag |= ISIG | ICANON | ECHO | ECHOE;
    t.cc[VERASE] = 0x08;
    t.cc[VKILL] = 0x15;
    t.cc[VEOF] = 0x04;
    if tcsets(0, &t) != 0 {
        canon_fail(&orig, 2)
    }
    Line::new().str("ttyt: canon ready\n").flush();

    let mut buf = [0u8; 128];
    let n = read(0, &mut buf);
    if tcsets(0, &orig) != 0 {
        canon_fail(&orig, 3)
    }
    if n <= 0 || buf[(n - 1) as usize] != b'\n' {
        canon_fail(&orig, 4)
    }
    Line::new()
        .str("ttyt: canon line ")
        .bytes(&buf[..(n - 1) as usize])
        .str("\n")
        .flush();
    Line::new().str("ttyt: canon ok\n").flush();
    exit(0)
}

fn raw_fail(orig: &Termios, n: u64) -> ! {
    let _ = tcsets(0, orig);
    Line::new().str("ttyt: raw FAIL ").num(n).str("\n").flush();
    exit(1)
}

/// Step-2 raw gate: `ISIG=0` turns Ctrl-C/ESC into data, and `ECHO=1` makes
/// the fd layer echo the raw bytes. One `read` of four bytes proves all four
/// reached the program unchanged; `z<` proves `<` was echoed live.
fn raw() -> ! {
    let mut orig = Termios::new();
    if tcgets(0, &mut orig) != 0 {
        Line::new().str("ttyt: raw FAIL 1\n").flush();
        exit(1)
    }
    let mut t = orig;
    t.lflag &= !(ISIG | ICANON | ECHOE);
    t.lflag |= ECHO;
    t.cc.fill(0);
    t.cc[VMIN] = 4;
    if tcsets(0, &t) != 0 {
        raw_fail(&orig, 2)
    }
    Line::new().str("ttyt: raw ready\n").flush();

    let mut buf = [0u8; 4];
    let n = read(0, &mut buf);
    if tcsets(0, &orig) != 0 {
        raw_fail(&orig, 3)
    }
    if n != 4 {
        raw_fail(&orig, 4)
    }
    let want = [b'z', b'<', 0x1b, 0x03];
    for (i, &b) in buf.iter().enumerate() {
        if b != want[i] {
            raw_fail(&orig, 5 + i as u64)
        }
        Line::new()
            .str("ttyt: raw byte ")
            .num(b as u64)
            .str("\n")
            .flush();
    }
    Line::new().str("ttyt: raw ok\n").flush();
    exit(0)
}

fn rawtime_fail(orig: &Termios, n: u64) -> ! {
    let _ = tcsets(0, orig);
    Line::new()
        .str("ttyt: rawtime FAIL ")
        .num(n)
        .str("\n")
        .flush();
    exit(1)
}

/// Step-4 timed raw read: `VMIN=0, VTIME=2` with no input must return 0 after
/// two 100 ms intervals.
fn rawtime() -> ! {
    let mut orig = Termios::new();
    if tcgets(0, &mut orig) != 0 {
        Line::new().str("ttyt: rawtime FAIL 1\n").flush();
        exit(1)
    }
    let mut t = orig;
    t.lflag &= !(ISIG | ICANON | ECHO | ECHOE);
    t.cc.fill(0);
    t.cc[VTIME] = 2;
    if tcsets(0, &t) != 0 {
        rawtime_fail(&orig, 2)
    }
    Line::new().str("ttyt: rawtime ready\n").flush();

    let mut buf = [0u8; 1];
    let t0 = uptime_ms();
    let n = read(0, &mut buf);
    let elapsed = uptime_ms().wrapping_sub(t0);
    if tcsets(0, &orig) != 0 {
        rawtime_fail(&orig, 3)
    }
    if n != 0 || elapsed < 150 {
        rawtime_fail(&orig, 4)
    }
    Line::new().str("ttyt: timeout\n").flush();
    Line::new().str("ttyt: rawtime ok\n").flush();
    exit(0)
}

fn rawbytes_fail(orig: &Termios, n: u64) -> ! {
    let _ = tcsets(0, orig);
    Line::new()
        .str("ttyt: rawbytes FAIL ")
        .num(n)
        .str("\n")
        .flush();
    exit(1)
}

/// Step-4 minimum raw read: `VMIN=4` returns after four typed bytes.
fn rawbytes() -> ! {
    let mut orig = Termios::new();
    if tcgets(0, &mut orig) != 0 {
        Line::new().str("ttyt: rawbytes FAIL 1\n").flush();
        exit(1)
    }
    let mut t = orig;
    t.lflag &= !(ISIG | ICANON | ECHO | ECHOE);
    t.cc.fill(0);
    t.cc[VMIN] = 4;
    if tcsets(0, &t) != 0 {
        rawbytes_fail(&orig, 2)
    }
    Line::new().str("ttyt: rawbytes ready\n").flush();

    let mut buf = [0u8; 4];
    let n = read(0, &mut buf);
    if tcsets(0, &orig) != 0 {
        rawbytes_fail(&orig, 3)
    }
    if n != 4 {
        rawbytes_fail(&orig, 4)
    }
    Line::new()
        .str("ttyt: rawbytes ")
        .bytes(&buf)
        .str("\n")
        .flush();
    Line::new().str("ttyt: rawbytes ok\n").flush();
    exit(0)
}

fn ctty_fail(n: u64) -> ! {
    Line::new().str("ttyt: ctty FAIL ").num(n).str("\n").flush();
    exit(1)
}

/// Step-5 controlling-terminal check: a new session has no `/dev/tty` until
/// TIOCSCTTY; TIOCNOTTY removes it again. The parent ignores SIGHUP because
/// the child's TIOCNOTTY posts it to the foreground (parent) group.
fn ctty() -> ! {
    Line::new().str("ttyt: ctty ready\n").flush();
    if sig_ignore(SIG_HUP) != 0 {
        ctty_fail(1)
    }
    let kid = fork();
    if kid == 0 {
        if setsid() != 0 {
            exit(1)
        }
        let fd = open_cstr(c"/dev/tty", O_RDONLY);
        if fd >= 0 {
            close(fd as u64);
            exit(2)
        }
        // Fork the sibling BEFORE acquiring the terminal. It inherits the new
        // session with `ctty = false` and waits; only a session-wide attach
        // can make its later `/dev/tty` open succeed.
        let Some((sr, sw)) = pipe() else { exit(7) };
        let sib = fork();
        if sib == 0 {
            close(sw);
            let mut go = [0u8; 1];
            if read(sr, &mut go) != 1 {
                exit(10)
            }
            close(sr);
            let fd = open_cstr(c"/dev/tty", O_RDONLY);
            if fd < 0 {
                exit(11)
            }
            close(fd as u64);
            exit(0)
        }
        if sib < 0 {
            close(sr);
            close(sw);
            exit(8)
        }
        close(sr);
        if tiocsctty(0) != 0 {
            close(sw);
            let mut st = 0u64;
            let _ = wait(sib as u64, Some(&mut st));
            exit(3)
        }
        if write(sw, &[1]) != 1 {
            close(sw);
            let mut st = 0u64;
            let _ = wait(sib as u64, Some(&mut st));
            exit(9)
        }
        close(sw);
        let mut st = 0u64;
        if wait(sib as u64, Some(&mut st)) != sib || st != 0 {
            exit(9)
        }
        let fd = open_cstr(c"/dev/tty", O_RDONLY);
        if fd < 0 {
            exit(4)
        }
        close(fd as u64);
        if tiocnotty(0) != 0 {
            exit(5)
        }
        let fd = open_cstr(c"/dev/tty", O_RDONLY);
        if fd >= 0 {
            close(fd as u64);
            exit(6)
        }
        exit(0)
    }
    if kid < 0 {
        ctty_fail(2)
    }
    let mut st = 0u64;
    if wait(kid as u64, Some(&mut st)) != kid || st != 0 {
        ctty_fail(3)
    }
    Line::new().str("ttyt: ctty ok\n").flush();
    exit(0)
}

extern "C" fn on_hup(_sig: u64) {
    Line::new().str("ttyt: hup caught\n").flush();
    exit(0)
}

fn hup_fail(n: u64) -> ! {
    Line::new().str("ttyt: hup FAIL ").num(n).str("\n").flush();
    exit(1)
}

/// Step-5 hangup check: a session leader that owns the console and exits
/// hangs up its foreground group. The grandchild installs a SIGHUP handler,
/// reports its pid and blocks in `read(0)`; the child exits.
fn hup() -> ! {
    Line::new().str("ttyt: hup ready\n").flush();
    let Some((pr, pw)) = pipe() else { hup_fail(1) };
    let kid = fork();
    if kid == 0 {
        close(pr);
        if setsid() != 0 {
            exit(1)
        }
        if tiocsctty(0) != 0 {
            exit(2)
        }
        if sig_ignore(SIGTTOU) != 0 {
            exit(3)
        }
        if tcsetpgrp(0, getpid() as u64) < 0 {
            exit(4)
        }
        // The child must not exit before the grandchild's handler is
        // installed (otherwise the HUP could kill it first).
        let Some((sr, sw)) = pipe() else { exit(9) };
        let grand = fork();
        if grand == 0 {
            close(sr);
            if sigaction(SIG_HUP, on_hup) != 0 {
                exit(5)
            }
            // Write the pid BEFORE signalling the child that the handler is
            // installed: the child exits (and hangs up the session) only
            // after this sync byte, so the parent's read(pr) must see the
            // pid even if SIGHUP is delivered immediately to this handler.
            let pid = getpid() as u64;
            if write(pw, &pid.to_le_bytes()) != 8 {
                exit(6)
            }
            close(pw);
            if write(sw, &[1]) != 1 {
                exit(10)
            }
            close(sw);
            let mut b = [0u8; 1];
            let _ = read(0, &mut b);
            exit(7)
        }
        if grand < 0 {
            exit(8)
        }
        close(sw);
        let mut sync = [0u8; 1];
        if read(sr, &mut sync) != 1 {
            exit(11)
        }
        close(sr);
        close(pw);
        exit(0)
    }
    if kid < 0 {
        hup_fail(2)
    }
    close(pw);
    let mut buf = [0u8; 8];
    if read(pr, &mut buf) != 8 {
        hup_fail(3)
    }
    close(pr);
    let grand = u64::from_le_bytes(buf);
    let mut st = 0u64;
    let _ = wait(kid as u64, Some(&mut st));
    let mut tries = 0u64;
    while kill(grand, 0) == 0 && tries < 100_000 {
        yield_now();
        tries += 1;
    }
    if kill(grand, 0) == 0 {
        hup_fail(4)
    }
    Line::new().str("ttyt: hup ok\n").flush();
    exit(0)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    let mode: &[u8] = if argc >= 2 {
        unsafe { arg(argv, 1) }.to_bytes()
    } else {
        b"session"
    };
    if mode == b"session" {
        session();
    }
    if mode == b"termios" {
        termios();
    }
    if mode == b"canon" {
        canon();
    }
    if mode == b"raw" {
        raw();
    }
    if mode == b"rawtime" {
        rawtime();
    }
    if mode == b"rawbytes" {
        rawbytes();
    }
    if mode == b"ctty" {
        ctty();
    }
    if mode == b"hup" {
        hup();
    }
    let mut out = Line::new();
    out.str("ttyt: ").bytes(mode).str(": not yet\n").flush();
    exit(2)
}
