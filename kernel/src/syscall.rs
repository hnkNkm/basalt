//! `int 0x80` syscall interface for ring-3 processes.
//!
//! ABI v2: rax = syscall number, rdi/rsi/rdx = arguments 1/2/3, return value
//! in rax. Errors are `u64::MAX` (-1); `read` returns 0 at EOF. The syscall
//! stubs save rdx in `CpuRegs`, and the return value is written into the saved
//! register block so the stub's pops deliver it back to user mode.
//!
//! User pointers are never dereferenced directly: the process helpers validate
//! the whole range through the active user page tables (`PRESENT|USER` at every
//! level, plus `WRITABLE` when the kernel is going to write it) before the first byte is copied. A rejected pointer therefore cannot
//! emit a single kernel/physmap byte.

use crate::fd::{self, Io};
use crate::idt::InterruptFrame;
use crate::print;
use crate::process::{self, Wait, WaitAnyResult, WaitResult};
use crate::tty::TtyKind;
use alloc::string::String;
use alloc::vec::Vec;
use common::{
    DirEnt, FsInfo, PollFd, SockAddr, Stat, Statx, Termios, WaitSpec, Winsize, CWD_MAX,
    ENV_NAME_MAX, ENV_VALUE_MAX, F_GETFD, F_GETFL, F_SETFD, F_SETFL, KIND_DIR, KIND_FILE,
    MAX_POLL_FDS, MAX_WAIT_ANY, MSG_DONTWAIT, O_APPEND, O_CLOEXEC, O_CREAT, O_EXCL, O_RDONLY,
    O_RDWR, O_TRUNC, O_WRONLY, RENAME_REPLACE, SIGFRAME_STATUS, SOCK_DGRAM, SOCK_STREAM,
    SPAWN_PGID_NEW_FG, STDIN_FILENO, SYS_ACCEPT, SYS_ALARM, SYS_BIND, SYS_BRK, SYS_CHDIR,
    SYS_CLONE, SYS_CLOSE, SYS_CONNECT, SYS_DUP, SYS_DUP2, SYS_ENV_DUMP, SYS_ENV_GET, SYS_ENV_SET,
    SYS_EXEC, SYS_EXIT, SYS_EXIT_GROUP, SYS_FB_INFO, SYS_FCNTL, SYS_FORK, SYS_FSTATX, SYS_FSYNC,
    SYS_FS_INFO, SYS_FTRUNCATE, SYS_FUTEX, SYS_GETCPU, SYS_GETCWD, SYS_GETDENTS, SYS_GETPGID,
    SYS_GETPID, SYS_GETPPID, SYS_GETRANDOM, SYS_GETSID, SYS_GETSOCKNAME, SYS_INPUT, SYS_IOCTL,
    SYS_KILL, SYS_LISTEN, SYS_LSEEK, SYS_MKDIR, SYS_MMAP, SYS_MPROTECT, SYS_MUNMAP, SYS_NET_CONFIG,
    SYS_NET_MAC, SYS_OPEN, SYS_PING, SYS_PIPE, SYS_POLL, SYS_POWEROFF, SYS_PTY_OPEN, SYS_READ,
    SYS_RECVFROM, SYS_RENAME, SYS_RMDIR, SYS_SENDTO, SYS_SETPGID, SYS_SETSID, SYS_SETTIME,
    SYS_SET_TLS, SYS_SHM_CLOSE, SYS_SHM_MAP, SYS_SHM_OPEN, SYS_SIGACTION, SYS_SIGPROCMASK,
    SYS_SIGRETURN, SYS_SLEEP, SYS_SOCKET, SYS_SPAWN, SYS_STAT, SYS_STATX, SYS_SYNC, SYS_TCGETPGRP,
    SYS_TCSETPGRP, SYS_TIME, SYS_TRUNCATE, SYS_UNLINK, SYS_UPTIME, SYS_UTIME, SYS_WAIT,
    SYS_WAIT_ANY, SYS_WRITE, SYS_YIELD, TCGETS, TCSETS, TIOCGKANA, TIOCGPGRP, TIOCGWINSZ,
    TIOCNOTTY, TIOCSCTTY, TIOCSKANA, TIOCSPGRP, UDP_MAX_PAYLOAD, WAIT_ANY_TIMEOUT,
};
use kcore::path::{self, Cwd};

const SYSCALL_ERR: u64 = u64::MAX;

/// Upper bound for one `write` to stdout/stderr: the whole call runs with
/// IF=0 at serial speed, so a huge console write would stall timers and
/// keyboard for as long. Files and pipes have no per-call cap: a file write
/// is copied and written in 4 KiB chunks and is bounded by the volume (and
/// the 4 GiB FAT file size), a pipe takes one 4 KiB chunk per call anyway.
const MAX_CONSOLE_WRITE_LEN: u64 = 1 << 20;

/// One `read` returns at most this many bytes; user programs loop for more.
const MAX_READ_LEN: u64 = 4096;

/// Longest path accepted by `open`, including the terminating NUL.
const MAX_PATH_LEN: usize = 256;

/// Length of the `int 0x80` encoding (`CD 80`). A restarted syscall rewinds
/// the saved user `rip` by this much so the process re-executes the `int`.
const SYSCALL_INSN_LEN: u64 = 2;

/// What the dispatcher does after a syscall returns.
pub enum Flow {
    /// Resume the calling process at the same frame.
    Resume,
    /// `SYS_EXIT(code)`: terminate the slot and switch to the next process
    /// (or the shell).
    Exit(u64),
    /// Block the caller on the given reason and switch away at syscall exit.
    /// The syscall has already set up the resume state: `Wait::Stdin` and
    /// `Wait::Child` leave `rax` (the syscall number) and rewind `rip` so the
    /// syscall re-runs on wakeup; `Wait::Sleep` has `rax = 0` already and
    /// resumes after the `int`.
    Block(Wait),
    /// `SYS_YIELD`: `rax = 0` is already set; switch to the next Runnable
    /// slot (resume at once when there is none).
    Yield,
}

