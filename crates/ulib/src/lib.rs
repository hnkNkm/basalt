//! Shared ring-3 syscall library (`ulib`) for the demo programs.
//!
//! ABI v2: `rax` = syscall number, `rdi`/`rsi`/`rdx` = arguments 1/2/3, return
//! value in `rax`. Errors come back as `u64::MAX` (-1), exposed here as a
//! negative `i64`. The constants live in `common` so the kernel and every user
//! binary share one definition.

#![no_std]

mod heap;
mod mem;

pub mod arith;
pub mod atomic;
pub mod dns;
pub mod filetree;
pub mod gui;
pub mod path;
pub mod printf;
pub mod regex;
mod stack_chk;

/// `alloc` for every program (`Vec`, `String`, `Box`, `format!`): the global
/// allocator lives in this crate and grows only through `brk`. Programs use
/// it as `ulib::alloc::...` and need no `extern crate alloc;` of their own.
pub extern crate alloc;

use core::arch::asm;

pub use common::{
    char_width, civil_from_days, civil_from_epoch, days_from_civil, dhcp_lease_timers,
    display_unit_width, epoch_from_civil, jdict_candidate, jdict_entry, jdict_find_match,
    jdict_find_suffix, jdict_lookup, jdict_validate, jfont_narrow, jfont_wide, text_width,
    utf8_decode, utf8_encode, utf8_trim_incomplete_len, utf8_unit_len, wifcontinued, wifstopped,
    wstopsig, DirEnt, FbInfo, FsInfo, InputEvent, JdictEntry, PollFd, SigFrame, SockAddr, Stat,
    Statx, Termios, Utf8Accumulator, Utf8Feed, WaitSpec, Winsize, ABI_VERSION, CONT_TAG, CWD_MAX,
    DHCP_DEFAULT_LEASE_SECS, ECHO, ECHOE, ENV_MAX, ENV_NAME_MAX, ENV_VALUE_MAX, FD_CLOEXEC,
    FUTEX_TIMEOUT, FUTEX_WAIT, FUTEX_WAKE, F_GETFD, F_GETFL, F_SETFD, F_SETFL, ICANON, INPUT_KEY,
    INPUT_MOUSE, INPUT_MOUSE_BUTTON, INPUT_MOUSE_MOVE, INPUT_NONBLOCK, ISIG, JDICT_MAX_CANDIDATES,
    JDICT_MAX_READING, JDICT_MAX_SUFFIX_BYTES, KIND_DIR, KIND_FILE, MAX_FDS, MAX_POLL_FDS,
    MAX_WAIT_ANY, MMAP_BASE, MMAP_END, MMAP_MAX_BYTES, MSG_DONTWAIT, NSIG, O_APPEND, O_CLOEXEC,
    O_CREAT, O_EXCL, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY, POLLERR, POLLHUP, POLLIN, POLLNVAL,
    POLLOUT, PROT_EXEC, PROT_READ, PROT_WRITE, RENAME_REPLACE, SEEK_CUR, SEEK_END, SEEK_SET,
    SHM_CREATE, SIGALRM, SIGCHLD, SIGCONT, SIGFRAME_SIZE, SIGFRAME_STATUS, SIGINT, SIGKILL,
    SIGPIPE, SIGQUIT, SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1, SIG_BLOCK, SIG_DFL,
    SIG_HUP, SIG_IGN, SIG_SETMASK, SIG_UNBLOCK, SOCK_DGRAM, SOCK_STREAM, SPAWN_PGID_INHERIT,
    SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG, STDERR_FILENO, STDIN_FILENO, STDOUT_FILENO, STOP_TAG,
    SYS_ACCEPT, SYS_ALARM, SYS_BIND, SYS_BRK, SYS_CHDIR, SYS_CLONE, SYS_CLOSE, SYS_CONNECT,
    SYS_DUP, SYS_DUP2, SYS_ENV_DUMP, SYS_ENV_GET, SYS_ENV_SET, SYS_EXEC, SYS_EXIT, SYS_EXIT_GROUP,
    SYS_FB_INFO, SYS_FCNTL, SYS_FORK, SYS_FSTATX, SYS_FSYNC, SYS_FS_INFO, SYS_FTRUNCATE, SYS_FUTEX,
    SYS_GETCPU, SYS_GETCWD, SYS_GETDENTS, SYS_GETPGID, SYS_GETPID, SYS_GETPPID, SYS_GETRANDOM,
    SYS_GETSID, SYS_GETSOCKNAME, SYS_INPUT, SYS_IOCTL, SYS_KILL, SYS_LISTEN, SYS_LSEEK, SYS_MKDIR,
    SYS_MMAP, SYS_MPROTECT, SYS_MUNMAP, SYS_NET_CONFIG, SYS_NET_MAC, SYS_OPEN, SYS_PING, SYS_PIPE,
    SYS_POLL, SYS_POWEROFF, SYS_PTY_OPEN, SYS_READ, SYS_RECVFROM, SYS_RENAME, SYS_RMDIR,
    SYS_SENDTO, SYS_SETPGID, SYS_SETSID, SYS_SETTIME, SYS_SET_TLS, SYS_SHM_CLOSE, SYS_SHM_MAP,
    SYS_SHM_OPEN, SYS_SIGACTION, SYS_SIGPROCMASK, SYS_SIGRETURN, SYS_SLEEP, SYS_SOCKET, SYS_SPAWN,
    SYS_STAT, SYS_STATX, SYS_SYNC, SYS_TCGETPGRP, SYS_TCSETPGRP, SYS_TIME, SYS_TRUNCATE,
    SYS_UNLINK, SYS_UPTIME, SYS_UTIME, SYS_WAIT, SYS_WAIT_ANY, SYS_WRITE, SYS_YIELD, TCGETS,
    TCSETS, TIOCGKANA, TIOCGPGRP, TIOCGWINSZ, TIOCNOTTY, TIOCSCTTY, TIOCSKANA, TIOCSPGRP,
    UDP_MAX_PAYLOAD, UTF8_REPLACEMENT, VEOF, VERASE, VKILL, VMIN, VTIME, WAIT_ANY_CHILD,
    WAIT_ANY_INPUT, WAIT_ANY_PIPE, WAIT_ANY_SOCKET, WAIT_ANY_TIMEOUT, WCONTINUED, WNOHANG,
    WUNTRACED,
};

use core::ffi::{c_char, CStr};

/// Most arguments `spawn` accepts (the kernel enforces the same limit).
pub const MAX_ARGC: usize = 16;

/// Raw `int 0x80` call.
///
/// # Safety
/// The kernel may read or write memory behind the pointer arguments; callers
/// must uphold each syscall's buffer contract.
#[inline(always)]
pub unsafe fn raw_syscall(num: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    let ret: u64;
    asm!(
        "int 0x80",
        inlateout("rax") num => ret,
        in("rdi") arg1,
        in("rsi") arg2,
        in("rdx") arg3,
        // Every 3-argument syscall passes a defined r10: `spawn` reads it
        // (pgid flags), so a stale user value must never leak into a syscall.
        in("r10") 0u64,
        options(nostack)
    );
    ret
}

