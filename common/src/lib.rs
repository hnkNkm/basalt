//! Shared constants and boot-info ABI between the UEFI boot loader and the
//! kernel. Kept tiny and layout-stable (`#[repr(C)]`).

#![no_std]

/// 4 KiB page size.
pub const PAGE_SIZE: u64 = 0x1000;

/// Kernel is linked (and mapped) at this virtual base.
pub const KERNEL_VBASE: u64 = 0xffff_ffff_8000_0000;

/// Direct physical-memory window (2 MiB pages over all of RAM).
pub const PHYSMAP_BASE: u64 = 0xffff_8000_0000_0000;

/// Virtual address the boot loader maps the `BootInfo` structure at.
pub const BOOTINFO_VIRT: u64 = 0xffff_ffff_7ff0_0000;

/// Virtual top of the boot stack handed to the kernel (grows downward).
pub const BOOT_STACK_TOP: u64 = 0xffff_ffff_7fe0_0000;

/// Size of the boot stack mapped by the loader below `BOOT_STACK_TOP`.
pub const BOOT_STACK_SIZE: u64 = 16 * PAGE_SIZE;

/// Top of the lower canonical half. Every user virtual address must be
/// strictly below this; addresses at or above it belong to the kernel.
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;

// Syscall ABI v2 (`int 0x80`): rax = number, rdi/rsi/rdx = args 1/2/3,
// return value in rax. Errors are `u64::MAX` (-1); `SYS_READ` returns 0 at
// EOF. Kernel and user programs share these values so the ABI cannot drift.

/// Terminate the process; `rdi` = exit code (62-bit: the kernel masks
/// the top two bits, which are reserved for the `wait` stop/continue tags).
pub const SYS_EXIT: u64 = 0;
/// `write(fd, buf, len)`; `rdi` = fd, `rsi` = user buffer, `rdx` = length.
pub const SYS_WRITE: u64 = 1;
/// `read(fd, buf, len)`; `rdi` = fd, `rsi` = user buffer, `rdx` = length.
pub const SYS_READ: u64 = 2;
/// `open(path, flags)`; `rdi` = NUL-terminated user string, `rsi` = flags.
pub const SYS_OPEN: u64 = 3;
/// `close(fd)`; `rdi` = fd.
pub const SYS_CLOSE: u64 = 4;
/// `lseek(fd, offset, whence)`; `rdi` = fd, `rsi` = offset, `rdx` = whence.
pub const SYS_LSEEK: u64 = 5;
/// `brk(addr)`; `rdi` = requested address (0 queries). Returns the new
/// page-aligned break, or `u64::MAX` when the address is out of range.
pub const SYS_BRK: u64 = 6;
/// `sleep(ms)`; `rdi` = milliseconds (rounded up to 10 ms timer ticks; 0
/// returns immediately). Blocks only the caller; returns 0.
pub const SYS_SLEEP: u64 = 7;
/// `getpid()`; returns the caller's pid (monotonic from 1, never reused).
pub const SYS_GETPID: u64 = 8;
/// `spawn(path, argv, argc, pgid)`; `rdi` = NUL-terminated path,
/// `rsi` = array of `argc` pointers to NUL-terminated strings, `rdx` = argc
/// (<= 16, each string <= 256 bytes incl. NUL, <= 4096 bytes in total),
/// `r10` = where the child starts in the process-group tree:
/// `SPAWN_PGID_INHERIT` (0) = the caller's group, `SPAWN_PGID_NEW` = a new
/// group whose pgid is the child's pid, `SPAWN_PGID_NEW_FG` = a new group that
/// also becomes the console foreground before the child is Runnable, or any
/// other value = join that existing group. The sentinels are near `u64::MAX`,
/// above every pid (pids are handed out from 1 and never reused), so a real
/// group value can never be mistaken for a flag. A missing join target is
/// `u64::MAX` before anything is created. `SPAWN_PGID_NEW_FG` from a caller
/// that is not the console foreground posts SIGTTOU to its group and restarts
/// (unless SIGTTOU is blocked/ignored, POSIX `tcsetpgrp` rules).
/// Returns the child's pid or `u64::MAX`. The child starts Runnable with
/// `_start(argc, argv)` in `rdi`/`rsi`; the caller keeps running. The child
/// inherits descriptors 0/1/2 BY REFERENCE, except that a flagged
/// (`FD_CLOEXEC`) one among them is NOT installed (the child gets that slot
/// empty, POSIX's post-exec state); fds 3 and above are never inherited.
pub const SYS_SPAWN: u64 = 9;
/// `spawn` `r10`: inherit the caller's process group.
pub const SPAWN_PGID_INHERIT: u64 = 0;
/// `spawn` `r10`: a new process group (pgid = the child's pid).
pub const SPAWN_PGID_NEW: u64 = u64::MAX;
/// `spawn` `r10`: a new group that also becomes the console foreground.
pub const SPAWN_PGID_NEW_FG: u64 = u64::MAX - 1;
/// `wait(pid, status, flags)`; `rdi` = child pid or 0 for any child, `rsi` =
/// user pointer for the 8-byte status or 0, `rdx` = flags (`WNOHANG`,
/// `WUNTRACED`, `WCONTINUED`; any other bit is an error). Blocks until a
/// matching child exits (reaps it), or, with `WUNTRACED`, until one stops or,
/// with `WCONTINUED`, until one continues; returns its pid. A stop/continue
/// report is written ONCE per event: `WIFSTOPPED(status)` is true and
/// `WSTOPSIG(status)` names the signal; `WIFCONTINUED(status)` is true for a
/// continuation. Exit statuses are unchanged (the code passed to `exit`), so
/// the stop/continue tags are `STOP_TAG`/`CONT_TAG` (`1 << 63` / `1 << 62`):
/// a tagged value is never an exit code from this kernel. `WNOHANG` returns 0
/// instead of blocking when matching children exist but none has exited.
/// Exit codes are 62-bit (the kernel masks `STOP_TAG`/`CONT_TAG` off the
/// value passed to `SYS_EXIT`), so a tagged status only ever comes from a
/// stop/continue report.
/// `u64::MAX` when there is no matching child or the status pointer is
/// invalid. A signal that interrupts the blocked wait runs its handler and
/// the wait restarts.
pub const SYS_WAIT: u64 = 10;
/// `wait` flag: do not block (see `SYS_WAIT`).
pub const WNOHANG: u64 = 1;
/// `wait` flag: also report stopped children once.
pub const WUNTRACED: u64 = 2;
/// `wait` flag: also report continued children once.
pub const WCONTINUED: u64 = 4;
/// Status tag for a stopped child (`status = STOP_TAG | signal`).
pub const STOP_TAG: u64 = 1 << 63;
/// Status tag for a continued child (`status = CONT_TAG`).
pub const CONT_TAG: u64 = 1 << 62;
/// True when `status` reports a stop (see `SYS_WAIT`).
pub const fn wifstopped(status: u64) -> bool {
    status & STOP_TAG != 0
}
/// Signal that stopped the child (only meaningful with `wifstopped`).
pub const fn wstopsig(status: u64) -> u64 {
    status & !STOP_TAG
}
/// True when `status` reports a continuation.
pub const fn wifcontinued(status: u64) -> bool {
    status == CONT_TAG
}
/// `getdents(fd, buf, len)`; `rdi` = directory fd, `rsi` = user buffer of
/// `DirEnt` records, `rdx` = buffer length in bytes. Returns the number of
/// bytes written (a multiple of `size_of::<DirEnt>()`), 0 at the end of the
/// directory, `u64::MAX` for a non-directory fd, a bad buffer or a `len` too
/// small for one entry.
pub const SYS_GETDENTS: u64 = 11;
/// `stat(path, out)`; `rdi` = NUL-terminated path, `rsi` = user pointer to a
/// `Stat`. Returns 0 or `u64::MAX` (missing path, bad pointer).
pub const SYS_STAT: u64 = 12;
/// `yield()`: give the CPU to the next Runnable process at syscall exit
/// (round-robin, the same choice as the timer tick). Returns 0; resumes at
/// once when no other process is Runnable.
pub const SYS_YIELD: u64 = 13;
/// `uptime()`: milliseconds since boot, `timer::ticks() * 1000 / HZ` (10 ms
/// granularity at 100 Hz; the tick comes from the local APIC timer in APIC mode
/// and from the PIT in the PIC fallback).
pub const SYS_UPTIME: u64 = 14;
/// `time()`: wall clock as Unix epoch seconds. The kernel reads the CMOS RTC
/// and assumes it holds UTC (QEMU's default), converting with
/// `days_from_civil`; `civil_from_days` is the inverse.
pub const SYS_TIME: u64 = 15;
// Syscall number 16 is RESERVED and unused: it was SYS_SETFG (the old
// per-pid foreground set). Job control now uses process groups and the console
// tty (`SYS_SETPGID`, `SYS_TCSETPGRP`); the number stays unassigned so the
// other numbers do not shift.

