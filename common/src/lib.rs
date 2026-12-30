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

/// Current syscall ABI version (`int 0x80` ABI v2). Existing syscall numbers
/// and their meanings never change; new operations are added with new
/// numbers, and shared structures keep their fixed `#[repr(C)]` layout
/// (extensions use a new syscall or a new structure).
pub const ABI_VERSION: u64 = 2;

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
/// (`SIG_HUP`, `SIGINT`, `SIGQUIT`, `SIGPIPE`, `SIGALRM`, `SIGUSR1`, `SIGTERM`, `SIGCHLD`, `SIGCONT`,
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

/// `fcntl(fd, cmd, arg)`: descriptor and open-file flags. `cmd` = `F_GETFD`
/// (1) returns the descriptor flags (`FD_CLOEXEC` or 0), ignoring `arg`;
/// `cmd` = `F_SETFD` (2) sets them from `arg`, which must be 0 or
/// `FD_CLOEXEC`; `cmd` = `F_GETFL` (3) returns the open-file status flags:
/// the access mode (`O_RDONLY`/`O_WRONLY`/`O_RDWR`) plus `O_APPEND` when
/// set; `cmd` = `F_SETFL` (4) sets `arg` (0 or `O_APPEND`; any other bit is
/// rejected), toggling append mode for regular files. Any other command or
/// flag value, or a bad (closed/out-of-range) fd, is -1 and changes nothing.
/// The `FD_CLOEXEC` flag belongs to the descriptor SLOT, not the shared open
/// file: `dup`/`dup2` clear it on the new fd, `fork` copies it and `exec`
/// closes the flagged descriptors after the new image is committed. The
/// access mode and `O_APPEND` belong to the shared open file: `dup`/`fork`
/// share them and `F_SETFL` on one descriptor changes writes through the
/// others.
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
/// `ioctl(fd, request, arg)`: console tty attributes, foreground group,
/// text size and the global PS/2 kana-mode flag. Only a readable console
/// handle (fd 0 with the console stdin object, or a readable `/dev/tty`) or
/// a readable pty slave is accepted for the termios and winsize requests;
/// `TIOCGKANA`/`TIOCSKANA` accept the same handles and control the single
/// keyboard IME. `arg` is a user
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
/// `fcntl` command: get the open-file status flags (`O_RDONLY`/`O_WRONLY`/
/// `O_RDWR` plus `O_APPEND`).
pub const F_GETFL: u64 = 3;
/// `fcntl` command: set the open-file status flags; `arg` must be 0 or
/// `O_APPEND` (all other bits are rejected).
pub const F_SETFL: u64 = 4;
/// `fcntl`/`FD_CLOEXEC`: close this descriptor on a successful `exec`.
pub const FD_CLOEXEC: u64 = 1;

/// `socket` type: datagram (UDP).
pub const SOCK_DGRAM: u64 = 2;
/// `SockAddr::flags` bit for `recvfrom`: return -1 instead of blocking.
pub const MSG_DONTWAIT: u16 = 1;
/// Largest UDP payload (1500 MTU - 20 IPv4 - 8 UDP).
pub const UDP_MAX_PAYLOAD: usize = 1472;

/// IPv4 endpoint passed to `sendto`/`recvfrom`/`getsockname`: 8 bytes,
/// `repr(C)`. `ip` is in
/// host order with the first octet in the top byte (10.0.2.15 =
/// `0x0a00020f`); `port` in host order.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockAddr {
    pub ip: u32,
    pub port: u16,
    pub flags: u16,
}

const _: () = assert!(core::mem::size_of::<SockAddr>() == 8);
const _: () = assert!(core::mem::align_of::<SockAddr>() == 4);

/// Signal numbers (Linux values). SIGKILL cannot be caught or ignored.
/// Hangup (controlling terminal leader exit/`TIOCNOTTY`); default terminates.
pub const SIG_HUP: u64 = 1;
pub const SIGINT: u64 = 2;
/// Quit request; default terminates (131 = 128 + 3). Catchable, ignorable
/// and blockable like `SIGTERM`; no generator is wired to it yet (nothing
/// interprets Ctrl-`\`), it is deliverable through `kill`.
pub const SIGQUIT: u64 = 3;
pub const SIGKILL: u64 = 9;
pub const SIGUSR1: u64 = 10;
/// Broken pipe / socket peer gone; default terminates (141). Generated on a
/// pipe write with no reader; with a handler or `SIG_IGN` the write returns
/// -1.
pub const SIGPIPE: u64 = 13;
/// Alarm timer expired (`SYS_ALARM`); default terminates (142).
pub const SIGALRM: u64 = 14;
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