/// `raw_syscall` with a fourth argument in `r10` (`sendto`/`recvfrom`).
///
/// # Safety
/// Same contract as [`raw_syscall`]: all pointer arguments must be valid for
/// the syscall's access mode.
#[inline(always)]
pub unsafe fn raw_syscall4(num: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64) -> u64 {
    let ret: u64;
    asm!(
        "int 0x80",
        inlateout("rax") num => ret,
        in("rdi") arg1,
        in("rsi") arg2,
        in("rdx") arg3,
        in("r10") arg4,
        options(nostack)
    );
    ret
}

/// Terminate the process. The kernel never returns from this call.
pub fn exit(code: u64) -> ! {
    unsafe { raw_syscall(SYS_EXIT, code, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

/// `write(fd, buf, len)`; returns bytes written or -1.
pub fn write(fd: u64, buf: &[u8]) -> i64 {
    unsafe { raw_syscall(SYS_WRITE, fd, buf.as_ptr() as u64, buf.len() as u64) as i64 }
}

/// `read(fd, buf, len)`; returns bytes read, 0 at EOF, or -1.
pub fn read(fd: u64, buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall(SYS_READ, fd, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 }
}

/// `open(path, flags)` for a NUL-terminated path. Returns a fd or -1.
/// `flags` are `O_RDONLY`, the `O_WRONLY` or the `O_RDWR` family (the latter
/// with any of `O_CREAT`/`O_TRUNC`/`O_APPEND`/`O_EXCL`; `O_EXCL` requires
/// `O_CREAT`), optionally with `O_CLOEXEC` (the new descriptor is closed by
/// `exec`). An `O_RDWR` descriptor shares one position between reads and
/// writes.
///
/// Takes `&CStr` (`c"demo.txt"`), which is already NUL-terminated, so no
/// path buffer has to be built.
pub fn open_cstr(path: &core::ffi::CStr, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_OPEN, path.as_ptr() as u64, flags, 0) as i64 }
}

/// `close(fd)`; 0 on success, -1 on error.
pub fn close(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_CLOSE, fd, 0, 0) as i64 }
}

/// `fcntl(fd, F_GETFD)`: the descriptor flags (`FD_CLOEXEC` or 0), or -1.
pub fn fcntl_getfd(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_FCNTL, fd, F_GETFD, 0) as i64 }
}

/// `fcntl(fd, F_SETFD, flags)`: set the descriptor flags (`flags` must be 0
/// or `FD_CLOEXEC`); 0 or -1.
pub fn fcntl_setfd(fd: u64, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_FCNTL, fd, F_SETFD, flags) as i64 }
}

/// `fcntl(fd, F_GETFL)`: the open-file status flags (`O_RDONLY`/`O_WRONLY`/
/// `O_RDWR` plus `O_APPEND`), or -1.
pub fn fcntl_getfl(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_FCNTL, fd, F_GETFL, 0) as i64 }
}

/// `fcntl(fd, F_SETFL, flags)`: set status flags; only `O_APPEND` (or 0 to
/// clear it) is accepted. 0 or -1.
pub fn fcntl_setfl(fd: u64, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_FCNTL, fd, F_SETFL, flags) as i64 }
}

/// Set or clear `FD_CLOEXEC` on `fd`: `exec` closes a flagged descriptor after
/// the new image is committed. 0 or -1.
pub fn set_cloexec(fd: u64, on: bool) -> i64 {
    fcntl_setfd(fd, if on { FD_CLOEXEC } else { 0 })
}

/// `lseek(fd, offset, whence)`; returns the new offset or -1.
pub fn lseek(fd: u64, offset: u64, whence: u64) -> i64 {
    unsafe { raw_syscall(SYS_LSEEK, fd, offset, whence) as i64 }
}

/// `brk(addr)`: set the user heap break (0 queries). Returns the new
/// page-aligned break, or `u64::MAX` on invalid input.
pub fn brk(addr: u64) -> u64 {
    unsafe { raw_syscall(SYS_BRK, addr, 0, 0) }
}

/// `sleep(ms)`: block this process for at least `ms` milliseconds (10 ms
/// granularity); other processes keep running. Returns 0.
pub fn sleep_ms(ms: u64) -> i64 {
    unsafe { raw_syscall(SYS_SLEEP, ms, 0, 0) as i64 }
}

/// `yield()`: let the next Runnable process run now (round-robin). Returns 0;
/// resumes at once when nothing else is Runnable.
pub fn yield_now() -> i64 {
    unsafe { raw_syscall(SYS_YIELD, 0, 0, 0) as i64 }
}

/// `uptime()`: milliseconds since boot (10 ms granularity).
pub fn uptime_ms() -> u64 {
    unsafe { raw_syscall(SYS_UPTIME, 0, 0, 0) }
}

/// `time()`: wall clock in Unix epoch seconds, UTC (the kernel assumes the
/// RTC holds UTC, QEMU's default). Display it with `civil_from_epoch`, which
/// is the exact inverse of the kernel's `epoch_from_civil` (one shared
/// definition in `common`).
pub fn time() -> u64 {
    unsafe { raw_syscall(SYS_TIME, 0, 0, 0) }
}

/// `getpid()`: the caller's process id (starts at 1, never reused).
pub fn getpid() -> i64 {
    unsafe { raw_syscall(SYS_GETPID, 0, 0, 0) as i64 }
}

/// `getppid()`: the caller's parent pid (0 for a direct kernel `run` child
/// or after the parent exited).
pub fn getppid() -> i64 {
    unsafe { raw_syscall(SYS_GETPPID, 0, 0, 0) as i64 }
}

/// `getrandom(buf)`: fill `buf` with random bytes; returns `buf.len()` or
/// -1 for a non-writable/invalid range.
pub fn getrandom(buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall(SYS_GETRANDOM, buf.as_mut_ptr() as u64, buf.len() as u64, 0) as i64 }
}

/// `spawn(path, argv)`: start `path` as a child with `argv` and return its pid,
/// or -1 (also for more than `MAX_ARGC` arguments). The child starts as
/// `_start(argc, argv)`. The caller keeps running; `wait` for the status.
///
pub fn spawn(path: &CStr, argv: &[&CStr]) -> i64 {
    spawn_flags(path, argv, 0)
}

