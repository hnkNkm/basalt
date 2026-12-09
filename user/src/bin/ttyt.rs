//! Tty/session regression. P7 starts with the session ledger; later steps
//! extend this binary with `termios`, `canon`, `raw`, `rawtime`, `rawbytes`,
//! `ctty` and `hup` modes.
//!
//! Mode `raw`: a raw tty (`ICANON|ISIG` clear, `ECHO` on, `VMIN=4`) reads
//! `z`, `<`, ESC and Ctrl-C as four data bytes (the last two are not signals).
//! The kernel echoes them; the program then prints each value and restores the
//! original attributes. It fails if Ctrl-C kills it or ESC is dropped.
//!
//! Mode `rawtime`: `VMIN=0, VTIME=2` with no input returns 0 after the
//! timeout and prints `ttyt: timeout`. Mode `rawbytes`: `VMIN=4` returns after
//! four typed bytes and prints `ttyt: rawbytes 4`.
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
//! Every mode prints one line per check and ends `ttyt: <mode> ok` or
//! `ttyt: <mode> FAIL <n>` (exit 1). Not-yet-implemented modes print
//! `ttyt: <mode>: not yet` and exit 2.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{
    arg, close, exit, fork, getpid, getsid, kill, pipe, read, setsid, tcgets, tcsets, wait, write,
    yield_now, Line, Termios, ECHO, ECHOE, ICANON, ISIG, VEOF, VERASE, VKILL, VMIN, VTIME,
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
    let n = read(0, &mut buf);
    if tcsets(0, &orig) != 0 {
        rawtime_fail(&orig, 3)
    }
    if n != 0 {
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
    Line::new().str("ttyt: rawbytes 4\n").flush();
    Line::new().str("ttyt: rawbytes ok\n").flush();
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
    let mut out = Line::new();
    out.str("ttyt: ").bytes(mode).str(": not yet\n").flush();
    exit(2)
}