/// `kill(pid, sig)`: post signal `sig` (`rsi`) to `pid`. Delivery is deferred
/// to a safe point in the kernel and happens before the target runs again in
/// ring 3 (default actions terminate with status 128 + sig: SIGKILL = 137,
/// or stop the process for SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU).
/// A signal the target blocks stays pending there and does not wake a process
/// blocked in a wait (it is delivered when the target unblocks it).
/// Signal 0 is the POSIX existence probe: nothing is posted, and the result is
/// 0 when `pid` is live (not a Zombie/Dead process), else `u64::MAX`. A
/// NEGATIVE `pid` names process group `-pid`: the signal goes to every alive
/// member (stopped ones included) and the probe succeeds when any member is
/// alive. Returns 0, or `u64::MAX` for pid 0, an unknown pid/group, a process
/// that already exited, or a signal number the kernel does not support. There
/// is no permission model: any process may signal any live pid or group
/// (single-user system; a shell's `kill` must reach its background jobs).
pub const SYS_KILL: u64 = 17;
/// `unlink(path)`: remove a file (not a directory); `rdi` = NUL-terminated
/// path. Returns 0 or `u64::MAX`.
pub const SYS_UNLINK: u64 = 18;
/// `mkdir(path)`: create a directory (8.3 or long file name, existing
/// parent); `rdi` = NUL-terminated path. Returns 0 or `u64::MAX`.
pub const SYS_MKDIR: u64 = 19;
/// `rmdir(path)`: remove an empty directory; `rdi` = NUL-terminated path.
/// Returns 0 or `u64::MAX`.
pub const SYS_RMDIR: u64 = 20;
/// `dup(oldfd)`: another descriptor (the lowest free one, 0 included) for the
/// same open file (shared position, pipe end or write buffer). The new
/// descriptor's `FD_CLOEXEC` flag is clear. Returns it or `u64::MAX`.
pub const SYS_DUP: u64 = 21;
/// `dup2(oldfd, newfd)`: make `newfd` refer to `oldfd`'s open file, closing
/// `newfd` first. `newfd`'s `FD_CLOEXEC` flag is clear afterwards. `oldfd ==
/// newfd` does nothing (the flag is kept, POSIX-style) and returns `newfd`; a
/// bad descriptor (`oldfd` not open, `newfd` out of range) returns `u64::MAX`.
pub const SYS_DUP2: u64 = 22;
/// `pipe(fds, flags)`: `rdi` = user pointer to `[u64; 2]`, `rsi` = flags: 0
/// or `O_CLOEXEC` (applied to BOTH ends); any other bit is -1. Stores the
/// read and the write descriptor and returns 0, or `u64::MAX` (bad pointer,
/// bad flags, no free descriptors). A 4 KiB ring: `read` blocks while empty
/// with writers left and returns 0 at EOF; `write` stores what fits (a
/// partial count), blocks when nothing fits, and fails when no reader is left.
pub const SYS_PIPE: u64 = 23;

/// `mmap(hint, len, prot)`: map `len` bytes (rounded up to whole pages) of
/// zero-filled anonymous memory inside the mmap window and return its
/// page-aligned address, or `u64::MAX`. `prot` is `PROT_READ` or
/// `PROT_READ | PROT_WRITE` (no `PROT_EXEC`, no `PROT_NONE`). `hint` 0 =
/// first fit; a non-zero hint must be page-aligned, inside the window and
/// free (there is no `MAP_FIXED` replacement). No frame is allocated here:
/// pages are mapped on first touch.
pub const SYS_MMAP: u64 = 24;
/// `munmap(addr, len)`: unmap `[addr, addr + len)` (page-aligned `addr`,
/// `len` > 0 rounded up, inside the window) and free the present pages.
/// Unmapped holes in the range are fine; 0 or `u64::MAX`.
pub const SYS_MUNMAP: u64 = 25;
/// `mprotect(addr, len, prot)`: change the protection of a range that is
/// entirely covered by mappings; same `prot` rules as `mmap`; 0 or `u64::MAX`.
pub const SYS_MPROTECT: u64 = 26;