/// `spawn` with the process-group argument `r10`: `SPAWN_PGID_INHERIT` (0) =
/// the caller's group, `SPAWN_PGID_NEW` = a new group for the child,
/// `SPAWN_PGID_NEW_FG` = that new group made the console foreground before the
/// child runs, or an existing pgid to join (the same value namespaces; the
/// sentinels are above every pid).
pub fn spawn_flags(path: &CStr, argv: &[&CStr], pgid: u64) -> i64 {
    if argv.len() > MAX_ARGC {
        return -1;
    }
    let mut ptrs = [0u64; MAX_ARGC];
    for (slot, a) in ptrs.iter_mut().zip(argv) {
        *slot = a.as_ptr() as u64;
    }
    unsafe {
        raw_syscall4(
            SYS_SPAWN,
            path.as_ptr() as u64,
            ptrs.as_ptr() as u64,
            argv.len() as u64,
            pgid,
        ) as i64
    }
}

/// `exec(path, argv)`: replace this process's image with `path` (see
/// `SYS_EXEC`). Returns only on failure, as -1 (also for more than
/// `MAX_ARGC` arguments); the caller is then unchanged and every descriptor
/// stays open. On success the descriptors flagged `FD_CLOEXEC` (see
/// [`set_cloexec`], `open_cstr` with `O_CLOEXEC`, [`pipe_flags`]) are closed
/// and the others stay open in the new image; the current directory is kept.
pub fn exec(path: &CStr, argv: &[&CStr]) -> i64 {
    if argv.len() > MAX_ARGC {
        return -1;
    }
    let mut ptrs = [0u64; MAX_ARGC];
    for (slot, a) in ptrs.iter_mut().zip(argv) {
        *slot = a.as_ptr() as u64;
    }
    unsafe {
        raw_syscall(
            SYS_EXEC,
            path.as_ptr() as u64,
            ptrs.as_ptr() as u64,
            argv.len() as u64,
        ) as i64
    }
}

/// `chdir(path)`: change the current directory (relative paths are resolved
/// against it; `..` stops at `/`). 0, or -1 when `path` is missing or not a
/// directory.
pub fn chdir(path: &CStr) -> i64 {
    unsafe { raw_syscall(SYS_CHDIR, path.as_ptr() as u64, 0, 0) as i64 }
}

/// `getcwd(buf)`: write the absolute current directory plus a NUL into `buf`
/// and return its length without the NUL, or -1 when `buf` is too small
/// (`CWD_MAX + 1` bytes always suffice). The buffer must already be mapped
/// (touched) memory.
pub fn getcwd(buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall(SYS_GETCWD, buf.as_mut_ptr() as u64, buf.len() as u64, 0) as i64 }
}

/// `wait(pid, status)`: block until the child `pid` (0 = any child) has
/// exited, reap it and return its pid, storing its exit status in `status`.
/// Returns -1 when there is no such child. A signal handler that runs while
/// blocked here does not end the wait (it restarts afterwards).
pub fn wait(pid: u64, status: Option<&mut u64>) -> i64 {
    let ptr = match status {
        Some(r) => r as *mut u64 as u64,
        None => 0,
    };
    unsafe { raw_syscall(SYS_WAIT, pid, ptr, 0) as i64 }
}

/// `wait` with explicit flags (`WNOHANG`, `WUNTRACED`, `WCONTINUED`). A
/// stopped/continued child is reported once; see `wifstopped`/`wstopsig`/
/// `wifcontinued` for the status tags.
pub fn wait_flags(pid: u64, status: Option<&mut u64>, flags: u64) -> i64 {
    let ptr = match status {
        Some(r) => r as *mut u64 as u64,
        None => 0,
    };
    unsafe { raw_syscall(SYS_WAIT, pid, ptr, flags) as i64 }
}

/// `wait` with `WNOHANG`: like `wait`, but returns 0 at once when matching
/// children exist and none has exited.
pub fn wait_nohang(pid: u64, status: Option<&mut u64>) -> i64 {
    let ptr = match status {
        Some(r) => r as *mut u64 as u64,
        None => 0,
    };
    unsafe { raw_syscall(SYS_WAIT, pid, ptr, WNOHANG) as i64 }
}

/// `alarm(seconds)`: arm SIGALRM after `seconds` (0 cancels) and return the
/// previous alarm's remaining seconds (rounded up; 0 if none).
pub fn alarm(seconds: u64) -> u64 {
    unsafe { raw_syscall(SYS_ALARM, seconds, 0, 0) }
}

/// `poll(fds, timeout_ms)`: wait for readiness on `fds` (`timeout_ms` -1
/// waits forever, 0 polls, >0 rounds up to ticks). Returns the number of
/// records with nonzero `revents`, 0 on timeout, or -1.
pub fn poll(fds: &mut [PollFd], timeout_ms: i64) -> i64 {
    unsafe {
        raw_syscall(
            SYS_POLL,
            fds.as_mut_ptr() as u64,
            fds.len() as u64,
            timeout_ms as u64,
        ) as i64
    }
}

/// `wait_any(entries, timeout_ms)`: wait until one of `entries` is ready (its
/// index is returned) or the timeout expires (`WAIT_ANY_TIMEOUT`). `timeout_ms`
/// 0 polls, `u64::MAX` waits forever. Nothing is consumed. -1 on bad
/// arguments (including 0 or more than `MAX_WAIT_ANY` entries).
pub fn wait_any(entries: &[WaitSpec], timeout_ms: u64) -> i64 {
    if entries.is_empty() || entries.len() > MAX_WAIT_ANY {
        return -1;
    }
    unsafe {
        raw_syscall(
            SYS_WAIT_ANY,
            entries.as_ptr() as u64,
            entries.len() as u64,
            timeout_ms,
        ) as i64
    }
}

/// `shm_open(name, size, flags)`: create (`SHM_CREATE`, `size > 0`) or open an
/// existing (`flags` 0, `size` 0) named shared-memory object. Returns the
/// per-process handle id, or -1.
pub fn shm_open(name: &CStr, size: usize, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_OPEN, name.as_ptr() as u64, size as u64, flags) as i64 }
}

/// `shm_map(id, hint)`: map the caller's open shm handle read-write in the
/// mmap window (`hint` 0 = first fit). Returns the address, or -1.
pub fn shm_map(id: u64, hint: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_MAP, id, hint, 0) as i64 }
}

/// `shm_close(id)`: drop the caller's handle. 0 or -1.
pub fn shm_close(id: u64) -> i64 {
    unsafe { raw_syscall(SYS_SHM_CLOSE, id, 0, 0) as i64 }
}

/// `pty_open()`: allocate the master/slave pair and return `(master, slave)`
/// fds, or `None` when the pair is already open or no descriptors are free.
pub fn pty_open() -> Option<(u64, u64)> {
    let mut fds = [0u64; 2];
    let r = unsafe { raw_syscall(SYS_PTY_OPEN, fds.as_mut_ptr() as u64, 0, 0) as i64 };
    if r == 0 {
        Some((fds[0], fds[1]))
    } else {
        None
    }
}

pub fn kill(pid: u64, sig: u64) -> i64 {
    unsafe { raw_syscall(SYS_KILL, pid, sig, 0) as i64 }
}