/// `open` flags. Exactly one of the three access modes must be given:
/// `O_RDONLY` (alone), `O_WRONLY` or `O_RDWR` (each with any of the
/// `O_CREAT`/`O_TRUNC`/`O_APPEND`/`O_EXCL` bits; `O_EXCL` requires
/// `O_CREAT`). `O_CLOEXEC` is accepted with every mode.
pub const O_RDONLY: u64 = 1;
/// Open for writing. Data is written through to disk as it is written (no
/// whole-file buffer, no size cap beyond FAT's own); the size and first
/// cluster are committed when the last reference to the open file goes away
/// (`close`, or when the process's descriptors are torn down).
pub const O_WRONLY: u64 = 2;
/// Open for both reading and writing on one descriptor. The value is the
/// `O_RDONLY | O_WRONLY` bit pattern, so the low two bits are a clean access
/// mode (1 read-only, 2 write-only, 3 read-write). Combinable with
/// `O_CREAT` / `O_TRUNC` / `O_APPEND` / `O_EXCL` / `O_CLOEXEC` like the
/// `O_WRONLY` family. One descriptor holds ONE shared position: a `write`
/// continues where the previous `write`/`read` ended, and `lseek` repositions both
/// (this OS does not keep separate read/write offsets). Devices are still
/// not seekable and procfs refuses any writable open.
pub const O_RDWR: u64 = 3;
/// Create the file if it does not exist (an 8.3 name, or a long file name
/// stored with LFN entries and a generated alias).
pub const O_CREAT: u64 = 4;
/// Start from an empty file instead of the existing contents.
pub const O_TRUNC: u64 = 8;
/// Every `write` goes to the end of the file.
pub const O_APPEND: u64 = 16;
/// Fail with -1 if the target already exists (`O_CREAT` is required; a
/// combination without it, including with `O_RDONLY`, is -1). The existence
/// check and creation are one BKL-atomic backend operation: FAT and tmpfs
/// create only a missing name (an existing file is never truncated or
/// changed); devfs and procfs reject `O_EXCL` with -1.
pub const O_EXCL: u64 = 32;
/// Set `FD_CLOEXEC` on the new descriptor: `exec` closes it after the new
/// image is committed. Combinable with `O_RDONLY`, with the `O_WRONLY` and
/// `O_RDWR` families, and accepted (alone) as the flag argument of
/// `SYS_PIPE`; `socket`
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

/// Result of `SYS_STATX` / `SYS_FSTATX`: 24 bytes, `repr(C)`, no padding.
/// `mtime` is UTC Unix epoch seconds; FAT timestamps have 2-second
/// granularity and assume UTC. A filesystem without timestamps (devfs/procfs,
/// the FAT root, or a malformed DOS date) reports 0.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statx {
    /// File size in bytes (0 for directories).
    pub size: u64,
    /// `KIND_FILE` or `KIND_DIR` (widened).
    pub kind: u64,
    /// Modification time in UTC Unix seconds (0 = no timestamp).
    pub mtime: u64,
}

const _: () = assert!(core::mem::size_of::<Statx>() == 24);
const _: () = assert!(core::mem::align_of::<Statx>() == 8);

/// Result of `SYS_FS_INFO`: 24 bytes, `repr(C)`, no padding. Root FAT
/// capacity in bytes, computed from the BPB cluster count and the in-memory
/// FAT (a cluster is free when its entry is 0); `used_bytes` is total minus
/// free, so reserved/bad clusters count as used.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsInfo {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
}

const _: () = assert!(core::mem::size_of::<FsInfo>() == 24);
const _: () = assert!(core::mem::align_of::<FsInfo>() == 8);

/// `ioctl` requests for the console tty (Linux x86_64 values).
/// `TCGETS`/`TCSETS` copy one [`Termios`] through the user pointer `arg`.
/// `TIOCGPGRP`/`TIOCSPGRP` copy one `u64` process-group id through `arg`.
pub const TCGETS: u64 = 0x5401;
pub const TCSETS: u64 = 0x5402;
/// Read the console text size into one [`Winsize`]. The framebuffer console
/// reports its 8x16 cell counts (`1280x800` -> 160x50); `xpixel`/`ypixel`
/// are 0 because only the text grid is part of this console's contract.
pub const TIOCGWINSZ: u64 = 0x5413;
pub const TIOCGPGRP: u64 = 0x540f;
pub const TIOCSPGRP: u64 = 0x5410;
/// Attach the caller's session to the console as its controlling terminal.
pub const TIOCSCTTY: u64 = 0x540e;
/// Detach the caller's controlling terminal.
pub const TIOCNOTTY: u64 = 0x5422;
/// Read the global PS/2 keyboard kana-mode flag into one `u64` through the
/// user pointer `arg` (`0` off, `1` on). Accepted on the console tty input
/// handle and on a pty slave; it controls the single system-wide keyboard IME.
pub const TIOCGKANA: u64 = 0x5423;
/// Set the global PS/2 keyboard kana-mode flag from one `u64` through the
/// user pointer `arg` (`0` off, `1` on; anything else is -1). Accepted on the
/// same handles as [`TIOCGKANA`]; turning the mode off clears any pending
/// romaji prefix.
pub const TIOCSKANA: u64 = 0x5424;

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
/// no padding. `rows`/`cols` are the 8x16 character-cell counts (`1280x800`
/// -> `160x50` for the framebuffer console; a pty defaults to `80x24`);
/// `xpixel`/`ypixel` are 0 (this console exposes no pixel geometry).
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

/// Unicode replacement character used for malformed UTF-8 input/output.
pub const UTF8_REPLACEMENT: u32 = 0xFFFD;

/// Decode one UTF-8 scalar value from the start of `bytes`.
///
/// Strict: returns `None` for an empty slice, a truncated sequence, an
/// invalid continuation byte, an overlong form, a UTF-16 surrogate
/// (`U+D800..=U+DFFF`) or a value above `U+10FFFF`. Otherwise returns the
/// scalar and the number of bytes consumed (1..=4).
pub const fn utf8_decode(bytes: &[u8]) -> Option<(u32, usize)> {
    if bytes.is_empty() {
        return None;
    }
    let b0 = bytes[0];
    if b0 < 0x80 {
        return Some((b0 as u32, 1));
    }
    let (need, min, init): (usize, u32, u32) = if b0 >= 0xC2 && b0 <= 0xDF {
        (2, 0x80, (b0 & 0x1F) as u32)
    } else if b0 >= 0xE0 && b0 <= 0xEF {
        (3, 0x800, (b0 & 0x0F) as u32)
    } else if b0 >= 0xF0 && b0 <= 0xF4 {
        (4, 0x10000, (b0 & 0x07) as u32)
    } else {
        return None;
    };
    if bytes.len() < need {
        return None;
    }
    let mut cp = init;
    let mut i = 1;
    while i < need {
        let b = bytes[i];
        if b & 0xC0 != 0x80 {
            return None;
        }
        cp = (cp << 6) | (b & 0x3F) as u32;
        i += 1;
    }
    if cp < min || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF) {
        return None;
    }
    Some((cp, need))
}