/// `fork()`: duplicate the calling process. Returns the child's pid to the
/// parent, 0 to the child, or `u64::MAX` (no free slot, out of frames). The
/// child gets a copy-on-write copy of the address space and shares ALL open
/// descriptors (same numbers, same open-file objects, and each slot's
/// `FD_CLOEXEC` flag is copied) with the parent.
pub const SYS_FORK: u64 = 27;

/// `exec(path, argv, argc)`: replace the calling process's image with the ELF
/// at `path` (POSIX `execve`-style; `argv`/`argc` as for `SYS_SPAWN`, same
/// limits). The new address space is built completely before the old one is
/// touched, so on ANY failure (bad pointer, missing file, invalid ELF, out of
/// frames) the result is `u64::MAX`, the caller continues unchanged and every
/// descriptor stays open. On success it does not return: the process restarts
/// at the new entry as `_start(argc, argv)` with pid, parent, current
/// directory and foreground membership kept. Every descriptor whose
/// `FD_CLOEXEC` flag is set is closed AFTER the new image is committed;
/// the others (flag clear) stay open.
pub const SYS_EXEC: u64 = 28;
/// `chdir(path)`: set the current directory. `path` is resolved against the
/// current directory (`.`/`..`/duplicate slashes normalized lexically; `..`
/// stops at `/`). 0, or `u64::MAX` when the path is missing, not a
/// directory, or its normalized form is longer than `CWD_MAX`.
pub const SYS_CHDIR: u64 = 29;
/// `getcwd(buf, len)`: write the NUL-terminated absolute current directory
/// (at most `CWD_MAX` = 255 bytes) to `buf` and return its length without the NUL;
/// `u64::MAX` when `len` is too small or `buf` is not writable user memory.
pub const SYS_GETCWD: u64 = 30;
/// Longest current-directory path in bytes (without the NUL).
pub const CWD_MAX: usize = 255;

/// `sigaction(sig, handler, restorer)`: set the disposition of `sig`
/// (`SIG_HUP`, `SIGINT`, `SIGUSR1`, `SIGTERM`, `SIGCHLD`, `SIGCONT`,
/// `SIGTSTP`, `SIGTTIN`, `SIGTTOU`; `SIGKILL`, `SIGSTOP` and unknown numbers are -1). `handler` is `SIG_DFL` (0), `SIG_IGN` (1) or the user address of
/// `extern "C" fn(signo)`; for a real handler `restorer` is the user address
/// of the trampoline that executes `SYS_SIGRETURN` (the handler's return
/// address). Both addresses must be below `USER_TOP` (anything else is -1). 0
/// on success. While a handler runs its signal is blocked (stays pending).
pub const SYS_SIGACTION: u64 = 31;
/// `sigreturn()`: end of a signal handler. Restores the `SigFrame` body the
/// kernel stored on the user stack (read at the current user `rsp`, which is
/// just above the popped return address) after validating it: user CS/SS,
/// `rip` and `rsp` below `USER_TOP`; RFLAGS is masked to the arithmetic flags,
/// DF and AC with IF forced on (TF and RF are dropped on purpose: there is no
/// debugger support, so a trap flag never survives a signal). A frame that cannot be read or fails
/// validation kills the process with status `SIGFRAME_STATUS`. Does not
/// return to its caller (the interrupted context resumes).
pub const SYS_SIGRETURN: u64 = 32;

/// `getcpu(what)`: `rdi` = 0: the index (0 = the boot processor) of the CPU the
/// caller is running on right now (it can change at any later instruction: the
/// scheduler moves processes between CPUs; with one CPU it is always 0);
/// `rdi` = 1: the number of CPUs online (indices `0..n`); anything else is -1.
pub const SYS_GETCPU: u64 = 33;

/// `socket(type)`: `rdi` = `SOCK_STREAM` (1, TCP) or `SOCK_DGRAM` (2, UDP),
/// optionally ORed with `O_CLOEXEC` (which sets `FD_CLOEXEC` on the new
/// descriptor). Returns a new descriptor (3 and up).
/// - `SOCK_STREAM` creates a closed TCP endpoint (up to 16 live stream
///   endpoints; a 17th fails with -1). `read`/`write` work on connected
///   streams; `lseek`/`sendto`/`recvfrom` fail with -1. `close`, `dup`,
///   `dup2` and `fork` work like any descriptor and share the stream object;
///   the last reference sends FIN.
/// - `SOCK_DGRAM` creates a UDP socket (up to 16); only socket calls accept it.
///
/// Returns -1 for another type or extra bit, or no free descriptor/slot.
pub const SYS_SOCKET: u64 = 34;
/// `bind(fd, port)`: `rdi` = socket descriptor, `rsi` = port 1..=65535 (host
/// order). 0, or -1 for a bad/non-socket fd, port 0, already bound, or a port
/// another endpoint owns (UDP and TCP port namespaces are independent; TCP
/// allocation avoids every local TCP port in use, including TIME_WAIT).
pub const SYS_BIND: u64 = 35;
/// `sendto(fd, buf, len, addr)`: `rdi` = socket, `rsi`/`rdx` = payload and its
/// length (at most `UDP_MAX_PAYLOAD`), `r10` = pointer to a `SockAddr` with the
/// destination `ip`/`port` (`flags` ignored). An unbound socket is bound to an
/// ephemeral port (49152 and up) first. Returns `len`, or -1 (bad fd or
/// pointer, too long, port 0, no route, multicast/reserved or the configured
/// subnet's network address, or the datagram could not be queued: a full TX
/// ring, or a second datagram while another waits for an ARP answer). The
/// limited broadcast 255.255.255.255 and the configured subnet broadcast are
/// accepted: they go to Ethernet ff:ff:ff:ff:ff:ff without ARP and are also
/// looped back to local sockets bound to the destination port (with no NIC the
/// local copy is the only delivery). UDP gives no delivery report: a datagram
/// to a port nobody listens on is sent (or, locally, dropped) and still
/// returns `len`; likewise a datagram accepted while its next hop's MAC is
/// being resolved is dropped later, silently but counted, when nobody answers
/// the ARP requests. Destinations at the configured interface IP and 127.x.x.x
/// are delivered locally without the NIC.
pub const SYS_SENDTO: u64 = 36;
/// `recvfrom(fd, buf, len, addr)`: `rdi` = socket, `rsi`/`rdx` = destination
/// buffer and its size, `r10` = pointer to a `SockAddr` or 0. With `addr`, the
/// caller sets `flags` (`MSG_DONTWAIT`); on return `ip`/`port` hold the sender.
/// Takes the oldest queued datagram and returns the bytes copied (a datagram
/// longer than `len` is truncated, the rest discarded). With nothing queued it
/// blocks (restart-style, so a signal handler runs and the call resumes; a
/// default-fatal signal kills the process), or returns -1 with
/// `MSG_DONTWAIT`. -1 also for a bad fd or pointer. Limitation: the flags
/// travel in the `SockAddr`, so a call with `addr` = 0 can only block; pass an
/// address block (its `ip`/`port` may be ignored on return) to poll.
pub const SYS_RECVFROM: u64 = 37;