/// `kill(-pgid, sig)`: signal every alive member of process group `pgid`;
/// signal 0 probes whether the group exists. -1 for an unknown group.
pub fn kill_group(pgid: u64, sig: u64) -> i64 {
    unsafe { raw_syscall(SYS_KILL, (pgid as i64).wrapping_neg() as u64, sig, 0) as i64 }
}

/// `setpgid(pid, pgid)`: move `pid` (0 = self) into group `pgid` (0 = `pid`).
pub fn setpgid(pid: u64, pgid: u64) -> i64 {
    unsafe { raw_syscall(SYS_SETPGID, pid, pgid, 0) as i64 }
}

/// `getpgid(pid)`: the group of `pid` (0 = self), or -1.
pub fn getpgid(pid: u64) -> i64 {
    unsafe { raw_syscall(SYS_GETPGID, pid, 0, 0) as i64 }
}

/// `setsid()`: start a new session (`sid = pgid = pid`, controlling terminal
/// dropped). 0 on success, -1 when the caller is already a group leader.
pub fn setsid() -> i64 {
    unsafe { raw_syscall(SYS_SETSID, 0, 0, 0) as i64 }
}

/// `getsid(pid)`: the session of `pid` (0 = self), or -1 for an unknown pid.
pub fn getsid(pid: u64) -> i64 {
    unsafe { raw_syscall(SYS_GETSID, pid, 0, 0) as i64 }
}

/// Raw `ioctl(fd, request, arg)`. `arg` is a user pointer for the termios,
/// winsize and process-group requests; see [`tcgets`], [`tcsets`],
/// [`tiocgwinsz`], [`tiocgpgrp`] and [`tiocspgrp`].
pub fn ioctl(fd: u64, request: u64, arg: u64) -> i64 {
    unsafe { raw_syscall(SYS_IOCTL, fd, request, arg) as i64 }
}

/// `TCGETS`: read the console tty attributes, 0 or -1.
pub fn tcgets(fd: u64, out: &mut Termios) -> i64 {
    ioctl(fd, TCGETS, out as *mut Termios as u64)
}

/// `TIOCGWINSZ`: read the console text size (rows/cols; xpixel/ypixel are
/// 0), 0 or -1.
pub fn tiocgwinsz(fd: u64, out: &mut Winsize) -> i64 {
    ioctl(fd, TIOCGWINSZ, out as *mut Winsize as u64)
}

/// `TCSETS`: replace the console tty attributes (whole-block validation), 0
/// or -1 with nothing changed.
pub fn tcsets(fd: u64, termios: &Termios) -> i64 {
    ioctl(fd, TCSETS, termios as *const Termios as u64)
}

/// `TIOCGPGRP`: read the console foreground process group (0 = none), 0 or -1.
pub fn tiocgpgrp(fd: u64, out: &mut u64) -> i64 {
    ioctl(fd, TIOCGPGRP, out as *mut u64 as u64)
}

/// `TIOCSPGRP`: make `pgid` the console foreground group. Restarts on SIGTTOU
/// for a background caller that does not ignore/block it, like `tcsetpgrp`.
pub fn tiocspgrp(fd: u64, pgid: u64) -> i64 {
    ioctl(fd, TIOCSPGRP, &pgid as *const u64 as u64)
}

/// `TIOCGKANA`: read the global PS/2 kana-mode flag (0 off, 1 on), 0 or -1.
pub fn tiocgkana(fd: u64, out: &mut u64) -> i64 {
    ioctl(fd, TIOCGKANA, out as *mut u64 as u64)
}

/// `TIOCSKANA`: set the global PS/2 kana-mode flag (0 off, 1 on), 0 or -1.
pub fn tiocskana(fd: u64, on: bool) -> i64 {
    let v: u64 = if on { 1 } else { 0 };
    ioctl(fd, TIOCSKANA, &v as *const u64 as u64)
}

/// `TIOCSCTTY`: attach the caller's session to the console (session leader,
/// no current controlling terminal), 0 or -1.
pub fn tiocsctty(fd: u64) -> i64 {
    ioctl(fd, TIOCSCTTY, 0)
}

/// `TIOCNOTTY`: detach the caller's controlling terminal, 0 or -1.
pub fn tiocnotty(fd: u64) -> i64 {
    ioctl(fd, TIOCNOTTY, 0)
}

/// `tcsetpgrp(fd, pgid)`: make `pgid` the console foreground group (fd 0).
/// Restarts on SIGTTOU when the caller is not the foreground group.
pub fn tcsetpgrp(fd: u64, pgid: u64) -> i64 {
    unsafe { raw_syscall(SYS_TCSETPGRP, fd, pgid, 0) as i64 }
}

/// `tcgetpgrp(fd)`: the console foreground group (0 = none), or -1.
pub fn tcgetpgrp(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_TCGETPGRP, fd, 0, 0) as i64 }
}

// The handler's return address: `ret` from the handler lands here with `rsp`
// pointing at the saved context, and `sigreturn` restores it.
core::arch::global_asm!(
    ".global __ulib_sigreturn",
    "__ulib_sigreturn:",
    "mov eax, {nr}",
    "int 0x80",
    "ud2",
    nr = const SYS_SIGRETURN,
);

extern "C" {
    fn __ulib_sigreturn();
}

/// `sigaction(sig, handler)`: run `handler(sig)` when `sig` (`SIGINT`,
/// `SIGUSR1`, `SIGTERM`, `SIGCHLD`) is delivered; 0, or -1 for `SIGKILL`, an
/// unsupported signal or a bad address. The handler runs on the process
/// stack with `sig` blocked until it returns (`ulib` supplies the return
/// trampoline that calls `sigreturn`); it may make syscalls or `exit`. A
/// blocked `read`/`wait`/pipe write restarts after the handler, `sleep_ms`
/// returns early.
pub fn sigaction(sig: u64, handler: extern "C" fn(u64)) -> i64 {
    sigaction_raw(
        sig,
        handler as usize as u64,
        __ulib_sigreturn as *const () as usize as u64,
    )
}

/// `sigaction` with explicit `SIG_DFL` / `SIG_IGN` / address values.
pub fn sigaction_raw(sig: u64, handler: u64, restorer: u64) -> i64 {
    unsafe { raw_syscall(SYS_SIGACTION, sig, handler, restorer) as i64 }
}

/// Bit of `sig` in a signal set (`sigprocmask` sets and `SigFrame::old_mask`).
/// `sig >= 64` returns `u64::MAX`: it contains bits the kernel does not
/// support, so `sigprocmask` rejects the set with -1 instead of the shift
/// wrapping onto a real signal.
pub const fn sig_bit(sig: u64) -> u64 {
    if sig >= 64 {
        u64::MAX
    } else {
        1 << sig
    }
}