/// Called from the IDT common handler for vector 0x80. `frame` points at the
/// stub's saved register block on the process kernel stack.
pub fn on_syscall(frame: *mut InterruptFrame) -> Flow {
    // `fork` and `exec` read/rewrite the whole saved frame, so they are
    // handled before a `&mut` into the frame's register block is taken.
    let nr = unsafe { (*frame).regs.rax };
    if nr == SYS_FORK {
        let r = process::fork(frame);
        unsafe { (*frame).regs.rax = r };
        return Flow::Resume;
    }
    if nr == SYS_EXEC {
        return sys_exec(frame);
    }
    // `sigreturn` replaces the whole frame (every register, rip, rsp), so it
    // also runs before the register borrow. A frame it refuses kills the
    // process (nothing was changed).
    if nr == SYS_SIGRETURN {
        return if process::sigreturn(frame) {
            Flow::Resume
        } else {
            Flow::Exit(SIGFRAME_STATUS)
        };
    }
    let regs = unsafe { &mut (*frame).regs };
    match regs.rax {
        SYS_EXIT => return Flow::Exit(regs.rdi),
        SYS_EXIT_GROUP => {
            process::prepare_exit_group(regs.rdi);
            return Flow::Exit(regs.rdi);
        }
        SYS_CLONE => {
            regs.rax = match process::clone_thread(regs.rdi, regs.rsi, regs.rdx) {
                Some(tid) => tid,
                None => SYSCALL_ERR,
            };
        }
        SYS_FUTEX => match process::futex(regs.rdi, regs.rsi, regs.rdx, regs.r10) {
            process::FutexOutcome::Done(v) => regs.rax = v,
            process::FutexOutcome::Block => {
                // Restart semantics: the wait state (key/deadline/result)
                // lives in the slot across the wakeup.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(Wait::Futex);
            }
        },
        SYS_SET_TLS => {
            regs.rax = if process::set_tls(regs.rdi) {
                0
            } else {
                SYSCALL_ERR
            };
        }
        SYS_WRITE => match sys_write(regs.rdi, regs.rsi, regs.rdx) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                // A full pipe: nothing was consumed; re-execute the `int`
                // after a reader drained it (or the last reader closed).
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_READ => match sys_read(regs.rdi, regs.rsi, regs.rdx) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                // SIGTTIN was posted: the read is re-executed after `fg`/
                // SIGCONT (or after the handler), like a blocking read.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                // Restart semantics: nothing was consumed, rax still holds
                // SYS_READ and the args are intact; re-execute the `int`.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_OPEN => regs.rax = sys_open(regs.rdi, regs.rsi),
        SYS_CLOSE => regs.rax = sys_close(regs.rdi),
        SYS_LSEEK => regs.rax = sys_lseek(regs.rdi, regs.rsi, regs.rdx),
        SYS_BRK => regs.rax = sys_brk(regs.rdi),
        SYS_SLEEP => {
            let ms = regs.rdi;
            regs.rax = 0;
            if ms != 0 {
                return Flow::Block(Wait::Sleep {
                    until_tick: sleep_deadline(ms),
                });
            }
        }
        SYS_GETPID => regs.rax = process::current_pid(),
        SYS_GETPPID => regs.rax = process::current_ppid(),
        SYS_SPAWN => match sys_spawn(regs.rdi, regs.rsi, regs.rdx, regs.r10) {
            SpawnOutcome::Pid(pid) => regs.rax = pid,
            SpawnOutcome::Failed => regs.rax = SYSCALL_ERR,
            SpawnOutcome::Restart => {
                // SIGTTOU was posted (A4); re-execute the call, which stops
                // or, once the caller owns the terminal, proceeds.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
        },
        SYS_WAIT => match process::wait_child(regs.rdi, regs.rsi, regs.rdx) {
            WaitResult::NoneYet => regs.rax = 0,
            WaitResult::Reaped(pid) | WaitResult::Reported(pid) => regs.rax = pid,
            WaitResult::Error => regs.rax = SYSCALL_ERR,
            WaitResult::Block(want) => {
                // Restart semantics, as for `read(0)`: re-execute the `int`
                // after a matching child exits.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(Wait::Child(want));
            }
        },
        SYS_GETDENTS => regs.rax = sys_getdents(regs.rdi, regs.rsi, regs.rdx),
        SYS_STAT => regs.rax = sys_stat(regs.rdi, regs.rsi),
        SYS_STATX => regs.rax = sys_statx(regs.rdi, regs.rsi),
        SYS_FSTATX => regs.rax = sys_fstatx(regs.rdi, regs.rsi),
        SYS_TRUNCATE => regs.rax = sys_truncate(regs.rdi, regs.rsi),
        SYS_FTRUNCATE => regs.rax = sys_ftruncate(regs.rdi, regs.rsi),
        SYS_GETRANDOM => regs.rax = sys_getrandom(regs.rdi, regs.rsi),
        SYS_FSYNC => regs.rax = sys_fsync(regs.rdi),
        SYS_GETSOCKNAME => regs.rax = sys_getsockname(regs.rdi, regs.rsi),
        SYS_UTIME => regs.rax = sys_utime(regs.rdi, regs.rsi),
        SYS_FS_INFO => regs.rax = sys_fs_info(regs.rdi),
        SYS_YIELD => {
            regs.rax = 0;
            return Flow::Yield;
        }
        SYS_UPTIME => regs.rax = crate::timer::ticks() * 1000 / crate::timer::HZ,
        SYS_TIME => regs.rax = crate::rtc::unix_time(),
        SYS_FB_INFO => regs.rax = sys_fb_info(regs.rdi),
        SYS_WAIT_ANY => match sys_wait_any(regs.rdi, regs.rsi, regs.rdx) {
            WaitAnySys::Done(v) => regs.rax = v,
            WaitAnySys::Block => {
                // Restart semantics: nothing was consumed; re-execute the
                // syscall after a readiness wake or the deadline.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(Wait::Any);
            }
        },
        SYS_ALARM => regs.rax = process::alarm(regs.rdi),
        SYS_POLL => match sys_poll(regs.rdi, regs.rsi, regs.rdx) {
            PollSys::Done(v) => regs.rax = v,
            PollSys::Block => {
                // Restart semantics: readiness is recomputed on wake and the
                // armed deadline survives the restart.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(Wait::Poll);
            }
        },
        SYS_SHM_OPEN => regs.rax = sys_shm_open(regs.rdi, regs.rsi, regs.rdx),
        SYS_SHM_MAP => {
            regs.rax = match process::shm_map(regs.rdi, regs.rsi) {
                Ok(addr) => addr,
                Err(_) => SYSCALL_ERR,
            };
        }
        SYS_SHM_CLOSE => {
            regs.rax = if process::shm_close(regs.rdi) {
                0
            } else {
                SYSCALL_ERR
            };
        }
        SYS_PTY_OPEN => regs.rax = sys_pty_open(regs.rdi),
        SYS_INPUT => match sys_input(regs.rdi, regs.rsi, regs.rdx) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {}
            SysIo::Block(_) => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(Wait::Input);
            }
        },
        SYS_SETPGID => {
            regs.rax = if process::setpgid(regs.rdi, regs.rsi) {
                0
            } else {
                SYSCALL_ERR
            }
        }
        SYS_GETPGID => {
            regs.rax = process::getpgid(regs.rdi).unwrap_or(SYSCALL_ERR);
        }
        SYS_SETSID => {
            regs.rax = if process::setsid() { 0 } else { SYSCALL_ERR };
        }
        SYS_GETSID => {
            regs.rax = process::getsid(regs.rdi).unwrap_or(SYSCALL_ERR);
        }
        SYS_IOCTL => match sys_ioctl(regs.rdi, regs.rsi, regs.rdx) {
            IoctlResult::Done(v) => regs.rax = v,
            IoctlResult::Restart => {
                // SIGTTOU was posted (A4): restart the TIOCSPGRP call.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
        },
        SYS_TCSETPGRP => match sys_tcsetpgrp(regs.rdi, regs.rsi) {
            TcResult::Ok => regs.rax = 0,
            TcResult::Failed => regs.rax = SYSCALL_ERR,
            TcResult::Restart => {
                // SIGTTOU was posted (A4): restart the syscall.
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
        },
        SYS_TCGETPGRP => regs.rax = sys_tcgetpgrp(regs.rdi),
        SYS_KILL => {
            regs.rax = if process::kill_pid(regs.rdi, regs.rsi) {
                0
            } else {
                SYSCALL_ERR
            }
        }
        SYS_SIGACTION => {
            regs.rax = if process::sigaction(regs.rdi, regs.rsi, regs.rdx) {
                0
            } else {
                SYSCALL_ERR
            }
        }
        SYS_SIGPROCMASK => {
            regs.rax = match process::sigprocmask(regs.rdi, regs.rsi) {
                Some(prev) => prev as u64,
                None => SYSCALL_ERR,
            }
        }
        SYS_GETCPU => {
            regs.rax = match regs.rdi {
                0 => crate::percpu::this_index() as u64,
                1 => crate::smp::online_count() as u64,
                _ => SYSCALL_ERR,
            }
        }
        SYS_NET_CONFIG => regs.rax = sys_net_config(regs.rdi, regs.rsi, regs.rdx),
        SYS_NET_MAC => regs.rax = sys_net_mac(regs.rdi),
        SYS_SOCKET => regs.rax = sys_socket(regs.rdi),
        SYS_BIND => regs.rax = sys_bind(regs.rdi, regs.rsi),
        SYS_SENDTO => regs.rax = sys_sendto(regs.rdi, regs.rsi, regs.rdx, regs.r10),
        SYS_RECVFROM => match sys_recvfrom(regs.rdi, regs.rsi, regs.rdx, regs.r10) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                // Nothing queued: nothing was consumed, so re-execute the
                // `int` once a datagram arrived (or a signal handler ran).
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_CONNECT => match sys_connect(regs.rdi, regs.rsi) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_LISTEN => regs.rax = sys_listen(regs.rdi, regs.rsi),
        SYS_ACCEPT => match sys_accept(regs.rdi, regs.rsi) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_RENAME => regs.rax = sys_rename(regs.rdi, regs.rsi, regs.rdx),
        SYS_SYNC => regs.rax = sys_sync(),
        SYS_POWEROFF => regs.rax = sys_poweroff(),
        SYS_PING => match sys_ping(regs.rdi, regs.rsi, regs.rdx) {
            SysIo::Done(v) => regs.rax = v,
            SysIo::Restart => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Resume;
            }
            SysIo::Block(wait) => {
                unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
                return Flow::Block(wait);
            }
        },
        SYS_SETTIME => {
            regs.rax = if crate::rtc::set_unix_time(regs.rdi) {
                0
            } else {
                SYSCALL_ERR
            }
        }
        SYS_UNLINK => regs.rax = sys_path_op(regs.rdi, PathOp::Unlink),
        SYS_MKDIR => regs.rax = sys_path_op(regs.rdi, PathOp::Mkdir),
        SYS_RMDIR => regs.rax = sys_path_op(regs.rdi, PathOp::Rmdir),
        SYS_CHDIR => regs.rax = sys_chdir(regs.rdi),
        SYS_GETCWD => regs.rax = sys_getcwd(regs.rdi, regs.rsi),
        SYS_DUP => regs.rax = sys_dup(regs.rdi),
        SYS_DUP2 => regs.rax = sys_dup2(regs.rdi, regs.rsi),
        SYS_PIPE => regs.rax = sys_pipe(regs.rdi, regs.rsi),
        SYS_FCNTL => regs.rax = sys_fcntl(regs.rdi, regs.rsi, regs.rdx),
        SYS_MMAP => regs.rax = process::mmap(regs.rdi, regs.rsi, regs.rdx).unwrap_or(SYSCALL_ERR),
        SYS_MUNMAP => {
            regs.rax = match process::munmap(regs.rdi, regs.rsi) {
                Ok(()) => 0,
                Err(_) => SYSCALL_ERR,
            }
        }
        SYS_MPROTECT => {
            regs.rax = match process::mprotect(regs.rdi, regs.rsi, regs.rdx) {
                Ok(()) => 0,
                Err(_) => SYSCALL_ERR,
            }
        }
        SYS_ENV_SET => regs.rax = sys_env_set(regs.rdi, regs.rsi),
        SYS_ENV_GET => regs.rax = sys_env_get(regs.rdi, regs.rsi, regs.rdx),
        SYS_ENV_DUMP => regs.rax = sys_env_dump(regs.rdi, regs.rsi, regs.rdx),
        n => {
            print!("syscall: unknown syscall {}\n", n);
            regs.rax = SYSCALL_ERR;
        }
    }
    Flow::Resume
}

/// Copy a NUL-terminated user path and resolve it against the caller's
/// current directory (`path::resolve_path`): the single entry point through
/// which every path-taking syscall (`open`, `stat`, `spawn`, `exec`,
/// `unlink`, `mkdir`, `rmdir`, `chdir`) reaches the FAT layer. `None` for a
/// bad pointer, a missing NUL, a non-UTF-8 string or a result longer than
/// `CWD_MAX`.
fn user_path(ptr: u64) -> Option<String> {
    let bytes = process::copy_cstr_from_user(ptr, MAX_PATH_LEN).ok()?;
    let s = core::str::from_utf8(&bytes).ok()?;
    path::resolve_path(process::cwd().as_str(), s).ok()
}