/// `fcntl(fd, cmd, arg)`: descriptor flags. `cmd` = `F_GETFD`: returns the
/// flags (`FD_CLOEXEC` or 0), ignoring `arg`; `cmd` = `F_SETFD`: sets them
/// from `arg`, which must be 0 or `FD_CLOEXEC`. Any other command or flag
/// value, or a bad (closed/out-of-range) fd, is -1. The flag belongs to the
/// descriptor SLOT, not the shared open file: `dup`/`dup2` clear it on the
/// new fd, `fork` copies it and `exec` closes the flagged descriptors after
/// the new image is committed.
pub const SYS_FCNTL: u64 = 38;

/// `sigprocmask(how, set)`: change the caller's blocked-signal set (its signal
/// mask). `how` is `SIG_BLOCK`, `SIG_UNBLOCK` or `SIG_SETMASK`; `set` is passed
/// BY VALUE as a bitmask (bit n = signal n, i.e. `1 << sig`; `NSIG` is 24, so
/// it fits in `rdi`/`rsi`). Returns the PREVIOUS mask, or `u64::MAX` for an
/// unknown `how` or a set bit naming no supported signal (strict: a typo must
/// not be silently ignored) -- except SIGKILL and SIGSTOP, which are silently
/// dropped from the applied set because they can never be blocked. A blocked signal stays
/// pending and does not wake a process blocked in a wait; unblocking a pending
/// signal delivers it at THIS syscall's exit, before user code resumes. There
/// is no pointer argument (nothing for `probe` to check).
pub const SYS_SIGPROCMASK: u64 = 39;

/// `setpgid(pid, pgid)`: move `pid` (0 = the caller) into process group
/// `pgid` (0 = `pid` itself). The target must be the caller or its child and
/// still alive (not Zombie/Dead); a group other than the target's own pid must
/// already have a member (a Zombie counts, so a shell can keep adding stages
/// to a job whose first stage already exited). The target must not be a
/// session leader and must be in the caller's session, so a child that called
/// `setsid` cannot be moved back. 0 on success.
pub const SYS_SETPGID: u64 = 40;
/// `getpgid(pid)`: the process group of `pid` (0 = the caller); -1 for an
/// unknown/free pid.
pub const SYS_GETPGID: u64 = 41;
/// `tcsetpgrp(fd, pgid)`: make process group `pgid` the console foreground
/// group; `fd` must be 0 (the console stdin) while it refers to a console
/// object. The group must exist. A caller that is not in the current
/// foreground group gets SIGTTOU posted to its group and the call restarts
/// (POSIX), unless SIGTTOU is blocked or ignored (then it proceeds); the
/// caller in the foreground group, `pgid` == the caller's own group, no
/// foreground group, or a foreground group with no alive member always
/// proceeds. Waking the new group's stdin waiters happens here.
pub const SYS_TCSETPGRP: u64 = 42;
/// `tcgetpgrp(fd)`: the console foreground process group for `fd` 0 (0 = no
/// foreground group), or -1 for another fd.
pub const SYS_TCGETPGRP: u64 = 43;
/// `setsid()`: start a new session. The caller becomes its session leader and
/// process-group leader (`sid = pgid = pid`) and clears the `ctty` flag
/// (`/dev/tty` opens require it; `TIOCSCTTY` reattaches a session leader's
/// whole session). -1 when the caller is already a process-group leader
/// (`pgid == pid`), 0 on success. The boot session is `sid = 0`; a process
/// started by the kernel `run`/init path has `sid = 0` and a controlling
/// terminal.
pub const SYS_SETSID: u64 = 44;
/// `getsid(pid)`: the session id of `pid` (0 = the caller), live or Zombie;
/// -1 for an unknown/free pid.
pub const SYS_GETSID: u64 = 45;
/// `ioctl(fd, request, arg)`: console tty attributes, foreground group and
/// text size. Only a readable console handle (fd 0 with the console stdin
/// object, or a readable `/dev/tty`) is accepted for the termios and winsize
/// requests. `arg` is a user
/// pointer except where the request says otherwise; a bad fd, request or
/// pointer is -1. `TIOCSPGRP` can restart (SIGTTOU), exactly like
/// `SYS_TCSETPGRP`.
pub const SYS_IOCTL: u64 = 46;
/// `rename(src, dst, flags)`: FAT only, one mount; same-directory files. Flags
/// 0 refuses an existing destination; [`RENAME_REPLACE`] replaces it for the
/// editor's temp+rename save. Returns 0 or -1; never frees a cluster of the
/// source on failure.
pub const SYS_RENAME: u64 = 47;
/// `sync()`: commit live FAT nodes, flush every dirty FAT copy/FSInfo sector,
/// then AHCI FLUSH CACHE. Returns 0 or -1.
pub const SYS_SYNC: u64 = 48;
/// `settime(unix_seconds)`: set the CMOS RTC (UTC, BCD) in one operation.
/// Any process may call it (single-user OS; no capability model).
pub const SYS_SETTIME: u64 = 49;
/// `SYS_RENAME` flag: replace an existing file at the destination.
pub const RENAME_REPLACE: u64 = 1;
/// `fcntl` command: get the descriptor flags.
pub const F_GETFD: u64 = 1;
/// `fcntl` command: set the descriptor flags (`arg` = 0 or `FD_CLOEXEC`).
pub const F_SETFD: u64 = 2;
/// `fcntl`/`FD_CLOEXEC`: close this descriptor on a successful `exec`.
pub const FD_CLOEXEC: u64 = 1;