/// `sigprocmask(how, set)`: change the blocked-signal set (`SIG_BLOCK`,
/// `SIG_UNBLOCK` or `SIG_SETMASK`; `set` is a by-value bitmask built with
/// [`sig_bit`]). Returns the PREVIOUS mask, or -1 for an unknown `how` or a
/// bit naming no supported signal (a SIGKILL bit is dropped: it can never be
/// blocked). A blocked signal stays pending and does not wake a waiting
/// process; unblocking a pending signal delivers it before this call returns
/// to the caller (at its syscall exit).
pub fn sigprocmask(how: u64, set: u64) -> i64 {
    unsafe { raw_syscall(SYS_SIGPROCMASK, how, set, 0) as i64 }
}

/// Index of the CPU the caller runs on right now (0 = boot processor).
pub fn getcpu() -> u64 {
    unsafe { raw_syscall(SYS_GETCPU, 0, 0, 0) }
}

/// Number of CPUs online.
pub fn cpu_count() -> u64 {
    unsafe { raw_syscall(SYS_GETCPU, 1, 0, 0) }
}

/// `input(events, flags)`: copy queued `InputEvent` records. Flags 0 blocks
/// while the ring is empty; `INPUT_NONBLOCK` returns 0 immediately.
pub fn input(events: &mut [InputEvent], flags: u64) -> i64 {
    unsafe {
        raw_syscall(
            SYS_INPUT,
            events.as_mut_ptr() as u64,
            events.len() as u64,
            flags,
        ) as i64
    }
}

/// `fb_info()`: the boot framebuffer description, or None on failure.
pub fn fb_info() -> Option<FbInfo> {
    let mut info = FbInfo {
        addr: 0,
        size: 0,
        stride_px: 0,
        width: 0,
        height: 0,
        rshift: 0,
        gshift: 0,
        bshift: 0,
        bpp: 0,
    };
    let r = unsafe { raw_syscall(SYS_FB_INFO, &mut info as *mut FbInfo as u64, 0, 0) };
    if r == 0 && info.addr != 0 && info.width != 0 && info.height != 0 && info.bpp == 32 {
        Some(info)
    } else {
        None
    }
}

/// `net_config(addr, netmask, gateway)`: configure the kernel IPv4 interface
/// (host-order `ip4` values; all zero = unconfigured). 0 or -1.
pub fn net_config(addr: u32, netmask: u32, gateway: u32) -> i64 {
    unsafe { raw_syscall(SYS_NET_CONFIG, addr as u64, netmask as u64, gateway as u64) as i64 }
}

/// `net_mac(buf)`: copy the active NIC's 6-byte MAC address into `buf`. 0 on
/// success, -1 when there is no NIC (`NET=0`) or the syscall is unavailable.
pub fn net_mac(buf: &mut [u8; 6]) -> i64 {
    unsafe { raw_syscall(SYS_NET_MAC, buf.as_mut_ptr() as u64, 0, 0) as i64 }
}

/// `socket(type)`: a new socket descriptor (`SOCK_STREAM`/`SOCK_DGRAM`,
/// optionally ORed with `O_CLOEXEC`), or -1.
pub fn socket_type(kind: u64) -> i64 {
    unsafe { raw_syscall(SYS_SOCKET, kind, 0, 0) as i64 }
}

/// `socket(SOCK_DGRAM)`: a new UDP socket descriptor, or -1.
pub fn socket() -> i64 {
    socket_type(SOCK_DGRAM)
}

/// `socket(SOCK_STREAM)`: a new closed TCP stream endpoint, or -1.
pub fn socket_stream() -> i64 {
    socket_type(SOCK_STREAM)
}

/// `connect(fd, to)`: active open on a stream socket; blocks until the
/// connection is established (restart semantics on signals), 0 or -1.
pub fn connect(fd: u64, to: &SockAddr) -> i64 {
    unsafe { raw_syscall(SYS_CONNECT, fd, to as *const SockAddr as u64, 0) as i64 }
}

/// `listen(fd, backlog)`: turn a bound stream fd into a listener; 0 or -1.
pub fn listen(fd: u64, backlog: u64) -> i64 {
    unsafe { raw_syscall(SYS_LISTEN, fd, backlog, 0) as i64 }
}

/// `accept(fd, out)`: accept a connection from a listener, blocking while the
/// queue is empty; optionally stores the peer address; returns the new fd >=3
/// or -1.
pub fn accept(fd: u64, out: Option<&mut SockAddr>) -> i64 {
    let ptr = match out {
        Some(a) => a as *mut SockAddr as u64,
        None => 0,
    };
    unsafe { raw_syscall(SYS_ACCEPT, fd, ptr, 0) as i64 }
}

/// `bind(fd, port)`: 0, or -1 (bad fd, port 0, already bound, port in use).
pub fn bind(fd: u64, port: u16) -> i64 {
    unsafe { raw_syscall(SYS_BIND, fd, port as u64, 0) as i64 }
}

/// `getsockname(fd, out)`: store the socket's local address (interface IP and
/// bound/connected port, flags 0) and return 0, or -1 for a bad/non-socket
/// fd or invalid pointer.
pub fn getsockname(fd: u64, out: &mut SockAddr) -> i64 {
    unsafe { raw_syscall(SYS_GETSOCKNAME, fd, out as *mut SockAddr as u64, 0) as i64 }
}

/// `sendto(fd, buf, to)`: bytes sent or -1. An unbound socket gets an
/// ephemeral port.
pub fn sendto(fd: u64, buf: &[u8], to: &SockAddr) -> i64 {
    unsafe {
        raw_syscall4(
            SYS_SENDTO,
            fd,
            buf.as_ptr() as u64,
            buf.len() as u64,
            to as *const SockAddr as u64,
        ) as i64
    }
}

/// `recvfrom(fd, buf, addr)`: blocks for a datagram unless `addr.flags` has
/// `MSG_DONTWAIT` (then -1 when none is queued); fills `addr` with the sender
/// and returns the bytes copied (truncating), or -1.
pub fn recvfrom(fd: u64, buf: &mut [u8], addr: &mut SockAddr) -> i64 {
    unsafe {
        raw_syscall4(
            SYS_RECVFROM,
            fd,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            addr as *mut SockAddr as u64,
        ) as i64
    }
}

/// An IPv4 address in the host order the socket calls use.
pub const fn ip4(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) << 24 | (b as u32) << 16 | (c as u32) << 8 | d as u32
}

/// Parse a decimal number (digits only, no sign), at most `max`.
pub fn parse_num(s: &[u8], max: u64) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &c in s {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
        if v > max {
            return None;
        }
    }
    Some(v)
}

/// Parse dotted-quad IPv4 text (`10.0.2.2`).
pub fn parse_ip4(s: &[u8]) -> Option<u32> {
    let mut ip = 0u32;
    let mut parts = 0;
    for part in s.split(|&c| c == b'.') {
        ip = ip << 8 | parse_num(part, 255)? as u32;
        parts += 1;
    }
    if parts == 4 {
        Some(ip)
    } else {
        None
    }
}

/// Ignore `sig` (`SIG_IGN`).
pub fn sig_ignore(sig: u64) -> i64 {
    sigaction_raw(sig, SIG_IGN, 0)
}