/// Copy `argc` user C strings out of the pointer array at `argv_ptr` (the
/// `spawn`/`exec` argument vector). Limits: `argc <= MAX_ARGC`, each string
/// `< MAX_ARG_LEN` bytes plus NUL, `MAX_ARGV_BYTES` of strings in total.
/// `argv_ptr` is ignored when `argc == 0`.
fn copy_argv(argv_ptr: u64, argc: u64) -> Option<Vec<Vec<u8>>> {
    if argc > process::MAX_ARGC as u64 {
        return None;
    }
    let argc = argc as usize;
    let mut args: Vec<Vec<u8>> = Vec::with_capacity(argc);
    if argc > 0 {
        let mut raw = [0u8; process::MAX_ARGC * 8];
        process::copy_from_user(&mut raw[..argc * 8], argv_ptr).ok()?;
        let mut total = 0usize;
        for i in 0..argc {
            let mut word = [0u8; 8];
            word.copy_from_slice(&raw[i * 8..i * 8 + 8]);
            let s = process::copy_cstr_from_user(u64::from_le_bytes(word), process::MAX_ARG_LEN)
                .ok()?;
            total += s.len() + 1;
            if total > process::MAX_ARGV_BYTES {
                return None;
            }
            args.push(s);
        }
    }
    Some(args)
}

/// `tcsetpgrp` outcome (SIGTTOU can restart the call, A4).
enum TcResult {
    Ok,
    Failed,
    Restart,
}

/// True when `fd` is the console stdin (fd 0 with the console stdin object).
fn console_stdin(fd: u64) -> bool {
    fd == STDIN_FILENO
        && process::fds()
            .get(fd)
            .map(|f| f.is_stdin())
            .unwrap_or(false)
}

/// The tty a readable terminal handle (console input or pty slave) refers to,
/// as used by `SYS_IOCTL`.
fn tty_handle(fd: u64) -> Option<TtyKind> {
    process::fds().peek(fd).and_then(|f| f.tty_input_kind())
}

/// The tty an `fd` names for `tcsetpgrp`/`tcgetpgrp`: fd 0 console stdin as
/// before, or any descriptor holding the pty slave open file.
fn tc_tty(fd: u64) -> Option<TtyKind> {
    if console_stdin(fd) {
        return Some(TtyKind::Console);
    }
    match process::fds().peek(fd).and_then(|f| f.tty_input_kind()) {
        Some(k @ TtyKind::Pty(_)) => Some(k),
        _ => None,
    }
}

/// `tcsetpgrp(fd, pgid)`: fd 0 is the console stdin, or `fd` is the pty slave.
/// The group must exist; a caller outside that tty's foreground group gets
/// SIGTTOU and the call restarts unless it blocks/ignores SIGTTOU (POSIX).
fn sys_tcsetpgrp(fd: u64, pgid: u64) -> TcResult {
    let Some(kind) = tc_tty(fd) else {
        return TcResult::Failed;
    };
    // pgid 0 means "no foreground group" to the kernel internals, but a user
    // must not create that state: it would deny the shell its next read.
    if pgid == 0 {
        return TcResult::Failed;
    }
    if !process::tty_access_allowed_for(kind) {
        return TcResult::Restart;
    }
    if process::tty_setpgrp_for(kind, pgid, true) {
        TcResult::Ok
    } else {
        TcResult::Failed
    }
}

/// `tcgetpgrp(fd)`: the foreground group of the tty behind `fd`, or -1 for any
/// other descriptor.
fn sys_tcgetpgrp(fd: u64) -> u64 {
    match tc_tty(fd) {
        Some(kind) => process::tty_getpgrp_for(kind),
        None => SYSCALL_ERR,
    }
}

/// `ioctl` result: a completed call, or a SIGTTOU restart (TIOCSPGRP).
enum IoctlResult {
    Done(u64),
    Restart,
}

fn termios_size() -> u64 {
    core::mem::size_of::<Termios>() as u64
}

fn termios_from_user(ptr: u64) -> Option<Termios> {
    let n = termios_size();
    if process::validate_user_range(ptr, n, false).is_err() {
        return None;
    }
    let mut t = Termios::new();
    // SAFETY: `t` is a live Termios; the byte slice is exactly its size.
    let bytes =
        unsafe { core::slice::from_raw_parts_mut(&mut t as *mut Termios as *mut u8, n as usize) };
    process::copy_from_user(bytes, ptr).ok()?;
    Some(t)
}

fn termios_to_user(ptr: u64, t: &Termios) -> bool {
    if process::validate_user_range(ptr, termios_size(), true).is_err() {
        return false;
    }
    // SAFETY: `t` is a live Termios; the byte slice is exactly its size.
    let bytes = unsafe {
        core::slice::from_raw_parts(t as *const Termios as *const u8, termios_size() as usize)
    };
    process::copy_to_user(ptr, bytes).is_ok()
}

fn winsize_to_user(ptr: u64, w: &Winsize) -> bool {
    let n = core::mem::size_of::<Winsize>() as u64;
    if process::validate_user_range(ptr, n, true).is_err() {
        return false;
    }
    // SAFETY: `w` is a live Winsize; the byte slice is exactly its size.
    let bytes =
        unsafe { core::slice::from_raw_parts(w as *const Winsize as *const u8, n as usize) };
    process::copy_to_user(ptr, bytes).is_ok()
}

fn u64_from_user(ptr: u64) -> Option<u64> {
    if process::validate_user_range(ptr, 8, false).is_err() {
        return None;
    }
    let mut raw = [0u8; 8];
    process::copy_from_user(&mut raw, ptr).ok()?;
    Some(u64::from_le_bytes(raw))
}

fn u64_to_user(ptr: u64, v: u64) -> bool {
    if process::validate_user_range(ptr, 8, true).is_err() {
        return false;
    }
    process::copy_to_user(ptr, &v.to_le_bytes()).is_ok()
}

/// `ioctl(fd, request, arg)`: console tty or pty slave (`tty_handle`).
/// `TCGETS`/`TCSETS` copy one `Termios`; `TIOCGWINSZ` copies one `Winsize`;
/// `TIOCGPGRP`/`TIOCSPGRP` copy one `u64` pgrp; `TIOCSCTTY`/`TIOCNOTTY`
/// attach/detach the controlling terminal of that tty kind;
/// `TIOCGKANA`/`TIOCSKANA` copy one `u64` (0/1) for the global PS/2 kana IME.
/// TCSETS validates
/// the WHOLE block before committing anything. TIOCSPGRP follows `tcsetpgrp`
/// exactly: pgrp 0 and a group with no alive member are -1, and a caller
/// outside the foreground group gets SIGTTOU and restarts unless it
/// blocks/ignores it.
fn sys_ioctl(fd: u64, request: u64, arg: u64) -> IoctlResult {
    let Some(kind) = tty_handle(fd) else {
        return IoctlResult::Done(SYSCALL_ERR);
    };
    match request {
        TCGETS => {
            let t = process::tty_termios_for(kind);
            let v = if termios_to_user(arg, &t) {
                0
            } else {
                SYSCALL_ERR
            };
            IoctlResult::Done(v)
        }
        TCSETS => {
            let Some(t) = termios_from_user(arg) else {
                return IoctlResult::Done(SYSCALL_ERR);
            };
            if kcore::tty::validate(&t).is_err() {
                return IoctlResult::Done(SYSCALL_ERR);
            }
            process::tty_set_termios_for(kind, t);
            IoctlResult::Done(0)
        }
        TIOCSCTTY => IoctlResult::Done(if process::tty_setsid_owner_for(kind) {
            0
        } else {
            SYSCALL_ERR
        }),
        TIOCNOTTY => IoctlResult::Done(if process::tty_relinquish_for(kind) {
            0
        } else {
            SYSCALL_ERR
        }),
        TIOCGWINSZ => {
            // The console reports its framebuffer grid (absent on a serial-only
            // boot -> -1); the pty reports its own 80x24 default grid.
            let Some(ws) = process::tty_winsize_for(kind) else {
                return IoctlResult::Done(SYSCALL_ERR);
            };
            let v = if winsize_to_user(arg, &ws) {
                0
            } else {
                SYSCALL_ERR
            };
            IoctlResult::Done(v)
        }
        TIOCGKANA => {
            let v = if u64_to_user(arg, crate::keyboard::kana_mode() as u64) {
                0
            } else {
                SYSCALL_ERR
            };
            IoctlResult::Done(v)
        }
        TIOCSKANA => {
            let Some(v) = u64_from_user(arg) else {
                return IoctlResult::Done(SYSCALL_ERR);
            };
            if v > 1 {
                return IoctlResult::Done(SYSCALL_ERR);
            }
            crate::keyboard::set_kana_mode(v == 1);
            IoctlResult::Done(0)
        }
        TIOCGPGRP => {
            let pgid = process::tty_getpgrp_for(kind);
            let v = if u64_to_user(arg, pgid) {
                0
            } else {
                SYSCALL_ERR
            };
            IoctlResult::Done(v)
        }
        TIOCSPGRP => {
            let Some(pgid) = u64_from_user(arg) else {
                return IoctlResult::Done(SYSCALL_ERR);
            };
            // pgid 0 means "no foreground group" internally; a user must not
            // create that state (the shell would lose its next input read).
            if pgid == 0 {
                return IoctlResult::Done(SYSCALL_ERR);
            }
            if !process::tty_access_allowed_for(kind) {
                return IoctlResult::Restart;
            }
            if process::tty_setpgrp_for(kind, pgid, true) {
                IoctlResult::Done(0)
            } else {
                IoctlResult::Done(SYSCALL_ERR)
            }
        }
        _ => IoctlResult::Done(SYSCALL_ERR),
    }
}