/// Encode the scalar `cp` as UTF-8 into `out`, returning the byte count
/// (1..=4). Invalid scalars (above `U+10FFFF` or surrogates) return 0 and
/// leave `out` untouched.
pub const fn utf8_encode(cp: u32, out: &mut [u8; 4]) -> usize {
    if cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF) {
        return 0;
    }
    if cp < 0x80 {
        out[0] = cp as u8;
        1
    } else if cp < 0x800 {
        out[0] = 0xC0 | (cp >> 6) as u8;
        out[1] = 0x80 | (cp & 0x3F) as u8;
        2
    } else if cp < 0x10000 {
        out[0] = 0xE0 | (cp >> 12) as u8;
        out[1] = 0x80 | ((cp >> 6) & 0x3F) as u8;
        out[2] = 0x80 | (cp & 0x3F) as u8;
        3
    } else {
        out[0] = 0xF0 | (cp >> 18) as u8;
        out[1] = 0x80 | ((cp >> 12) & 0x3F) as u8;
        out[2] = 0x80 | ((cp >> 6) & 0x3F) as u8;
        out[3] = 0x80 | (cp & 0x3F) as u8;
        4
    }
}

/// Terminal column width of a Unicode scalar: 0 for C0/C1 controls, DEL and
/// the zero-width/combining ranges; 2 for East Asian Wide/Fullwidth (Hangul
/// Jamo, CJK radicals/kana/ideographs, fullwidth forms); 1 otherwise
/// (printable ASCII and unknown high codepoints).
pub const fn char_width(cp: u32) -> u8 {
    if cp < 0x20 || (cp >= 0x7F && cp <= 0x9F) {
        return 0;
    }
    // Combining marks and zero-width formatting characters (minimal set:
    // they are consumed without advancing the cursor; no glyph composing).
    if (cp >= 0x0300 && cp <= 0x036F)
        || (cp >= 0x200B && cp <= 0x200F)
        || (cp >= 0x202A && cp <= 0x202E)
        || (cp >= 0x2060 && cp <= 0x206F)
        || (cp >= 0x1DC0 && cp <= 0x1DFF)
        || (cp >= 0x20D0 && cp <= 0x20FF)
        || (cp >= 0xFE00 && cp <= 0xFE0F)
        || (cp >= 0xFE20 && cp <= 0xFE2F)
        || cp == 0xFEFF
        || (cp >= 0xE0100 && cp <= 0xE01EF)
    {
        return 0;
    }
    if (cp >= 0x1100 && cp <= 0x115F)
        || (cp >= 0x2E80 && cp <= 0x303E)
        || (cp >= 0x3040 && cp <= 0x30FF)
        || (cp >= 0x31F0 && cp <= 0x31FF)
        || (cp >= 0x3400 && cp <= 0x4DBF)
        || (cp >= 0x4E00 && cp <= 0x9FFF)
        || (cp >= 0xF900 && cp <= 0xFAFF)
        || (cp >= 0xFF01 && cp <= 0xFF60)
        || (cp >= 0xFFE0 && cp <= 0xFFE6)
    {
        return 2;
    }
    1
}

/// Byte length of the display unit at the start of `bytes`: a valid UTF-8
/// scalar, or (for malformed data) one invalid lead byte plus any following
/// continuation bytes (at most 4 total), or one run of stray continuation
/// bytes. Empty input has length 0; non-empty input always advances.
pub fn utf8_unit_len(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let b = bytes[0];
    if b < 0x80 {
        return 1;
    }
    if let Some((_, n)) = utf8_decode(bytes) {
        return n;
    }
    let mut n = 1usize;
    if b >= 0xC0 {
        while n < 4 && n < bytes.len() && (bytes[n] & 0xC0) == 0x80 {
            n += 1;
        }
    } else {
        while n < bytes.len() && (bytes[n] & 0xC0) == 0x80 {
            n += 1;
        }
    }
    n
}

/// Visual columns of one UTF-8 display unit: TAB=4; printable ASCII and
/// unknown width-1 scalars=1; wide=2; combining/zero-width=0; controls
/// (C0/C1/DEL) and malformed units=1 because viewers render them as `?`.
pub fn display_unit_width(bytes: &[u8]) -> usize {
    if bytes.len() == 1 {
        if bytes[0] == b'\t' {
            return 4;
        }
        if bytes[0] < 0x80 {
            return 1;
        }
    }
    match utf8_decode(bytes) {
        Some((cp, n)) if n == bytes.len() => {
            if cp < 0x20 || (0x7F..=0x9F).contains(&cp) {
                1
            } else {
                char_width(cp) as usize
            }
        }
        _ => 1,
    }
}

/// Visual columns of one line (no newline expected), using display units:
/// TAB is 4 columns; printable ASCII and unknown width-1 scalars are 1; East
/// Asian wide is 2; combining/zero-width is 0; control characters (C0/C1/DEL)
/// and malformed byte units are 1 column because viewers render them as `?`.
pub fn text_width(bytes: &[u8]) -> usize {
    let mut i = 0usize;
    let mut width = 0usize;
    while i < bytes.len() {
        let n = utf8_unit_len(&bytes[i..]);
        if n == 0 {
            break;
        }
        width += display_unit_width(&bytes[i..i + n]);
        i += n;
    }
    width
}