/// Restore the default action of `sig` (`SIG_DFL`).
pub fn sig_default(sig: u64) -> i64 {
    sigaction_raw(sig, SIG_DFL, 0)
}

/// `dup(fd)`: another descriptor (the lowest free) for the same open file.
/// Returns it, or -1.
pub fn dup(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_DUP, fd, 0, 0) as i64 }
}

/// `dup2(old, new)`: make `new` an alias of `old`, closing `new` first. Returns
/// `new`, or -1 for a bad descriptor.
pub fn dup2(old: u64, new: u64) -> i64 {
    unsafe { raw_syscall(SYS_DUP2, old, new, 0) as i64 }
}

/// `pipe()`: returns `(read_fd, write_fd)` with clear `FD_CLOEXEC` flags, or
/// `None`.
pub fn pipe() -> Option<(u64, u64)> {
    pipe_flags(0)
}

/// `pipe(flags)`: like [`pipe`], with `flags` 0 or `O_CLOEXEC` (both ends get
/// the flag: `exec` closes them). Any other bit is a -1, so `None`.
pub fn pipe_flags(flags: u64) -> Option<(u64, u64)> {
    let mut fds = [0u64; 2];
    let r = unsafe { raw_syscall(SYS_PIPE, fds.as_mut_ptr() as u64, flags, 0) as i64 };
    if r < 0 {
        None
    } else {
        Some((fds[0], fds[1]))
    }
}

/// Write all of `buf` to `fd`, looping over partial writes (a pipe takes at
/// most what fits per call). False on an error, e.g. a pipe whose reader is
/// gone.
pub fn write_all(fd: u64, mut buf: &[u8]) -> bool {
    while !buf.is_empty() {
        let n = write(fd, buf);
        if n <= 0 {
            return false;
        }
        buf = &buf[n as usize..];
    }
    true
}

/// `mmap(hint, len, prot)`: anonymous zero-filled memory in the mmap window.
/// `hint` 0 = first fit; otherwise the exact page-aligned, free address.
/// Returns the address or -1. Pages are mapped on first touch (a buffer handed
/// to a syscall must have been touched first).
pub fn mmap_at(hint: u64, len: u64, prot: u64) -> i64 {
    unsafe { raw_syscall(SYS_MMAP, hint, len, prot) as i64 }
}

/// `mmap` anywhere: `mmap_at(0, len, prot)`.
pub fn mmap(len: u64, prot: u64) -> i64 {
    mmap_at(0, len, prot)
}

/// `munmap(addr, len)`; 0 or -1.
pub fn munmap(addr: u64, len: u64) -> i64 {
    unsafe { raw_syscall(SYS_MUNMAP, addr, len, 0) as i64 }
}

/// `fork()`: copy-on-write duplicate of the calling process. Returns the
/// child's pid in the parent, 0 in the child, -1 on failure. The child shares
/// every open descriptor with the parent.
pub fn fork() -> i64 {
    unsafe { raw_syscall(SYS_FORK, 0, 0, 0) as i64 }
}

/// `clone(entry, arg, stack_top)`: create a new thread in the calling
/// process. The thread shares the address space, fd table, signal
/// dispositions, cwd/env/shm handles and process id (`getpid`), starts at
/// `entry` with `rdi = arg` and `rsp = stack_top` (16-byte aligned, below
/// `USER_TOP`) and must never return. Returns the new thread's tid (> 0) or
/// -1.
pub fn clone(entry: u64, arg: u64, stack_top: u64) -> i64 {
    unsafe { raw_syscall(SYS_CLONE, entry, arg, stack_top) as i64 }
}

/// `futex(addr, op, val, timeout_ms)`: raw futex syscall. `op` is
/// `FUTEX_WAIT` or `FUTEX_WAKE`; `FUTEX_WAIT` returns 0 (woken), `-2`
/// (`FUTEX_TIMEOUT`) or -1 (mismatch/bad pointer); `FUTEX_WAKE` returns the
/// number woken. `timeout_ms = 0` waits forever.
pub fn futex(addr: u64, op: u64, val: u64, timeout_ms: u64) -> i64 {
    unsafe { raw_syscall4(SYS_FUTEX, addr, op, val, timeout_ms) as i64 }
}

/// `futex` WAIT: block while the 32-bit word at `addr` equals `val`, up to
/// `timeout_ms` (0 = forever). 0 = woken, -2 = timeout, -1 = mismatch/error.
pub fn futex_wait(addr: u64, val: u64, timeout_ms: u64) -> i64 {
    futex(addr, FUTEX_WAIT, val, timeout_ms)
}

/// `futex` WAKE: wake up to `count` waiters on `addr`; returns the number
/// woken or -1.
pub fn futex_wake(addr: u64, count: u64) -> i64 {
    futex(addr, FUTEX_WAKE, count, 0)
}

/// `set_tls(base)`: set the calling thread's FS base (`IA32_FS_BASE`) to a
/// user address (0 clears it); 0 or -1.
pub fn set_tls(base: u64) -> i64 {
    unsafe { raw_syscall(SYS_SET_TLS, base, 0, 0) as i64 }
}

/// `exit_group(code)`: terminate every thread of the process with exit
/// status `code`. Does not return.
pub fn exit_group(code: u64) -> ! {
    unsafe { raw_syscall(SYS_EXIT_GROUP, code, 0, 0) };
    loop {
        core::hint::spin_loop();
    }
}

/// `mprotect(addr, len, prot)`; 0 or -1.
pub fn mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    unsafe { raw_syscall(SYS_MPROTECT, addr, len, prot) as i64 }
}

/// `getdents(fd, entries)`: fill `entries` with the next directory records of
/// the directory fd (from `open_cstr` on a directory path). Returns the number
/// of entries written (0 at the end of the directory) or -1 (not a directory,
/// empty `entries`). Directory snapshots never contain `.` or `..`.
pub fn getdents(fd: u64, entries: &mut [DirEnt]) -> i64 {
    let r = unsafe {
        raw_syscall(
            SYS_GETDENTS,
            fd,
            entries.as_mut_ptr() as u64,
            core::mem::size_of_val(entries) as u64,
        ) as i64
    };
    if r > 0 {
        r / core::mem::size_of::<DirEnt>() as i64
    } else {
        r
    }
}

/// `stat(path, out)`: size and kind (`KIND_FILE`/`KIND_DIR`) of a path.
/// Returns 0, or -1 for a missing path.
pub fn stat(path: &CStr, out: &mut Stat) -> i64 {
    unsafe { raw_syscall(SYS_STAT, path.as_ptr() as u64, out as *mut Stat as u64, 0) as i64 }
}

/// `statx(path, out)`: extended metadata (size, kind, UTC mtime seconds).
/// Returns 0, or -1 for a missing path or bad pointer.
pub fn statx(path: &CStr, out: &mut Statx) -> i64 {
    unsafe { raw_syscall(SYS_STATX, path.as_ptr() as u64, out as *mut Statx as u64, 0) as i64 }
}