/// Outcome of `sys_spawn` (the FG case can restart on SIGTTOU, A4).
enum SpawnOutcome {
    Pid(u64),
    Failed,
    Restart,
}

/// `spawn(path, argv, argc, pgid_flags)`: copy the path and argv out of the
/// caller (every pointer validated by the `copy_*_from_user` helpers) and start
/// the child in the group `r10` requests. Limits: see `copy_argv`. Any failure
/// returns -1 and consumes no slot. The child inherits the caller's current
/// directory. `SPAWN_PGID_NEW_FG` from a caller outside the current
/// foreground group posts SIGTTOU to its group and restarts before anything
/// is created (A4).
fn sys_spawn(path_ptr: u64, argv_ptr: u64, argc: u64, pgid: u64) -> SpawnOutcome {
    // The only flag-like r10 value is the foreground sentinel; every other
    // value is either 0, the new-group sentinel, or a group to join (validated
    // by `process::spawn`). Sentinels are far above every pid, so a real
    // group can never be confused with one (A6).
    if pgid == SPAWN_PGID_NEW_FG {
        let Some(kind) = process::current_ctty_tty() else {
            return SpawnOutcome::Failed;
        };
        if !process::tty_access_allowed_for(kind) {
            return SpawnOutcome::Restart;
        }
    }
    if argc > process::MAX_ARGC as u64 {
        return SpawnOutcome::Failed;
    }
    let Some(path) = user_path(path_ptr) else {
        return SpawnOutcome::Failed;
    };
    let Some(args) = copy_argv(argv_ptr, argc) else {
        return SpawnOutcome::Failed;
    };
    let refs: Vec<&[u8]> = args.iter().map(|a| a.as_slice()).collect();
    match process::spawn(&path, &refs, pgid) {
        Some(pid) => SpawnOutcome::Pid(pid),
        None => SpawnOutcome::Failed,
    }
}

/// `exec(path, argv, argc)`: same argument handling and limits as `spawn`;
/// `process::exec` replaces the image or fails with the caller untouched. On
/// success the frame was rewritten for the new image (rax = 0, unused: exec
/// does not return) and every close-on-exec descriptor is closed NOW, after
/// the new image is committed (a failed exec closes nothing); on failure
/// rax = -1.
fn sys_exec(frame: *mut InterruptFrame) -> Flow {
    let (path_ptr, argv_ptr, argc) = unsafe {
        let r = &(*frame).regs;
        (r.rdi, r.rsi, r.rdx)
    };
    let Some(path) = user_path(path_ptr) else {
        unsafe { (*frame).regs.rax = SYSCALL_ERR };
        return Flow::Resume;
    };
    let Some(args) = copy_argv(argv_ptr, argc) else {
        unsafe { (*frame).regs.rax = SYSCALL_ERR };
        return Flow::Resume;
    };
    let refs: Vec<&[u8]> = args.iter().map(|a| a.as_slice()).collect();
    match process::exec(frame, &path, &refs) {
        process::ExecOutcome::Done => {
            // Syscall context with no fd-table borrow live; the last-reference
            // drops may commit a FAT file or wake pipe peers (invariant 12).
            process::close_on_exec();
            process::close_shm_on_exec();
            Flow::Resume
        }
        process::ExecOutcome::Failed => {
            unsafe { (*frame).regs.rax = SYSCALL_ERR };
            Flow::Resume
        }
        process::ExecOutcome::Wait => {
            // Siblings were asked to terminate; re-execute `exec` once this
            // thread is the only live thread.
            unsafe { (*frame).rip -= SYSCALL_INSN_LEN };
            Flow::Block(Wait::Exec)
        }
    }
}

/// `chdir(path)`: resolve against the current directory, require an existing
/// directory and store the normalized absolute path (as typed, not
/// re-cased). -1 otherwise.
fn sys_chdir(ptr: u64) -> u64 {
    let Some(path) = user_path(ptr) else {
        return SYSCALL_ERR;
    };
    match crate::vfs::lookup(&path) {
        Some((_, true)) => {}
        _ => return SYSCALL_ERR,
    }
    match Cwd::new(&path) {
        Some(cwd) => {
            process::set_cwd(cwd);
            0
        }
        None => SYSCALL_ERR,
    }
}

/// `getcwd(buf, len)`: write the absolute current directory plus a NUL and
/// return its length without the NUL. -1 when `len` cannot hold it, or when
/// `buf` is not writable user memory (`copy_to_user` checks every page for
/// WRITABLE, so read-only text/rodata is refused).
fn sys_getcwd(ptr: u64, len: u64) -> u64 {
    let cwd = process::cwd();
    let s = cwd.as_str().as_bytes();
    if (s.len() as u64) >= len {
        return SYSCALL_ERR;
    }
    let mut out = [0u8; CWD_MAX + 1];
    out[..s.len()].copy_from_slice(s);
    match process::copy_to_user(ptr, &out[..s.len() + 1]) {
        Ok(()) => s.len() as u64,
        Err(_) => SYSCALL_ERR,
    }
}

/// `ping(ip, timeout_ms, out_rtt_ms)`: validate the output pointer before
/// sending, then issue one ICMP echo request through the net pending table.
/// Blocking returns `Wait::Ping` with the stored deadline; the syscall is
/// re-executed on wake so it can consume the reply/timeout without resending.
fn sys_ping(ip: u64, timeout_ms: u64, out_ptr: u64) -> SysIo {
    if ip > u32::MAX as u64 {
        return SysIo::Done(SYSCALL_ERR);
    }
    if out_ptr != 0 && process::validate_user_range(out_ptr, 8, true).is_err() {
        crate::net::ping_abort(process::current_pid());
        return SysIo::Done(SYSCALL_ERR);
    }
    let ms = if timeout_ms == 0 {
        1000
    } else {
        timeout_ms.min(10_000)
    };
    match crate::net::ping(ip as u32, ms, process::current_pid()) {
        crate::net::PingOutcome::Reply(rtt) => {
            if out_ptr != 0 && process::copy_to_user(out_ptr, &rtt.to_le_bytes()).is_err() {
                return SysIo::Done(SYSCALL_ERR);
            }
            SysIo::Done(0)
        }
        crate::net::PingOutcome::Pending(until_tick) => SysIo::Block(Wait::Ping { until_tick }),
        crate::net::PingOutcome::Timeout | crate::net::PingOutcome::Failed => {
            SysIo::Done(SYSCALL_ERR)
        }
    }
}

/// Timer tick at which a `sleep(ms)` ends: the duration rounded up to whole
/// ticks (so at least one tick for any `ms > 0`), saturating.
fn sleep_deadline(ms: u64) -> u64 {
    let ticks = ms.saturating_mul(crate::timer::HZ).div_ceil(1000);
    crate::timer::ticks().saturating_add(ticks)
}

/// Outcome of a `read`/`write`: a result for `rax`, or block the caller (the
/// dispatcher rewinds `rip` so the syscall is re-executed on wake-up).
enum SysIo {
    Done(u64),
    /// Restart the syscall at once (rewind `rip`, keep `rax`): console
    /// SIGTTIN/SIGTTOU was posted, and the tail `deliver_signals` stops the
    /// caller or runs its handler; a later SIGCONT re-executes the call.
    Restart,
    Block(Wait),
}

/// `write(fd, buf, len)`: stdout/stderr, writable FAT descriptors (the data
/// lands in the descriptor's buffer; the disk is written when the last
/// reference closes), pipe write ends and pty ends. A file or console range
/// is validated in full first, then copied in 4 KiB chunks through the
/// physmap and handed to the fd layer; when a later chunk fails after some
/// were written, the call returns the bytes written so far (the descriptor's
/// position already moved past them), and -1 only when nothing was written.
/// A pipe/pty write takes ONE chunk of at most 4096 bytes per call and
/// returns that (possibly partial) count; it blocks only when nothing fits,
/// so callers loop (`ulib::write_all`).
fn sys_write(fd: u64, ptr: u64, len: u64) -> SysIo {
    let Ok(file) = process::fds().get(fd) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    if len == 0 {
        // Nothing to copy; still reject a descriptor that cannot be written.
        return SysIo::Done(match file.write(&[]) {
            Ok(_) => 0,
            Err(_) => SYSCALL_ERR,
        });
    }
    if file.is_console() && len > MAX_CONSOLE_WRITE_LEN {
        return SysIo::Done(SYSCALL_ERR);
    }
    let mut buf = [0u8; MAX_READ_LEN as usize];
    if file.is_stream_write() {
        let chunk = core::cmp::min(len, buf.len() as u64) as usize;
        if process::validate_user_range(ptr, chunk as u64, false).is_err()
            || process::copy_from_user(&mut buf[..chunk], ptr).is_err()
        {
            return SysIo::Done(SYSCALL_ERR);
        }
        return match file.write(&buf[..chunk]) {
            Ok(Io::Done(n)) => SysIo::Done(n as u64),
            Ok(Io::Block(wait)) => SysIo::Block(wait),
            Err(_) => SysIo::Done(SYSCALL_ERR),
        };
    }
    if process::validate_user_range(ptr, len, false).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    let mut done = 0u64;
    while done < len {
        let chunk = core::cmp::min(len - done, buf.len() as u64) as usize;
        let wrote = match process::copy_from_user(&mut buf[..chunk], ptr + done) {
            Ok(()) => match file.write(&buf[..chunk]) {
                Ok(Io::Done(n)) if n > 0 => n as u64,
                _ => 0,
            },
            Err(_) => 0,
        };
        if wrote == 0 {
            // Report what already landed: a retry of the whole call would
            // duplicate it.
            return SysIo::Done(if done > 0 { done } else { SYSCALL_ERR });
        }
        done += wrote;
    }
    SysIo::Done(done)
}