/// Length to keep after trimming an incomplete UTF-8 scalar at the end of a
/// buffer (for a truncated read). Returns `bytes.len()` when the tail is
/// complete or not a valid partial lead+continuation prefix.
pub fn utf8_trim_incomplete_len(bytes: &[u8]) -> usize {
    let n = bytes.len();
    let mut back = 1usize;
    while back <= 3 && back <= n {
        let lead = bytes[n - back];
        let need = match lead {
            0xC2..=0xDF => 2usize,
            0xE0..=0xEF => 3usize,
            0xF0..=0xF4 => 4usize,
            _ => {
                back += 1;
                continue;
            }
        };
        if back < need && bytes[n - back + 1..].iter().all(|&b| (b & 0xC0) == 0x80) {
            return n - back;
        }
        back += 1;
    }
    n
}

/// One byte of streaming UTF-8 input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Utf8Feed {
    /// A leading/continuation sequence is incomplete and retained.
    Pending,
    /// A complete scalar: canonical bytes, byte length, codepoint.
    Scalar([u8; 4], u8, u32),
    /// Malformed input. `retry` means the byte just fed interrupted an
    /// incomplete sequence and must be fed again after resetting.
    Invalid { retry: bool },
}

/// Small streaming UTF-8 decoder that retains a partial scalar across calls.
/// Callers handle ASCII bytes themselves; bytes >= 0x80 go through [`feed`].
#[derive(Clone, Copy)]
pub struct Utf8Accumulator {
    buf: [u8; 4],
    len: u8,
    need: u8,
}

impl Default for Utf8Accumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl Utf8Accumulator {
    pub const fn new() -> Self {
        Utf8Accumulator {
            buf: [0; 4],
            len: 0,
            need: 0,
        }
    }

    pub fn reset(&mut self) {
        self.len = 0;
        self.need = 0;
    }

    pub fn pending(&self) -> bool {
        self.len > 0
    }

    pub fn feed(&mut self, b: u8) -> Utf8Feed {
        if self.len > 0 {
            if (b & 0xC0) == 0x80 {
                self.buf[self.len as usize] = b;
                self.len += 1;
                if self.len == self.need {
                    let len = self.len as usize;
                    let decoded = utf8_decode(&self.buf[..len]);
                    let bytes = self.buf;
                    self.len = 0;
                    self.need = 0;
                    return match decoded {
                        Some((cp, n)) if n == len => Utf8Feed::Scalar(bytes, len as u8, cp),
                        _ => Utf8Feed::Invalid { retry: false },
                    };
                }
                return Utf8Feed::Pending;
            }
            self.len = 0;
            self.need = 0;
            return Utf8Feed::Invalid { retry: true };
        }
        if b < 0x80 {
            return Utf8Feed::Invalid { retry: false };
        }
        let need = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return Utf8Feed::Invalid { retry: false },
        };
        self.buf[0] = b;
        self.len = 1;
        self.need = need;
        Utf8Feed::Pending
    }
}

fn u16_le(data: &[u8], off: usize) -> Option<u16> {
    let b = data.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_le(data: &[u8], off: usize) -> Option<u32> {
    let b = data.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Look up an ASCII glyph in the `JF16` font asset: `Some` is the 16-byte
/// 8x16 row-major bitmap (bit 7 = leftmost pixel) for `U+0020..=U+007E`.
/// Returns `None` for other codepoints or a malformed header.
pub fn jfont_narrow(data: &[u8], cp: u32) -> Option<&[u8; 16]> {
    if !(0x20..=0x7E).contains(&cp) || data.get(0..4)? != &b"JF16"[..] {
        return None;
    }
    let off = 32usize.checked_add((cp - 0x20) as usize * 16)?;
    data.get(off..off + 16)?.try_into().ok()
}

/// Look up a wide glyph in the `JF16` font asset: `Some` is the 32-byte
/// 16x16 bitmap (16 little-endian u16 rows, bit 15 = leftmost pixel).
/// The wide index is binary-searched; malformed headers/offsets yield `None`.
pub fn jfont_wide(data: &[u8], cp: u32) -> Option<&[u8; 32]> {
    if cp > 0xFFFF
        || data.get(0..4)? != &b"JF16"[..]
        || u16_le(data, 4)? != 1
        || u16_le(data, 6)? != 95
    {
        return None;
    }
    let wide_count = u32_le(data, 8)? as usize;
    let index_off = u32_le(data, 12)? as usize;
    let glyph_off = u32_le(data, 16)? as usize;
    let cp16 = cp as u16;
    let mut lo = 0usize;
    let mut hi = wide_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let ent = index_off.checked_add(mid.checked_mul(4)?)?;
        let ent_cp = u16_le(data, ent)?;
        if ent_cp == cp16 {
            let glyph_index = u16_le(data, ent + 2)? as usize;
            let off = glyph_off.checked_add(glyph_index.checked_mul(32)?)?;
            return data.get(off..off + 32)?.try_into().ok();
        }
        if ent_cp < cp16 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    None
}

/// JDIC dictionary limits from the asset contract.
pub const JDICT_MAX_READING: usize = 48;
pub const JDICT_MAX_CANDIDATES: usize = 16;
pub const JDICT_MAX_CANDIDATE_LEN: usize = 120;
pub const JDICT_MAX_SUFFIX_CHARS: usize = 8;
pub const JDICT_MAX_SUFFIX_BYTES: usize = 24;

/// One validated dictionary index entry (borrowed from the asset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JdictEntry<'a> {
    pub reading: &'a [u8],
    pub data_off: usize,
    pub cand_count: usize,
}

fn jdict_header(data: &[u8]) -> Option<(usize, usize)> {
    if data.len() < 16 || &data[..4] != b"JDIC" {
        return None;
    }
    if u16_le(data, 4)? != 1 || u16_le(data, 6)? != 0 {
        return None;
    }
    let count = u32_le(data, 8)? as usize;
    let index_off = u32_le(data, 12)? as usize;
    if index_off < 16 {
        return None;
    }
    let table_end = index_off.checked_add(count.checked_mul(12)?)?;
    if table_end > data.len() {
        return None;
    }
    Some((count, index_off))
}

/// Return the validated index entry at `index` (strict bounds checks).
pub fn jdict_entry(data: &[u8], index: usize) -> Option<JdictEntry<'_>> {
    let (count, index_off) = jdict_header(data)?;
    if index >= count {
        return None;
    }
    let off = index_off.checked_add(index.checked_mul(12)?)?;
    let reading_off = u32_le(data, off)? as usize;
    let data_off = u32_le(data, off + 4)? as usize;
    let reading_len = u16_le(data, off + 8)? as usize;
    let cand_count = u16_le(data, off + 10)? as usize;
    if reading_len == 0 || reading_len > JDICT_MAX_READING {
        return None;
    }
    if cand_count == 0 || cand_count > JDICT_MAX_CANDIDATES || data_off > data.len() {
        return None;
    }
    let reading_end = reading_off.checked_add(reading_len)?;
    let reading = data.get(reading_off..reading_end)?;
    Some(JdictEntry {
        reading,
        data_off,
        cand_count,
    })
}

