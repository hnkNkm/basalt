//! `exec` and current-directory regression. Numbered checks:
//!
//!  1. `exec` of a missing file -> -1, the process continues;
//!  2. `exec` with a kernel-address path -> -1;
//!  3. `fork`, the child execs `args.elf` with argv `[args.elf, p, q]`; the
//!     parent's `wait` sees args' status 7;
//!  4. fds survive exec: a pipe is `dup2`ed onto fd 1, a spawned child execs
//!     `args.elf`, and the parent reads `args: pid=` from the pipe to EOF (so
//!     the exec'd image really inherited fd 1, and every write end is closed);
//!  5. the pid is unchanged across exec: the pid `spawn` returned equals the
//!     `args: pid=N` printed after the child exec'd;
//!  6. the current directory is inherited by `fork` and `spawn` and kept by
//!     `exec` (the re-exec'd helper compares `getcwd` with the expected path);
//!  7. `getcwd` with a too-small buffer -> -1 (and writes nothing);
//!  8. `exec` of a file that is not an ELF -> -1; 9. a valid path with a
//!     kernel-address argv -> -1; 10. a directory -> -1 (still the same
//!     process);
//! 11. a relative path with `..` resolves against the current directory;
//! 12. `chdir` to a missing path or a file fails and keeps the directory;
//! 13. `chdir` normalizes `.`, `..` and duplicate slashes, `..` stops at `/`.
//!
//! Prints `exec: ok`, or `exec: FAIL <n>` and exits 1. The same binary is the
//! helper the checks exec: `exect.elf exec1` execs `/args.elf`, `exect.elf
//! cwd <path>` exits 0 when `getcwd` equals `<path>`, 1 otherwise.
//!
//! `exect cloexec` runs the close-on-exec checks instead (14-17) and prints
//! `exec: cloexec ok`: a successful `exec` closes a flagged pipe write end
//! (the parent sees EOF while the child is still alive) and keeps an unflagged
//! one usable in the new image (`exechelper` writes to it); a failed `exec`
//! keeps the flagged descriptor open; and `spawn` does not install a flagged
//! fd 1 (`newwrite` exits 0 only when `write(1)` fails).
//!
//! Checks 18-19 run in the DEFAULT mode after 13: `exec` KEEPS the
//! environment and `spawn` copies the parent's (both verified by the
//! `envkeep` helper mode reading FDT_A=keepme back).

#![no_std]
#![no_main]

use core::ffi::{c_char, CStr};
use ulib::{
    arg, chdir, close, dup, dup2, env_get, env_set, exec, exit, fcntl_getfd, fork, getcwd, kill,
    mkdir, pipe, puts, raw_syscall, read, rmdir, set_cloexec, sleep_ms, spawn, wait, write, Line,
    CWD_MAX, FD_CLOEXEC, SIGKILL, STDOUT_FILENO, SYS_EXEC,
};

const KERNEL_PTR: u64 = 0xffff_ffff_8010_0000;
const ERR: u64 = u64::MAX;

fn fail(n: u32) -> ! {
    Line::new()
        .str("exec: FAIL ")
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
    if wait(pid as u64, Some(&mut st)) != pid {
        return u64::MAX;
    }
    st
}