/// Outcome of `SYS_WAIT_ANY`.
enum WaitAnySys {
    Done(u64),
    Block,
}

/// `wait_any(entries, count, timeout_ms)`: copy `count` `WaitSpec` records and
/// hand them to the scheduler. Nothing is consumed; the ready index is
/// returned, `WAIT_ANY_TIMEOUT` on timeout, -1 on bad arguments, and the
/// caller blocks as `Wait::Any` (re-executed on wake).
fn sys_wait_any(ptr: u64, count: u64, timeout_ms: u64) -> WaitAnySys {
    if count == 0 || count > MAX_WAIT_ANY as u64 {
        return WaitAnySys::Done(SYSCALL_ERR);
    }
    let n = count as usize;
    let mut raw = [0u8; MAX_WAIT_ANY * 16];
    if process::copy_from_user(&mut raw[..n * 16], ptr).is_err() {
        return WaitAnySys::Done(SYSCALL_ERR);
    }
    let mut specs = [WaitSpec { kind: 0, id: 0 }; MAX_WAIT_ANY];
    for (i, s) in specs.iter_mut().take(n).enumerate() {
        let o = i * 16;
        s.kind = le_u64(&raw[o..o + 8]);
        s.id = le_u64(&raw[o + 8..o + 16]);
    }
    match process::wait_any(&specs[..n], timeout_ms) {
        WaitAnyResult::Ready(i) => WaitAnySys::Done(i),
        WaitAnyResult::Timeout => WaitAnySys::Done(WAIT_ANY_TIMEOUT as u64),
        WaitAnyResult::Error => WaitAnySys::Done(SYSCALL_ERR),
        WaitAnyResult::Block => WaitAnySys::Block,
    }
}

fn le_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

/// Outcome of `SYS_POLL`.
enum PollSys {
    Done(u64),
    Block,
}

/// Copy `entries`' `revents` back into the user `PollFd` array (`raw` holds
/// the bytes read at entry; only the 2-byte `revents` field changes).
fn poll_write_back(
    ptr: u64,
    raw: &mut [u8; MAX_POLL_FDS * 8],
    entries: &[PollFd],
) -> Result<(), &'static str> {
    for (i, e) in entries.iter().enumerate() {
        let o = i * 8 + 6;
        raw[o..o + 2].copy_from_slice(&e.revents.to_le_bytes());
    }
    process::copy_to_user(ptr, &raw[..entries.len() * 8])
}

/// `poll(fds, nfds, timeout_ms)`: validate the whole `PollFd` array
/// (read/write), copy it in, compute readiness or arm `Wait::Poll`, and write
/// `revents` back on return (including all-zero revents on timeout).
fn sys_poll(fds_ptr: u64, nfds: u64, timeout_ms: u64) -> PollSys {
    if nfds > MAX_POLL_FDS as u64 {
        process::poll_abort();
        return PollSys::Done(SYSCALL_ERR);
    }
    let n = nfds as usize;
    let bytes = n * core::mem::size_of::<PollFd>();
    if n > 0 && process::validate_user_range(fds_ptr, bytes as u64, true).is_err() {
        process::poll_abort();
        return PollSys::Done(SYSCALL_ERR);
    }
    let mut raw = [0u8; MAX_POLL_FDS * 8];
    if n > 0 && process::copy_from_user(&mut raw[..bytes], fds_ptr).is_err() {
        process::poll_abort();
        return PollSys::Done(SYSCALL_ERR);
    }
    let mut entries = [PollFd::default(); MAX_POLL_FDS];
    for (i, e) in entries.iter_mut().take(n).enumerate() {
        let o = i * 8;
        e.fd = i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]);
        e.events = i16::from_le_bytes([raw[o + 4], raw[o + 5]]);
        e.revents = i16::from_le_bytes([raw[o + 6], raw[o + 7]]);
    }
    match process::poll(&mut entries[..n], timeout_ms) {
        process::PollResult::Error => PollSys::Done(SYSCALL_ERR),
        process::PollResult::Block => PollSys::Block,
        process::PollResult::Ready(count) => {
            if n > 0 && poll_write_back(fds_ptr, &mut raw, &entries[..n]).is_err() {
                return PollSys::Done(SYSCALL_ERR);
            }
            PollSys::Done(count as u64)
        }
        process::PollResult::Timeout => {
            if n > 0 && poll_write_back(fds_ptr, &mut raw, &entries[..n]).is_err() {
                return PollSys::Done(SYSCALL_ERR);
            }
            PollSys::Done(0)
        }
    }
}

/// `shm_open(name, size, flags)`: copy the NUL-terminated UTF-8 name (1..=31
/// bytes) into a fixed buffer with no heap allocation, then create/open the
/// object in the caller's handle table.
fn sys_shm_open(name_ptr: u64, size: u64, flags: u64) -> u64 {
    let mut name = [0u8; 32];
    let Ok(len) = process::copy_cstr_from_user_into(name_ptr, &mut name) else {
        return SYSCALL_ERR;
    };
    if len == 0 || core::str::from_utf8(&name[..len]).is_err() {
        return SYSCALL_ERR;
    }
    match process::shm_open(&name[..len], size, flags) {
        Some(id) => id,
        None => SYSCALL_ERR,
    }
}

/// `pty_open(out)`: validate the 16-byte writable output first, claim the
/// single pair, install master/slave fds and copy them out. Every failure
/// releases the pair (dropping both ends) and leaves the fd table unchanged.
fn sys_pty_open(ptr: u64) -> u64 {
    if process::validate_user_range(ptr, 16, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some(idx) = crate::pty::allocate() else {
        return SYSCALL_ERR;
    };
    let master = fd::new_pty_master(idx);
    let slave = fd::new_pty_slave(idx);
    let installed = process::fds().install_pair(master, slave, false);
    let (mfd, sfd) = match installed {
        Ok(p) => p,
        Err((m, s)) => {
            drop(m);
            drop(s);
            return SYSCALL_ERR;
        }
    };
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&mfd.to_le_bytes());
    out[8..].copy_from_slice(&sfd.to_le_bytes());
    if process::copy_to_user(ptr, &out).is_err() {
        for n in [mfd, sfd] {
            let taken = process::fds().take(n);
            if let Ok(f) = taken {
                let _ = fd::release(f);
            }
        }
        return SYSCALL_ERR;
    }
    0
}

/// `input(out, max_events, flags)`: copy queued `InputEvent` records. Flags 0
/// blocks while empty; `INPUT_NONBLOCK` returns 0. The caller restarts with
/// `Wait::Input` after an event arrives.
fn sys_input(ptr: u64, cap: u64, flags: u64) -> SysIo {
    if flags & !common::INPUT_NONBLOCK != 0 {
        return SysIo::Done(SYSCALL_ERR);
    }
    let cap = core::cmp::min(cap, 64) as usize;
    if cap == 0 {
        return SysIo::Done(0);
    }
    let bytes = cap * core::mem::size_of::<common::InputEvent>();
    if process::validate_user_range(ptr, bytes as u64, true).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    let mut events = [common::InputEvent {
        kind: 0,
        code: 0,
        value: 0,
        aux: 0,
    }; 64];
    let n = crate::input::read(&mut events[..cap]);
    if n > 0 {
        let raw = unsafe {
            core::slice::from_raw_parts(
                events.as_ptr() as *const u8,
                n * core::mem::size_of::<common::InputEvent>(),
            )
        };
        if process::copy_to_user(ptr, raw).is_err() {
            return SysIo::Done(SYSCALL_ERR);
        }
        return SysIo::Done(n as u64);
    }
    if flags & common::INPUT_NONBLOCK != 0 {
        SysIo::Done(0)
    } else {
        SysIo::Block(Wait::Input)
    }
}

/// `read(fd, buf, len)`: console stdin/`/dev/tty` and the pty slave return a
/// line (or a full buffer) once one is queued; with no complete line they
/// block and consume nothing (the pty slave runs its own tty discipline). FAT
/// descriptors return file bytes and 0 at EOF. A pipe returns what is
/// queued, blocks while it is empty and has writers, and returns 0 once
/// empty with no writer left; the pty master drains slave output and returns
/// 0 at EOF. Requests are capped at 4096 bytes per call (documented in the
/// README); the user loops for more.
fn sys_read(fd: u64, ptr: u64, len: u64) -> SysIo {
    // The descriptor is checked BEFORE the length: a zero-length read on a
    // closed or bad fd is -1 (as a zero-length `write` is), not a silent 0.
    let Ok(file) = process::fds().get(fd) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    let len = core::cmp::min(len, MAX_READ_LEN);
    if len == 0 {
        return SysIo::Done(0);
    }
    // The tty line discipline: only the foreground group may read the console
    // stdin or the pty slave. A background reader gets SIGTTIN to its group
    // and restarts; with SIGTTIN blocked/ignored, or with no foreground group,
    // it is -1 (A2).
    if let Some(kind) = file.tty_input_kind() {
        match process::stdin_gate_for(kind) {
            process::StdinGate::Allow => {}
            process::StdinGate::Deny => return SysIo::Done(SYSCALL_ERR),
            process::StdinGate::Restart => return SysIo::Restart,
        }
    }
    if process::validate_user_range(ptr, len, true).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }

    let mut buf = [0u8; MAX_READ_LEN as usize];
    let dst = &mut buf[..len as usize];
    let n = match file.read(dst) {
        Ok(Io::Done(n)) => n,
        Ok(Io::Block(wait)) => return SysIo::Block(wait),
        Err(_) => return SysIo::Done(SYSCALL_ERR),
    };
    if n == 0 {
        return SysIo::Done(0); // EOF
    }
    if process::copy_to_user(ptr, &dst[..n]).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    SysIo::Done(n as u64)
}