/// Strictly binary-search the sorted index for an exact reading.
pub fn jdict_lookup<'a>(data: &'a [u8], reading: &[u8]) -> Option<JdictEntry<'a>> {
    if reading.is_empty() || reading.len() > JDICT_MAX_READING {
        return None;
    }
    let (count, _) = jdict_header(data)?;
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let e = jdict_entry(data, mid)?;
        match e.reading.cmp(reading) {
            core::cmp::Ordering::Equal => return Some(e),
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
        }
    }
    None
}

/// Borrow candidate `index` (0-based) from an entry's candidate block. Each
/// candidate is a 1-byte length (1..=120) followed by that many UTF-8 bytes.
pub fn jdict_candidate<'a>(
    data: &'a [u8],
    entry: JdictEntry<'a>,
    index: usize,
) -> Option<&'a [u8]> {
    if index >= entry.cand_count {
        return None;
    }
    let mut off = entry.data_off;
    let mut k = 0usize;
    while k <= index {
        let len = *data.get(off)? as usize;
        if len == 0 || len > JDICT_MAX_CANDIDATE_LEN {
            return None;
        }
        let start = off.checked_add(1)?;
        let end = start.checked_add(len)?;
        let slice = data.get(start..end)?;
        if k == index {
            return Some(slice);
        }
        off = end;
        k += 1;
    }
    None
}

fn jdict_is_hiragana(cp: u32) -> bool {
    (0x3040..=0x309F).contains(&cp) || cp == 0x30FC
}

/// Structural validation used by host tests: header, strictly ascending
/// readings (all hiragana/ー), and fully bounded candidate blocks. Not called
/// in the kernel hot path; malformed lookups simply return `None`.
pub fn jdict_validate(data: &[u8]) -> bool {
    let Some((count, _)) = jdict_header(data) else {
        return false;
    };
    let mut prev: Option<&[u8]> = None;
    let mut i = 0usize;
    while i < count {
        let Some(e) = jdict_entry(data, i) else {
            return false;
        };
        if let Some(p) = prev {
            if p >= e.reading {
                return false;
            }
        }
        prev = Some(e.reading);
        let mut r = e.reading;
        while !r.is_empty() {
            let Some((cp, n)) = utf8_decode(r) else {
                return false;
            };
            if !jdict_is_hiragana(cp) {
                return false;
            }
            r = &r[n..];
        }
        let mut off = e.data_off;
        let mut c = 0usize;
        while c < e.cand_count {
            let Some(&len_b) = data.get(off) else {
                return false;
            };
            let len = len_b as usize;
            if len == 0 || len > JDICT_MAX_CANDIDATE_LEN {
                return false;
            }
            let Some(start) = off.checked_add(1) else {
                return false;
            };
            let Some(end) = start.checked_add(len) else {
                return false;
            };
            let Some(cand) = data.get(start..end) else {
                return false;
            };
            if core::str::from_utf8(cand).is_err() {
                return false;
            }
            off = end;
            c += 1;
        }
        i += 1;
    }
    true
}

/// Start of the valid UTF-8 scalar immediately before `pos` in `bytes`.
fn prev_utf8_scalar_start(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos == 0 || pos > bytes.len() {
        return None;
    }
    let mut s = pos - 1;
    let mut steps = 0;
    while s > 0 && (bytes[s] & 0xC0) == 0x80 && steps < 3 {
        s -= 1;
        steps += 1;
    }
    let unit = &bytes[s..pos];
    let (_, n) = utf8_decode(unit)?;
    if n == unit.len() {
        Some(s)
    } else {
        None
    }
}