/// `socket` type: datagram (UDP).
pub const SOCK_DGRAM: u64 = 2;
/// `SockAddr::flags` bit for `recvfrom`: return -1 instead of blocking.
pub const MSG_DONTWAIT: u16 = 1;
/// Largest UDP payload (1500 MTU - 20 IPv4 - 8 UDP).
pub const UDP_MAX_PAYLOAD: usize = 1472;

/// IPv4 endpoint passed to `sendto`/`recvfrom`: 8 bytes, `repr(C)`. `ip` is in
/// host order with the first octet in the top byte (10.0.2.15 =
/// `0x0a00020f`); `port` in host order.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockAddr {
    pub ip: u32,
    pub port: u16,
    pub flags: u16,
}

/// Signal numbers (Linux values). SIGKILL cannot be caught or ignored.
/// Hangup (controlling terminal leader exit/`TIOCNOTTY`); default terminates.
pub const SIG_HUP: u64 = 1;
pub const SIGINT: u64 = 2;
pub const SIGKILL: u64 = 9;
pub const SIGUSR1: u64 = 10;
pub const SIGTERM: u64 = 15;
pub const SIGCHLD: u64 = 17;
/// Continue a stopped process (default: continue, otherwise discard).
pub const SIGCONT: u64 = 18;
/// Stop the process: uncatchable and unblockable.
pub const SIGSTOP: u64 = 19;
/// Terminal stop request (Ctrl-Z); default action: stop.
pub const SIGTSTP: u64 = 20;
/// Background read from the console; default action: stop.
pub const SIGTTIN: u64 = 21;
/// Background `tcsetpgrp`/foreground-spawn; default action: stop.
pub const SIGTTOU: u64 = 22;
/// One more than the largest signal number (disposition tables are indexed by
/// signal number).
pub const NSIG: usize = 24;
/// `sigaction` handler values: default action, ignore.
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
/// `sigprocmask` commands (Linux values).
pub const SIG_BLOCK: u64 = 0;
pub const SIG_UNBLOCK: u64 = 1;
pub const SIG_SETMASK: u64 = 2;
/// Exit status of a process killed because its signal frame could not be
/// written (no stack) or a `sigreturn` frame was unreadable or invalid
/// (128 + 11, the SIGSEGV convention).
pub const SIGFRAME_STATUS: u64 = 139;

/// The frame the kernel builds on the user stack to run a signal handler
/// (`SYS_SIGACTION`). `ret` sits at the handler's initial `rsp`, which is
/// 8 mod 16 (the SysV state right after a `call`); the handler's `ret` pops
/// it, so `SYS_SIGRETURN` runs with `rsp` pointing at `regs`. Everything after
/// `ret` is the saved context in `CpuRegs` order (`r15` first, `rax` last)
/// followed by the iretq fields; `signo` is the signal being handled and
/// `old_mask` the blocked set before the handler was entered (`sigreturn`
/// restores it, so a forged value is only a `sigprocmask`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SigFrame {
    pub ret: u64,
    pub regs: [u64; 15],
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
    pub signo: u64,
    pub old_mask: u64,
    pub reserved: u64,
}

pub const SIGFRAME_SIZE: usize = core::mem::size_of::<SigFrame>();
const _: () = assert!(SIGFRAME_SIZE == 24 * 8);

/// `prot` bits. Only `PROT_READ` and `PROT_READ | PROT_WRITE` are accepted;
/// `PROT_EXEC` is defined so it can be rejected (W^X).
pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;

/// The mmap window: `[MMAP_BASE, MMAP_END)` of user space (64 GiB), far above
/// the ELF (0x400000), the heap window (0x2000_0000..0x2400_0000) and the
/// stack (below 0x7fff_f000); the ELF validator refuses segments that touch it.
pub const MMAP_BASE: u64 = 0x10_0000_0000;
pub const MMAP_END: u64 = 0x20_0000_0000;
/// Most address space one process may have mapped through `mmap` at once.
pub const MMAP_MAX_BYTES: u64 = 256 << 20;

/// Standard descriptors installed by `process::run`.
pub const STDIN_FILENO: u64 = 0;

/// Largest descriptor number (0..MAX_FDS) a process fd table can hold.
pub const MAX_FDS: usize = 64;
pub const STDOUT_FILENO: u64 = 1;
pub const STDERR_FILENO: u64 = 2;

/// `open` flags. Exactly one of `O_RDONLY` / `O_WRONLY` must be given
/// (`O_RDONLY` alone; the others only with `O_WRONLY`).
pub const O_RDONLY: u64 = 1;
/// Open for writing. Data is written through to disk as it is written (no
/// whole-file buffer, no size cap beyond FAT's own); the size and first
/// cluster are committed when the last reference to the open file goes away
/// (`close`, or when the process's descriptors are torn down).
pub const O_WRONLY: u64 = 2;
/// Create the file if it does not exist (an 8.3 name, or a long file name
/// stored with LFN entries and a generated alias).
pub const O_CREAT: u64 = 4;
/// Start from an empty file instead of the existing contents.
pub const O_TRUNC: u64 = 8;
/// Every `write` goes to the end of the file.
pub const O_APPEND: u64 = 16;
/// Set `FD_CLOEXEC` on the new descriptor: `exec` closes it after the new
/// image is committed. Combinable with `O_RDONLY` and with the `O_WRONLY`
/// family, and accepted (alone) as the flag argument of `SYS_PIPE`; `socket`
/// accepts it ORed into the type, like Linux's `SOCK_CLOEXEC`. 1 << 19, the
/// Linux value, so it never collides with the low open bits.
pub const O_CLOEXEC: u64 = 1 << 19;

/// `lseek` origins.
pub const SEEK_SET: u64 = 0;
pub const SEEK_CUR: u64 = 1;
pub const SEEK_END: u64 = 2;

/// `DirEnt::kind` / `Stat::kind` values.
pub const KIND_FILE: u8 = 1;
pub const KIND_DIR: u8 = 2;

/// Longest name (UTF-8 bytes) a `DirEnt` holds: the VFAT limit of 255.
pub const DIRENT_NAME_MAX: usize = 255;

/// One directory record written by `SYS_GETDENTS`: 264 bytes, 4-byte aligned,
/// no padding (offsets: `size` 0, `kind` 4, `name_len` 5, `name` 6,
/// `_reserved` 262).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DirEnt {
    /// File size in bytes (0 for directories).
    pub size: u32,
    /// `KIND_FILE` or `KIND_DIR`.
    pub kind: u8,
    /// Used bytes of `name` (at most `DIRENT_NAME_MAX`).
    pub name_len: u8,
    /// The entry name in UTF-8, NUL-padded to 256 bytes: the long file name
    /// when the entry has a valid one, otherwise the 8.3 `NAME.EXT` form
    /// (always upper case, the NT lower-case flags are not honoured).
    pub name: [u8; DIRENT_NAME_MAX + 1],
    /// Always zero; keeps the record free of padding.
    pub _reserved: [u8; 2],
}