/// Whether the current directory is exactly `want`.
fn cwd_is(want: &[u8]) -> bool {
    let mut b = [0u8; CWD_MAX + 1];
    let n = getcwd(&mut b);
    n >= 0 && b[..n as usize] == *want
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

/// Write `v` in decimal to `out`, NUL-terminated; returns the length. `out`
/// must hold at least 21 bytes.
fn fmt_u64(v: u64, out: &mut [u8]) -> usize {
    let mut digits = [0u8; 20];
    let mut n = 0;
    let mut x = v;
    loop {
        digits[n] = b'0' + (x % 10) as u8;
        n += 1;
        x /= 10;
        if x == 0 {
            break;
        }
    }
    let mut i = 0;
    while n > 0 {
        n -= 1;
        out[i] = digits[n];
        i += 1;
    }
    out[i] = 0;
    i
}

/// `exect cloexec`: close-on-exec behaviour across `exec` and `spawn`
/// (checks 14-17; see the module notes). Never returns.
fn cloexec_mode() -> ! {
    // 14, 15: a successful exec closes the flagged write end and keeps the
    // unflagged one. The child execs the `exechelper` mode with the unflagged
    // write end's number; its `go` proves the exec completed and that the
    // inherited (unflagged) fd is still usable. Only then does the parent read
    // its read end: it sees EOF because the child's FLAGGED write end was
    // closed by the exec, not because the child exited (the child is still
    // sleeping, which the liveness probe confirms).
    let Some((r1, w1)) = pipe() else { fail(14) };
    let Some((r2, w2)) = pipe() else { fail(14) };
    check(set_cloexec(w1, true) == 0, 14);
    check(fcntl_getfd(w1) == FD_CLOEXEC as i64, 14);
    check(fcntl_getfd(w2) == 0, 14);
    let pid = fork();
    check(pid >= 0, 14);
    if pid == 0 {
        let mut num = [0u8; 24];
        let n = fmt_u64(w2, &mut num);
        // SAFETY: `fmt_u64` wrote a NUL at `num[n]`.
        let w2arg = unsafe { CStr::from_bytes_with_nul_unchecked(&num[..=n]) };
        exec(c"/exect.elf", &[c"exect.elf", c"exechelper", w2arg]);
        exit(99);
    }
    // The parent's own write ends would keep the pipe open for ever.
    close(w1);
    close(w2);
    let mut got = 0usize;
    let mut b = [0u8; 8];
    while got < 2 {
        let n = read(r2, &mut b[got..]);
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    check(got == 2 && b[..2] == *b"go", 14);
    let n = read(r1, &mut b);
    check(n == 0, 15); // EOF: the flagged write end went away with the exec
    check(kill(pid as u64, 0) == 0, 15); // ... and the child is still alive
    check(kill(pid as u64, SIGKILL) == 0, 15);
    check(status_of(pid) == 137, 15);
    close(r1);
    close(r2);

    // 16: a FAILED exec leaves the flagged descriptor open.
    let Some((r3, w3)) = pipe() else { fail(16) };
    check(set_cloexec(w3, true) == 0, 16);
    let pid = fork();
    check(pid >= 0, 16);
    if pid == 0 {
        let kept = exec(c"/no-such-file.elf", &[c"no-such-file.elf"]) == -1
            && fcntl_getfd(w3) == FD_CLOEXEC as i64;
        exit(if kept && write(w3, b"y") == 1 { 0 } else { 1 });
    }
    close(w3);
    let mut one = [0u8; 1];
    check(read(r3, &mut one) == 1 && one[0] == b'y', 16);
    check(read(r3, &mut one) == 0, 16); // EOF once the child exits
    check(status_of(pid) == 0, 16);
    close(r3);

    // 17: `spawn` is fork+exec-like: a flagged fd 1 is not installed in the
    // child, so its `write(1, ..)` fails (the helper exits 0 only then).
    check(set_cloexec(STDOUT_FILENO, true) == 0, 17);
    let pid = spawn(c"/exect.elf", &[c"exect.elf", c"newwrite"]);
    check(set_cloexec(STDOUT_FILENO, false) == 0, 17);
    check(pid > 0 && status_of(pid) == 0, 17);

    puts("exec: cloexec ok\n");
    exit(0)
}

/// fork; the child execs `path` with `argv` (exit 99 if exec returns); the
/// parent returns the child's exit status.
fn fork_exec(path: &CStr, argv: &[&CStr]) -> u64 {
    let pid = fork();
    if pid < 0 {
        return u64::MAX;
    }
    if pid == 0 {
        exec(path, argv);
        exit(99);
    }
    status_of(pid)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc >= 2 {
        let mode = unsafe { arg(argv, 1) }.to_bytes();
        if mode == b"cloexec" {
            cloexec_mode();
        }
        if mode == b"envkeep" {
            // The exec'd/spawned image: the inherited environment must hold
            // FDT_A=keepme (checks 18/19 in the parent).
            let mut b = [0u8; 16];
            exit(if env_get(c"FDT_A", &mut b) == 6 && &b[..6] == b"keepme" {
                0
            } else {
                1
            });
        }
        if mode == b"exechelper" && argc >= 3 {
            // The exec'd child: report through the unflagged pipe write end
            // named by argv[2], then idle bounded (the parent kills it once it
            // saw the EOF and checked that we are alive).
            let Some(wfd) = parse_u64(unsafe { arg(argv, 2) }.to_bytes()) else {
                exit(2);
            };
            if write(wfd, b"go") != 2 {
                exit(3);
            }
            // Bounded idle: if close-on-exec is broken the parent's EOF comes
            // only when this exits, and its liveness probe then fails. The
            // working path kills us right after the probe, so this costs
            // nothing then.
            sleep_ms(5000);
            exit(0);
        }
        if mode == b"newwrite" {
            // Spawned with fd 1 close-on-exec: it must not be installed.
            exit(if write(STDOUT_FILENO, b"leak\n") < 0 {
                0
            } else {
                1
            });
        }
        if mode == b"exec1" {
            exec(c"/args.elf", &[c"args.elf"]);
            exit(99);
        }
        if mode == b"cwd" && argc >= 3 {
            let want = unsafe { arg(argv, 2) }.to_bytes();
            exit(if cwd_is(want) { 0 } else { 1 });
        }
        exit(2);
    }

    check(chdir(c"/") == 0, 0);

    // 1, 2: failures leave the process running.
    check(exec(c"nosuch.elf", &[c"nosuch.elf"]) == -1, 1);
    check(unsafe { raw_syscall(SYS_EXEC, KERNEL_PTR, 0, 0) } == ERR, 2);

    // 3: fork + exec with argv; args exits with status 7.
    check(fork_exec(c"args.elf", &[c"args.elf", c"p", c"q"]) == 7, 3);

    // 4, 5: fd 1 (a pipe) survives exec, and so does the pid.
    let Some((r, w)) = pipe() else { fail(4) };
    let saved = dup(STDOUT_FILENO);
    check(
        saved >= 0 && dup2(w, STDOUT_FILENO) == STDOUT_FILENO as i64,
        4,
    );
    let pid = spawn(c"/exect.elf", &[c"exect.elf", c"exec1"]);
    // Restore our stdout and drop our write end first: the child holds the
    // only one, so the read below ends with EOF when it exits.
    dup2(saved as u64, STDOUT_FILENO);
    close(saved as u64);
    close(w);
    check(pid > 0, 4);
    let mut buf = [0u8; 512];
    let mut len = 0usize;
    loop {
        let n = read(r, &mut buf[len..]);
        if n <= 0 {
            break;
        }
        len += n as usize;
    }
    close(r);
    check(status_of(pid) == 7, 4);
    let prefix = b"args: pid=";
    check(len > prefix.len() && buf[..prefix.len()] == *prefix, 4);
    let mut seen = 0u64;
    let mut i = prefix.len();
    while i < len && buf[i].is_ascii_digit() {
        seen = seen * 10 + (buf[i] - b'0') as u64;
        i += 1;
    }
    check(seen == pid as u64, 5);

    // 6, 7: the current directory follows fork, spawn and exec.
    let _ = mkdir(c"exd"); // may be left over from an aborted run
    check(chdir(c"exd") == 0, 6);
    check(cwd_is(b"/exd"), 6);
    let want = [c"exect.elf", c"cwd", c"/exd"];
    check(fork_exec(c"/exect.elf", &want) == 0, 6);
    let pid = spawn(c"/exect.elf", &want);
    check(pid > 0 && status_of(pid) == 0, 6);
    let mut small = [0u8; 8];
    let mut envbuf = [0u8; 16];
    check(getcwd(&mut small[..4]) == -1 && small == [0u8; 8], 7);
    check(getcwd(&mut small[..0]) == -1, 7);
    check(getcwd(&mut small[..5]) == 4 && small[..5] == *b"/exd\0", 7);

    // 8, 9, 10: more failing exec calls; this is still the same process.
    check(exec(c"/demo.txt", &[c"x"]) == -1, 8);
    check(
        unsafe { raw_syscall(SYS_EXEC, c"/args.elf".as_ptr() as u64, KERNEL_PTR, 1) } == ERR,
        9,
    );
    check(exec(c"/efi", &[c"x"]) == -1, 10);

    // 11: relative path through `..`, cwd (/exd) kept by exec.
    check(fork_exec(c"../exect.elf", &want) == 0, 11);

    // 12, 13: chdir failures and normalization.
    check(chdir(c"nosuch") == -1 && cwd_is(b"/exd"), 12);
    check(chdir(c"/demo.txt") == -1 && cwd_is(b"/exd"), 12);
    check(chdir(c"..") == 0 && cwd_is(b"/"), 13);
    check(chdir(c"exd/.//../exd/") == 0 && cwd_is(b"/exd"), 13);
    check(chdir(c"../../..") == 0 && cwd_is(b"/"), 13);
    check(rmdir(c"exd") == 0, 13);

    // 18: exec KEEPS the environment: set FDT_A, fork+exec this binary in
    // `envkeep` mode, and the new image reads the same value back.
    check(env_set(c"FDT_A", c"keepme") == 0, 18);
    check(
        fork_exec(c"/exect.elf", &[c"exect.elf", c"envkeep"]) == 0,
        18,
    );

    // 19: spawn copies the parent's table (the child of a spawn reads the
    // same entry).
    let pid = spawn(c"/exect.elf", &[c"exect.elf", c"envkeep"]);
    check(pid > 0 && status_of(pid) == 0, 19);
    check(
        env_get(c"FDT_A", &mut envbuf) == 6 && &envbuf[..6] == b"keepme",
        19,
    );
    check(env_set(c"FDT_A", c"") == 0, 19);

    puts("exec: ok\n");
    exit(0)
}