/// Find the longest dictionary match ending at `cursor` in `text`. Only the
/// trailing hiragana/ー run is considered, bounded to 8 scalars / 24 bytes;
/// if the exact run is absent, progressively shorter suffixes are tried
/// (leftmost dropped first). Returns `(start_byte, entry)`.
pub fn jdict_find_suffix<'a>(
    data: &'a [u8],
    text: &[u8],
    cursor: usize,
) -> Option<(usize, JdictEntry<'a>)> {
    if cursor == 0 || cursor > text.len() {
        return None;
    }
    let mut starts = [0usize; JDICT_MAX_SUFFIX_CHARS];
    let mut count = 0usize;
    let mut p = cursor;
    while count < JDICT_MAX_SUFFIX_CHARS {
        let Some(prev) = prev_utf8_scalar_start(text, p) else {
            break;
        };
        if cursor - prev > JDICT_MAX_SUFFIX_BYTES {
            break;
        }
        let unit = &text[prev..p];
        let Some((cp, n)) = utf8_decode(unit) else {
            break;
        };
        if n != unit.len() || !jdict_is_hiragana(cp) {
            break;
        }
        starts[count] = prev;
        count += 1;
        p = prev;
    }
    if count == 0 {
        return None;
    }
    let mut idx = count;
    while idx > 0 {
        idx -= 1;
        let start = starts[idx];
        if let Some(e) = jdict_lookup(data, &text[start..cursor]) {
            return Some((start, e));
        }
    }
    None
}