const _: () = assert!(core::mem::size_of::<DirEnt>() == 264);
const _: () = assert!(core::mem::align_of::<DirEnt>() == 4);

impl DirEnt {
    pub const EMPTY: DirEnt = DirEnt {
        size: 0,
        kind: 0,
        name_len: 0,
        name: [0; DIRENT_NAME_MAX + 1],
        _reserved: [0; 2],
    };

    /// The name bytes (`name[..name_len]`).
    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

/// Result of `SYS_STAT`: 16 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Stat {
    /// File size in bytes (0 for directories).
    pub size: u64,
    /// `KIND_FILE` or `KIND_DIR` (widened).
    pub kind: u64,
}

const _: () = assert!(core::mem::size_of::<Stat>() == 16);

/// `ioctl` requests for the console tty (Linux x86_64 values).
/// `TCGETS`/`TCSETS` copy one [`Termios`] through the user pointer `arg`.
/// `TIOCGPGRP`/`TIOCSPGRP` copy one `u64` process-group id through `arg`.
pub const TCGETS: u64 = 0x5401;
pub const TCSETS: u64 = 0x5402;
/// Read the console text size into one [`Winsize`]. The framebuffer console
/// reports its 8x8 cell counts (`1280x800` -> 160x100); `xpixel`/`ypixel`
/// are 0 because only the text grid is part of this console's contract.
pub const TIOCGWINSZ: u64 = 0x5413;
pub const TIOCGPGRP: u64 = 0x540f;
pub const TIOCSPGRP: u64 = 0x5410;
/// Attach the caller's session to the console as its controlling terminal.
pub const TIOCSCTTY: u64 = 0x540e;
/// Detach the caller's controlling terminal.
pub const TIOCNOTTY: u64 = 0x5422;

/// `Termios.lflag` bits implemented by P7. Every other lflag bit is rejected
/// by `TCSETS` (as are every iflag/oflag/cflag bit: those fields must be 0).
pub const ISIG: u32 = 0x0001;
pub const ICANON: u32 = 0x0002;
pub const ECHO: u32 = 0x0008;
pub const ECHOE: u32 = 0x0010;
/// Mask of lflag bits this kernel understands.
pub const TERMIOS_LFLAG_SUPPORTED: u32 = ISIG | ICANON | ECHO | ECHOE;

/// `Termios.cc` indices. 0 disables a control character. `VMIN`/`VTIME` are
/// consulted only when `ICANON` is clear; `kcore::tty::validate` accepts raw
/// timing (canonical non-zero and `(>0,>0)` are rejected).
pub const VERASE: usize = 0;
pub const VKILL: usize = 1;
pub const VEOF: usize = 2;
pub const VMIN: usize = 3;
pub const VTIME: usize = 4;
/// Number of control-character slots in [`Termios::cc`]; 5..7 are reserved.
pub const TERMIOS_NCCS: usize = 8;

/// Console tty attributes copied by `TCGETS`/`TCSETS`: 24 bytes, `repr(C)`,
/// align 4, no padding. Offsets: `iflag` 0, `oflag` 4, `cflag` 8, `lflag` 12,
/// `cc` 16. The default is cooked: `ISIG|ICANON|ECHO|ECHOE` with the standard
/// erase/kill/EOF characters; `raw()` is the old inert `ISIG`-only block.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Termios {
    /// Input flags. No bit is implemented; `TCSETS` requires 0.
    pub iflag: u32,
    /// Output flags. No bit is implemented; `TCSETS` requires 0.
    pub oflag: u32,
    /// Control flags. No bit is implemented; `TCSETS` requires 0.
    pub cflag: u32,
    /// Local flags: `ISIG`, `ICANON`, `ECHO`, `ECHOE` (see the constants).
    pub lflag: u32,
    /// Control characters at `VERASE`/`VKILL`/`VEOF`/`VMIN`/`VTIME`; the
    /// remaining three bytes are reserved and must be 0.
    pub cc: [u8; TERMIOS_NCCS],
}

const _: () = assert!(core::mem::size_of::<Termios>() == 24);
const _: () = assert!(core::mem::align_of::<Termios>() == 4);

impl Termios {
    /// The console default: cooked canonical editing with echo, signals
    /// enabled, and the standard erase/kill/EOF characters. Raw timing
    /// (`VMIN`/`VTIME`) remains 0.
    pub const fn new() -> Self {
        let mut cc = [0; TERMIOS_NCCS];
        cc[VERASE] = 0x08;
        cc[VKILL] = 0x15;
        cc[VEOF] = 0x04;
        Termios {
            iflag: 0,
            oflag: 0,
            cflag: 0,
            lflag: ISIG | ICANON | ECHO | ECHOE,
            cc,
        }
    }

    /// The old behavior-inert block: `ISIG` only, canonical/echo clear, every
    /// control character 0. Emulates a terminal that does no line editing.
    pub const fn raw() -> Self {
        Termios {
            iflag: 0,
            oflag: 0,
            cflag: 0,
            lflag: ISIG,
            cc: [0; TERMIOS_NCCS],
        }
    }
}

impl Default for Termios {
    fn default() -> Self {
        Self::new()
    }
}

/// Console text size copied by [`TIOCGWINSZ`]: 8 bytes, `repr(C)`, align 2,
/// no padding. `rows`/`cols` are the 8x8 character-cell counts; `xpixel`/
/// `ypixel` are 0 (this console exposes no pixel geometry).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Winsize {
    pub rows: u16,
    pub cols: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

const _: () = assert!(core::mem::size_of::<Winsize>() == 8);
const _: () = assert!(core::mem::align_of::<Winsize>() == 2);