/// `fstatx(fd, out)`: extended metadata of an open descriptor (size, kind,
/// UTC mtime seconds). FAT matches `statx(path)` (committed entry size/mtime),
/// tmpfs reports its live inode, procfs the open snapshot length, devfs and
/// directory fds size 0/mtime 0. Returns 0, or -1 for a bad/read-only pointer,
/// a closed/bad fd, or a non-file/non-directory descriptor.
pub fn fstatx(fd: u64, out: &mut Statx) -> i64 {
    unsafe { raw_syscall(SYS_FSTATX, fd, out as *mut Statx as u64, 0) as i64 }
}

/// `utime(path, unix_secs)`: set a regular file's modify time (2-second FAT
/// granularity, clamped to 1980..2107; tmpfs stores it exactly). Returns 0,
/// or -1 for directories/mounts/devfs/procfs/missing paths.
pub fn utime(path: &CStr, unix_secs: u64) -> i64 {
    unsafe { raw_syscall(SYS_UTIME, path.as_ptr() as u64, unix_secs, 0) as i64 }
}

/// `truncate(path, len)`: change a FAT/tmpfs regular file's size (zero-filled
/// growth, cluster/page-freeing shrink). Returns 0 or -1.
pub fn truncate(path: &CStr, len: u64) -> i64 {
    unsafe { raw_syscall(SYS_TRUNCATE, path.as_ptr() as u64, len, 0) as i64 }
}

/// `ftruncate(fd, len)`: change the size of a writable FAT/tmpfs file fd and
/// commit the new size immediately. Returns 0 or -1.
pub fn ftruncate(fd: u64, len: u64) -> i64 {
    unsafe { raw_syscall(SYS_FTRUNCATE, fd, len, 0) as i64 }
}

/// `fs_info(out)`: root-FAT capacity in bytes. Returns 0, or -1 when no root
/// FAT is mounted or the pointer is bad.
pub fn fs_info(out: &mut FsInfo) -> i64 {
    unsafe { raw_syscall(SYS_FS_INFO, out as *mut FsInfo as u64, 0, 0) as i64 }
}

/// `unlink(path)`: remove a file. Returns 0, or -1 (missing, a directory).
pub fn unlink(path: &CStr) -> i64 {
    unsafe { raw_syscall(SYS_UNLINK, path.as_ptr() as u64, 0, 0) as i64 }
}

/// `mkdir(path)`: create a directory (8.3 name). Returns 0 or -1.
pub fn mkdir(path: &CStr) -> i64 {
    unsafe { raw_syscall(SYS_MKDIR, path.as_ptr() as u64, 0, 0) as i64 }
}

/// `rmdir(path)`: remove an empty directory. Returns 0 or -1.
pub fn rmdir(path: &CStr) -> i64 {
    unsafe { raw_syscall(SYS_RMDIR, path.as_ptr() as u64, 0, 0) as i64 }
}

/// `rename(src, dst, flags)`: FAT file/directory rename or move (same or
/// cross directory); tmpfs renames files. `flags` 0 refuses an existing
/// destination; [`RENAME_REPLACE`] replaces it.
pub fn rename(src: &CStr, dst: &CStr, flags: u64) -> i64 {
    unsafe { raw_syscall(SYS_RENAME, src.as_ptr() as u64, dst.as_ptr() as u64, flags) as i64 }
}

/// `env_set(name, value)`: store `NAME=value` in this process's environment
/// (an EMPTY value deletes the name). 0 or -1 (bad name/value, missing
/// delete, full table, hostile pointer).
pub fn env_set(name: &CStr, value: &CStr) -> i64 {
    unsafe { raw_syscall(SYS_ENV_SET, name.as_ptr() as u64, value.as_ptr() as u64, 0) as i64 }
}

/// `env_get(name, buf)`: copy this process's value for `name` plus its NUL
/// into `buf`; returns the value length without the NUL, or -1 (missing
/// name, too-small buffer, hostile pointer).
pub fn env_get(name: &CStr, buf: &mut [u8]) -> i64 {
    unsafe {
        raw_syscall(
            SYS_ENV_GET,
            name.as_ptr() as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ) as i64
    }
}

/// `env_dump(idx, buf)`: copy the idx-th used entry as `NAME=value` plus NUL
/// (slot order); returns the line length without the NUL, 0 past the last
/// entry, or -1 on bad arguments.
pub fn env_dump(idx: u64, buf: &mut [u8]) -> i64 {
    unsafe { raw_syscall(SYS_ENV_DUMP, idx, buf.as_mut_ptr() as u64, buf.len() as u64) as i64 }
}

/// `sync()`: flush dirty FAT nodes/copies and the AHCI write cache.
pub fn sync() -> i64 {
    unsafe { raw_syscall(SYS_SYNC, 0, 0, 0) as i64 }
}

/// `fsync(fd)`: commit and flush a FAT file's dirty state; 0 for other open
/// descriptors, -1 for a bad/closed fd or a failed flush.
pub fn fsync(fd: u64) -> i64 {
    unsafe { raw_syscall(SYS_FSYNC, fd, 0, 0) as i64 }
}

/// `poweroff()`: sync all filesystem state and power off through ACPI S5.
/// Returns only on failure (-1): sync failed or ACPI S5 is unavailable.
pub fn poweroff() -> i64 {
    unsafe { raw_syscall(SYS_POWEROFF, 0, 0, 0) as i64 }
}

/// `ping(ip, timeout_ms, out_rtt_ms)`: one ICMP echo request. Returns 0 on
/// reply, -1 on timeout/error; the optional out pointer receives RTT ms.
pub fn ping(ip: u32, timeout_ms: u64, out_rtt_ms: Option<&mut u64>) -> i64 {
    let ptr = match out_rtt_ms {
        Some(v) => v as *mut u64 as u64,
        None => 0,
    };
    unsafe { raw_syscall(SYS_PING, ip as u64, timeout_ms, ptr) as i64 }
}

/// `settime(unix_seconds)`: set the CMOS RTC (UTC). Returns 0 or -1.
pub fn settime(unix: u64) -> i64 {
    unsafe { raw_syscall(SYS_SETTIME, unix, 0, 0) as i64 }
}

/// Print `<prog>: <path>: <reason>\n` on stdout (the error format of the
/// file utilities).
pub fn report(prog: &str, path: &CStr, reason: &str) {
    write(STDOUT_FILENO, prog.as_bytes());
    write(STDOUT_FILENO, b": ");
    write(STDOUT_FILENO, path.to_bytes());
    write(STDOUT_FILENO, b": ");
    write(STDOUT_FILENO, reason.as_bytes());
    write(STDOUT_FILENO, b"\n");
}