/// Find the longest dictionary match within the trailing hiragana/ー run
/// ending at `cursor` (bounded to 8 scalars / 24 bytes). The whole run is
/// tried first; ties in length prefer the earliest start. This handles both
/// prefix leftovers (`きょうは` -> `きょう` + `は`) and suffix leftovers
/// (`あにほんご` -> `あ` + `にほんご`). Returns `(start, end, entry)`.
pub fn jdict_find_match<'a>(
    data: &'a [u8],
    text: &[u8],
    cursor: usize,
) -> Option<(usize, usize, JdictEntry<'a>)> {
    if cursor == 0 || cursor > text.len() {
        return None;
    }
    let mut rev_starts = [0usize; JDICT_MAX_SUFFIX_CHARS];
    let mut count = 0usize;
    let mut p = cursor;
    while count < JDICT_MAX_SUFFIX_CHARS {
        let Some(prev) = prev_utf8_scalar_start(text, p) else {
            break;
        };
        if cursor - prev > JDICT_MAX_SUFFIX_BYTES {
            break;
        }
        let unit = &text[prev..p];
        let Some((cp, n)) = utf8_decode(unit) else {
            break;
        };
        if n != unit.len() || !jdict_is_hiragana(cp) {
            break;
        }
        rev_starts[count] = prev;
        count += 1;
        p = prev;
    }
    if count == 0 {
        return None;
    }
    let mut bounds = [0usize; JDICT_MAX_SUFFIX_CHARS + 1];
    let mut i = 0usize;
    while i < count {
        bounds[i] = rev_starts[count - 1 - i];
        i += 1;
    }
    bounds[count] = cursor;
    let mut len = count;
    while len >= 1 {
        let mut start_idx = 0usize;
        while start_idx + len <= count {
            let start = bounds[start_idx];
            let end = bounds[start_idx + len];
            if let Some(entry) = jdict_lookup(data, &text[start..end]) {
                return Some((start, end, entry));
            }
            start_idx += 1;
        }
        len -= 1;
    }
    None
}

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
/// `net_mac(buf)`: copy the active NIC's 6-byte MAC address into the
/// writable 6-byte user buffer `rdi` and return 0. Returns -1 when the
/// pointer is not writable user memory, the interface is unconfigured/
/// unsupported, or there is no NIC (`NET=0`). MAC addresses are not exposed
/// through `SYS_NET_CONFIG`.
pub const SYS_NET_MAC: u64 = 63;
/// `statx(path, out)`: extended stat. `rdi` = NUL-terminated path, `rsi` =
/// writable user pointer to a [`Statx`] (24 bytes). The output pointer is
/// validated before any filesystem work. Returns 0 or `u64::MAX` (missing
/// path, bad pointer). FAT reports the entry's modify timestamp as UTC Unix
/// seconds (2-second DOS granularity; invalid/zero DOS dates report 0).
/// Tmpfs reports its inode mtime (set on create/write/truncate and by
/// `SYS_UTIME`); procfs, devfs, the FAT root and mount points report 0.
pub const SYS_STATX: u64 = 64;
/// `utime(path, unix_secs)`: set the modify time of a regular file to UTC
/// Unix seconds. FAT stores the modify date/time (2-second granularity,
/// clamped to 1980-01-01..2107-12-31 23:59:58) and the modify/access date,
/// flushes it through the FAT transaction and `FLUSH CACHE`; tmpfs updates
/// the inode mtime. Directories, mount points, devices, procfs, the FAT root
/// and missing paths return `u64::MAX` (tmpfs directories too). Returns 0 on
/// success. An open writable FAT node's later close/commit stamps the time
/// of that commit.
pub const SYS_UTIME: u64 = 65;
/// `fs_info(out)`: copy root-FAT capacity into a [`FsInfo`] (24 bytes) at
/// the writable user pointer `rdi`. The free count is computed by scanning
/// the in-memory FAT under the BKL (O(clusters), acceptable for `df`); a
/// missing root FAT or bad pointer returns `u64::MAX`. Returns 0 on success.
pub const SYS_FS_INFO: u64 = 66;
/// `alarm(seconds)`: arm the per-process alarm timer for `seconds` seconds
/// (0 cancels; values above `u32::MAX` are clamped). On expiry `SIGALRM` is
/// posted once. Returns the remaining seconds of the previous alarm (0 when
/// none was armed), rounded up. The alarm is cleared in a `fork` child and is
/// preserved across `exec`.
pub const SYS_ALARM: u64 = 67;
/// `poll(fds, nfds, timeout_ms)`: POSIX-style readiness poll over up to
/// [`MAX_POLL_FDS`] [`PollFd`] records (`nfds` 0..=16). `timeout_ms` is a
/// signed value in `rdx`: -1 waits forever, 0 returns at once, >0 rounds up
/// to timer ticks, and any other negative value is -1. The whole array is
/// validated read/write before any work; `revents` is written back for every
/// entry. Returns the number of entries with a nonzero `revents`, 0 on
/// timeout, or -1 on bad arguments. Readiness never consumes data or a
/// connection; a blocked poll is interrupted by an unblocked signal (the
/// handler runs and the poll restarts with its original deadline).
pub const SYS_POLL: u64 = 68;
/// `env_set(name, value)`: store `NAME=value` in the CALLING process's
/// environment table (both NUL-terminated user cstrs). An EMPTY value deletes
/// the name. Returns 0, or -1 for a kernel/unmapped pointer, a name that is
/// empty, contains `=` or is [`ENV_NAME_MAX`] bytes or longer, a value that
/// is [`ENV_VALUE_MAX`] bytes or longer, a delete of a missing name, or a new
/// name while the table is full. `fork` copies the table, `spawn` gives the
/// child the parent's copy, `exec` keeps it, and a fresh slot starts empty.
/// The kernel itself never reads it (policy lives in user space); nothing is
/// passed on the child's stack.
pub const SYS_ENV_SET: u64 = 69;
/// `env_get(name, buf, len)`: copy the calling process's value for `name`
/// plus its NUL into `buf` and return the value length without the NUL. -1
/// for a missing name, a bad pointer, or `len` smaller than the value plus
/// its NUL (nothing is written then).
pub const SYS_ENV_GET: u64 = 70;
/// `env_dump(idx, buf, len)`: copy the idx-th used entry of the calling
/// process's environment as `NAME=value` plus NUL into `buf` (entries are
/// enumerated in slot order) and return the line length without the NUL.
/// `idx` past the last entry returns 0 (the terminator); -1 for a bad
/// pointer or a too-small `len`.
pub const SYS_ENV_DUMP: u64 = 71;
/// `fstatx(fd, *mut Statx)`: copy the 24-byte [`Statx`] of an open descriptor
/// into `out` (the output pointer is validated writable before any
/// filesystem work) and return 0. Regular files match `SYS_STATX` for the
/// same path: FAT reports the directory entry's committed size and modify
/// time (an unlinked open file reports its live size and mtime 0), tmpfs the
/// live inode size and mtime, procfs the open snapshot's length (mtime 0),
/// and devfs size 0/mtime 0. A directory fd reports `KIND_DIR`, size 0,
/// mtime 0. -1 for a bad/read-only output pointer, a closed/bad descriptor,
/// or a descriptor that is neither a regular file nor a directory (std fds,
/// pipes, pty, sockets).
pub const SYS_FSTATX: u64 = 72;
/// `getppid()`: return the caller's parent pid (0 when started directly by
/// the kernel `run` path, when the parent exited, or when there is no parent).
/// `fork`/`spawn` children start with the creator's pid; when a parent exits
/// its children's `ppid` becomes 0. Never fails.
pub const SYS_GETPPID: u64 = 73;
/// `truncate(path, len)`: change the size of the regular file at `path` to
/// `len` bytes. Supported for FAT and tmpfs files only; directories, mount
/// points, devfs/procfs and missing paths are -1. Shrinking frees the
/// trailing clusters/pages (FAT follows the commit order: the directory entry
/// is made durable before the tail chain is freed); growing zero-fills the
/// new region (FAT new clusters are zeroed before the size is updated; tmpfs
/// pages are zeroed and the limit is 64 pages = 256 KiB). `len` above
/// `u32::MAX` on FAT or above 256 KiB on tmpfs is -1. Returns 0 or -1.
pub const SYS_TRUNCATE: u64 = 74;
/// `ftruncate(fd, len)`: like [`SYS_TRUNCATE`] on an open descriptor, which
/// must be writable and refer to a regular FAT or tmpfs file (a read-only fd,
/// directory, devfs/procfs, pipe, socket, pty or bad fd is -1). The size
/// change is committed immediately, so `SYS_STATX`/`SYS_FSTATX` observe it
/// before `close`. Returns 0 or -1.
pub const SYS_FTRUNCATE: u64 = 75;
/// `getrandom(buf, len)`: fill the writable user range `[buf, buf+len)` with
/// random bytes and return `len` (0 for `len == 0`). The range is validated
/// writable before any byte is written (no demand paging: kernel, unmapped
/// and read-only addresses are -1). The kernel uses CPUID-checked
/// RDRAND/RDSEED when available and otherwise a ChaCha20 DRBG seeded from
/// timer ticks, TSC and pid; no heap, no locks, never panics.
pub const SYS_GETRANDOM: u64 = 76;
/// `fsync(fd)`: make the file's dirty data/metadata durable. For a FAT file
/// this commits the open node, flushes the FAT copies/FSInfo and issues AHCI
/// FLUSH CACHE; tmpfs, procfs, devfs, directory and other open descriptors
/// have no persistent dirty state and return 0. A bad/closed fd is -1.
pub const SYS_FSYNC: u64 = 77;
/// `getsockname(fd, out)`: write the socket's local `SockAddr` (8 bytes:
/// `ip`, `port`, `flags = 0`) to the writable user pointer `out` and return
/// 0. `ip` is the configured interface address (0 when unconfigured); a UDP
/// socket reports its bound port or 0 when unbound, a TCP stream reports its
/// bound/ephemeral local port (0 when unbound/closed) and a listener its
/// listening port. A bad fd, non-socket fd, invalid/read-only pointer or
/// closed socket is -1.
pub const SYS_GETSOCKNAME: u64 = 78;
/// `clone(entry, arg, stack_top)`: create a new thread in the caller's
/// process. The new thread shares the caller's address space, fd table,
/// signal dispositions, cwd/env/shm handles and process identity (`getpid`
/// returns the same process id), starts at user `entry` with `rdi = arg` and
/// `rsp = stack_top` (16-byte aligned, below `USER_TOP`) and has its own
/// kernel stack and TLS base (initially 0). The caller receives the new
/// thread's unique tid (`> 0`), or -1 when no slot is free or an argument is
/// invalid. Threads consume the 16 process slots. A multithreaded process
/// cannot `fork` (-1); `exec` terminates the other threads first.
pub const SYS_CLONE: u64 = 79;
/// `futex(uaddr, op, val, timeout_ms)`: wait on / wake a 32-bit word in user
/// memory. `op` is `FUTEX_WAIT` or `FUTEX_WAKE`. The word must be a present,
/// readable, 4-byte-aligned user address within one page (no demand paging);
/// the wait key is its physical address, so mappings of the same shared
/// frame in different address spaces match. `FUTEX_WAIT` returns 0 when
/// woken, -2 (`FUTEX_TIMEOUT`) when `timeout_ms > 0` expires, -1 when the
/// word does not equal `val` (or on a bad pointer/op). `timeout_ms = 0`
/// waits forever. `FUTEX_WAKE` wakes up to `val` waiters and returns the
/// number woken (0..=`val`).
pub const SYS_FUTEX: u64 = 80;
/// `futex` operation: wait while `*uaddr == val`.
pub const FUTEX_WAIT: u64 = 0;
/// `futex` operation: wake up to `val` waiters on `uaddr`.
pub const FUTEX_WAKE: u64 = 1;
/// `futex` `FUTEX_WAIT` timeout return value (like `WAIT_ANY_TIMEOUT`).
pub const FUTEX_TIMEOUT: i64 = -2;
/// `set_tls(base)`: set the calling thread's FS base (IA32_FS_BASE) to
/// `base` (a canonical user address below `USER_TOP`; 0 clears it) so
/// `fs:`-relative user accesses use it. The value is saved/restored across
/// context switches; new threads start at 0. Returns 0 or -1.
pub const SYS_SET_TLS: u64 = 81;
/// `exit_group(code)`: terminate every thread of the calling process and
/// record `code` as the process exit status (reaped by `wait`). The caller
/// does not return.
pub const SYS_EXIT_GROUP: u64 = 82;
/// Environment table capacity per process. The table lives in the process
/// slot (static `.data`, ~4.6 KiB per slot, ~72 KiB = 18 frames across the
/// 16 slots).
pub const ENV_MAX: usize = 16;
/// Name buffer size per entry (31 bytes + NUL room).
pub const ENV_NAME_MAX: usize = 32;
/// Value buffer size per entry (255 bytes + NUL room).
pub const ENV_VALUE_MAX: usize = 256;