/// Days since 1970-01-01 of the proleptic Gregorian date `y-m-d` (`m` 1..=12,
/// `d` 1..=31). Howard Hinnant's `days_from_civil`; shared by the kernel
/// (`SYS_TIME`) and `ulib` so both directions use one definition.
pub const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m as i64 - 3 } else { m as i64 + 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of `days_from_civil`: `(year, month, day)` for a day count since
/// 1970-01-01.
pub const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// Unix epoch seconds for a UTC calendar time.
pub const fn epoch_from_civil(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> u64 {
    (days_from_civil(y, mo, d) * 86_400 + h as i64 * 3600 + mi as i64 * 60 + s as i64) as u64
}

/// Calendar time `(y, mo, d, h, mi, s)` (UTC) for Unix epoch seconds.
pub const fn civil_from_epoch(t: u64) -> (i64, u32, u32, u32, u32, u32) {
    let (y, mo, d) = civil_from_days((t / 86_400) as i64);
    let r = t % 86_400;
    (
        y,
        mo,
        d,
        (r / 3600) as u32,
        (r % 3600 / 60) as u32,
        (r % 60) as u32,
    )
}

// Both directions must agree: known anchors and a round trip over the leap
// day, a century boundary and the year-2000 leap rule.
const _: () = {
    assert!(days_from_civil(1970, 1, 1) == 0);
    assert!(days_from_civil(2000, 1, 1) == 10_957);
    assert!(epoch_from_civil(2024, 2, 29, 12, 34, 56) == 1_709_210_096);
    let dates: [(i64, u32, u32); 6] = [
        (1970, 1, 1),
        (2000, 2, 29),
        (2024, 2, 29),
        (2026, 12, 6),
        (2100, 3, 1),
        (2099, 12, 31),
    ];
    let mut i = 0;
    while i < dates.len() {
        let (y, m, d) = dates[i];
        let (y2, m2, d2) = civil_from_days(days_from_civil(y, m, d));
        assert!(y == y2 && m == m2 && d == d2);
        i += 1;
    }
    let t = epoch_from_civil(2026, 12, 6, 23, 59, 58);
    let c = civil_from_epoch(t);
    assert!(c.0 == 2026 && c.1 == 12 && c.2 == 6 && c.3 == 23 && c.4 == 59 && c.5 == 58);
};

/// UEFI memory-map type value for free, usable RAM (EfiConventionalMemory).
pub const MEMTYPE_CONVENTIONAL: u32 = 7;
/// UEFI memory-map types for boot-services code/data. They become ordinary
/// free RAM once `ExitBootServices` has returned.
pub const MEMTYPE_BOOT_SERVICES_CODE: u32 = 3;
pub const MEMTYPE_BOOT_SERVICES_DATA: u32 = 4;

/// Physical memory below this address is never handed to the frame
/// allocator: frame 0 must stay unusable (`0` means "none" in several
/// places, e.g. `Process::pml4`), and the legacy first MiB holds firmware
/// structures (real-mode IVT/BDA, EBDA, VGA/option ROMs, SMM-adjacent areas)
/// that firmware may type as boot-services data or conventional memory.
pub const FREE_RAM_FLOOR: u64 = 0x10_0000;

/// True for memory-map types the kernel frame allocator may own: conventional
/// RAM plus reclaimed boot-services code/data. Boot (bitmap + physmap sizing)
/// and kernel (`frames::init`) must agree on this set.
pub const fn memtype_is_free_ram(ty: u32) -> bool {
    ty == MEMTYPE_CONVENTIONAL
        || ty == MEMTYPE_BOOT_SERVICES_CODE
        || ty == MEMTYPE_BOOT_SERVICES_DATA
}

#[repr(C)]
pub struct BootInfo {
    /// Physical == virtual address of the linear framebuffer (mapped 1:1).
    pub fb_addr: u64,
    /// Framebuffer size in bytes.
    pub fb_size: u64,
    /// Pixels per scan line (stride in pixels, 32 bpp).
    pub fb_stride_px: u64,
    /// Visible resolution.
    pub fb_width: u64,
    pub fb_height: u64,
    /// Bit shifts of the red/green/blue components within a 32-bit pixel.
    pub fb_rshift: u32,
    pub fb_gshift: u32,
    pub fb_bshift: u32,
    /// Physical address of the ACPI RSDP (0 if unknown).
    pub rsdp_addr: u64,
    /// Base of the physical-memory window.
    pub physmap_base: u64,
    /// Physical base of the copied kernel image.
    pub kernel_phys: u64,
    /// Physical address of the frame-allocator bitmap.
    pub bitmap_addr: u64,
    /// Size of the frame-allocator bitmap in bytes.
    pub bitmap_bytes: u64,
    /// Number of memory-map entries (filled right before ExitBootServices).
    pub memmap_count: u64,
    /// Physical address of the first compacted memory-map entry.
    pub memmap_phys: u64,
}

/// Compacted UEFI memory-map entry.
#[repr(C)]
pub struct MemEntry {
    /// UEFI memory type (raw value).
    pub ty: u32,
    pub _pad: u32,
    /// Physical start address.
    pub phys: u64,
    /// Number of 4 KiB pages.
    pub pages: u64,
}

/// `fb_info(out)`: copy the actual framebuffer description. The framebuffer
/// is already mapped read-write at `addr` in every user address space with a
/// no-free software bit (P10); this syscall only reports the mapping.
pub const SYS_FB_INFO: u64 = 50;
/// `input(out, max_events)` returns queued input events (0 when empty and
/// non-blocking, blocks by default). Each event is 16 bytes.
pub const SYS_INPUT: u64 = 51;
/// `wait_any(entries, count, timeout_ms)`: wait for one of `count` objects
/// (child/pipe/socket/input) or the timeout. Returns the ready index, -2 on
/// timeout, -1 on error. No entry is consumed: `wait`/`read`/`recvfrom` still
/// reap or read it afterwards.
pub const SYS_WAIT_ANY: u64 = 52;
/// Maximum number of `WaitSpec` entries accepted by `SYS_WAIT_ANY`.
pub const MAX_WAIT_ANY: usize = 8;
/// `shm_open(name, size, flags)`: create (`SHM_CREATE`, `size > 0`) or open
/// an existing (`flags` 0, `size` 0) named shared-memory object and return a
/// per-process handle id, or -1. Names are 1..=31-byte UTF-8; objects are
/// page-rounded, up to 256 pages (1 MiB), and zero-filled.
pub const SYS_SHM_OPEN: u64 = 53;
/// `shm_map(id, hint)`: map the object read-write in the mmap window and
/// return the user address (detach with `munmap`). `id` must be an open
/// handle of the caller; pages exist immediately and are shared across every
/// mapping of the object.
pub const SYS_SHM_MAP: u64 = 54;
/// `shm_close(id)`: drop the caller's handle; when the object's last handle
/// closes its name and base frames are released, while existing mappings stay
/// valid until unmapped/destroyed.
pub const SYS_SHM_CLOSE: u64 = 55;
/// `pty_open(out)`: allocate one free master/slave pair and store the two fds
/// in `out[0]`/`out[1]` (16 writable bytes). Two pairs exist system-wide since
/// P11; a third concurrent call fails while both are in use. Both ends are
/// full-duplex byte streams; the slave has its own tty state (termios, editor,
/// foreground group, session owner).
pub const SYS_PTY_OPEN: u64 = 56;
/// `net_config(addr, netmask, gateway)`: set the IPv4 interface configuration
/// used by the kernel UDP/IP stack. The three `u32` values use the same
/// host-order representation as `ip4`/`SockAddr.ip`; there are no pointers.
/// The all-zero triple marks the interface unconfigured (used by the DHCP
/// bootstrap). Otherwise the netmask must be contiguous (/30 or broader), the
/// address a host address of that subnet, and the gateway 0 or a host address
/// on the same subnet. Returns 0, or -1 on invalid arguments (the previous
/// configuration is left unchanged). DNS is user-space policy and is not part
/// of this syscall.
pub const SYS_NET_CONFIG: u64 = 57;

/// `connect(fd, addr)`: active open on a `SOCK_STREAM` fd. `rdi` = fd,
/// `rsi` = pointer to a readable 8-byte `SockAddr` (ip/port; flags ignored).
/// The endpoint must be closed (bound or unbound; unbound gets a TCP ephemeral
/// port), the destination a unicast host address, the interface configured,
/// and a route/NIC available. Blocks until ESTABLISHED (restart semantics on
/// signal) -> 0, or -1 on RST, retry exhaustion or bad arguments. A connected
/// endpoint, listener, UDP socket or non-socket fd is -1. TCP loopback and
/// self-connect are not supported in P13.
pub const SYS_CONNECT: u64 = 58;
/// `listen(fd, backlog)`: turn a bound, closed `SOCK_STREAM` fd into a
/// listening socket (the fd itself becomes the listener). `rdi` = fd,
/// `rsi` = backlog (1..; values above 8 are clamped to 8; 0 is -1). Requires a
/// bound port; already listening/connected/unbound/UDP/other fds are -1.
/// Up to 4 listeners exist; listening does not consume a connection slot, so
/// one listener + 16 accepted/connected endpoints is possible.
pub const SYS_LISTEN: u64 = 59;
/// `accept(fd, addr)`: dequeue an established connection from a listening
/// stream fd. `rdi` = listener fd, `rsi` = writable `SockAddr` out pointer
/// (8 bytes) or 0; when non-zero the pointer is validated before anything is
/// consumed and receives the peer ip/port (flags 0). Returns a new fd (3 and
/// up, FD_CLOEXEC clear) or -1 (bad fd/pointer, no free fd). Blocks while the
/// accept queue is empty (restart semantics). Only listening fds are valid.
pub const SYS_ACCEPT: u64 = 60;
/// `poweroff()`: sync all filesystem state (the same work as [`SYS_SYNC`]) and
/// then power off through ACPI S5. Any process may call it (single-user OS;
/// no permission model). Returns 0 only if the machine somehow stayed on, and
/// -1 when the sync failed (the machine is not powered off) or ACPI S5 is
/// unavailable. On success the call never returns.
pub const SYS_POWEROFF: u64 = 61;
/// `ping(ip, timeout_ms, out_rtt_ms)`: send one ICMP echo request to `ip`
/// (host-order IPv4). `rsi` = timeout in ms (0 = default 1000; clamped to
/// 10000); `rdx` = writable u64 out pointer receiving the RTT in ms (ticks
/// rounded down to 10 ms; loopback 0) or 0. The out pointer is validated
/// before anything is sent. Blocks until a matching echo reply arrives or the
/// timeout expires; returns 0 on reply, -1 on timeout/error (any process;
/// single-user no permission model).
pub const SYS_PING: u64 = 62;

/// `SOCK_STREAM`: TCP stream socket type (`SYS_SOCKET`, P13).
pub const SOCK_STREAM: u64 = 1;
/// `input` event kind: key.
pub const INPUT_KEY: u32 = 1;
/// `input` event kind: mouse.
pub const INPUT_MOUSE: u32 = 2;
/// Mouse move event code; `value`/`aux` are dx/dy.
pub const INPUT_MOUSE_MOVE: u32 = 1;
/// Mouse button event code; `value` is the button mask.
pub const INPUT_MOUSE_BUTTON: u32 = 2;
/// `input` flag: return 0 instead of blocking when empty.
pub const INPUT_NONBLOCK: u64 = 1;
/// `shm_open` flag: create the object.
pub const SHM_CREATE: u64 = 1;
/// `wait_any` object kinds. `WAIT_ANY_SOCKET` accepts a UDP socket, a TCP
/// stream (readable when data is queued or EOF/error is pending) or a TCP
/// listener (readable when its accept queue is non-empty); readiness never
/// consumes data or a connection.
pub const WAIT_ANY_CHILD: u64 = 1;
pub const WAIT_ANY_PIPE: u64 = 2;
pub const WAIT_ANY_SOCKET: u64 = 3;
pub const WAIT_ANY_INPUT: u64 = 4;
/// `wait_any` return: timeout.
pub const WAIT_ANY_TIMEOUT: i64 = -2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FbInfo {
    pub addr: u64,
    pub size: u64,
    pub stride_px: u64,
    pub width: u32,
    pub height: u32,
    pub rshift: u32,
    pub gshift: u32,
    pub bshift: u32,
    pub bpp: u32,
}
const _: () = assert!(core::mem::size_of::<FbInfo>() == 48);
const _: () = assert!(core::mem::align_of::<FbInfo>() == 8);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct InputEvent {
    /// `INPUT_KEY` or `INPUT_MOUSE`.
    pub kind: u32,
    /// Key scancode/char code, or the mouse event code.
    pub code: u32,
    /// Key value (1 = press, 0 = release) or mouse dx/button mask.
    pub value: i32,
    /// Mouse dy, positive down (0 for key events).
    pub aux: i32,
}
const _: () = assert!(core::mem::size_of::<InputEvent>() == 16);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WaitSpec {
    /// One of `WAIT_ANY_*`.
    pub kind: u64,
    /// Child pid (0 = any), fd, or 0 for input.
    pub id: u64,
}
const _: () = assert!(core::mem::size_of::<WaitSpec>() == 16);