/// `argv[i]` of a program started as `_start(argc, argv)`.
///
/// # Safety
/// `argv` must be the pointer the kernel passed in `rsi` and `i < argc`.
/// Scans for the NUL by hand with volatile reads: `CStr::from_ptr` would call
/// `strlen`, which the user target does not provide, and a plain loop is
/// turned into a `strlen` call by LLVM's loop-idiom pass.
pub unsafe fn arg<'a>(argv: *const *const c_char, i: usize) -> &'a CStr {
    let p = *argv.add(i) as *const u8;
    let mut n = 0;
    while core::ptr::read_volatile(p.add(n)) != 0 {
        n += 1;
    }
    CStr::from_bytes_with_nul_unchecked(core::slice::from_raw_parts(p, n + 1))
}

/// Allocation-free, `core::fmt`-free line builder: collect pieces, then
/// `flush` them with ONE `write`, so the line cannot interleave with another
/// process's output. Anything beyond 320 bytes is dropped (room for a
/// 255-byte file name, padding and a number).
pub struct Line {
    buf: [u8; 320],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Line {
    pub fn new() -> Line {
        Line {
            buf: [0; 320],
            len: 0,
        }
    }

    pub fn bytes(&mut self, s: &[u8]) -> &mut Line {
        let mut i = 0;
        while i < s.len() && self.len < self.buf.len() {
            self.buf[self.len] = s[i];
            self.len += 1;
            i += 1;
        }
        self
    }

    pub fn str(&mut self, s: &str) -> &mut Line {
        self.bytes(s.as_bytes())
    }

    /// Append `v` in decimal.
    pub fn num(&mut self, mut v: u64) -> &mut Line {
        let mut digits = [0u8; 20];
        let mut n = 0;
        loop {
            digits[n] = b'0' + (v % 10) as u8;
            n += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while n > 0 && self.len < self.buf.len() {
            n -= 1;
            self.buf[self.len] = digits[n];
            self.len += 1;
        }
        self
    }

    /// Append an IPv4 address (host order) as `a.b.c.d`.
    pub fn ip(&mut self, ip: u32) -> &mut Line {
        self.num((ip >> 24) as u64).str(".");
        self.num((ip >> 16 & 0xff) as u64).str(".");
        self.num((ip >> 8 & 0xff) as u64).str(".");
        self.num((ip & 0xff) as u64)
    }

    /// Append `v` in decimal, left-padded with zeros to `width` digits.
    pub fn num_pad(&mut self, v: u64, width: usize) -> &mut Line {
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
        let mut pad = width.saturating_sub(n);
        while pad > 0 && self.len < self.buf.len() {
            self.buf[self.len] = b'0';
            self.len += 1;
            pad -= 1;
        }
        while n > 0 && self.len < self.buf.len() {
            n -= 1;
            self.buf[self.len] = digits[n];
            self.len += 1;
        }
        self
    }

    /// Append a UTC timestamp `YYYY-MM-DD HH:MM` (or `:SS` when `seconds`).
    pub fn utc_datetime(&mut self, unix: u64, seconds: bool) -> &mut Line {
        let (y, mo, d, h, mi, s) = civil_from_epoch(unix);
        self.num_pad(y.max(0) as u64, 4)
            .str("-")
            .num_pad(mo as u64, 2)
            .str("-")
            .num_pad(d as u64, 2)
            .str(" ")
            .num_pad(h as u64, 2)
            .str(":")
            .num_pad(mi as u64, 2);
        if seconds {
            self.str(":").num_pad(s as u64, 2);
        }
        self
    }

    /// Write the collected bytes to stdout (all of them, even through a
    /// pipe that takes them in parts). Returns the length, or -1.
    pub fn flush(&self) -> i64 {
        if write_all(STDOUT_FILENO, &self.buf[..self.len]) {
            self.len as i64
        } else {
            -1
        }
    }
}

/// Render one text line (without its newline) into `out` as valid UTF-8 for
/// the visual column window `[left, left + cols)`: tabs become spaces,
/// zero-width scalars are skipped, control/malformed units render as `?`, and
/// a wide glyph that cannot fit in the last visible column is omitted (never
/// split). `out` is cleared first; trailing spaces are not trimmed here.
pub fn render_text_line(line: &[u8], left: usize, cols: usize, out: &mut alloc::vec::Vec<u8>) {
    out.clear();
    let mut col = 0usize;
    let mut out_col = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        let n = utf8_unit_len(&line[i..]);
        if n == 0 {
            break;
        }
        let unit = &line[i..i + n];
        if unit.len() == 1 && unit[0] == b'\t' {
            let vis_start = col.max(left);
            let vis_end = (col + 4).min(left + cols);
            if vis_start < vis_end {
                let target = vis_start - left;
                while out_col < target {
                    out.push(b' ');
                    out_col += 1;
                }
                let count = vis_end - vis_start;
                let mut k = 0;
                while k < count && out_col < cols {
                    out.push(b' ');
                    out_col += 1;
                    k += 1;
                }
            }
            col += 4;
            i += n;
            if col >= left + cols {
                break;
            }
            continue;
        }
        let w = display_unit_width(unit);
        if w == 0 {
            i += n;
            continue;
        }
        if col + w <= left {
            col += w;
            i += n;
            continue;
        }
        if col >= left + cols {
            break;
        }
        if col < left {
            col += w;
            i += n;
            continue;
        }
        let target = col - left;
        if target + w > cols {
            break;
        }
        while out_col < target {
            out.push(b' ');
            out_col += 1;
        }
        match utf8_decode(unit) {
            Some((cp, m)) if m == unit.len() && !(cp < 0x20 || (0x7F..=0x9F).contains(&cp)) => {
                out.extend_from_slice(unit);
            }
            _ => out.push(b'?'),
        }
        out_col += w;
        col += w;
        i += n;
        if out_col >= cols {
            break;
        }
    }
}

/// Write a string to stdout (all of it); returns its length or -1.
pub fn puts(s: &str) -> i64 {
    if write_all(STDOUT_FILENO, s.as_bytes()) {
        s.len() as i64
    } else {
        -1
    }
}

/// Test-only deterministic crash gate shared by `scripts/p9_crash.py` and
/// `scripts/p14_crash.py`: while a root `SAVE.HOLD` file exists, print
/// `\r\n<marker>\n` on stdout and sleep 1 s so the host can SIGKILL QEMU at
/// that point. A normal system has no `SAVE.HOLD`, so this costs one `stat`.
pub fn hold_mark(marker: &str) {
    let mut st = Stat { size: 0, kind: 0 };
    if stat(c"/SAVE.HOLD", &mut st) == 0 {
        puts("\r\n");
        puts(marker);
        puts("\n");
        sleep_ms(1000);
    }
}

/// Shared panic handler for every program that links `ulib`: report on stderr
/// and exit with status 101 (the Rust convention for a panicking process), so
/// `run` returns instead of hanging. The message is fixed (no formatting, no
/// allocation), so a panic raised by the allocator itself (out of memory)
/// cannot recurse.
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    write(STDERR_FILENO, b"panic\n");
    exit(101)
}