/// DHCP lease default (seconds) used when a server omits option 51.
pub const DHCP_DEFAULT_LEASE_SECS: u32 = 86_400;

/// Effective DHCP renewal timers in seconds: `(T1, T2)` from the lease time
/// and options 58 (T1) / 59 (T2), with 0 meaning "option absent". Defaults are
/// T1 = lease / 2 and T2 = 7/8 lease; T2 is clamped to the lease and T1 to T2
/// (T1 is at least 1 s for a positive lease). A zero lease yields `(0, 0)`.
pub const fn dhcp_lease_timers(lease: u32, t1_opt: u32, t2_opt: u32) -> (u32, u32) {
    if lease == 0 {
        return (0, 0);
    }
    let mut t2 = if t2_opt != 0 {
        t2_opt
    } else {
        // floor(lease * 7 / 8) without overflowing u32 at large leases
        let eighth = lease / 8 + if lease & 7 != 0 { 1 } else { 0 };
        lease - eighth
    };
    if t2 > lease {
        t2 = lease;
    }
    if t2 == 0 {
        t2 = 1;
    }
    let mut t1 = if t1_opt != 0 { t1_opt } else { lease / 2 };
    if t1 == 0 {
        t1 = 1;
    }
    if t1 > t2 {
        t1 = t2;
    }
    (t1, t2)
}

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

/// One `SYS_POLL` record (Linux-compatible layout, 8 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PollFd {
    /// Descriptor (negative values are ignored and get `revents = 0`).
    pub fd: i32,
    /// Requested events (`POLLIN`/`POLLOUT`).
    pub events: i16,
    /// Returned readiness (`POLLIN`, `POLLOUT`, `POLLERR`, `POLLHUP`,
    /// `POLLNVAL`).
    pub revents: i16,
}
const _: () = assert!(core::mem::size_of::<PollFd>() == 8);
const _: () = assert!(core::mem::align_of::<PollFd>() == 4);
/// Maximum number of descriptors one `SYS_POLL` call accepts.
pub const MAX_POLL_FDS: usize = 16;
/// `poll` readiness bit: data (or EOF/error) may be read.
pub const POLLIN: i16 = 1;
/// `poll` readiness bit: writing will not block.
pub const POLLOUT: i16 = 4;
/// `poll` error condition (broken pipe/peer closed for writing).
pub const POLLERR: i16 = 8;
/// `poll` hangup (read EOF / peer closed).
pub const POLLHUP: i16 = 0x10;
/// `poll` invalid descriptor.
pub const POLLNVAL: i16 = 0x20;