/// `open(path, flags)`: copy a NUL-terminated path (max 256 bytes) and open a
/// read-only streaming FAT file or a directory snapshot for `getdents`
/// (`O_RDONLY` alone), a writable file (`O_WRONLY` plus any of `O_CREAT`,
/// `O_TRUNC`, `O_APPEND`, `O_EXCL`) or a read-write one (`O_RDWR` with the
/// same bits). Exactly one of the three access modes is required; every other
/// bit pattern is rejected (`O_RDONLY` stays strict: no create/truncate/
/// append/excl bits). `O_EXCL` requires `O_CREAT`; without it the call is -1.
/// `O_CLOEXEC` is accepted with any of them and sets the new descriptor's
/// flag.
fn sys_open(ptr: u64, flags: u64) -> u64 {
    const WRITE_BITS: u64 = O_CREAT | O_TRUNC | O_APPEND | O_EXCL;
    let cloexec = flags & O_CLOEXEC != 0;
    let flags = flags & !O_CLOEXEC;
    if flags & O_EXCL != 0 && flags & O_CREAT == 0 {
        return SYSCALL_ERR;
    }
    let mode = match flags & (O_RDONLY | O_WRONLY) {
        O_RDONLY if flags == O_RDONLY => crate::vfs::OpenMode::Read,
        O_WRONLY if flags & !(O_WRONLY | WRITE_BITS) == 0 => crate::vfs::OpenMode::Write {
            create: flags & O_CREAT != 0,
            trunc: flags & O_TRUNC != 0,
            append: flags & O_APPEND != 0,
            excl: flags & O_EXCL != 0,
        },
        O_RDWR if flags & !(O_RDWR | WRITE_BITS) == 0 => crate::vfs::OpenMode::ReadWrite {
            create: flags & O_CREAT != 0,
            trunc: flags & O_TRUNC != 0,
            append: flags & O_APPEND != 0,
            excl: flags & O_EXCL != 0,
        },
        _ => return SYSCALL_ERR,
    };
    let Some(path) = user_path(ptr) else {
        return SYSCALL_ERR;
    };
    let path = path.as_str();
    match process::fds().open_file(path, mode, cloexec) {
        Ok(fd) => fd,
        Err(_) => SYSCALL_ERR,
    }
}

/// Which directory mutation `sys_path_op` runs.
enum PathOp {
    Unlink,
    Mkdir,
    Rmdir,
}

/// `unlink`/`mkdir`/`rmdir(path)`: copy the path, run the VFS operation, 0 on
/// success and -1 on any failure (bad pointer, missing path, a name that is
/// neither a valid 8.3 nor a valid long file name, directory not empty, a
/// mount point, an I/O error).
fn sys_path_op(ptr: u64, op: PathOp) -> u64 {
    let Some(path) = user_path(ptr) else {
        return SYSCALL_ERR;
    };
    let path = path.as_str();
    let r = match op {
        PathOp::Unlink => crate::vfs::unlink(path),
        PathOp::Mkdir => crate::vfs::mkdir(path),
        PathOp::Rmdir => crate::vfs::rmdir(path),
    };
    match r {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `rename(src, dst, flags)`: both path pointers are copied and normalized
/// before any filesystem work. Only `RENAME_REPLACE` is known; any other flag
/// or a bad pointer is -1.
fn sys_rename(src: u64, dst: u64, flags: u64) -> u64 {
    if flags & !RENAME_REPLACE != 0 {
        return SYSCALL_ERR;
    }
    let Some(src) = user_path(src) else {
        return SYSCALL_ERR;
    };
    let Some(dst) = user_path(dst) else {
        return SYSCALL_ERR;
    };
    match crate::vfs::rename(src.as_str(), dst.as_str(), flags & RENAME_REPLACE != 0) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `sync()`: flush live FAT nodes, the FAT copies and the AHCI write cache.
fn sys_sync() -> u64 {
    match crate::vfs::sync() {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// Shared by `SYS_SYNC`-style callers and both poweroff entry points: flush
/// every filesystem before asking firmware to cut power. Runs in syscall or
/// kernel-shell context under the BKL; never from an IRQ or a live fd borrow.
pub fn sync_and_poweroff() -> Result<(), &'static str> {
    crate::vfs::sync().map_err(|_| "sync failed")?;
    crate::acpi::poweroff()
}

/// `poweroff()`: sync all filesystem state, then ACPI S5. -1 on sync failure
/// (no poweroff attempted) or when ACPI S5 is unavailable/does not cut power.
fn sys_poweroff() -> u64 {
    match sync_and_poweroff() {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `close(fd)`; closing 0/1/2 is allowed and later operations fail. The slot's
/// reference is removed first and released with no table borrow live: when it
/// was the last one, a writable file is flushed (an error is -1) and a pipe
/// end closes (waking the other side).
fn sys_close(fd: u64) -> u64 {
    let taken = process::fds().take(fd);
    match taken {
        Ok(f) => match fd::release(f) {
            Ok(()) => 0,
            Err(_) => SYSCALL_ERR,
        },
        Err(_) => SYSCALL_ERR,
    }
}

/// `dup(oldfd)`: the lowest free descriptor for the same open file.
fn sys_dup(old: u64) -> u64 {
    match process::fds().dup(old) {
        Ok(fd) => fd,
        Err(_) => SYSCALL_ERR,
    }
}

/// `dup2(oldfd, newfd)`: `newfd` is closed first (its reference released after
/// the table borrow ends: it may flush a file or close a pipe end);
/// `oldfd == newfd` is a no-op returning `newfd`; a bad fd is -1.
fn sys_dup2(old: u64, new: u64) -> u64 {
    let r = process::fds().dup2(old, new);
    match r {
        Ok((fd, displaced)) => {
            if let Some(d) = displaced {
                let _ = fd::release(d); // nobody left to tell about a flush error
            }
            fd
        }
        Err(_) => SYSCALL_ERR,
    }
}

/// `fcntl(fd, cmd, arg)`: descriptor flags (`F_GETFD`/`F_SETFD`) and
/// open-file status flags (`F_GETFL`/`F_SETFL`). `F_GETFL` returns the access
/// mode plus `O_APPEND`; `F_SETFL` accepts only 0 or `O_APPEND`. An unknown
/// command, an unknown flag bit or a bad descriptor is -1 and changes nothing.
fn sys_fcntl(fd: u64, cmd: u64, arg: u64) -> u64 {
    match cmd {
        F_GETFD => process::fds().get_flags(fd).unwrap_or(SYSCALL_ERR),
        F_SETFD => match process::fds().set_flags(fd, arg) {
            Ok(()) => 0,
            Err(_) => SYSCALL_ERR,
        },
        F_GETFL => {
            let Ok(file) = process::fds().get(fd) else {
                return SYSCALL_ERR;
            };
            file.getfl().unwrap_or(SYSCALL_ERR)
        }
        F_SETFL => {
            let Ok(file) = process::fds().get(fd) else {
                return SYSCALL_ERR;
            };
            match file.setfl(arg) {
                Ok(()) => 0,
                Err(_) => SYSCALL_ERR,
            }
        }
        _ => SYSCALL_ERR,
    }
}

/// `pipe(fds, flags)`: create a pipe and store its read and write descriptors
/// (two u64) at the user pointer. The pointer is validated before anything is
/// created; two free descriptors are needed. `flags` is 0 or `O_CLOEXEC`
/// (both ends flagged); any other bit is rejected before anything exists.
fn sys_pipe(ptr: u64, flags: u64) -> u64 {
    let cloexec = flags & O_CLOEXEC != 0;
    if flags & !O_CLOEXEC != 0 || process::validate_user_range(ptr, 16, true).is_err() {
        return SYSCALL_ERR;
    }
    let Ok((r, w)) = fd::new_pipe() else {
        return SYSCALL_ERR;
    };
    let installed = process::fds().install_pipe(r, w, cloexec);
    let (rfd, wfd) = match installed {
        Ok(p) => p,
        Err(ends) => {
            drop(ends); // outside the table borrow
            return SYSCALL_ERR;
        }
    };
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&rfd.to_le_bytes());
    out[8..].copy_from_slice(&wfd.to_le_bytes());
    if process::copy_to_user(ptr, &out).is_err() {
        for n in [rfd, wfd] {
            let taken = process::fds().take(n);
            if let Ok(f) = taken {
                let _ = fd::release(f);
            }
        }
        return SYSCALL_ERR;
    }
    0
}

/// `net_config(addr, netmask, gateway)`: replace the IPv4 interface config
/// (used by user-space DHCP); scalar arguments only, invalid values leave the
/// previous configuration untouched and return -1.
fn sys_net_config(addr: u64, netmask: u64, gateway: u64) -> u64 {
    if addr > u32::MAX as u64 || netmask > u32::MAX as u64 || gateway > u32::MAX as u64 {
        return SYSCALL_ERR;
    }
    if crate::net::configure(addr as u32, netmask as u32, gateway as u32) {
        0
    } else {
        SYSCALL_ERR
    }
}

/// `net_mac(buf)`: copy the active NIC's 6-byte MAC into a writable user
/// buffer. The pointer is validated before any copy; no NIC (`NET=0`) or a
/// bad/read-only pointer is -1.
fn sys_net_mac(ptr: u64) -> u64 {
    if process::validate_user_range(ptr, 6, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some(mac) = crate::net::mac() else {
        return SYSCALL_ERR;
    };
    match process::copy_to_user(ptr, &mac) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `socket(type)`: a new TCP (`SOCK_STREAM`) or UDP (`SOCK_DGRAM`) socket
/// descriptor, optionally ORed with `O_CLOEXEC` (sets the new fd flag).
fn sys_socket(kind: u64) -> u64 {
    let cloexec = kind & O_CLOEXEC != 0;
    let base = kind & !O_CLOEXEC;
    let file = match base {
        SOCK_DGRAM => {
            let Some(sock) = crate::net::socket() else {
                return SYSCALL_ERR;
            };
            fd::new_udp(sock)
        }
        SOCK_STREAM => {
            let Some(conn) = crate::tcp::socket() else {
                return SYSCALL_ERR;
            };
            fd::new_tcp_conn(conn)
        }
        _ => return SYSCALL_ERR,
    };
    let installed = process::fds().install_new(file, cloexec);
    match installed {
        Ok(n) => n,
        Err(file) => {
            drop(file); // closes the socket/TCP endpoint outside the table
            SYSCALL_ERR
        }
    }
}

/// The UDP socket slot behind `fd`, if it is a UDP socket.
fn socket_of(fd: u64) -> Option<usize> {
    let file = process::fds().get(fd).ok()?;
    file.udp_sock()
}

/// `bind(fd, port)`: UDP or stream endpoint.
fn sys_bind(fd: u64, port: u64) -> u64 {
    if port == 0 || port > 0xffff {
        return SYSCALL_ERR;
    }
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    if let Some(sock) = file.udp_sock() {
        return if crate::net::bind(sock, port as u16) {
            0
        } else {
            SYSCALL_ERR
        };
    }
    if let Some(conn) = file.tcp_conn() {
        return if crate::tcp::bind(conn, port as u16) {
            0
        } else {
            SYSCALL_ERR
        };
    }
    SYSCALL_ERR
}

/// `connect(fd, addr)`: active open on a stream endpoint.
fn sys_connect(fd: u64, addr: u64) -> SysIo {
    let Ok(file) = process::fds().get(fd) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    let Some(conn) = file.tcp_conn() else {
        return SysIo::Done(SYSCALL_ERR);
    };
    let Some(to) = read_sockaddr(addr) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    match crate::tcp::connect(conn, to.ip, to.port) {
        crate::tcp::ConnectOutcome::Established => SysIo::Done(0),
        crate::tcp::ConnectOutcome::Pending => SysIo::Block(Wait::TcpConnect(conn as u64)),
        crate::tcp::ConnectOutcome::Failed => SysIo::Done(SYSCALL_ERR),
    }
}

/// `listen(fd, backlog)`: turn a bound stream endpoint into a listener.
fn sys_listen(fd: u64, backlog: u64) -> u64 {
    if backlog == 0 {
        return SYSCALL_ERR;
    }
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    let clamped = backlog.min(8) as u8;
    if file.tcp_listen(clamped).is_ok() {
        0
    } else {
        SYSCALL_ERR
    }
}

/// `accept(fd, out)`: dequeue an established connection from a listener.
fn sys_accept(fd: u64, out: u64) -> SysIo {
    let Ok(file) = process::fds().get(fd) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    let Some(listener) = file.tcp_listener() else {
        return SysIo::Done(SYSCALL_ERR);
    };
    if out != 0 && process::validate_user_range(out, 8, true).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    if !process::fds().has_free_file_fd() {
        return SysIo::Done(SYSCALL_ERR);
    }
    let Some((conn, ip, port)) = crate::tcp::accept(listener) else {
        return SysIo::Block(Wait::TcpAccept(listener as u64));
    };
    let new_file = fd::new_tcp_conn(conn);
    let new_fd = match process::fds().install_new(new_file, false) {
        Ok(n) => n,
        Err(f) => {
            drop(f);
            return SysIo::Done(SYSCALL_ERR);
        }
    };
    if out != 0 {
        let mut raw = [0u8; 8];
        raw[0..4].copy_from_slice(&ip.to_le_bytes());
        raw[4..6].copy_from_slice(&port.to_le_bytes());
        raw[6..8].copy_from_slice(&0u16.to_le_bytes());
        if process::copy_to_user(out, &raw).is_err() {
            if let Ok(f) = process::fds().take(new_fd) {
                let _ = fd::release(f);
            }
            return SysIo::Done(SYSCALL_ERR);
        }
    }
    SysIo::Done(new_fd)
}

fn read_sockaddr(ptr: u64) -> Option<SockAddr> {
    let mut raw = [0u8; 8];
    process::copy_from_user(&mut raw, ptr).ok()?;
    Some(SockAddr {
        ip: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
        port: u16::from_le_bytes([raw[4], raw[5]]),
        flags: u16::from_le_bytes([raw[6], raw[7]]),
    })
}

/// `sendto(fd, buf, len, addr)`.
fn sys_sendto(fd: u64, buf: u64, len: u64, addr: u64) -> u64 {
    let Some(sock) = socket_of(fd) else {
        return SYSCALL_ERR;
    };
    if len > UDP_MAX_PAYLOAD as u64 {
        return SYSCALL_ERR;
    }
    let Some(to) = read_sockaddr(addr) else {
        return SYSCALL_ERR;
    };
    let mut data = [0u8; UDP_MAX_PAYLOAD];
    let data = &mut data[..len as usize];
    if process::copy_from_user(data, buf).is_err() {
        return SYSCALL_ERR;
    }
    if crate::net::sendto(sock, to.ip, to.port, data) {
        len
    } else {
        SYSCALL_ERR
    }
}

/// `recvfrom(fd, buf, len, addr)`.
fn sys_recvfrom(fd: u64, buf: u64, len: u64, addr: u64) -> SysIo {
    let Some(sock) = socket_of(fd) else {
        return SysIo::Done(SYSCALL_ERR);
    };
    let want = len.min(UDP_MAX_PAYLOAD as u64);
    let mut flags = 0u16;
    if addr != 0 {
        // The address block is read (flags) and written back: both checked
        // before a datagram is consumed.
        if process::validate_user_range(addr, 8, true).is_err() {
            return SysIo::Done(SYSCALL_ERR);
        }
        match read_sockaddr(addr) {
            Some(a) => flags = a.flags,
            None => return SysIo::Done(SYSCALL_ERR),
        }
    }
    if process::validate_user_range(buf, want, true).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    crate::net::rx_poll(); // pick up what the NIC already has
    let mut data = [0u8; UDP_MAX_PAYLOAD];
    let Some((n, ip, port)) = crate::net::recv(sock, &mut data) else {
        if flags & MSG_DONTWAIT != 0 {
            return SysIo::Done(SYSCALL_ERR);
        }
        return SysIo::Block(Wait::Udp(sock as u64));
    };
    let n = n.min(want as usize);
    if process::copy_to_user(buf, &data[..n]).is_err() {
        return SysIo::Done(SYSCALL_ERR);
    }
    if addr != 0 {
        let mut raw = [0u8; 8];
        raw[0..4].copy_from_slice(&ip.to_le_bytes());
        raw[4..6].copy_from_slice(&port.to_le_bytes());
        raw[6..8].copy_from_slice(&flags.to_le_bytes());
        if process::copy_to_user(addr, &raw).is_err() {
            return SysIo::Done(SYSCALL_ERR);
        }
    }
    SysIo::Done(n as u64)
}

/// `lseek(fd, offset, whence)` for FAT descriptors (pipes are not seekable).
fn sys_lseek(fd: u64, offset: u64, whence: u64) -> u64 {
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    match file.lseek(offset, whence) {
        Ok(pos) => pos,
        Err(_) => SYSCALL_ERR,
    }
}

/// `getdents(fd, buf, len)`: copy as many whole `DirEnt` records as fit in
/// `len` bytes (and remain) to the user buffer. Returns the byte count, 0 at
/// the end of the directory, -1 for a non-directory fd, a bad buffer, or a
/// `len` below one record. The whole destination range is validated before
/// anything is written, and entries are consumed only after the copy
/// succeeded, so a failed call can be retried.
fn sys_getdents(fd: u64, ptr: u64, len: u64) -> u64 {
    const ENT: usize = core::mem::size_of::<DirEnt>();
    if len < ENT as u64 {
        return SYSCALL_ERR;
    }
    let max = (len / ENT as u64) as usize;
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    // `copy_to_user` validates the whole range before writing a byte; the
    // entries are consumed only when it succeeded.
    match file.getdents(max, |bytes| process::copy_to_user(ptr, bytes).is_ok()) {
        Ok(n) => (n * ENT) as u64,
        Err(_) => SYSCALL_ERR,
    }
}

/// `fb_info(out)`: copy the framebuffer description (48 bytes). The mapper is
/// installed at process construction; this call never allocates a frame.
fn sys_fb_info(ptr: u64) -> u64 {
    let info = process::fb_info();
    let bytes = unsafe {
        core::slice::from_raw_parts(
            &info as *const _ as *const u8,
            core::mem::size_of_val(&info),
        )
    };
    if process::copy_to_user(ptr, bytes).is_err() {
        SYSCALL_ERR
    } else {
        0
    }
}

/// `stat(path, out)`: the output pointer is validated before any FAT work.
/// Returns 0 and writes a `Stat`, or -1 for a missing path or bad pointer.
fn sys_stat(path_ptr: u64, out_ptr: u64) -> u64 {
    if process::validate_user_range(out_ptr, core::mem::size_of::<Stat>() as u64, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some(path) = user_path(path_ptr) else {
        return SYSCALL_ERR;
    };
    let path = path.as_str();
    let Some((size, is_dir)) = crate::vfs::lookup(path) else {
        return SYSCALL_ERR;
    };
    let kind = if is_dir { KIND_DIR } else { KIND_FILE };
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&size.to_le_bytes());
    out[8..].copy_from_slice(&(kind as u64).to_le_bytes());
    match process::copy_to_user(out_ptr, &out) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `statx(path, out)`: extended metadata. The output pointer is validated
/// before any filesystem work. Writes a 24-byte `Statx` (size, kind, UTC
/// mtime) and returns 0, or -1.
fn sys_statx(path_ptr: u64, out_ptr: u64) -> u64 {
    if process::validate_user_range(out_ptr, core::mem::size_of::<Statx>() as u64, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some(path) = user_path(path_ptr) else {
        return SYSCALL_ERR;
    };
    let path = path.as_str();
    let Some((size, is_dir, mtime)) = crate::vfs::statx(path) else {
        return SYSCALL_ERR;
    };
    let kind = if is_dir { KIND_DIR } else { KIND_FILE } as u64;
    let mut out = [0u8; 24];
    out[..8].copy_from_slice(&size.to_le_bytes());
    out[8..16].copy_from_slice(&kind.to_le_bytes());
    out[16..].copy_from_slice(&mtime.to_le_bytes());
    match process::copy_to_user(out_ptr, &out) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `fstatx(fd, out)`: extended metadata of an open descriptor. The 24-byte
/// output pointer is validated writable before any filesystem work. Writes a
/// 24-byte `Statx` and returns 0, or -1 for a bad pointer, a closed/bad fd,
/// or a descriptor that is not a regular file or directory.
fn sys_fstatx(fd: u64, out_ptr: u64) -> u64 {
    if process::validate_user_range(out_ptr, core::mem::size_of::<Statx>() as u64, true).is_err() {
        return SYSCALL_ERR;
    }
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    let Some((size, is_dir, mtime)) = file.statx() else {
        return SYSCALL_ERR;
    };
    let kind = if is_dir { KIND_DIR } else { KIND_FILE } as u64;
    let mut out = [0u8; 24];
    out[..8].copy_from_slice(&size.to_le_bytes());
    out[8..16].copy_from_slice(&kind.to_le_bytes());
    out[16..].copy_from_slice(&mtime.to_le_bytes());
    match process::copy_to_user(out_ptr, &out) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `truncate(path, len)`: path resolution uses `user_path`; the VFS routes
/// FAT/tmpfs regular files and rejects directories, mount points and
/// pseudo-filesystems.
fn sys_truncate(path_ptr: u64, len: u64) -> u64 {
    let Some(path) = user_path(path_ptr) else {
        return SYSCALL_ERR;
    };
    match crate::vfs::truncate(path.as_str(), len) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `ftruncate(fd, len)`: the fd layer requires a writable regular FAT/tmpfs
/// file; the size change is committed immediately.
fn sys_ftruncate(fd: u64, len: u64) -> u64 {
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    match file.truncate(len) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `getrandom(buf, len)`: validate the whole writable range first (no demand
/// paging), then fill it in bounded stack chunks from the kernel RNG.
fn sys_getrandom(ptr: u64, len: u64) -> u64 {
    if len == 0 {
        return 0;
    }
    if process::validate_user_range(ptr, len, true).is_err() {
        return SYSCALL_ERR;
    }
    let mut chunk = [0u8; 256];
    let mut done = 0u64;
    while done < len {
        let n = core::cmp::min(len - done, chunk.len() as u64) as usize;
        crate::rng::fill(&mut chunk[..n]);
        if process::copy_to_user(ptr + done, &chunk[..n]).is_err() {
            return SYSCALL_ERR;
        }
        done += n as u64;
    }
    len
}

/// `fsync(fd)`: FAT files commit and flush; other open descriptors have no
/// persistent dirty state and return 0; a bad fd is -1.
fn sys_fsync(fd: u64) -> u64 {
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    match file.fsync() {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `getsockname(fd, out)`: validate the writable 8-byte `SockAddr` first,
/// then report the local interface IP and the socket's bound/connected port.
fn sys_getsockname(fd: u64, out: u64) -> u64 {
    if process::validate_user_range(out, 8, true).is_err() {
        return SYSCALL_ERR;
    }
    let Ok(file) = process::fds().get(fd) else {
        return SYSCALL_ERR;
    };
    let port = if let Some(sock) = file.udp_sock() {
        match crate::net::socket_port(sock) {
            Some(p) => p,
            None => return SYSCALL_ERR,
        }
    } else if let Some(conn) = file.tcp_conn() {
        match crate::tcp::conn_local_port(conn) {
            Some(p) => p,
            None => return SYSCALL_ERR,
        }
    } else if let Some(listener) = file.tcp_listener() {
        match crate::tcp::listener_local_port(listener) {
            Some(p) => p,
            None => return SYSCALL_ERR,
        }
    } else {
        return SYSCALL_ERR;
    };
    let mut raw = [0u8; 8];
    raw[0..4].copy_from_slice(&crate::net::local_ip().to_le_bytes());
    raw[4..6].copy_from_slice(&port.to_le_bytes());
    raw[6..8].copy_from_slice(&0u16.to_le_bytes());
    match process::copy_to_user(out, &raw) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `utime(path, unix_secs)`: set a regular file's modify time. The path is
/// resolved and validated before touching the filesystem.
fn sys_utime(path_ptr: u64, unix_secs: u64) -> u64 {
    let Some(path) = user_path(path_ptr) else {
        return SYSCALL_ERR;
    };
    match crate::vfs::utime(path.as_str(), unix_secs) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `fs_info(out)`: copy root-FAT capacity into a 24-byte `FsInfo`. The
/// output pointer is validated before scanning the FAT.
fn sys_fs_info(out_ptr: u64) -> u64 {
    if process::validate_user_range(out_ptr, core::mem::size_of::<FsInfo>() as u64, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some((total, free, used)) = crate::vfs::fs_info() else {
        return SYSCALL_ERR;
    };
    let mut out = [0u8; 24];
    out[..8].copy_from_slice(&total.to_le_bytes());
    out[8..16].copy_from_slice(&free.to_le_bytes());
    out[16..].copy_from_slice(&used.to_le_bytes());
    match process::copy_to_user(out_ptr, &out) {
        Ok(()) => 0,
        Err(_) => SYSCALL_ERR,
    }
}

/// `brk(addr)`: move the page-aligned break inside the fixed heap window.
/// 0 queries; invalid addresses return -1. Mapping is demand-driven.
fn sys_brk(addr: u64) -> u64 {
    match process::brk(addr) {
        Ok(brk) => brk,
        Err(_) => SYSCALL_ERR,
    }
}

/// `env_set(name, value)`: store or delete a `NAME=value` pair in the
/// CALLING process's environment table. Both arguments are NUL-terminated
/// user strings copied with the same limits the table enforces (a name under
/// `ENV_NAME_MAX` with no `=`, a value under `ENV_VALUE_MAX`; an empty value
/// deletes). Hostile pointers are refused before the table is touched.
fn sys_env_set(name_ptr: u64, value_ptr: u64) -> u64 {
    let Ok(name) = process::copy_cstr_from_user(name_ptr, ENV_NAME_MAX) else {
        return SYSCALL_ERR;
    };
    let Ok(value) = process::copy_cstr_from_user(value_ptr, ENV_VALUE_MAX) else {
        return SYSCALL_ERR;
    };
    if process::env_set(&name, &value) {
        0
    } else {
        SYSCALL_ERR
    }
}

/// `env_get(name, buf, len)`: copy the calling process's value for `name`
/// plus its NUL into `buf`; returns the value length without the NUL. The
/// destination is validated WRITABLE before the table is read; a missing
/// name or a too-small `len` writes nothing and returns -1.
fn sys_env_get(name_ptr: u64, buf: u64, len: u64) -> u64 {
    // `len` is the caller's buffer size; the longest possible write is a
    // full value plus its NUL, and the per-name check below enforces that.
    if len == 0 {
        return SYSCALL_ERR;
    }
    if process::validate_user_range(buf, len, true).is_err() {
        return SYSCALL_ERR;
    }
    let Ok(name) = process::copy_cstr_from_user(name_ptr, ENV_NAME_MAX) else {
        return SYSCALL_ERR;
    };
    let Some(value) = process::env_ref().get(&name) else {
        return SYSCALL_ERR;
    };
    if (value.len() as u64) + 1 > len {
        return SYSCALL_ERR;
    }
    let mut out = [0u8; ENV_VALUE_MAX + 1];
    out[..value.len()].copy_from_slice(value);
    match process::copy_to_user(buf, &out[..value.len() + 1]) {
        Ok(()) => value.len() as u64,
        Err(_) => SYSCALL_ERR,
    }
}

/// `env_dump(idx, buf, len)`: copy the idx-th used entry of the calling
/// process's environment as a `NAME=value` line plus NUL (entries in slot
/// order). `idx` past the end returns 0 (the terminator); a bad pointer or a
/// too-small `len` is -1 with nothing written.
fn sys_env_dump(idx: u64, buf: u64, len: u64) -> u64 {
    if idx > common::ENV_MAX as u64 {
        return SYSCALL_ERR;
    }
    // `len` is the caller's buffer size; the longest possible write is
    // name + '=' + value + NUL, enforced per entry below.
    if len == 0 {
        return SYSCALL_ERR;
    }
    if process::validate_user_range(buf, len, true).is_err() {
        return SYSCALL_ERR;
    }
    let Some((name, value)) = process::env_ref().entry(idx as usize) else {
        return 0; // past the last used entry: the terminator
    };
    let line_len = name.len() + 1 + value.len();
    if line_len as u64 + 1 > len {
        return SYSCALL_ERR;
    }
    let mut out = [0u8; ENV_NAME_MAX + ENV_VALUE_MAX + 1];
    out[..name.len()].copy_from_slice(name);
    out[name.len()] = b'=';
    out[name.len() + 1..line_len].copy_from_slice(value);
    match process::copy_to_user(buf, &out[..line_len + 1]) {
        Ok(()) => line_len as u64,
        Err(_) => SYSCALL_ERR,
    }
}
