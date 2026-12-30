//! Ring-3 process slots, the round-robin scheduler and the ring-0 -> ring-3
//! entry path.
//!
//! Up to `MAX_PROCS` processes share the CPUs (each CPU runs one at a time; all
//! kernel work is serialized by the BKL, see `bkl.rs`). Each slot owns its user
//! PML4, kernel stack, fds and demand-paging state. Every IDT stub saves a
//! full frame on the current slot's kernel stack; `handle_interrupt` returns
//! the frame RSP to resume from, so the scheduler can switch frames by
//! returning another slot's saved RSP. Slot kernel stacks live in the shared
//! PML4[511] window and are visible from every user address space, so a CR3
//! switch never unmaps the stack the switch runs on.
//!
//! Lifecycle: a process exits (or is killed) into `Zombie` when its parent
//! (`ppid`, a pid) is still live, otherwise into `Dead`. A parent reaps a
//! Zombie with `wait` (`wait_child`), on its *own* kernel stack and CR3; the
//! slot's user AS, kernel stack and fds are freed then. Dead slots (orphans,
//! Zombies whose parent exited) are freed lazily by `reap_dead` from the next
//! `load`/`wait` of a running process, so a long-lived process (the user
//! shell) never exhausts the slots. Whatever is still Dead or Zombie when the
//! batch ends is freed in bulk by `cleanup_all_dead`, after switching back to
//! the boot stack and kernel CR3. A slot's resources are never freed while
//! its stack or CR3 is in use (`destroy_slot`).
use crate::print;

use crate::fd::FdTable;
use crate::frames::{self, alloc_frame, free_frame};
use crate::gdt::{USER_CODE_SEL, USER_DATA_SEL};
use crate::idt::{CpuRegs, InterruptFrame};
use crate::paging::{NX, PCD, PRESENT, WRITABLE};
use crate::tty::TtyKind;
use alloc::vec::Vec;
use common::{
    BootInfo, PollFd, SigFrame, Termios, WaitSpec, Winsize, CONT_TAG, FUTEX_TIMEOUT, FUTEX_WAIT,
    FUTEX_WAKE, ISIG, MAX_WAIT_ANY, MMAP_BASE, MMAP_END, MMAP_MAX_BYTES, NSIG, PAGE_SIZE,
    PHYSMAP_BASE, PROT_READ, PROT_WRITE, SIGALRM, SIGCHLD, SIGCONT, SIGFRAME_SIZE, SIGFRAME_STATUS,
    SIGINT, SIGKILL, SIGPIPE, SIGQUIT, SIGSTOP, SIGTERM, SIGTSTP, SIGTTIN, SIGTTOU, SIGUSR1,
    SIG_DFL, SIG_HUP, SIG_IGN, SPAWN_PGID_INHERIT, SPAWN_PGID_NEW, SPAWN_PGID_NEW_FG, STOP_TAG,
    USER_TOP, WAIT_ANY_CHILD, WAIT_ANY_INPUT, WAIT_ANY_PIPE, WAIT_ANY_SOCKET, WCONTINUED, WNOHANG,
    WUNTRACED,
};
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};
use kcore::elf::Image;
use kcore::path::{comm_from_path, Cwd, COMM_MAX};
use kcore::vma::VmaTable;

const USER: u64 = 1 << 2;
const HUGE: u64 = 1 << 7;
/// Physical-address bits [51:12] of a table entry (flags, NX and the software
/// bits 9-11 / 52+ are excluded).
const PTE_ADDR: u64 = 0x000f_ffff_ffff_f000;

/// Software PTE bit (bits 52-58 are ignored by hardware) marking a 2 MiB leaf
/// that maps *device* memory. `destroy` must never return such a leaf's frame
/// to the allocator: the framebuffer was never allocated from it, and freeing
/// it would hand out device memory as RAM.
const DEV_NOFREE: u64 = 1 << 52;

/// Software PTE bit 9 (ignored by hardware; `PTE_ADDR` excludes it): copy on
/// write. Set by `fork` on every page that was writable and is now shared, in
/// BOTH address spaces, together with W cleared. A write fault (or a kernel
/// write through `copy_to_user`) on such a page gets a private copy
/// (`cow_break`); the bit therefore also means "writable in principle".
/// `mprotect` to read-only clears it, `mprotect` to writable sets it instead
/// of W while the frame is shared.
const PTE_COW: u64 = 1 << 9;

/// Software PTE bit 10: a shared-memory mapping. Its frame is intentionally
/// shared (the object holds a base reference and every mapping a share), so
/// `mprotect` back to writable must restore `WRITABLE` directly instead of
/// marking the page copy-on-write. `fork` still sets `PTE_COW` on these pages
/// like on any other writable leaf, so a forked mapping breaks CoW on write.
const PTE_SHARED: u64 = 1 << 10;

/// User stack: top at this address; 2 pages are mapped initially and rest
/// are demand-mapped on ring-3 faults down to `USER_STACK_FLOOR`.
const USER_STACK_TOP: u64 = 0x0000_0000_7fff_f000;
const USER_STACK_PAGES: u64 = 2;

/// User heap window: 64 MiB starting at 512 MiB, well clear of the ELF image
/// (0x400000) and the user stack (top 0x7ffff000). `brk` only moves the break;
/// pages are mapped on first touch by the page-fault path.
const USER_HEAP_BASE: u64 = 0x0000_0000_2000_0000;
const USER_HEAP_MAX: u64 = 64 << 20;

/// Initial user-stack mapping: 2 pages (8 KiB) below `USER_STACK_TOP`.
const USER_STACK_INITIAL_LOW: u64 = USER_STACK_TOP - USER_STACK_PAGES * 0x1000;
/// Demand stack growth is capped at 64 additional pages (256 KiB).
const USER_STACK_MAX_GROWTH: u64 = 64 * 0x1000;
const USER_STACK_FLOOR: u64 = USER_STACK_INITIAL_LOW - USER_STACK_MAX_GROWTH;

/// Per-slot kernel stacks in the shared PML4[511] window. Slot `i` occupies
/// `[stack_top(i) - 8*4KiB, stack_top(i))`; the 0x20000 stride leaves a
/// 96 KiB guard gap below each stack. The stacks are mapped in the *kernel*
/// tables, so every user PML4 sees them through the shared slot 511.
const KERNEL_STACK_TOP: u64 = 0xffff_ffff_ff00_0000;
const KERNEL_STACK_PAGES: u64 = 8;
const KERNEL_STACK_STRIDE: u64 = 0x2_0000;

/// Number of process slots (and the `run` argument limit). Sixteen slots'
/// kernel stacks occupy `[0xffffffffff000000 - 15*0x20000 - 0x8000,
/// 0xffffffffff000000)` = `0xfffffffffee18000..0xffffffffff000000`: still
/// inside the single 2 MiB page-table range
/// `0xfffffffffee00000..0xffffffffff000000` (so no extra page tables), far
/// above the AHCI ABAR (`0xffffffffc0000000`) and the heap, and below the DF
/// stack (`0xffffffffff0fc000..`).
pub const MAX_PROCS: usize = 16;
/// `Sched::current` sentinel: no process owns the CPU (shell context).
const NO_CURRENT: usize = MAX_PROCS;
/// `Sched::current` while a CPU idles in the scheduler (`percpu::CUR_IDLE`).
const IDLE_CURRENT: usize = crate::percpu::CUR_IDLE;
const _: () = assert!(IDLE_CURRENT == MAX_PROCS + 1);
/// `Process::on_cpu` of a slot that is not Running.
const NO_CPU: u8 = 0xff;
/// `Process::leader_slot` of a free slot (no thread group).
const NO_LEADER: u8 = 0xff;

/// argv limits for a new process (enforced on the `spawn` path): at most this
/// many arguments, each at most `MAX_ARG_LEN` bytes including the NUL, and at
/// most `MAX_ARGV_BYTES` bytes of strings in total (NULs included).
pub const MAX_ARGC: usize = 16;
pub const MAX_ARG_LEN: usize = 256;
pub const MAX_ARGV_BYTES: usize = 4096;

/// Exit status recorded for a ring-3 fault kill is `FAULT_STATUS_BASE + vector`
/// (128 + 14 = 142 for a page fault), mirroring the shell convention of
/// 128 + signal. A program can still `exit` with the same number; the status
/// is a single u64, not a tagged union.
const FAULT_STATUS_BASE: u64 = 128;

// A default signal action that terminates ends the process with status
// `FAULT_STATUS_BASE + signo` (SIGINT 130, SIGKILL 137, SIGUSR1 138, SIGTERM
// 143).

/// Double-fault handler stack (IST1): 4 pages just above the kernel stack
/// window. Mapped once into the kernel tables and shared with every user
/// space via PML4[511], so the #DF handler runs no matter which CR3 is active
/// when the double fault fires — including with a broken RSP0.
const DF_STACK_TOP: u64 = 0xffff_ffff_ff10_0000;
const DF_STACK_PAGES: u64 = 4;

/// Why a Blocked slot is not schedulable.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// `read(0)` found no complete line; woken by any keyboard IRQ and the
    /// syscall is re-executed (the caller rewound `rip`).
    Stdin,
    /// A raw `read` with `VMIN=0, VTIME>0` is waiting for the first byte or
    /// the deadline. The input IRQ wakes it for data; the timer wakes it once
    /// `timer::ticks() >= until_tick`. The deadline lives in the tty, so the
    /// restarted syscall does not extend it.
    TtyTimeout { until_tick: u64 },
    /// `sleep`; woken by the timer once `timer::ticks() >= until_tick`. The
    /// syscall already completed (`rax = 0`), so no re-execution.
    Sleep { until_tick: u64 },
    /// `wait(pid)`: children exist but none is a Zombie yet. `0` = any child,
    /// otherwise that child's pid. Woken when a matching child exits; the
    /// syscall is re-executed (the caller rewound `rip`).
    Child(u64),
    /// `read` on an empty pipe that still has writers; woken (by
    /// `wake_pipe`) when data arrives or the last writer closes. The
    /// syscall is re-executed.
    PipeRead(u64),
    /// `write` to a full pipe that still has readers; woken when it is
    /// drained or the last reader closes. The syscall is re-executed.
    PipeWrite(u64),
    /// `recvfrom` on a socket with nothing queued; woken (by `wake_udp`) when
    /// a datagram is delivered to socket `n`. The syscall is re-executed.
    Udp(u64),
    /// `connect` on a TCP stream: waiting for SYN-ACK or failure. Woken by
    /// `wake_tcp` when the handshake completes or the connection errors; the
    /// syscall is re-executed.
    TcpConnect(u64),
    /// `accept` on a TCP listener with an empty accept queue. Woken when a
    /// connection is queued; the syscall is re-executed.
    TcpAccept(u64),
    /// `read` on a TCP stream with no queued data and no EOF/error yet.
    TcpRead(u64),
    /// `write` on a TCP stream whose TX ring is full.
    TcpWrite(u64),
    /// `input` with no queued event; woken by any keyboard/mouse event. The
    /// syscall is re-executed.
    Input,
    /// `ping`: waiting for an ICMP echo reply or timeout. Woken by
    /// `wake_ping` when a matching reply arrives and by the timer once
    /// `until_tick` has passed; the syscall is re-executed.
    Ping { until_tick: u64 },
    /// `wait_any`: armed entries and deadline live in `Process::wait_any`;
    /// woken when a watched object becomes ready or the deadline expires. The
    /// syscall is re-executed on wake.
    Any,
    /// `poll`: armed deadline lives in `Process::poll_*`; woken when any
    /// descriptor readiness may have changed (every wake hook wakes poll
    /// waiters) or the deadline expires. The syscall is re-executed.
    Poll,
    /// `read` on the pty master with an empty output ring; woken when the
    /// slave writes/echoes or closes. The syscall is re-executed.
    PtyMasterRead,
    /// `write` on the pty master with a full input ring; woken when the slave
    /// consumes input or closes. The syscall is re-executed.
    PtyMasterWrite,
    /// `read` on the pty slave with no input; woken when the master writes or
    /// closes (and by a foreground-group change). The syscall is re-executed.
    PtySlaveRead,
    /// Raw pty slave read with `VMIN=0, VTIME>0` waiting for its deadline.
    PtySlaveTimeout { until_tick: u64 },
    /// `write` on the pty slave with a full output ring; woken when the master
    /// reads or closes. The syscall is re-executed.
    PtySlaveWrite,
    /// `futex` WAIT blocked on a matching word; woken by `wake_futex` (result
    /// 0) or the timer deadline (result `FUTEX_TIMEOUT`). The syscall is
    /// re-executed with the result stored in `Process::futex_*`.
    Futex,
    /// `exec` from a multithreaded process: waiting for the other threads
    /// (marked `exec_kill`) to terminate, then the syscall restarts and
    /// replaces the image single-threaded. Woken when a sibling exits.
    Exec,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Runnable,
    Running,
    Blocked(Wait),
    /// Stopped by SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU: alive but never picked by
    /// `pick_next`, with no CPU. Its saved `frame_rsp` is the ring-3 resume
    /// frame. SIGKILL makes it Runnable (it then dies through the normal
    /// `deliver_signals`/`terminate_current` on its own stack, so its fds
    /// close at exit, not at reap); SIGCONT makes it Runnable and continues
    /// it. Any other signal stays pending until the continue.
    Stopped,
    /// The thread-group leader exited (`SYS_EXIT`) while other threads are
    /// still alive. Not schedulable, not alive and not reapable: it keeps the
    /// shared process state (PML4, fd handle, shm/cwd/env, signal
    /// dispositions) until the last thread exits, at which point it becomes
    /// `Zombie`/`Dead` and is reaped by the parent like any process.
    LeaderExited,
    /// Exited with a live parent: only `pid`, `ppid`, `pgid`, `exit_code` and
    /// the still-allocated resources remain until the parent reaps it.
    Zombie,
    Dead,
}

impl State {
    /// Runnable, Running or Blocked: the process can execute right now.
    fn is_live(self) -> bool {
        matches!(self, State::Runnable | State::Running | State::Blocked(_))
    }

    /// Runnable, Running, Blocked or Stopped: the process exists, can be
    /// signalled and keeps a batch alive. Zombie/Dead/Free do not.
    fn is_alive(self) -> bool {
        self.is_live() || self == State::Stopped
    }
}

struct Process {
    state: State,
    /// Process id (thread-group id): monotonic from 1, never reused within a
    /// boot. Every thread of a process carries the same `pid`; `getpid`,
    /// `kill`, `wait` and process-group/tty operations use it. 0 = free slot.
    pid: u64,
    /// Per-thread id: unique and monotonic (the leader's `tid` equals its
    /// `pid`; `clone` returns the new thread's tid). Not used as a process
    /// id by `kill`/`wait`.
    tid: u64,
    /// Slot index of the thread-group leader (the slot holding the shared
    /// process state). `NO_LEADER` for a free slot; the leader's own value is
    /// its own slot index.
    leader_slot: u8,
    /// IA32_FS_BASE of this thread (TLS): set by `SYS_SET_TLS`, saved and
    /// restored at every context switch (`activate`/`go_idle`).
    fs_base: u64,
    /// Process name derived from the executable basename (sanitized ASCII,
    /// NUL-padded; set at load/exec, copied by fork, cleared at teardown).
    comm: [u8; COMM_MAX],
    /// Parent's pid, 0 when started by the kernel shell's `run` or after the
    /// parent exited (orphan). Pids are never reused, so a stale `ppid` can
    /// never name a different process.
    ppid: u64,
    /// Process group id (a pid; 0 only in a free slot). `spawn`/`fork` set or
    /// inherit it, `setpgid` moves the process, `kill(-pgid)` and the console
    /// foreground group address the whole group.
    pgid: u64,
    /// Session id (a pid; 0 = the boot session). A child inherits it from
    /// `fork`/`spawn`, `exec` keeps it, and `setsid` starts a new session
    /// (`sid = pgid = pid`). Pids are never reused, so a stale sid can never
    /// name a different process.
    sid: u64,
    /// The controlling terminal: `Some(Console)`, `Some(Pty)`, or `None`.
    /// The boot session starts with the console, `fork`/`spawn` copy it,
    /// `exec` keeps it, `setsid` clears it, and `destroy_slot` resets it.
    /// `/dev/tty` open is console-only; a session leader that owns a terminal
    /// posts SIGHUP on exit or `TIOCNOTTY`.
    ctty: Option<TtyKind>,
    /// Exit status recorded when the process dies: the `rdi` passed to
    /// `SYS_EXIT`, or `FAULT_STATUS_BASE + vector` for a ring-3 fault kill.
    /// Teardown does not clear it (`wait_child` reads it before freeing);
    /// `load` resets it for the next occupant. `run` uses `Sched::batch_code`.
    exit_code: u64,
    /// Physical address of the user PML4 (0 when the slot is free).
    pml4: u64,
    /// Per-process file descriptors (std fds are installed on creation).
    fds: FdTable,
    /// User heap window base and current page-aligned break.
    heap_base: u64,
    brk: u64,
    /// Lowest currently mapped user-stack page; lowered by demand growth.
    stack_low: u64,
    /// Anonymous `mmap` areas (see `vma.rs`); pages inside are mapped on
    /// first touch and freed by `munmap` or with the address space.
    vmas: VmaTable,
    /// Open shared-memory handles: `0` = free, otherwise `object index + 1`.
    shm: [u8; crate::shm::MAX_SHM_HANDLES],
    /// Armed `wait_any` request (entries, count, deadline; `deadline = 0`
    /// means infinite). Used by wake scans under the BKL, no allocation.
    wait_any: WaitAny,
    /// Absolute tick deadline of the process's `alarm(2)` timer (0 = none).
    alarm_deadline: u64,
    /// Armed `poll` deadline (0 = infinite while `poll_armed`).
    poll_deadline: u64,
    poll_armed: bool,
    /// Physical frames of the slot's kernel stack.
    kstack: [u64; KERNEL_STACK_PAGES as usize],
    kstack_mapped: bool,
    /// Saved IDT-frame RSP to resume from: a synthetic iretq frame before the
    /// first run, then the frame captured on every preemptive switch.
    frame_rsp: u64,
    /// Signals: pending set, blocked mask, handlers (see `SigState`). Posted
    /// from IRQ1/serial (Ctrl-C/Ctrl-Z), `SYS_KILL` and the exit of a child
    /// (SIGCHLD); acted on only by `deliver_signals` just before the slot
    /// would resume in ring 3.
    sig: SigState,
    /// Signal that stopped the slot (`State::Stopped`), 0 otherwise.
    stop_sig: u64,
    /// A stop/continue event was already handed to the parent by `wait`
    /// (each event is reported once; cleared by the next stop/continue).
    notified_stop: bool,
    notified_cont: bool,
    /// Current directory: an absolute, lexically normalized path
    /// (`path::resolve_path`). Inherited by `spawn` and `fork`, kept by
    /// `exec`; a new `run` process starts at `/`.
    cwd: Cwd,
    /// Environment (`kcore::env::EnvTable`): plain Copy, inherited by
    /// `spawn` and `fork`, kept by `exec`, empty for a fresh `run` slot and
    /// reset at teardown. The kernel never reads it; the `SYS_ENV_*` calls
    /// are the only mutators, on the owning process.
    env: kcore::env::EnvTable,
    /// Index of the CPU the slot is Running on (`NO_CPU` otherwise): a signal
    /// posted to it needs that CPU to enter the kernel (reschedule IPI).
    on_cpu: u8,
    /// `exec` in a multithreaded process asked this thread to terminate
    /// (set on the siblings of the exec caller, never on the caller).
    exec_kill: bool,
    /// Leader slot only: an `exit_group`/process-fatal event was requested
    /// for the whole thread group; every thread terminates at its next safe
    /// point with `group_exit_code`.
    group_exit: bool,
    group_exit_code: u64,
    /// Per-thread futex wait state (`Wait::Futex`): armed while the thread is
    /// blocked/restarting, keyed by the physical address of the user word.
    /// `futex_result`: 0 = still waiting, 1 = woken, 2 = timed out.
    futex_armed: bool,
    futex_key: u64,
    futex_deadline: u64,
    futex_result: u8,
}

/// Armed `wait_any` state stored in a process slot (plain `Copy` data).
#[derive(Clone, Copy)]
struct WaitAny {
    entries: [WaitSpec; MAX_WAIT_ANY],
    count: u8,
    /// Timer tick deadline; 0 = infinite (while `armed`).
    deadline: u64,
    armed: bool,
}

impl WaitAny {
    const fn new() -> Self {
        WaitAny {
            entries: [WaitSpec { kind: 0, id: 0 }; MAX_WAIT_ANY],
            count: 0,
            deadline: 0,
            armed: false,
        }
    }
}

/// Outcome of `wait_any`.
pub enum WaitAnyResult {
    /// Lowest-index ready entry.
    Ready(u64),
    /// Deadline passed (or `timeout_ms` was 0 and nothing was ready).
    Timeout,
    /// Block the caller as `Wait::Any`.
    Block,
    /// Bad arguments.
    Error,
}

impl Process {
    const fn new() -> Self {
        Process {
            state: State::Free,
            pid: 0,
            tid: 0,
            leader_slot: NO_LEADER,
            fs_base: 0,
            comm: [0; COMM_MAX],
            ppid: 0,
            pgid: 0,
            sid: 0,
            ctty: Some(TtyKind::Console),
            exit_code: 0,
            pml4: 0,
            fds: FdTable::new(),
            heap_base: 0,
            brk: 0,
            stack_low: 0,
            vmas: VmaTable::new(),
            shm: [0; crate::shm::MAX_SHM_HANDLES],
            wait_any: WaitAny::new(),
            alarm_deadline: 0,
            poll_deadline: 0,
            poll_armed: false,
            kstack: [0; KERNEL_STACK_PAGES as usize],
            kstack_mapped: false,
            frame_rsp: 0,
            sig: SigState::new(),
            stop_sig: 0,
            notified_stop: false,
            notified_cont: false,
            cwd: Cwd::root(),
            env: kcore::env::EnvTable::new(),
            on_cpu: NO_CPU,
            exec_kill: false,
            group_exit: false,
            group_exit_code: 0,
            futex_armed: false,
            futex_key: 0,
            futex_deadline: 0,
            futex_result: 0,
        }
    }
}

/// Per-process signal state. Signals are `common::SIG*` numbers (1..NSIG), the
/// masks hold bit `1 << signo`. Plain `Copy` data (no allocation: it is used
/// from the IRQ tail).
#[derive(Clone, Copy)]
struct SigState {
    /// Posted, not yet delivered. Never contains a signal whose disposition
    /// is "ignore" (`post_signal` drops those) except after a later
    /// `sigaction` changed it (cleared there).
    pending: u32,
    /// The blocked set (signal mask): a pending signal in it is not
    /// deliverable and does not wake a blocked process. Extended by
    /// `setup_handler` with the signal whose handler runs and restored from
    /// `SigFrame::old_mask` by `sigreturn`; `SYS_SIGPROCMASK` reads and edits
    /// it. Never contains SIGKILL.
    blocked: u32,
    /// `SIG_DFL` (0), `SIG_IGN` (1) or a user handler address, per signal.
    handler: [u64; NSIG],
    /// User address of the handler's return trampoline, per signal.
    restorer: [u64; NSIG],
}

impl SigState {
    const fn new() -> Self {
        SigState {
            pending: 0,
            blocked: 0,
            handler: [SIG_DFL; NSIG],
            restorer: [0; NSIG],
        }
    }

    /// `exec`: handlers point into the old image, so they revert to the
    /// default; the blocked set and pending signals are kept (POSIX: the mask
    /// and the pending set survive `execve`; a signal whose handler was
    /// running stays blocked, exactly as its mask says).
    fn on_exec(&mut self) {
        for i in 0..NSIG {
            if self.handler[i] > SIG_IGN {
                self.handler[i] = SIG_DFL;
            }
            self.restorer[i] = 0;
        }
    }

    /// Posting `sig` does nothing: it is ignored explicitly, or by default
    /// (SIGCHLD). SIGKILL is never ignored.
    fn ignores(&self, sig: u64) -> bool {
        let h = self.handler[sig as usize];
        sig != SIGKILL && (h == SIG_IGN || (h == SIG_DFL && sig == SIGCHLD))
    }
}

/// A signal number the kernel supports.
fn sig_valid(sig: u64) -> bool {
    matches!(
        sig,
        SIG_HUP
            | SIGINT
            | SIGQUIT
            | SIGKILL
            | SIGUSR1
            | SIGPIPE
            | SIGALRM
            | SIGTERM
            | SIGCHLD
            | SIGCONT
            | SIGSTOP
            | SIGTSTP
            | SIGTTIN
            | SIGTTOU
    )
}

/// Bit mask of every supported signal.
const SIG_MASK: u32 = (1 << SIG_HUP)
    | (1 << SIGINT)
    | (1 << SIGQUIT)
    | (1 << SIGKILL)
    | (1 << SIGUSR1)
    | (1 << SIGPIPE)
    | (1 << SIGALRM)
    | (1 << SIGTERM)
    | (1 << SIGCHLD)
    | (1 << SIGCONT)
    | (1 << SIGSTOP)
    | (1 << SIGTSTP)
    | (1 << SIGTTIN)
    | (1 << SIGTTOU);

/// Signals whose default action stops the process.
const STOP_SIGNALS: u32 = (1 << SIGSTOP) | (1 << SIGTSTP) | (1 << SIGTTIN) | (1 << SIGTTOU);

/// Signals that can never be blocked (removed from every applied set).
const UNBLOCKABLE: u32 = (1 << SIGKILL) | (1 << SIGSTOP);

struct Sched {
    slots: [Process; MAX_PROCS],
    /// Index of the Running slot, or `NO_CURRENT` while the shell runs.
    current: usize,
    /// PID given to the next loaded process (starts at 1, only increases).
    next_pid: u64,
    /// Framebuffer location (boot constant, set once by `init`).
    fb_addr: u64,
    fb_size: u64,
    fb_stride: u64,
    fb_width: u32,
    fb_height: u32,
    fb_rshift: u32,
    fb_gshift: u32,
    fb_bshift: u32,
    /// Pids loaded by the current `run` batch (0 = unused entry) and their
    /// exit status, recorded by `terminate_current`. `run` reports from here
    /// because a batch process's slot may already be reaped and reused.
    batch_pid: [u64; MAX_PROCS],
    batch_code: [u64; MAX_PROCS],
    /// The one console tty: foreground group and Ctrl-Z policy
    /// (`kernel/src/tty.rs`). `batch_active` below is separate: it gates the
    /// kernel-shell `run` batch, not the terminal.
    tty: crate::tty::Tty,
    /// A `run` batch is in flight (processes may exist on any CPU). The
    /// wake hooks and the Ctrl-C hook act only while it is.
    batch_active: bool,
    /// No live slot is left: the boot CPU must return to the shell.
    batch_done: bool,
}

struct SchedCell(UnsafeCell<Sched>);
// SAFETY: every access happens with the big kernel lock held (`bkl.rs`; the
// boot CPU holds it from boot), so one CPU at a time. Every access goes
// through this cell's raw pointer.
unsafe impl Sync for SchedCell {}
static SCHED: SchedCell = SchedCell(UnsafeCell::new(Sched {
    slots: [const { Process::new() }; MAX_PROCS],
    current: NO_CURRENT,
    next_pid: 1,
    fb_addr: 0,
    fb_size: 0,
    fb_stride: 0,
    fb_width: 0,
    fb_height: 0,
    fb_rshift: 0,
    fb_gshift: 0,
    fb_bshift: 0,
    batch_pid: [0; MAX_PROCS],
    batch_code: [0; MAX_PROCS],
    tty: crate::tty::Tty::new(),
    batch_active: false,
    batch_done: false,
}));

/// Some slot is Runnable (recomputed at every BKL release): an idle CPU may
/// skip the lock for its own tick while this is false.
static ANY_RUNNABLE: AtomicBool = AtomicBool::new(false);
/// Mirror of `Sched::batch_done` for the lock-free idle fast path.
static BATCH_DONE: AtomicBool = AtomicBool::new(false);

/// Boot-stack rsp / kernel CR3 saved by `scheduler_start` and consumed by
/// `finish_scheduler` (written from assembly, read via raw pointers).
static mut SHELL_RSP: u64 = 0;
static mut SHELL_CR3: u64 = 0;

fn sched() -> &'static mut Sched {
    crate::bkl::assert_held();
    // SAFETY: sole accessor; the caller holds the BKL.
    unsafe { &mut *SCHED.0.get() }
}

/// IA32_FS_BASE MSR (user TLS base). The kernel uses no GS/FS state of its
/// own; each thread's FS base is saved into its slot when it leaves the CPU
/// and written back when it is dispatched.
const IA32_FS_BASE: u32 = 0xC000_0100;

unsafe fn read_fs_base() -> u64 {
    let lo: u32;
    let hi: u32;
    asm!(
        "rdmsr",
        in("ecx") IA32_FS_BASE,
        out("eax") lo,
        out("edx") hi,
        options(nostack, preserves_flags)
    );
    (lo as u64) | ((hi as u64) << 32)
}

unsafe fn write_fs_base(base: u64) {
    let lo = base as u32;
    let hi = (base >> 32) as u32;
    asm!(
        "wrmsr",
        in("ecx") IA32_FS_BASE,
        in("eax") lo,
        in("edx") hi,
        options(nostack, preserves_flags)
    );
}

/// Save the outgoing Running thread's FS base into its slot (no-op in idle or
/// shell context).
fn save_outgoing_fs_base(s: &mut Sched) {
    let cur = s.current;
    if cur < MAX_PROCS {
        // SAFETY: ring 0 with the BKL held; the MSR is architectural.
        let base = unsafe { read_fs_base() };
        s.slots[cur].fs_base = base;
    }
}

/// Copy the process-wide fields of slot `src` to every other live/LeaderExited
/// thread of its group. Threads replicate these plain-data fields (rather than
/// indirecting through the leader) so the existing single-threaded paths read
/// their own slot; every mutation site calls this under the BKL. Per-thread
/// state (state, tid, kstack, frame, signal pending/blocked, wait/poll/futex,
/// TLS, exec_kill) is never touched, and `env` has its own helper because it
/// is 4.6 KiB.
fn sync_group_fields(s: &mut Sched, src: usize) {
    let leader = s.slots[src].leader_slot;
    let pml4 = s.slots[src].pml4;
    let comm = s.slots[src].comm;
    let ppid = s.slots[src].ppid;
    let pgid = s.slots[src].pgid;
    let sid = s.slots[src].sid;
    let ctty = s.slots[src].ctty;
    let heap_base = s.slots[src].heap_base;
    let brk = s.slots[src].brk;
    let stack_low = s.slots[src].stack_low;
    let vmas = s.slots[src].vmas;
    let shm = s.slots[src].shm;
    let cwd = s.slots[src].cwd;
    let alarm_deadline = s.slots[src].alarm_deadline;
    let handler = s.slots[src].sig.handler;
    let restorer = s.slots[src].sig.restorer;
    for j in 0..MAX_PROCS {
        if j == src {
            continue;
        }
        let q = &mut s.slots[j];
        if q.leader_slot != leader || !(q.state.is_alive() || q.state == State::LeaderExited) {
            continue;
        }
        q.pml4 = pml4;
        q.comm = comm;
        q.ppid = ppid;
        q.pgid = pgid;
        q.sid = sid;
        q.ctty = ctty;
        q.heap_base = heap_base;
        q.brk = brk;
        q.stack_low = stack_low;
        q.vmas = vmas;
        q.shm = shm;
        q.cwd = cwd;
        q.alarm_deadline = alarm_deadline;
        q.sig.handler = handler;
        q.sig.restorer = restorer;
    }
}

/// Copy the process environment table to every other live/LeaderExited thread
/// of `src`'s group (only `env_set` changes it; 4.6 KiB per sibling).
fn sync_group_env(s: &mut Sched, src: usize) {
    let leader = s.slots[src].leader_slot;
    let env = s.slots[src].env;
    for j in 0..MAX_PROCS {
        if j == src {
            continue;
        }
        let q = &mut s.slots[j];
        if q.leader_slot == leader && (q.state.is_alive() || q.state == State::LeaderExited) {
            q.env = env;
        }
    }
}

/// True when `cur`'s process has another live thread besides `cur`.
fn group_has_other_alive(s: &Sched, cur: usize) -> bool {
    let pid = s.slots[cur].pid;
    s.slots
        .iter()
        .enumerate()
        .any(|(j, q)| j != cur && q.pid == pid && q.state.is_alive())
}

/// Idle CPUs with nothing to do may skip the BKL; false when a slot is
/// Runnable or the batch just ended (the boot CPU must go back to the shell).
pub fn work_pending() -> bool {
    ANY_RUNNABLE.load(Ordering::Relaxed) || BATCH_DONE.load(Ordering::Relaxed)
}

pub fn batch_done() -> bool {
    BATCH_DONE.load(Ordering::Relaxed)
}

/// Just took the BKL: `Sched::current` becomes this CPU's `current`.
pub fn bkl_acquired(cpu_current: usize) {
    sched().current = cpu_current;
}

/// Called by the IDT stub (and `scheduler_start`) once `rsp` stands on the
/// frame this CPU resumes: save this CPU's `current`, recompute the wake-up
/// hints, give the BKL back, then (after unlock, fire-and-forget) send the
/// reschedule IPIs that are owed: to every CPU a signal was posted to and, when
/// work is waiting, to ONE idle CPU.
#[unsafe(no_mangle)]
pub extern "sysv64" fn bkl_release() {
    let me = crate::percpu::this_index();
    let cpu = crate::percpu::cpu_at(me);
    let (runnable, done) = {
        let s = sched();
        cpu.current.store(s.current, Ordering::Relaxed);
        (
            s.slots.iter().any(|p| p.state == State::Runnable),
            s.batch_done,
        )
    };
    ANY_RUNNABLE.store(runnable, Ordering::Relaxed);
    BATCH_DONE.store(done, Ordering::Relaxed);
    cpu.holds.store(false, Ordering::Relaxed);
    crate::bkl::unlock();
    if !crate::smp::active() {
        return;
    }
    let mut woke_idle = !runnable;
    for i in 0..crate::smp::online_count() {
        if i == me {
            continue;
        }
        let c = crate::percpu::cpu_at(i);
        let kicked = c.kick.load(Ordering::Relaxed);
        let idle_wake =
            !woke_idle && c.idle.load(Ordering::Relaxed) && !c.woken.load(Ordering::Relaxed);
        if kicked || (done && i == 0) || idle_wake {
            // The IPI may fail (ICR busy): then the obligations stay (the
            // kick flag is only cleared once it was sent) and the next
            // release or the CPU's tick retries.
            if crate::apic::send_ipi(c.apic_id.load(Ordering::Relaxed), crate::irq::VEC_RESCHED) {
                c.kick.store(false, Ordering::Relaxed);
                if idle_wake {
                    // This idle CPU now has its wake-up: a second Runnable
                    // slot goes to another idle CPU.
                    c.woken.store(true, Ordering::Relaxed);
                    woke_idle = true;
                }
            }
        }
    }
}

/// Sole access point for the running PCB.
fn pcb() -> &'static mut Process {
    let s = sched();
    assert!(s.current < MAX_PROCS, "process: no current process");
    &mut s.slots[s.current]
}

/// Top of `slot`'s kernel stack.
fn stack_top(slot: usize) -> u64 {
    KERNEL_STACK_TOP - slot as u64 * KERNEL_STACK_STRIDE
}

/// Virtual range of `slot`'s always-mapped kernel stack (when mapped).
pub fn kernel_stack_range(slot: usize) -> (u64, u64) {
    let top = stack_top(slot);
    (top - KERNEL_STACK_PAGES * 0x1000, top)
}

/// Virtual range of the boot CPU's #DF IST stack.
pub fn df_stack_range() -> (u64, u64) {
    (DF_STACK_TOP - DF_STACK_PAGES * 0x1000, DF_STACK_TOP)
}

/// Copy the boot framebuffer description. The mapping is installed for every
/// user address space by `build_user_as` (USER read/write, PCD, DEV_NOFREE).
pub fn fb_info() -> common::FbInfo {
    let s = sched();
    common::FbInfo {
        addr: s.fb_addr,
        size: s.fb_size,
        stride_px: s.fb_stride,
        width: s.fb_width,
        height: s.fb_height,
        rshift: s.fb_rshift,
        gshift: s.fb_gshift,
        bshift: s.fb_bshift,
        bpp: 32,
    }
}

/// Virtual range that can hold a user stack (demand-grown pages inside it are
/// not necessarily present; readers must use `copy_from_user`).
pub fn user_stack_range() -> (u64, u64) {
    (USER_STACK_FLOOR, USER_STACK_TOP)
}

/// Set boot constants and allocate the permanent double-fault IST stack.
/// Called once from kernel_main, after the frame allocator is up and while
/// the kernel CR3 is active.
pub fn init(bi: &BootInfo) {
    let s = sched();
    s.fb_addr = bi.fb_addr;
    s.fb_size = bi.fb_size;
    s.fb_stride = bi.fb_stride_px;
    s.fb_width = bi.fb_width as u32;
    s.fb_height = bi.fb_height as u32;
    s.fb_rshift = bi.fb_rshift;
    s.fb_gshift = bi.fb_gshift;
    s.fb_bshift = bi.fb_bshift;
    s.current = NO_CURRENT;

    for i in 0..DF_STACK_PAGES {
        let phys = alloc_frame().expect("process: out of frames for the DF stack");
        unsafe {
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = crate::paging::map_page(
                DF_STACK_TOP - (i + 1) * 0x1000,
                phys,
                PRESENT | WRITABLE | NX,
            ) {
                panic!("process: {}", e);
            }
        }
    }
    crate::gdt::set_ist0(DF_STACK_TOP);
}

pub fn current_cr3() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v & !0xfff
}

/// The running process's descriptor table. Sole mutable accessor (the syscall
/// path runs with IF off except inside fd::read's blocking wait, which never
/// touches the table from interrupt context).
pub fn fds() -> &'static mut FdTable {
    &mut pcb().fds
}

/// The one console tty (`kernel/src/tty.rs`), under the BKL. Callers must not
/// hold another `Sched` borrow across this accessor.
pub fn console_tty() -> &'static mut crate::tty::Tty {
    let s = sched();
    &mut s.tty
}

/// Whether the console tty's `ISIG` is on: Ctrl-C/Ctrl-Z signal the
/// foreground group instead of becoming input bytes.
pub fn console_isig() -> bool {
    console_tty().termios().lflag & ISIG != 0
}

/// Does the current process have the public console as its controlling
/// terminal? `/dev/tty` is console-only in P10 (a pty controlling terminal
/// does not open it; use the pty slave fd instead).
pub fn has_ctty() -> bool {
    let s = sched();
    s.current < MAX_PROCS && s.slots[s.current].ctty == Some(TtyKind::Console)
}

/// The current process's controlling terminal, if any.
pub fn current_ctty_tty() -> Option<TtyKind> {
    let s = sched();
    if s.current >= MAX_PROCS {
        return None;
    }
    s.slots[s.current].ctty
}

/// A pty pair was finally closed: drop any process's controlling-terminal
/// marker for that pair so a later reuse cannot alias an old session.
pub fn clear_ctty_for_pty(idx: u8) {
    let s = sched();
    let target = Some(TtyKind::Pty(idx));
    for p in s.slots.iter_mut() {
        if p.ctty == target {
            p.ctty = None;
        }
    }
}

/// Foreground process group of `kind`'s tty given a live `Sched` borrow.
fn tty_fg(s: &Sched, kind: TtyKind) -> u64 {
    match kind {
        TtyKind::Console => s.tty.fg_pgrp(),
        TtyKind::Pty(idx) => crate::pty::fg_pgrp(idx),
    }
}

pub fn tty_termios_for(kind: TtyKind) -> Termios {
    match kind {
        TtyKind::Console => sched().tty.termios(),
        TtyKind::Pty(idx) => crate::pty::termios(idx),
    }
}

pub fn tty_set_termios_for(kind: TtyKind, t: Termios) {
    match kind {
        TtyKind::Console => sched().tty.set_termios(t),
        TtyKind::Pty(idx) => crate::pty::set_termios(idx, t),
    }
}

pub fn tty_winsize_for(kind: TtyKind) -> Option<Winsize> {
    match kind {
        TtyKind::Console => crate::console::size().map(|(cols, rows)| Winsize {
            rows,
            cols,
            xpixel: 0,
            ypixel: 0,
        }),
        TtyKind::Pty(idx) => Some(crate::pty::winsize(idx)),
    }
}

/// `TIOCSCTTY` on `kind`: attach the caller's session as its controlling
/// terminal. The caller must be that session's leader, not already have a
/// controlling terminal, and the terminal must be owned by nobody or by this
/// session. A leader's attach applies to every slot in its session.
pub fn tty_setsid_owner_for(kind: TtyKind) -> bool {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return false;
    }
    let (sid, pid, ctty) = {
        let p = &s.slots[cur];
        (p.sid, p.pid, p.ctty)
    };
    if sid != pid || ctty.is_some() {
        return false;
    }
    let owner = match kind {
        TtyKind::Console => s.tty.owner_sid(),
        TtyKind::Pty(idx) => crate::pty::owner_sid(idx),
    };
    if owner != 0 && owner != sid {
        return false;
    }
    for q in s.slots.iter_mut() {
        if q.sid == sid {
            q.ctty = Some(kind);
        }
    }
    match kind {
        TtyKind::Console => s.tty.set_owner_sid(sid),
        TtyKind::Pty(idx) => crate::pty::set_owner_sid(idx, sid),
    }
    true
}

/// `TIOCNOTTY` on `kind`: detach the caller's controlling terminal. A session
/// leader detaches every slot in its session, posts SIGHUP to that terminal's
/// foreground group and releases ownership; a non-leader clears only itself.
pub fn tty_relinquish_for(kind: TtyKind) -> bool {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS || s.slots[cur].ctty != Some(kind) {
        return false;
    }
    let sid = s.slots[cur].sid;
    let pid = s.slots[cur].pid;
    if sid == pid {
        for q in s.slots.iter_mut() {
            if q.sid == sid {
                q.ctty = None;
            }
        }
        let fg = tty_fg(s, kind);
        post_group(s, fg, SIG_HUP);
        let owner = match kind {
            TtyKind::Console => s.tty.owner_sid(),
            TtyKind::Pty(idx) => crate::pty::owner_sid(idx),
        };
        if owner == sid {
            match kind {
                TtyKind::Console => s.tty.set_owner_sid(0),
                TtyKind::Pty(idx) => crate::pty::set_owner_sid(idx, 0),
            }
        }
    } else {
        // ctty is process-wide (replicated across the thread group).
        for q in s.slots.iter_mut() {
            if q.pid == pid && (q.state.is_alive() || q.state == State::LeaderExited) {
                q.ctty = None;
            }
        }
    }
    true
}

/// Close every descriptor flagged `FD_CLOEXEC` (`exec`, after the new image
/// is committed). The references are taken out of the table first and dropped
/// outside any borrow: a last-reference drop can commit a FAT file or wake a
/// blocked pipe peer. Syscall context with IF=0, like `close`/`dup2`
/// (invariant 12).
pub fn close_on_exec() {
    let refs = pcb().fds.take_cloexec();
    for f in refs.into_iter().flatten() {
        let _ = crate::fd::release(f);
    }
}

/// Drop every open shared-memory handle (`exec`, after the new image is
/// committed). The last reference to an object releases its base frames.
pub fn close_shm_on_exec() {
    let s = sched();
    let cur = s.current;
    let mut handles = core::mem::replace(&mut s.slots[cur].shm, [0; crate::shm::MAX_SHM_HANDLES]);
    crate::shm::release_handles(&mut handles);
    sync_group_fields(s, cur);
}

/// `SYS_BRK`: move the page-aligned heap break inside the fixed window.
/// `addr == 0` queries. No page is mapped here; first touches fault and are
/// resolved by `try_demand_page`, so an untouched break costs no frames.
pub fn brk(addr: u64) -> Result<u64, &'static str> {
    let s = sched();
    let cur = s.current;
    if addr == 0 {
        return Ok(s.slots[cur].brk);
    }
    let new = addr.checked_add(0xfff).ok_or("brk: address overflow")? & !0xfff;
    let limit = USER_HEAP_BASE + USER_HEAP_MAX;
    if new < USER_HEAP_BASE || new > limit {
        return Err("brk: address outside the user heap window");
    }
    s.slots[cur].brk = new;
    sync_group_fields(s, cur);
    Ok(new)
}

/// `prot` values `mmap`/`mprotect` accept: readable, optionally writable.
/// `PROT_NONE` (0) and anything with `PROT_EXEC` (W^X) are rejected.
fn prot_ok(prot: u64) -> bool {
    prot == PROT_READ || prot == PROT_READ | PROT_WRITE
}

/// Validate `[addr, addr + len)` for `munmap`/`mprotect`: page-aligned `addr`,
/// `len` > 0 rounded up to whole pages, inside the mmap window.
fn window_range(addr: u64, len: u64) -> Result<(u64, u64), &'static str> {
    if addr & 0xfff != 0 || len == 0 {
        return Err("mmap: bad address or length");
    }
    let end = len
        .checked_add(0xfff)
        .and_then(|l| addr.checked_add(l & !0xfff))
        .ok_or("mmap: range overflow")?;
    if addr < MMAP_BASE || end > MMAP_END {
        return Err("mmap: range outside the mmap window");
    }
    Ok((addr, end))
}

/// 2 MiB-rounded range of the framebuffer (mapped 1:1 into every user PML4
/// as huge leaves); `mmap` never hands out addresses that touch it.
fn fb_avoid() -> (u64, u64) {
    let s = sched();
    if s.fb_size == 0 {
        return (0, 0);
    }
    (
        s.fb_addr & !0x1f_ffff,
        (s.fb_addr + s.fb_size + 0x1f_ffff) & !0x1f_ffff,
    )
}

/// `SYS_MMAP`: reserve `len` bytes (rounded up to pages) of anonymous,
/// zero-filled memory in the mmap window. Nothing is mapped or allocated
/// here; the first touch of each page faults it in (`try_demand_page`).
pub fn mmap(hint: u64, len: u64, prot: u64) -> Result<u64, &'static str> {
    if !prot_ok(prot) {
        return Err("mmap: unsupported protection");
    }
    if len == 0 || len > MMAP_MAX_BYTES {
        return Err("mmap: bad length");
    }
    let len = (len + 0xfff) & !0xfff;
    let avoid = fb_avoid();
    let s = sched();
    let cur = s.current;
    let p = &mut s.slots[cur];
    if p.vmas.total() + len > MMAP_MAX_BYTES {
        return Err("mmap: per-process limit reached");
    }
    let start = if hint == 0 {
        p.vmas.find_free(len, avoid).ok_or("mmap: no free range")?
    } else {
        let end = hint.checked_add(len).ok_or("mmap: range overflow")?;
        if hint & 0xfff != 0 || hint < MMAP_BASE || end > MMAP_END {
            return Err("mmap: bad hint");
        }
        if !p.vmas.is_free(hint, end) || (hint < avoid.1 && end > avoid.0) {
            return Err("mmap: hint range is not free");
        }
        hint
    };
    if !p.vmas.insert(start, start + len, prot) {
        return Err("mmap: area table full");
    }
    sync_group_fields(s, cur);
    Ok(start)
}

/// `SYS_MUNMAP`: remove `[addr, addr + len)` from the areas (all-or-nothing:
/// a split needs a free table entry), free every present page in it, then
/// give back the page-table frames the range no longer needs (`reclaim_tables`).
pub fn munmap(addr: u64, len: u64) -> Result<(), &'static str> {
    let (start, end) = window_range(addr, len)?;
    let s = sched();
    let cur = s.current;
    let p = &mut s.slots[cur];
    let old = p.vmas;
    if !p.vmas.remove(start, end) {
        return Err("mmap: area table full");
    }
    let pml4 = p.pml4;
    let mut changed = false;
    for v in old.as_slice() {
        let (lo, hi) = (v.start.max(start), v.end.min(end));
        let mut page = lo;
        while page < hi {
            // SAFETY: the process's own PML4 is active (syscall context).
            if let Some(pte) = unsafe { leaf_slot(pml4, page) } {
                let e = unsafe { *pte };
                if e & PRESENT != 0 {
                    // Shared (forked) frames only lose one owner. Frames are
                    // freed before the shootdown but cannot be reused while
                    // this CPU holds the BKL; the shootdown runs before the
                    // BKL is released.
                    frames::release(e & PTE_ADDR);
                    unsafe { *pte = 0 };
                    unsafe {
                        asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags))
                    };
                    changed = true;
                }
            }
            page += 0x1000;
        }
    }
    // SAFETY: the process's own PML4 is active (syscall context).
    if unsafe { reclaim_tables(pml4, start, end) } {
        // Freed PT/PD/PDPT frames may still be named by cached paging-structure
        // entries (PDE/PDPTE caches), which a per-page `invlpg` of the leaves
        // does not reliably drop for ranges whose leaves were never present.
        // A frame reused as anything else would then be walked as a table, so
        // flush everything (CR3 reload) before this call returns.
        changed = true;
    }
    sync_group_fields(s, cur);
    if changed {
        crate::percpu::tlb_shootdown();
    }
    Ok(())
}

fn table_empty(t: &[u64; 512]) -> bool {
    t.iter().all(|&e| e == 0)
}

/// Free the page-table frames under `[start, end)` that are now completely
/// empty, bottom up: a PT whose 512 entries are zero (its PD entry is
/// cleared), then the PD, then the PDPT the same way. Returns whether
/// anything was freed. Only user slots (< 256) are looked at, never PML4
/// itself and never the slots shared with the kernel (256, 511). The range is
/// inside the mmap window, whose PTs/PDs are not shared with the ELF, heap or
/// stack (those sit in PDPT entries 0 and 1), and a table that still holds any
/// entry is kept, so emptiness is sufficient. `destroy` only walks what is
/// still linked, so nothing is freed twice. Page-table frames are never
/// shared between processes (fork builds its own), so `free_frame` is right.
unsafe fn reclaim_tables(root: u64, start: u64, end: u64) -> bool {
    let mut freed = false;
    let l4 = ptable(root);
    let mut g = start & !0x3fff_ffff; // one PDPT entry = 1 GiB
    while g < end {
        let i4 = ((g >> 39) & 0x1ff) as usize;
        let i3 = ((g >> 30) & 0x1ff) as usize;
        let e4 = l4[i4];
        if i4 < 256 && e4 & PRESENT != 0 {
            let l3 = ptable(e4 & PTE_ADDR);
            let e3 = l3[i3];
            if e3 & PRESENT != 0 && e3 & HUGE == 0 {
                let l2 = ptable(e3 & PTE_ADDR);
                let hi = (g + 0x4000_0000).min(end);
                let mut r = g.max(start & !0x1f_ffff);
                while r < hi {
                    let i2 = ((r >> 21) & 0x1ff) as usize;
                    let e2 = l2[i2];
                    if e2 & PRESENT != 0 && e2 & HUGE == 0 && table_empty(ptable(e2 & PTE_ADDR)) {
                        l2[i2] = 0;
                        free_frame(e2 & PTE_ADDR);
                        freed = true;
                    }
                    r += 0x20_0000;
                }
                if table_empty(l2) {
                    l3[i3] = 0;
                    free_frame(e3 & PTE_ADDR);
                    freed = true;
                    if table_empty(l3) {
                        l4[i4] = 0;
                        free_frame(e4 & PTE_ADDR);
                    }
                }
            }
        }
        g += 0x4000_0000;
    }
    freed
}

/// `SYS_MPROTECT`: change the protection of `[addr, addr + len)`, which must
/// be covered by areas. Present pages get their W bit updated at once; pages
/// not yet touched pick the new protection up from the area when they fault.
pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<(), &'static str> {
    if !prot_ok(prot) {
        return Err("mprotect: unsupported protection");
    }
    let (start, end) = window_range(addr, len)?;
    let s = sched();
    let cur = s.current;
    let p = &mut s.slots[cur];
    if !p.vmas.protect(start, end, prot) {
        return Err("mprotect: range not mapped or area table full");
    }
    let pml4 = p.pml4;
    let mut changed = false;
    let mut page = start;
    while page < end {
        if let Some(pte) = unsafe { leaf_slot(pml4, page) } {
            let e = unsafe { *pte };
            if e & PRESENT != 0 {
                let new = if prot & PROT_WRITE == 0 {
                    e & !(WRITABLE | PTE_COW)
                } else if e & PTE_COW != 0 && frames::is_shared(e & PTE_ADDR) {
                    // Shared with a forked relative: writable only through a
                    // copy on the first write.
                    (e & !WRITABLE) | PTE_COW
                } else if e & PTE_SHARED != 0 {
                    // A shm mapping stays shared with its other mappings; its
                    // frame is intentionally shared.
                    (e | WRITABLE) & !PTE_COW
                } else if frames::is_shared(e & PTE_ADDR) {
                    (e & !WRITABLE) | PTE_COW
                } else {
                    (e | WRITABLE) & !PTE_COW
                };
                if new != e {
                    unsafe { *pte = new };
                    unsafe {
                        asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags))
                    };
                    changed = true;
                }
            }
        }
        page += 0x1000;
    }
    sync_group_fields(s, cur);
    if changed {
        crate::percpu::tlb_shootdown();
    }
    Ok(())
}

/// Open a shared-memory object for the caller (`SYS_SHM_OPEN`); the syscall
/// layer has already validated the name/flags.
pub fn shm_open(name: &[u8], size: u64, flags: u64) -> Option<u64> {
    let s = sched();
    let cur = s.current;
    let r = crate::shm::open(name, size, flags, &mut s.slots[cur].shm);
    if r.is_some() {
        sync_group_fields(s, cur);
    }
    r
}

/// Close one of the caller's shared-memory handles.
pub fn shm_close(id: u64) -> bool {
    let s = sched();
    let cur = s.current;
    let ok = crate::shm::close(&mut s.slots[cur].shm, id);
    if ok {
        sync_group_fields(s, cur);
    }
    ok
}

/// Clear + release the first `mapped` mappings starting at `start` (shm_map
/// rollback), then reclaim page tables over the whole `span`-page reserved
/// range that the rollback emptied (including tables created by a failed
/// `map_user`).
fn shm_unmap_pages(pml4: u64, start: u64, mapped: usize, span: usize) {
    for i in 0..mapped {
        let va = start + i as u64 * PAGE_SIZE;
        // SAFETY: the caller's own PML4 is active in syscall context.
        unsafe {
            if let Some(pte) = leaf_slot(pml4, va) {
                let e = *pte;
                if e & PRESENT != 0 {
                    let phys = e & PTE_ADDR;
                    *pte = 0;
                    asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags));
                    frames::release(phys);
                }
            }
        }
    }
    // SAFETY: the caller's own PML4 is active in syscall context.
    let reclaimed =
        span > 0 && unsafe { reclaim_tables(pml4, start, start + span as u64 * PAGE_SIZE) };
    if mapped > 0 || reclaimed {
        crate::percpu::tlb_shootdown();
    }
}

/// `SYS_SHM_MAP`: create a read-write VMA in the mmap window (same rules and
/// limits as anonymous `mmap`) and map every object page immediately through
/// `frames::share` + `map_user` (RW, NX, user). All-or-nothing: a failure
/// unmaps and releases everything and leaves the VMA table unchanged.
pub fn shm_map(id: u64, hint: u64) -> Result<u64, &'static str> {
    let avoid = fb_avoid();
    let s = sched();
    let cur = s.current;
    let p = &mut s.slots[cur];
    let oi = crate::shm::object_of(&p.shm, id).ok_or("shm: handle not open")?;
    let pages = crate::shm::pages(oi).ok_or("shm: bad object")?;
    let len = pages as u64 * PAGE_SIZE;
    if p.vmas.total() + len > MMAP_MAX_BYTES {
        return Err("mmap: per-process limit reached");
    }
    let start = if hint == 0 {
        p.vmas.find_free(len, avoid).ok_or("mmap: no free range")?
    } else {
        let end = hint.checked_add(len).ok_or("mmap: range overflow")?;
        if hint & 0xfff != 0 || hint < MMAP_BASE || end > MMAP_END {
            return Err("mmap: bad hint");
        }
        if !p.vmas.is_free(hint, end) || (hint < avoid.1 && end > avoid.0) {
            return Err("mmap: hint range is not free");
        }
        hint
    };
    let mut mapped = 0usize;
    while mapped < pages {
        let phys = crate::shm::frame(oi, mapped).ok_or("shm: bad object")?;
        if !frames::share(phys) {
            shm_unmap_pages(p.pml4, start, mapped, pages);
            return Err("shm: frame reference count overflow");
        }
        let va = start + mapped as u64 * PAGE_SIZE;
        // SAFETY: user mmap window, fresh leaf; active PML4 is the caller's.
        if let Err(e) = unsafe {
            map_user(
                p.pml4,
                va,
                phys,
                PRESENT | WRITABLE | USER | NX | PTE_SHARED,
            )
        } {
            frames::release(phys);
            shm_unmap_pages(p.pml4, start, mapped, pages);
            return Err(e);
        }
        unsafe { asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags)) };
        mapped += 1;
    }
    if !p.vmas.insert(start, start + len, PROT_READ | PROT_WRITE) {
        shm_unmap_pages(p.pml4, start, pages, pages);
        return Err("shm: area table full");
    }
    sync_group_fields(s, cur);
    Ok(start)
}

/// Resolve a write to a copy-on-write page of the ACTIVE address space `root`
/// at `va`: with no other owner of the frame just make the PTE writable,
/// otherwise copy the 4 KiB into a fresh frame, map that writable and drop one
/// owner of the old frame. `Ok(false)` = not a copy-on-write page (a real
/// protection fault); `Err` = out of frames. Callers: the user write-fault
/// path and `validate_user_range` (kernel writes into user memory). IF=0,
/// lock-free like the rest of the fault path.
unsafe fn cow_break(root: u64, va: u64) -> Result<bool, &'static str> {
    if va >= common::USER_TOP {
        return Ok(false);
    }
    let Some(pte) = leaf_slot(root, va) else {
        return Ok(false);
    };
    let e = *pte;
    if e & (PRESENT | USER) != (PRESENT | USER) || e & PTE_COW == 0 || e & WRITABLE != 0 {
        return Ok(false);
    }
    let old = e & PTE_ADDR;
    if !frames::is_shared(old) {
        *pte = (e | WRITABLE) & !(PTE_COW | PTE_SHARED);
    } else {
        let new = alloc_frame().ok_or("out of frames for a copy-on-write page")?;
        core::ptr::copy_nonoverlapping(
            (PHYSMAP_BASE + old) as *const u8,
            (PHYSMAP_BASE + new) as *mut u8,
            PAGE_SIZE as usize,
        );
        *pte = ((e & !PTE_ADDR & !(PTE_COW | PTE_SHARED)) | WRITABLE) | new;
        frames::release(old);
    }
    let page = va & !0xfff;
    asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
    // The address space may be running on another CPU (threads): drop stale
    // translations before the old frame can be reused after the BKL opens.
    crate::percpu::tlb_shootdown();
    Ok(true)
}

/// Pointer to the 4 KiB leaf PTE for `virt` under `root`, or `None` when an
/// upper level is missing or a huge leaf is in the way.
unsafe fn leaf_slot(root: u64, virt: u64) -> Option<*mut u64> {
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let e4 = ptable(root)[idx(39)];
    if e4 & PRESENT == 0 {
        return None;
    }
    let e3 = ptable(e4 & PTE_ADDR)[idx(30)];
    if e3 & PRESENT == 0 || e3 & HUGE != 0 {
        return None;
    }
    let e2 = ptable(e3 & PTE_ADDR)[idx(21)];
    if e2 & PRESENT == 0 || e2 & HUGE != 0 {
        return None;
    }
    Some(&mut ptable(e2 & PTE_ADDR)[idx(12)] as *mut u64)
}

/// Address of the page table living at physical address `phys` (physmap).
unsafe fn ptable(phys: u64) -> &'static mut [u64; 512] {
    &mut *((PHYSMAP_BASE + phys) as *mut [u64; 512])
}

fn new_user_pml4() -> Option<u64> {
    let pml4 = alloc_frame()?;
    let kcr3 = current_cr3();
    unsafe {
        ptable(pml4).fill(0);
        // Share the whole higher half: kernel image, physmap (slot 256) and
        // everything else in slot 511 (incl. the process kernel stack once it
        // is mapped into the kernel tables below).
        ptable(pml4)[256] = ptable(kcr3)[256];
        ptable(pml4)[511] = ptable(kcr3)[511];
    }
    Some(pml4)
}

/// Map one 4 KiB page into the table set rooted at `root`, creating
/// intermediate tables from fresh frames where needed. Returns Err on OOM or
/// when the leaf is already present; an existing leaf PTE is never
/// overwritten. `virt` is guaranteed to be in the lower half by the ELF/user
pub(crate) unsafe fn map_user(
    root: u64,
    virt: u64,
    phys: u64,
    flags: u64,
) -> Result<(), &'static str> {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    let p1 = ((virt >> 12) & 0x1ff) as usize;
    // Slots 256 (physmap) and 511 (kernel) are shared with the kernel tables
    // and must never be modified from the user-space builder.
    assert!(
        p4 != 256 && p4 != 511,
        "process: user map touched a shared PML4 slot"
    );

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    if l2[p2] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l2[p2] = np | PRESENT | WRITABLE | USER;
    }
    let l1 = ptable(l2[p2] & !0xfff);
    if l1[p1] & PRESENT != 0 {
        return Err("user page already mapped");
    }
    l1[p1] = (phys & !0xfff) | flags;
    Ok(())
}

/// Map one 2 MiB page into the table set rooted at `root` (framebuffer).
/// Device memory: the leaf gets DEV_NOFREE so `destroy` never frees it.
unsafe fn map_user_2m(root: u64, virt: u64, phys: u64, flags: u64) -> Result<(), &'static str> {
    let p4 = ((virt >> 39) & 0x1ff) as usize;
    let p3 = ((virt >> 30) & 0x1ff) as usize;
    let p2 = ((virt >> 21) & 0x1ff) as usize;
    assert!(
        p4 != 256 && p4 != 511,
        "process: user map touched a shared PML4 slot"
    );

    let l4 = ptable(root);
    if l4[p4] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l4[p4] = np | PRESENT | WRITABLE | USER;
    }
    let l3 = ptable(l4[p4] & !0xfff);
    if l3[p3] & PRESENT == 0 {
        let np = alloc_frame().ok_or("out of frames for user page tables")?;
        ptable(np).fill(0);
        l3[p3] = np | PRESENT | WRITABLE | USER;
    }
    let l2 = ptable(l3[p3] & !0xfff);
    if l2[p2] & PRESENT != 0 {
        return Err("user 2M page already mapped");
    }
    l2[p2] = (phys & !0x1f_ffff) | flags | PRESENT | HUGE | DEV_NOFREE;
    Ok(())
}

/// Page-fault error-code bits.
const PF_PRESENT: u64 = 1 << 0;
const PF_WRITE: u64 = 1 << 1;
const PF_USER: u64 = 1 << 2;

fn read_cr2() -> u64 {
    let v: u64;
    unsafe {
        asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

/// Resolve a ring-3 page fault by demand-mapping one zeroed page.
///
/// Called from the page-fault stub with IF=0, on the process kernel stack and
/// with the user PML4 active (so `map_user` operates on the right tables).
/// Returns `Ok(true)` when the page was mapped and the stub can `iretq` to
/// re-execute the instruction, `Ok(false)` when the fault is not a demand
/// candidate (the caller keeps the fatal `process: fault` path), and `Err`
/// when the candidate's mapping/OOM allocation failed.
pub unsafe fn try_demand_page(
    frame: *const crate::idt::InterruptFrame,
) -> Result<bool, &'static str> {
    let f = &*frame;
    // Ring-3 faults only.
    if f.cs & 3 != 3 || f.error & PF_USER == 0 {
        return Ok(false);
    }
    // Present page + write: a copy-on-write page (fork) gets its private
    // copy and the store is retried; any other protection fault (a write to a
    // `PROT_READ` mmap page, to ELF text...) stays fatal.
    if f.error & PF_PRESENT != 0 {
        if f.error & PF_WRITE == 0 {
            return Ok(false);
        }
        let p = pcb();
        if p.pml4 == 0 {
            return Ok(false);
        }
        let root = p.pml4;
        let va = read_cr2();
        match cow_break(root, va) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(e) => return Err(e),
        }
        // A sibling thread on another CPU may have broken the same CoW page
        // (or mapped it writable) after this CPU cached the old read-only
        // translation: the PTE is now writable, so flush the stale entry and
        // retry instead of treating it as a protection fault.
        if let Some(pte) = leaf_slot(root, va) {
            let e = *pte;
            if e & (PRESENT | USER | WRITABLE) == (PRESENT | USER | WRITABLE) {
                let page = va & !0xfff;
                asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // Not-present faults are demand candidates; address 0 and anything
    // outside the heap, stack and mmap areas stay fatal.
    let cr2 = read_cr2();
    if cr2 == 0 {
        return Ok(false);
    }
    let p = pcb();
    if p.pml4 == 0 {
        return Ok(false);
    }
    let page = cr2 & !0xfff;
    // Another thread of the same address space may have mapped the page after
    // this CPU took the not-present fault (both faults serialize on the BKL):
    // flush any stale translation and retry.
    if let Some(pte) = leaf_slot(p.pml4, page) {
        if *pte & PRESENT != 0 {
            asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
            return Ok(true);
        }
    }
    let heap = cr2 >= p.heap_base && cr2 < p.brk;
    // Any page in the stack growth window may fault in out of order (a large
    // stack frame touched from its low end can skip pages that were not part
    // of the small initial mapping).
    let stack = (USER_STACK_FLOOR..USER_STACK_INITIAL_LOW).contains(&page);
    // An mmap area: PRESENT|USER|NX, writable only for PROT_WRITE. A write to
    // a read-only area is fatal without spending a frame on it.
    let mut flags = PRESENT | WRITABLE | USER | NX;
    if !heap && !stack {
        let Some(v) = p.vmas.find(cr2) else {
            return Ok(false);
        };
        if v.prot & PROT_WRITE == 0 {
            if f.error & PF_WRITE != 0 {
                return Ok(false);
            }
            flags &= !WRITABLE;
        }
    }

    let phys = alloc_frame().ok_or("out of frames for a demand page")?;
    ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
    if let Err(e) = map_user(p.pml4, page, phys, flags) {
        free_frame(phys);
        return Err(e);
    }
    if stack && page < p.stack_low {
        p.stack_low = page;
    }
    asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
    Ok(true)
}

/// Translate a virtual address through a 4-level table set (accessed via the
/// physmap). Returns the physical address, or None if unmapped.
pub unsafe fn translate(root: u64, virt: u64) -> Option<u64> {
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & PRESENT == 0 {
        return None;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & PRESENT == 0 {
        return None;
    }
    if e3 & HUGE != 0 {
        return Some((e3 & 0x000f_ffff_c000_0000) | (virt & 0x3fff_ffff));
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & PRESENT == 0 {
        return None;
    }
    if e2 & HUGE != 0 {
        return Some((e2 & 0x000f_ffff_ffff_e000) | (virt & 0x1f_ffff));
    }
    let l1 = ptable(e2 & !0xfff);
    let e1 = l1[idx(12)];
    if e1 & PRESENT == 0 {
        return None;
    }
    // Mask to physical address bits [51:12]: flag bits (NX at 63, etc.) must
    // not leak into the result, or PHYSMAP_BASE + phys overflows bit 63.
    Some((e1 & 0x000f_ffff_ffff_f000) | (virt & 0xfff))
}

/// Translate a *user* virtual address through the table set rooted at `root`.
/// Unlike `translate`, every level must be present **and** user-accessible:
/// the kernel, physmap and other supervisor mappings are invisible to ring 3,
/// so a user-supplied pointer can never be used to read them. Huge (1 GiB and
/// 2 MiB) leaves are handled; addresses at or above `USER_TOP` are rejected
/// before the walk (the lower half is canonical by construction).
///
/// With `write` the access must also be allowed to *write*: every level needs
/// `WRITABLE` (the effective permission is the AND over the levels). The
/// kernel reaches user memory through the physmap alias, where CR0.WP does not
/// apply, so this check is the only thing that keeps `read()` and friends from
/// writing into read-only user pages (ELF text/rodata, `PROT_READ` mmaps, and
/// later copy-on-write pages).
pub unsafe fn translate_user(root: u64, virt: u64, write: bool) -> Option<u64> {
    if virt >= common::USER_TOP {
        return None;
    }
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let need = PRESENT | USER | if write { WRITABLE } else { 0 };
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & need != need {
        return None;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & need != need {
        return None;
    }
    if e3 & HUGE != 0 {
        // 1 GiB leaf: physical bits [51:30] + offset bits [29:0].
        return Some((e3 & 0x000f_ffff_c000_0000) | (virt & 0x3fff_ffff));
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & need != need {
        return None;
    }
    if e2 & HUGE != 0 {
        // 2 MiB leaf: physical bits [51:21] + offset bits [20:0].
        return Some((e2 & 0x000f_ffff_ffff_e000) | (virt & 0x1f_ffff));
    }
    let l1 = ptable(e2 & !0xfff);
    let e1 = l1[idx(12)];
    if e1 & need != need {
        return None;
    }
    // Mask to physical bits [51:12] so NX and software bits cannot leak.
    Some((e1 & 0x000f_ffff_ffff_f000) | (virt & 0xfff))
}

//
// User pointer copying.
//
// User virtual addresses are never dereferenced directly. Every helper first
// validates the complete range through `translate_user` (which requires
// PRESENT|USER at every level), then copies via the physmap. Because the
// whole range is checked before the first byte moves, a rejected pointer can
// never leak a kernel/physmap byte, and a partially valid buffer fails as a
// whole.
//

/// Validate that `[ptr, ptr+len)` is entirely user-accessible in the active
/// address space (and user-writable when the kernel is going to `write` it).
/// Zero-length ranges are accepted (nothing is read). Only pages that are
/// already present count: a never-touched heap, stack or mmap page is
/// rejected (invariant 1), the caller gets -1 rather than a demand fault.
pub fn validate_user_range(ptr: u64, len: u64, write: bool) -> Result<(), &'static str> {
    if len == 0 {
        return Ok(());
    }
    let end = ptr.checked_add(len).ok_or("user: range overflow")?;
    if end > common::USER_TOP {
        return Err("user: range outside user space");
    }
    let cr3 = current_cr3();
    let mut va = ptr;
    while va < end {
        if unsafe { translate_user(cr3, va, write) }.is_none() {
            // A write destination that is a copy-on-write page (fork) gets
            // its private copy first: the kernel writes through the physmap
            // alias, which ignores page protection, so it must never write
            // into a shared frame.
            let broke = write
                && matches!(unsafe { cow_break(cr3, va) }, Ok(true))
                && unsafe { translate_user(cr3, va, true) }.is_some();
            if !broke {
                return Err("user: unmapped user page");
            }
        }
        // Jump to the next page boundary, or to `end` within this page.
        va += core::cmp::min(end - va, 0x1000 - (va & 0xfff));
    }
    Ok(())
}

/// Copy `src` to the user address `ptr`.
pub fn copy_to_user(ptr: u64, src: &[u8]) -> Result<(), &'static str> {
    validate_user_range(ptr, src.len() as u64, true)?;
    let cr3 = current_cr3();
    let mut off = 0usize;
    while off < src.len() {
        let va = ptr + off as u64;
        let page_left = (0x1000 - (va & 0xfff)) as usize;
        let chunk = core::cmp::min(src.len() - off, page_left);
        let phys = unsafe { translate_user(cr3, va, true) }.ok_or("user: unmapped user page")?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                src.as_ptr().add(off),
                (PHYSMAP_BASE + phys) as *mut u8,
                chunk,
            );
        }
        off += chunk;
    }
    Ok(())
}

/// Copy `dst.len()` bytes from the user address `ptr`.
pub fn copy_from_user(dst: &mut [u8], ptr: u64) -> Result<(), &'static str> {
    validate_user_range(ptr, dst.len() as u64, false)?;
    let cr3 = current_cr3();
    let mut off = 0usize;
    while off < dst.len() {
        let va = ptr + off as u64;
        let page_left = (0x1000 - (va & 0xfff)) as usize;
        let chunk = core::cmp::min(dst.len() - off, page_left);
        let phys = unsafe { translate_user(cr3, va, false) }.ok_or("user: unmapped user page")?;
        unsafe {
            core::ptr::copy_nonoverlapping(
                (PHYSMAP_BASE + phys) as *const u8,
                dst.as_mut_ptr().add(off),
                chunk,
            );
        }
        off += chunk;
    }
    Ok(())
}

/// Copy a NUL-terminated user string into a fixed caller buffer, stopping at
/// the NUL (which is not stored). `out.len()` bytes are examined at most; a
/// missing NUL is an error. No heap allocation.
pub fn copy_cstr_from_user_into(ptr: u64, out: &mut [u8]) -> Result<usize, &'static str> {
    let cr3 = current_cr3();
    for (i, slot) in out.iter_mut().enumerate() {
        let va = ptr
            .checked_add(i as u64)
            .ok_or("user: string address overflow")?;
        let phys = unsafe { translate_user(cr3, va, false) }.ok_or("user: unmapped user string")?;
        let b = unsafe { *((PHYSMAP_BASE + phys) as *const u8) };
        if b == 0 {
            return Ok(i);
        }
        *slot = b;
    }
    Err("user: unterminated string")
}

/// Copy a NUL-terminated user string, stopping at the NUL (which is not
/// returned). At most `max` bytes are examined; a missing NUL is an error.
pub fn copy_cstr_from_user(ptr: u64, max: usize) -> Result<Vec<u8>, &'static str> {
    let cr3 = current_cr3();
    let mut out = Vec::with_capacity(core::cmp::min(max, 64));
    for i in 0..max {
        let va = ptr
            .checked_add(i as u64)
            .ok_or("user: string address overflow")?;
        let phys = unsafe { translate_user(cr3, va, false) }.ok_or("user: unmapped user string")?;
        let b = unsafe { *((PHYSMAP_BASE + phys) as *const u8) };
        if b == 0 {
            return Ok(out);
        }
        out.push(b);
    }
    Err("user: unterminated string")
}

//
// Address-space destruction.
//
// `destroy` mirrors the construction: `new_user_pml4` shares exactly two PML4
// entries with the kernel tables — slot 256 (physmap) and slot 511 (high
// half). Everything else was built by `map_user`/`map_user_2m` and belongs to
// the process. Tables are reached through the physmap, which is visible from
// any CR3, but the *active* PML4 must never be the one being freed: callers
// switch to the kernel CR3 first (see `finish_scheduler` and `destroy_slot`).
//

/// Free the whole user address space rooted at `pml4` back to the frame
/// allocator: leaf frames, intermediate table frames, then the PML4 itself.
unsafe fn destroy(pml4: u64) {
    let l4 = ptable(pml4);
    for p4 in 0..512usize {
        if p4 == 256 || p4 == 511 {
            continue; // shared kernel entries: kernel image, physmap, stacks
        }
        if l4[p4] & PRESENT == 0 {
            continue;
        }
        let pdpt = l4[p4] & !0xfff;
        destroy_pdpt(pdpt);
        free_frame(pdpt);
    }
    free_frame(pml4);
}

/// Log (once, serial only: teardown contexts must not take the console lock)
/// that `destroy` met a huge user leaf it does not own.
fn note_huge_leaf() {
    static SEEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if !SEEN.swap(true, core::sync::atomic::Ordering::Relaxed) {
        crate::serial::write_str(
            "[os] process: skipping a user huge leaf that is not the framebuffer\n",
        );
    }
}

/// User huge leaves are framebuffer-only (`DEV_NOFREE` 2 MiB, `map_user_2m`);
/// RAM is always mapped as counted 4 KiB leaves. A 1 GiB leaf or a 2 MiB leaf
/// without `DEV_NOFREE` cannot be produced by the kernel; `destroy` never frees
/// or walks one (it would not know its frames' owners), it only skips and logs.
unsafe fn destroy_pdpt(pdpt: u64) {
    let l3 = ptable(pdpt);
    for p3 in 0..512usize {
        if l3[p3] & PRESENT == 0 {
            continue;
        }
        if l3[p3] & HUGE != 0 {
            note_huge_leaf();
            continue;
        }
        let pd = l3[p3] & !0xfff;
        destroy_pd(pd);
        free_frame(pd);
    }
}

unsafe fn destroy_pd(pd: u64) {
    let l2 = ptable(pd);
    for p2 in 0..512usize {
        if l2[p2] & PRESENT == 0 {
            continue;
        }
        if l2[p2] & HUGE != 0 {
            // 2 MiB leaf: only the framebuffer (`DEV_NOFREE`, device memory,
            // never returned to the allocator). Anything else is skipped.
            if l2[p2] & DEV_NOFREE == 0 {
                note_huge_leaf();
            }
            continue;
        }
        let pt = l2[p2] & !0xfff;
        destroy_pt(pt);
        free_frame(pt);
    }
}

unsafe fn destroy_pt(pt: u64) {
    let l1 = ptable(pt);
    for p1 in 0..512usize {
        if l1[p1] & PRESENT == 0 {
            continue;
        }
        // A user data leaf: possibly shared with a forked relative.
        frames::release(l1[p1] & PTE_ADDR);
    }
}

/// Zero the leaf PTE for `virt` in the table set rooted at `root` (no-op when
/// any level is missing).
unsafe fn clear_pte(root: u64, virt: u64) {
    let idx = |shift: u32| ((virt >> shift) & 0x1ff) as usize;
    let l4 = ptable(root);
    let e4 = l4[idx(39)];
    if e4 & PRESENT == 0 {
        return;
    }
    let l3 = ptable(e4 & !0xfff);
    let e3 = l3[idx(30)];
    if e3 & PRESENT == 0 {
        return;
    }
    let l2 = ptable(e3 & !0xfff);
    let e2 = l2[idx(21)];
    if e2 & PRESENT == 0 || e2 & HUGE != 0 {
        return;
    }
    let l1 = ptable(e2 & !0xfff);
    l1[idx(12)] = 0;
}

/// Shell command `run <file>...`: load one process per path into a free slot
/// and run them round-robin until every one is dead. With one path this is
/// the same blocking `run` as before; the shell call resumes after the last
/// process (including anything the batch spawned) exits or faults. Each
/// process starts with `argc = 1`, `argv[0] = path`.
pub fn run(paths: &[&str]) {
    if paths.is_empty() {
        print!("usage: run <file>\n");
        return;
    }
    if paths.len() > MAX_PROCS {
        print!("run: too many processes (max {})\n", MAX_PROCS);
        return;
    }
    if !crate::vfs::has_root() {
        print!("vfs: no root filesystem\n");
        return;
    }
    if sched().slots.iter().any(|p| p.state != State::Free) {
        print!("run: a process is already running\n");
        return;
    }

    // Pids in load order, for the exit-status report below.
    {
        let s = sched();
        s.batch_pid = [0; MAX_PROCS];
        s.batch_code = [0; MAX_PROCS];
    }
    // One process group per batch: the first loaded pid names it, every other
    // member joins it (so Ctrl-C reaches spawned descendants too).
    let mut batch_pgid = 0u64;
    for (n, &path) in paths.iter().enumerate() {
        let pgid = if n == 0 {
            PgidSpec::New
        } else {
            PgidSpec::Join(batch_pgid)
        };
        match load(
            path,
            &[path.as_bytes()],
            0,
            None,
            Cwd::root(),
            kcore::env::EnvTable::new(),
            pgid,
            LoadSession {
                sid: 0,
                ctty: Some(TtyKind::Console),
            },
        ) {
            Ok(l) => {
                print!(
                    "run: loaded '{}' pid={} entry={:#x}\n",
                    path, l.pid, l.entry
                );
                sched().batch_pid[n] = l.pid;
                if n == 0 {
                    batch_pgid = l.pid;
                }
            }
            Err(e) => {
                e.report(path);
                destroy_all_slots();
                return;
            }
        }
    }

    // Start the lowest-numbered slot. IF is kept off from just before the
    // Running state is published until scheduler_start's iretq loads the
    // process's own RFLAGS (IF=1), so a timer cannot observe a half-armed
    // slot whose saved frame still lives on the shell stack.
    crate::irq::disable_interrupts();
    let first = (0..MAX_PROCS)
        .find(|&i| sched().slots[i].state == State::Runnable)
        .expect("process: no runnable slot after load");
    let (pml4, frame, fs_base) = {
        let s = sched();
        s.current = first;
        // The batch is the console foreground group, but the kernel shell has
        // no job control: Ctrl-Z is ignored (a stopped batch could not be
        // continued from the `>` prompt).
        s.tty.set_foreground(batch_pgid, false);
        s.batch_active = true;
        s.batch_done = false;
        s.slots[first].state = State::Running;
        s.slots[first].on_cpu = crate::percpu::this_index() as u8;
        crate::gdt::set_rsp0(stack_top(first));
        (
            s.slots[first].pml4,
            s.slots[first].frame_rsp,
            s.slots[first].fs_base,
        )
    };
    // `scheduler_start` gives the BKL up (this CPU becomes an ordinary
    // worker) right before it enters ring 3.
    unsafe { scheduler_start(pml4, frame, fs_base) };
    // scheduler_start returns only after finish_scheduler's cleanup restored
    // the shell context and reset every slot to Free. Every batch process
    // is dead (it had no parent, so it never became a Zombie); its status
    // was recorded in `batch_code` when it exited. Report abnormal exits.
    for (n, &path) in paths.iter().enumerate() {
        let code = sched().batch_code[n];
        if code != 0 {
            print!("run: '{}' exited with status {}\n", path, code);
        }
    }
}

/// Why `load` failed. `run` prints it as a `run:` diagnostic; `spawn` only
/// reports failure to its caller.
enum LoadErr {
    NoFile,
    BadElf(&'static str),
    NoSlot,
    NoFrames,
    Other(&'static str),
}

impl LoadErr {
    fn report(&self, path: &str) {
        match self {
            LoadErr::NoFile => print!("run: no such file: '{}'\n", path),
            LoadErr::BadElf(e) => print!("run: invalid ELF ({}): '{}'\n", e, path),
            LoadErr::NoSlot => print!("run: no free process slot\n"),
            LoadErr::NoFrames => print!("run: out of frames\n"),
            LoadErr::Other(e) => print!("run: {}\n", e),
        }
    }
}

struct Loaded {
    pid: u64,
    entry: u64,
}

/// The process group a newly loaded slot gets. `Join` is validated by the
/// caller before `load`; `New` uses the child's own pid (known only here).
#[derive(Clone, Copy)]
enum PgidSpec {
    New,
    Join(u64),
}

/// Session identity inherited by a newly loaded slot: the boot session is
/// `sid = 0` with the console as controlling terminal, `spawn` passes the
/// caller's pair, and `setsid` changes it later.
#[derive(Clone, Copy)]
struct LoadSession {
    sid: u64,
    ctty: Option<TtyKind>,
}

/// Load `path` into the first free slot as a Runnable process with the given
/// `argv` on its stack (`rdi = argc`, `rsi = argv`), parent pid `ppid`
/// (0 = none) and current directory `cwd`. `inherit` is the parent's std fds
/// 0/1/2 (cloned by reference by `spawn`); `None` (kernel `run`) installs
/// fresh stdin/stdout/stderr. The signal state is fresh (`SigState::new()`:
/// empty blocked mask, default dispositions), so a `spawn` child does NOT
/// inherit the parent's `sigprocmask` mask; `fork` does copy it.
/// Callable from the shell (before the scheduler starts) and from
/// the `spawn` syscall (ring 0, IF=0, the parent's CR3 active): everything is
/// built through the physmap and the new PML4, never by switching CR3, and
/// the shared PML4[511] (copied from whichever root is active) already holds
/// the kernel tables the kernel-stack mapping extends. On failure nothing is
/// published and only this one slot's partial state is released (the
/// `inherit` references just drop: the parent still holds the objects).
// The parameter list is the full construction context of a new slot (path,
// argv, identity, std fds, inherited cwd/environment, group, session);
// grouping them further would hide which fields `run`, `spawn` and `exec`
// each pass differently.
#[allow(clippy::too_many_arguments)]
fn load(
    path: &str,
    argv: &[&[u8]],
    ppid: u64,
    inherit: Option<[Option<crate::fd::FileRef>; 3]>,
    cwd: Cwd,
    env: kcore::env::EnvTable,
    pgid: PgidSpec,
    session: LoadSession,
) -> Result<Loaded, LoadErr> {
    let mut file = ElfFile::open(path).ok_or(LoadErr::NoFile)?;
    let img: Image = file.parse().map_err(LoadErr::BadElf)?;
    reap_dead();
    let slot = sched()
        .slots
        .iter()
        .position(|p| p.state == State::Free)
        .ok_or(LoadErr::NoSlot)?;
    let pml4 = new_user_pml4().ok_or(LoadErr::NoFrames)?;
    let (fb_addr, fb_size) = {
        let s = sched();
        (s.fb_addr, s.fb_size)
    };
    if let Err(e) = unsafe { build_user_as(pml4, &img, &mut file, fb_addr, fb_size) } {
        unsafe { destroy(pml4) };
        return Err(LoadErr::Other(e));
    }
    let kstack = match unsafe { map_slot_kstack(slot) } {
        Ok(frames) => frames,
        Err(e) => {
            unsafe { destroy(pml4) };
            return Err(LoadErr::Other(e));
        }
    };
    let user_rsp = match unsafe { write_user_args(pml4, argv) } {
        Ok(v) => v,
        Err(e) => {
            unsafe {
                unmap_stack_pages(stack_top(slot), &kstack, KERNEL_STACK_PAGES as usize);
                destroy(pml4);
            }
            return Err(LoadErr::Other(e));
        }
    };

    // Synthetic user iretq frame at the top of the slot's kernel stack.
    let frame =
        (stack_top(slot) - core::mem::size_of::<InterruptFrame>() as u64) as *mut InterruptFrame;
    unsafe { init_user_frame(frame, img.entry, user_rsp, argv.len()) };

    let pid = {
        let s = sched();
        let pid = s.next_pid;
        s.next_pid += 1;
        pid
    };
    let p = &mut sched().slots[slot];
    p.pid = pid;
    p.tid = pid;
    p.leader_slot = slot as u8;
    p.fs_base = 0;
    p.exec_kill = false;
    p.group_exit = false;
    p.group_exit_code = 0;
    p.futex_armed = false;
    p.futex_key = 0;
    p.futex_deadline = 0;
    p.futex_result = 0;
    p.comm = comm_from_path(path);
    p.ppid = ppid;
    p.pgid = match pgid {
        PgidSpec::New => pid,
        PgidSpec::Join(g) => g,
    };
    p.sid = session.sid;
    p.ctty = session.ctty;
    p.exit_code = 0;
    p.sig = SigState::new();
    p.stop_sig = 0;
    p.notified_stop = false;
    p.notified_cont = false;
    p.pml4 = pml4;
    p.kstack = kstack;
    p.kstack_mapped = true;
    p.frame_rsp = frame as u64;
    p.heap_base = USER_HEAP_BASE;
    p.brk = USER_HEAP_BASE;
    p.stack_low = USER_STACK_INITIAL_LOW;
    p.vmas.clear();
    p.shm = [0; crate::shm::MAX_SHM_HANDLES];
    p.wait_any = WaitAny::new();
    p.alarm_deadline = 0;
    p.poll_deadline = 0;
    p.poll_armed = false;
    p.cwd = cwd;
    p.env = env;
    // The table was emptied by `destroy_slot`; installing replaces nothing.
    p.fds = FdTable::new();
    p.fds
        .install_std(inherit.unwrap_or_else(crate::fd::fresh_std));
    p.state = State::Runnable;
    Ok(Loaded {
        pid,
        entry: img.entry,
    })
}

/// Copy `src` to user address `va` in the (inactive) address space `root`
/// through the physmap, page by page. Every page must already be mapped.
unsafe fn copy_to_pml4(root: u64, mut va: u64, mut src: &[u8]) -> Result<(), &'static str> {
    while !src.is_empty() {
        let phys = translate(root, va).ok_or("internal error: unmapped argv page")?;
        let n = core::cmp::min(src.len(), (0x1000 - (va & 0xfff)) as usize);
        ((PHYSMAP_BASE + phys) as *mut u8).copy_from_nonoverlapping(src.as_ptr(), n);
        va += n as u64;
        src = &src[n..];
    }
    Ok(())
}

/// Lay out `argv` on the new process's initial user stack (already mapped in
/// `pml4`): the NUL-terminated strings at the very top, then a 16-byte aligned,
/// NULL-terminated array of pointers to them. Returns the initial user rsp,
/// which is also the address of that array (`argv`). Limits are enforced by
/// the `spawn` syscall; the argc and total-size checks here only protect the
/// stack from an internal caller bug.
unsafe fn write_user_args(pml4: u64, argv: &[&[u8]]) -> Result<u64, &'static str> {
    if argv.len() > MAX_ARGC {
        return Err("too many arguments");
    }
    let mut ptrs = [0u64; MAX_ARGC + 1];
    let mut sp = USER_STACK_TOP;
    let mut total = 0usize;
    for (i, a) in argv.iter().enumerate() {
        total += a.len() + 1;
        if total > MAX_ARGV_BYTES {
            return Err("argument list too long");
        }
        sp -= a.len() as u64 + 1;
        copy_to_pml4(pml4, sp, a)?;
        copy_to_pml4(pml4, sp + a.len() as u64, &[0])?;
        ptrs[i] = sp;
    }
    let n = argv.len() + 1; // argv[argc] = NULL (ptrs[argc] is already 0)
    sp = (sp & !0xf) - n as u64 * 8;
    sp &= !0xf;
    let mut bytes = [0u8; (MAX_ARGC + 1) * 8];
    for i in 0..n {
        bytes[i * 8..i * 8 + 8].copy_from_slice(&ptrs[i].to_le_bytes());
    }
    copy_to_pml4(pml4, sp, &bytes[..n * 8])?;
    Ok(sp)
}

/// `SYS_SPAWN` back end: start `path` as a child of the calling process with
/// `argv` (already copied and limit-checked by the syscall layer). The child
/// inherits the parent's fds 0, 1 and 2 BY REFERENCE (the same open-file
/// objects, so a pipe or redirected file is shared), EXCEPT that a slot
/// flagged `FD_CLOEXEC` is not installed (the child gets it empty, the state
/// an exec would leave); fds 3 and above are not inherited at all. `pgid` is
/// the spawn `r10`: `SPAWN_PGID_INHERIT` (0) = the caller's group,
/// `SPAWN_PGID_NEW` = a new group (pgid = child pid), `SPAWN_PGID_NEW_FG` =
/// that new group, made the console foreground before the child runs; any
/// other value joins that group. The sentinels are far above every pid, so a
/// group id can never collide with them. A missing group returns `None`
/// before anything is created. The FG permission check (SIGTTOU) is done by
/// the syscall layer. Returns the child's pid, or `None` on any failure
/// (nothing is left allocated; the parent's other processes are untouched).
/// The child is Runnable; the caller keeps running.
pub fn spawn(path: &str, argv: &[&[u8]], pgid: u64) -> Option<u64> {
    let (ppid, my_pgid, session, std, cwd, env) = {
        let p = pcb();
        (
            p.pid,
            p.pgid,
            LoadSession {
                sid: p.sid,
                ctty: p.ctty,
            },
            p.fds.clone_std(),
            p.cwd,
            p.env,
        )
    };
    let spec = match pgid {
        SPAWN_PGID_INHERIT => PgidSpec::Join(my_pgid),
        SPAWN_PGID_NEW | SPAWN_PGID_NEW_FG => PgidSpec::New,
        v if pgrp_exists(sched(), v) => PgidSpec::Join(v),
        _ => return None,
    };
    let l = load(path, argv, ppid, Some(std), cwd, env, spec, session).ok()?;
    if pgid == SPAWN_PGID_NEW_FG {
        if let Some(kind) = session.ctty {
            let _ = tty_setpgrp_for(kind, l.pid, true);
        }
    }
    Some(l.pid)
}

/// Snapshot of one live process for procfs. `state`: 0 = runnable/running,
/// 1 = blocked, 2 = stopped. `cpu`: the LAPIC index while Running, else 0xff.
#[derive(Clone, Copy)]
pub struct ProcInfo {
    pub pid: u64,
    pub ppid: u64,
    pub pgid: u64,
    pub comm: [u8; COMM_MAX],
    pub state: u8,
    pub cpu: u8,
}

fn proc_info_of(p: &Process) -> ProcInfo {
    ProcInfo {
        pid: p.pid,
        ppid: p.ppid,
        pgid: p.pgid,
        comm: p.comm,
        state: match p.state {
            State::Runnable | State::Running => 0,
            State::Blocked(_) => 1,
            _ => 2, // Stopped (only alive slots reach here)
        },
        cpu: if p.state == State::Running && p.on_cpu != NO_CPU {
            p.on_cpu
        } else {
            0xff
        },
    }
}

/// `/proc/<pid>`: a live process (Stopped included; Zombie/Dead are not alive).
/// Prefers the thread-group leader; if the leader exited early (`LeaderExited`)
/// the first live sibling represents the process.
pub fn proc_info(pid: u64) -> Option<ProcInfo> {
    let s = sched();
    let mut fallback = None;
    for (i, p) in s.slots.iter().enumerate() {
        if p.state.is_alive() && p.pid == pid {
            if p.leader_slot as usize == i {
                return Some(proc_info_of(p));
            }
            if fallback.is_none() {
                fallback = Some(proc_info_of(p));
            }
        }
    }
    fallback
}

/// Fill `out` with every live process (a fixed snapshot, no allocation) and
/// return the count. Threads are not separate processes: only each group's
/// leader slot is listed (a process whose leader exited early is omitted).
pub fn proc_snapshot(out: &mut [ProcInfo; MAX_PROCS]) -> usize {
    let mut n = 0;
    for (i, p) in sched().slots.iter().enumerate() {
        if p.leader_slot as usize == i && p.state.is_alive() && n < MAX_PROCS {
            out[n] = proc_info_of(p);
            n += 1;
        }
    }
    n
}

/// The running process's current directory (a copy; `Cwd` is plain data).
pub fn cwd() -> Cwd {
    pcb().cwd
}

/// `SYS_CHDIR` back end: `cwd` is an already resolved, existing directory.
pub fn set_cwd(cwd: Cwd) {
    let s = sched();
    let cur = s.current;
    s.slots[cur].cwd = cwd;
    sync_group_fields(s, cur);
}

/// The running process's environment table (a shared reference into the
/// slot; the `SYS_ENV_GET`/`SYS_ENV_DUMP` readers must not mutate it). A
/// copy would put 4.6 KiB on the kernel stack (invariant 5).
pub fn env_ref() -> &'static kcore::env::EnvTable {
    &pcb().env
}

/// `SYS_ENV_SET` back end: mutate the running process's table in place.
/// The bool is the table's own accept/refuse (bad name, over-long value,
/// missing delete, full table).
pub fn env_set(name: &[u8], value: &[u8]) -> bool {
    let s = sched();
    let cur = s.current;
    let ok = s.slots[cur].env.set(name, value);
    if ok {
        sync_group_env(s, cur);
    }
    ok
}

/// Write a fresh user-mode `iretq` frame at `frame`: every register zero
/// except `rdi = argc` and `rsi = argv` (the array sits at the initial rsp),
/// user CS/SS with RPL 3, RFLAGS 0x202 (IF on, DF/AC/everything else clear).
/// Used for a new slot (`load`) and, in place, for the syscall frame of an
/// exec'ing process.
unsafe fn init_user_frame(frame: *mut InterruptFrame, entry: u64, user_rsp: u64, argc: usize) {
    core::ptr::write_bytes(frame as *mut u8, 0, core::mem::size_of::<InterruptFrame>());
    (*frame).regs.rdi = argc as u64;
    (*frame).regs.rsi = user_rsp;
    (*frame).rip = entry;
    (*frame).cs = USER_CODE_SEL as u64 | 3;
    (*frame).rflags = 0x202;
    (*frame).rsp = user_rsp;
    (*frame).ss = USER_DATA_SEL as u64 | 3;
}

/// Outcome of `SYS_EXEC`: completed (frame rewritten), failed (caller
/// untouched), or the process was multithreaded and the other threads were
/// asked to terminate — the syscall layer rewinds `rip` and blocks in
/// `Wait::Exec`, and `exec` runs again single-threaded on wakeup.
pub enum ExecOutcome {
    Done,
    Failed,
    Wait,
}

/// Ask every other live thread of `cur`'s process to terminate (for `exec`).
/// Blocked/Stopped siblings become Runnable so they reach the safe point and
/// see `exec_kill`; a Running sibling on another CPU gets a reschedule IPI.
/// The caller itself is not marked.
fn begin_exec_kill(s: &mut Sched, cur: usize) {
    let pid = s.slots[cur].pid;
    let me = crate::percpu::this_index();
    for j in 0..MAX_PROCS {
        if j == cur {
            continue;
        }
        let q = &mut s.slots[j];
        if q.pid != pid || !q.state.is_alive() {
            continue;
        }
        q.exec_kill = true;
        match q.state {
            State::Blocked(_) => q.state = State::Runnable,
            State::Stopped => {
                q.state = State::Runnable;
                q.stop_sig = 0;
            }
            State::Running if q.on_cpu != NO_CPU && q.on_cpu as usize != me => {
                crate::percpu::cpu_at(q.on_cpu as usize)
                    .kick
                    .store(true, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

/// `SYS_EXEC` back end: replace the calling process's image with `path`
/// (already resolved; `argv` copied and limit-checked by the syscall layer).
/// Returns `Failed`, with the caller completely untouched, when anything
/// fails; on `Done` the syscall frame at `frame` has been rewritten to start
/// the new image (`init_user_frame`) and the caller just resumes it.
///
/// Phase 1 builds a complete new user address space (new PML4, ELF segments,
/// stack with argv, framebuffer leaf) without touching the process: the
/// file is read and validated, every frame comes from the allocator, and a
/// failure only `destroy`s the half-built new tables. Phase 2 cannot fail: the
/// PCB switches to the new PML4 and per-image state (heap window, break,
/// stack_low, VMAs) is reset, CR3 is loaded, the OLD tables are destroyed
/// (refcount-aware: frames shared with a forked relative are only released)
/// and the frame is rewritten. pid, ppid, cwd, foreground membership, the
/// blocked signal mask, pending signals and "ignore" dispositions live in the
/// slot and are deliberately kept (caught handlers revert to the default). The fd table is kept too, EXCEPT
/// that the syscall layer calls `close_on_exec` right after this returns true:
/// every slot flagged `FD_CLOEXEC` is closed then, with no table borrow live
/// (a failed exec never reaches it, so it leaves every descriptor alone).
///
/// Why freeing the old address space here is safe (AGENTS.md invariants 3, 6,
/// 11-15): invariant 3 asks that neither the freed CR3 is active nor the freed
/// kernel stack is in use. CR3 is switched to the new PML4 BEFORE `destroy`,
/// so the old root is inactive. The kernel stack we are running on is not
/// freed at all, and it stays mapped across the switch: it lives in
/// PML4[511], copied into the new PML4 by `new_user_pml4`, and `destroy` skips
/// slots 256 and 511 (so neither the physmap nor any stack is touched). This
/// runs in the caller's syscall with IF=0 (no timer can observe the slot
/// between the PCB update and the CR3 load, so `activate`/`fork` always see
/// a PML4 that matches CR3); `destroy` only uses `frames::{release,
/// free_frame}`, which are lock-free and allocation-free (invariant 6), and
/// the shared-frame owner counts stay exact (invariant 14). Huge leaves are
/// framebuffer-only and skipped (15). The only FAT access is the read-only
/// `ElfFile` before phase 2 (header, then each segment streamed into the new
/// frames), the same context as `spawn` (11a, 13). Nothing
/// after the switch dereferences a user pointer: path and argv were copied
/// into kernel memory by the syscall layer, and `frame` is on the kernel
/// stack. This function does not touch the fd table; `syscall::sys_exec`
/// calls `close_on_exec` only after it returns true, with the same syscall
/// context and no borrow live (invariant 12), and a failed exec never
/// reaches that point.
pub fn exec(frame: *mut InterruptFrame, path: &str, argv: &[&[u8]]) -> ExecOutcome {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return ExecOutcome::Failed;
    }
    if group_has_other_alive(s, cur) {
        // Validate the ELF first so a bad path leaves the whole process
        // untouched; after the siblings terminate the syscall restarts and
        // builds the address space single-threaded.
        let Some(mut file) = ElfFile::open(path) else {
            return ExecOutcome::Failed;
        };
        if file.parse().is_err() {
            return ExecOutcome::Failed;
        }
        drop(file);
        begin_exec_kill(s, cur);
        return ExecOutcome::Wait;
    }
    let Some(mut file) = ElfFile::open(path) else {
        return ExecOutcome::Failed;
    };
    let Ok(img) = file.parse() else {
        return ExecOutcome::Failed;
    };
    let Some(new_pml4) = new_user_pml4() else {
        return ExecOutcome::Failed;
    };
    let (fb_addr, fb_size) = {
        let s = sched();
        (s.fb_addr, s.fb_size)
    };
    if unsafe { build_user_as(new_pml4, &img, &mut file, fb_addr, fb_size) }.is_err() {
        unsafe { destroy(new_pml4) };
        return ExecOutcome::Failed;
    }
    let user_rsp = match unsafe { write_user_args(new_pml4, argv) } {
        Ok(v) => v,
        Err(_) => {
            unsafe { destroy(new_pml4) };
            return ExecOutcome::Failed;
        }
    };

    // Phase 2: no failure past this point. Update the caller's slot and
    // replicate the process-wide fields to the leader slot (which may be
    // LeaderExited if a non-leader thread called exec) and any sibling
    // LeaderExited/Dead slots are not used for shared state.
    let old_pml4 = {
        let s = sched();
        let cur = s.current;
        let p = &mut s.slots[cur];
        let old = p.pml4;
        p.pml4 = new_pml4;
        p.comm = comm_from_path(path);
        p.heap_base = USER_HEAP_BASE;
        p.brk = USER_HEAP_BASE;
        p.stack_low = USER_STACK_INITIAL_LOW;
        p.vmas.clear();
        p.wait_any = WaitAny::new();
        // The alarm is preserved across exec (POSIX/Linux); a blocked poll
        // belongs to the old image and is cancelled.
        p.poll_deadline = 0;
        p.poll_armed = false;
        p.sig.on_exec();
        p.fs_base = 0;
        p.exec_kill = false;
        sync_group_fields(s, cur);
        old
    };
    unsafe {
        write_fs_base(0);
        asm!("mov cr3, {0}", in(reg) new_pml4, options(nostack));
        destroy(old_pml4);
        init_user_frame(frame, img.entry, user_rsp, argv.len());
    }
    ExecOutcome::Done
}

/// Allocate a zeroed page-table frame for the child.
unsafe fn new_table() -> Result<u64, &'static str> {
    let t = alloc_frame().ok_or("fork: out of frames for page tables")?;
    ptable(t).fill(0);
    Ok(t)
}

/// Pass 1 of `fork`: build the child's tables as a copy of `parent`'s user
/// half (slots 0..256) WITHOUT touching the parent. Every present 4 KiB leaf
/// gains an owner (`frames::share`); a writable one is entered in the child
/// with W cleared and `PTE_COW` set, anything else (read-only: ELF text and
/// rodata, `PROT_READ` mmaps; already-COW pages) is copied unchanged. 2 MiB
/// leaves must be the framebuffer (`DEV_NOFREE`): same physical address, never
/// counted. Each child table is linked in BEFORE it is filled, so on any
/// failure `destroy(child)` finds everything built so far: it drops exactly the
/// owners taken and frees every table, and the parent is as it was.
unsafe fn fork_tables(parent: u64) -> Result<u64, &'static str> {
    let child = new_user_pml4().ok_or("fork: out of frames for the page directory")?;
    if let Err(e) = fork_level(parent, child, 4) {
        destroy(child);
        return Err(e);
    }
    Ok(child)
}

/// Copy one table level. `level` 4 = PML4 (user slots only), 3 = PDPT,
/// 2 = PD, 1 = PT (leaves).
unsafe fn fork_level(src: u64, dst: u64, level: u32) -> Result<(), &'static str> {
    let s = ptable(src);
    let d = ptable(dst);
    let n = if level == 4 { 256 } else { 512 };
    for i in 0..n {
        let e = s[i];
        if e & PRESENT == 0 {
            continue;
        }
        match level {
            1 => {
                if !frames::share(e & PTE_ADDR) {
                    return Err("fork: frame reference count overflow");
                }
                d[i] = if e & WRITABLE != 0 {
                    (e & !WRITABLE) | PTE_COW
                } else {
                    e
                };
            }
            2 if e & HUGE != 0 => {
                if e & DEV_NOFREE == 0 {
                    return Err("fork: unexpected 2 MiB user page");
                }
                d[i] = e;
            }
            _ => {
                if e & HUGE != 0 {
                    return Err("fork: unexpected huge user page");
                }
                let t = new_table()?;
                d[i] = t | (e & !PTE_ADDR);
                fork_level(e & PTE_ADDR, t, level - 1)?;
            }
        }
    }
    Ok(())
}

/// Pass 2 of `fork` (cannot fail): the parent's writable leaves become
/// copy-on-write too, matching what pass 1 gave the child.
unsafe fn fork_mark_parent(root: u64, level: u32) {
    let t = ptable(root);
    let n = if level == 4 { 256 } else { 512 };
    for i in 0..n {
        let e = t[i];
        if e & PRESENT == 0 {
            continue;
        }
        if level == 1 {
            if e & WRITABLE != 0 {
                t[i] = (e & !WRITABLE) | PTE_COW;
            }
        } else if e & HUGE == 0 {
            fork_mark_parent(e & PTE_ADDR, level - 1);
        }
    }
}

/// `SYS_FORK`: duplicate the calling process. Returns the child's pid, or
/// `u64::MAX` with everything rolled back.
///
/// The child is a Runnable copy: new pid, `ppid` = the caller, the same heap,
/// stack and mmap bookkeeping (`VmaTable` is plain data), all fds shared by
/// reference (POSIX fork; `spawn` passes only 0/1/2), a copy-on-write copy of
/// the address space (`fork_tables`) and its own kernel stack whose top holds
/// a copy of the caller's syscall frame with `rax = 0`. Nothing of the parent
/// is modified until every step that can fail has succeeded, so a failure
/// (no slot, out of frames, counter overflow) only has to `destroy` the
/// half-built child address space; the parent's PTEs and TLB never change.
/// Runs in the caller's syscall (IF=0, its own CR3 active); `frame` is the
/// syscall stub's saved frame.
pub fn fork(frame: *const InterruptFrame) -> u64 {
    const FAIL: u64 = u64::MAX;
    reap_dead();
    {
        let s = sched();
        if s.current >= MAX_PROCS || group_has_other_alive(s, s.current) {
            // A multithreaded process cannot fork: only the calling thread
            // would be duplicated while the shared mm/fd/signal state is
            // process-wide (POSIX-fork-of-threads semantics are out of scope).
            return FAIL;
        }
    }
    let Some(slot) = sched().slots.iter().position(|p| p.state == State::Free) else {
        return FAIL;
    };
    let (
        ppid,
        pgid,
        sid,
        ctty,
        parent_pml4,
        heap_base,
        brk,
        stack_low,
        vmas,
        cwd,
        env,
        comm,
        fs_base,
    ) = {
        let p = pcb();
        (
            p.pid,
            p.pgid,
            p.sid,
            p.ctty,
            p.pml4,
            p.heap_base,
            p.brk,
            p.stack_low,
            p.vmas,
            p.cwd,
            p.env,
            p.comm,
            p.fs_base,
        )
    };
    let child_pml4 = match unsafe { fork_tables(parent_pml4) } {
        Ok(v) => v,
        Err(_) => return FAIL,
    };
    let kstack = match unsafe { map_slot_kstack(slot) } {
        Ok(f) => f,
        Err(_) => {
            unsafe { destroy(child_pml4) };
            return FAIL;
        }
    };
    // The child resumes from a copy of the caller's frame, `fork()` = 0.
    let cframe =
        (stack_top(slot) - core::mem::size_of::<InterruptFrame>() as u64) as *mut InterruptFrame;
    unsafe {
        core::ptr::copy_nonoverlapping(frame, cframe, 1);
        (*cframe).regs.rax = 0;
    }
    let fds = pcb().fds.clone_all();
    let shm = pcb().shm;
    // Handlers and the blocked mask are inherited; pending signals are not.
    let mut sig = pcb().sig;
    sig.pending = 0;
    let pid = {
        let s = sched();
        let pid = s.next_pid;
        s.next_pid += 1;
        pid
    };
    let c = &mut sched().slots[slot];
    c.pid = pid;
    c.tid = pid;
    c.leader_slot = slot as u8;
    c.fs_base = fs_base;
    c.exec_kill = false;
    c.group_exit = false;
    c.group_exit_code = 0;
    c.futex_armed = false;
    c.futex_key = 0;
    c.futex_deadline = 0;
    c.futex_result = 0;
    c.comm = comm;
    c.ppid = ppid;
    c.pgid = pgid;
    c.sid = sid;
    c.ctty = ctty;
    c.exit_code = 0;
    c.stop_sig = 0;
    c.notified_stop = false;
    c.notified_cont = false;
    c.sig = sig;
    c.pml4 = child_pml4;
    c.kstack = kstack;
    c.kstack_mapped = true;
    c.frame_rsp = cframe as u64;
    c.heap_base = heap_base;
    c.brk = brk;
    c.stack_low = stack_low;
    c.vmas = vmas;
    c.shm = shm;
    c.wait_any = WaitAny::new();
    c.alarm_deadline = 0; // alarms are not inherited by fork
    c.poll_deadline = 0;
    c.poll_armed = false;
    c.cwd = cwd;
    c.env = env;
    c.fds = fds;
    c.state = State::Runnable;
    crate::shm::retain_handles(&shm);
    // Commit: the parent's writable pages become copy-on-write as well, and
    // its stale writable TLB entries go away.
    unsafe {
        fork_mark_parent(parent_pml4, 4);
        asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack, preserves_flags));
    }
    pid
}

/// `SYS_CLONE` back end: create a new thread in the caller's process. The
/// new slot shares the address space (same PML4), fd table (shared core),
/// signal dispositions, cwd/env/shm handles, process identity (`pid`), group
/// and session; it gets its own kernel stack, tid, TLS base (0) and signal
/// mask (inherited from the caller, pending cleared). Returns the new tid or
/// `None` (bad arguments, no free slot, OOM, or a group already exiting).
pub fn clone_thread(entry: u64, arg: u64, user_sp: u64) -> Option<u64> {
    if !kcore::thread::clone_args_valid(entry, user_sp) {
        return None;
    }
    reap_dead();
    let slot = {
        let s = sched();
        let cur = s.current;
        if cur >= MAX_PROCS {
            return None;
        }
        let leader = s.slots[cur].leader_slot as usize;
        if leader >= MAX_PROCS || s.slots[leader].group_exit {
            return None;
        }
        s.slots.iter().position(|p| p.state == State::Free)?
    };
    let kstack = match unsafe { map_slot_kstack(slot) } {
        Ok(f) => f,
        Err(_) => return None,
    };
    // Synthetic ring-3 frame: entry(rdi = arg) with rsp = stack_top.
    let frame =
        (stack_top(slot) - core::mem::size_of::<InterruptFrame>() as u64) as *mut InterruptFrame;
    unsafe {
        core::ptr::write_bytes(frame as *mut u8, 0, core::mem::size_of::<InterruptFrame>());
        (*frame).regs.rdi = arg;
        (*frame).rip = entry;
        (*frame).cs = USER_CODE_SEL as u64 | 3;
        (*frame).rflags = 0x202;
        (*frame).rsp = user_sp;
        (*frame).ss = USER_DATA_SEL as u64 | 3;
    }
    let tid = {
        let s = sched();
        let t = s.next_pid;
        s.next_pid += 1;
        t
    };
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        unsafe {
            unmap_stack_pages(stack_top(slot), &kstack, KERNEL_STACK_PAGES as usize);
        }
        return None;
    }
    let pid = s.slots[cur].pid;
    let leader = s.slots[cur].leader_slot;
    let pml4 = s.slots[cur].pml4;
    let heap_base = s.slots[cur].heap_base;
    let brk = s.slots[cur].brk;
    let stack_low = s.slots[cur].stack_low;
    let vmas = s.slots[cur].vmas;
    let shm = s.slots[cur].shm;
    let cwd = s.slots[cur].cwd;
    let env = s.slots[cur].env;
    let comm = s.slots[cur].comm;
    let ppid = s.slots[cur].ppid;
    let pgid = s.slots[cur].pgid;
    let sid = s.slots[cur].sid;
    let ctty = s.slots[cur].ctty;
    let alarm_deadline = s.slots[cur].alarm_deadline;
    let mut sig = s.slots[cur].sig;
    sig.pending = 0;
    let fds = s.slots[cur].fds.share();
    let c = &mut s.slots[slot];
    c.state = State::Runnable;
    c.pid = pid;
    c.tid = tid;
    c.leader_slot = leader;
    c.fs_base = 0;
    c.comm = comm;
    c.ppid = ppid;
    c.pgid = pgid;
    c.sid = sid;
    c.ctty = ctty;
    c.exit_code = 0;
    c.pml4 = pml4;
    c.fds = fds;
    c.heap_base = heap_base;
    c.brk = brk;
    c.stack_low = stack_low;
    c.vmas = vmas;
    c.shm = shm;
    c.wait_any = WaitAny::new();
    c.alarm_deadline = alarm_deadline;
    c.poll_deadline = 0;
    c.poll_armed = false;
    c.kstack = kstack;
    c.kstack_mapped = true;
    c.frame_rsp = frame as u64;
    c.sig = sig;
    c.stop_sig = 0;
    c.notified_stop = false;
    c.notified_cont = false;
    c.cwd = cwd;
    c.env = env;
    c.on_cpu = NO_CPU;
    c.exec_kill = false;
    c.group_exit = false;
    c.group_exit_code = 0;
    c.futex_armed = false;
    c.futex_key = 0;
    c.futex_deadline = 0;
    c.futex_result = 0;
    Some(tid)
}

/// `SYS_SET_TLS`: set the calling thread's FS base and remember it in the
/// slot for the next context switch. `base` must be below `USER_TOP`.
pub fn set_tls(base: u64) -> bool {
    if !kcore::thread::tls_base_valid(base) {
        return false;
    }
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS || !s.slots[cur].state.is_alive() {
        return false;
    }
    s.slots[cur].fs_base = base;
    // SAFETY: ring 0 with the BKL held; base is a canonical user address.
    unsafe { write_fs_base(base) };
    true
}

/// Outcome of `SYS_FUTEX`'s core: a completed result (0, woken count, -1 or
/// `FUTEX_TIMEOUT`) or block the caller as `Wait::Futex` (the syscall layer
/// rewinds `rip` and restarts it on wakeup).
pub enum FutexOutcome {
    Done(u64),
    Block,
}

/// `SYS_FUTEX` core: WAIT on / WAKE a 32-bit user word keyed by its physical
/// address (so mappings of the same shared frame match across processes).
/// The word must be present and readable (no demand paging) and fit in one
/// page. All state is in the caller's `Process` fields (16-slot static table;
/// no heap). A restarted WAIT reads the stored result/deadline instead of
/// re-checking the user word.
pub fn futex(uaddr: u64, op: u64, val: u64, timeout_ms: u64) -> FutexOutcome {
    const ERR: u64 = u64::MAX;
    if !kcore::thread::futex_op_valid(op) || !kcore::thread::futex_addr_valid(uaddr) {
        return FutexOutcome::Done(ERR);
    }
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS || !s.slots[cur].state.is_alive() {
        return FutexOutcome::Done(ERR);
    }
    if op == FUTEX_WAIT && s.slots[cur].futex_armed {
        let r = s.slots[cur].futex_result;
        if r == 1 {
            s.slots[cur].futex_armed = false;
            return FutexOutcome::Done(0);
        }
        if r == 2 {
            s.slots[cur].futex_armed = false;
            return FutexOutcome::Done(FUTEX_TIMEOUT as u64);
        }
        // A signal interrupted the wait: the deadline survives the restart.
        let deadline = s.slots[cur].futex_deadline;
        if deadline != 0 && crate::timer::ticks() >= deadline {
            s.slots[cur].futex_armed = false;
            return FutexOutcome::Done(FUTEX_TIMEOUT as u64);
        }
        return FutexOutcome::Block;
    }
    // Physical key of the word (translate_user requires a present USER page).
    let cr3 = current_cr3();
    let Some(phys) = (unsafe { translate_user(cr3, uaddr, false) }) else {
        return FutexOutcome::Done(ERR);
    };
    match op {
        FUTEX_WAIT => {
            if val > u32::MAX as u64 {
                return FutexOutcome::Done(ERR);
            }
            let mut b = [0u8; 4];
            if copy_from_user(&mut b, uaddr).is_err() {
                return FutexOutcome::Done(ERR);
            }
            if kcore::thread::futex_word_matches(&b, val) != Some(true) {
                return FutexOutcome::Done(ERR);
            }
            let deadline = if timeout_ms == 0 {
                0
            } else {
                let now = crate::timer::ticks();
                let ticks = timeout_ms.saturating_mul(crate::timer::HZ).div_ceil(1000);
                now.saturating_add(ticks.max(1))
            };
            let p = &mut s.slots[cur];
            p.futex_armed = true;
            p.futex_key = phys;
            p.futex_deadline = deadline;
            p.futex_result = 0;
            FutexOutcome::Block
        }
        FUTEX_WAKE => {
            if val > u32::MAX as u64 {
                return FutexOutcome::Done(ERR);
            }
            let want = val;
            let mut woken = 0u64;
            for i in 0..MAX_PROCS {
                if woken >= want {
                    break;
                }
                let p = &mut s.slots[i];
                if p.futex_armed && p.futex_result == 0 && p.futex_key == phys && p.state.is_alive()
                {
                    p.futex_result = 1;
                    if matches!(p.state, State::Blocked(Wait::Futex)) {
                        p.state = State::Runnable;
                    }
                    woken += 1;
                }
            }
            FutexOutcome::Done(woken)
        }
        _ => FutexOutcome::Done(ERR),
    }
}

/// `begin_group_exit`: mark the leader slot so every live thread terminates
/// at its next safe point with `code`; wake Blocked/Stopped siblings and kick
/// Running siblings on other CPUs. Called with the BKL held.
fn begin_group_exit(s: &mut Sched, cur: usize, code: u64) {
    let leader = s.slots[cur].leader_slot as usize;
    if leader >= MAX_PROCS {
        return;
    }
    let masked = code & !(STOP_TAG | CONT_TAG);
    s.slots[leader].group_exit = true;
    s.slots[leader].group_exit_code = masked;
    let pid = s.slots[cur].pid;
    let me = crate::percpu::this_index();
    for j in 0..MAX_PROCS {
        if j == cur {
            continue;
        }
        let q = &mut s.slots[j];
        if q.pid != pid || !q.state.is_alive() {
            continue;
        }
        match q.state {
            State::Blocked(_) => q.state = State::Runnable,
            State::Stopped => {
                q.state = State::Runnable;
                q.stop_sig = 0;
            }
            State::Running if q.on_cpu != NO_CPU && q.on_cpu as usize != me => {
                crate::percpu::cpu_at(q.on_cpu as usize)
                    .kick
                    .store(true, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

/// `SYS_EXIT_GROUP` back end: mark every thread of the caller's process for
/// termination with `code`; the syscall layer then returns `Flow::Exit(code)`
/// for the calling thread itself.
pub fn prepare_exit_group(code: u64) {
    let s = sched();
    let cur = s.current;
    if cur < MAX_PROCS {
        begin_group_exit(s, cur, code);
    }
}

/// `SYS_GETPID`.
pub fn current_pid() -> u64 {
    pcb().pid
}

/// `SYS_GETPPID`: the caller's parent pid (0 for a kernel `run` child or an
/// orphan whose parent exited).
pub fn current_ppid() -> u64 {
    pcb().ppid
}

/// The running process's pid, or `None` in kernel/shell context (procfs
/// `/proc/self` lookup and listing must not panic there).
pub fn try_current_pid() -> Option<u64> {
    let s = sched();
    if s.current < MAX_PROCS && s.slots[s.current].pid != 0 {
        Some(s.slots[s.current].pid)
    } else {
        None
    }
}

/// Whether process `pid` is still alive (not reaped/Dead/Free). Used by the
/// ping table to reclaim slots left by a killed process.
pub fn pid_is_alive(pid: u64) -> bool {
    let s = sched();
    s.slots.iter().any(|p| p.pid == pid && p.state.is_alive())
}

/// Map `slot`'s 32 KiB kernel stack into the kernel tables. Frames are
/// zero-filled so no kernel data leaks between runs. On failure the pages
/// mapped so far are cleared and freed; intermediate page tables stay.
unsafe fn map_slot_kstack(slot: usize) -> Result<[u64; KERNEL_STACK_PAGES as usize], &'static str> {
    let top = stack_top(slot);
    let mut frames = [0u64; KERNEL_STACK_PAGES as usize];
    for (mapped, i) in (0..KERNEL_STACK_PAGES as usize).enumerate() {
        let Some(phys) = alloc_frame() else {
            unmap_stack_pages(top, &frames, mapped);
            return Err("out of frames");
        };
        ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        if let Err(e) =
            crate::paging::map_page(top - (i as u64 + 1) * 0x1000, phys, PRESENT | WRITABLE | NX)
        {
            free_frame(phys);
            unmap_stack_pages(top, &frames, mapped);
            return Err(e);
        }
        frames[i] = phys;
    }
    Ok(frames)
}

/// Clear + invlpg + free `count` kernel-stack pages at `top`. The pages are
/// cleared through whichever root is active: PML4[511] is shared by every
/// address space, so the walk reaches the same kernel page tables. Nothing
/// may be executing on the stack.
unsafe fn unmap_stack_pages(top: u64, frames: &[u64; KERNEL_STACK_PAGES as usize], count: usize) {
    let kcr3 = current_cr3();
    for i in 0..count {
        let va = top - (i as u64 + 1) * 0x1000;
        clear_pte(kcr3, va);
        asm!("invlpg [{0}]", in(reg) va, options(nostack, preserves_flags));
        // Other CPUs flush for this at their next BKL acquire (see KGEN).
        crate::percpu::KGEN.fetch_add(1, Ordering::Release);
        free_frame(frames[i]);
    }
}

/// Release one slot's user address space, kernel stack and fds. The slot's
/// own PML4 must not be the active CR3 and its kernel stack must not be in
/// use (see `wait_child`, `reap_dead` and `cleanup_all_dead` for why each
/// caller satisfies that). `pid` and `ppid` are cleared; `exit_code` is kept.
unsafe fn destroy_slot(slot: usize) {
    let (is_leader, pml4, frames, mapped) = {
        let p = &sched().slots[slot];
        (
            p.leader_slot as usize == slot,
            p.pml4,
            p.kstack,
            p.kstack_mapped,
        )
    };
    // Shared process resources (address space, shm handles) belong to the
    // leader slot only. A non-leader thread slot owns just its kernel stack
    // and its FdTable handle (which only decrements the shared core's count).
    if is_leader && pml4 != 0 {
        destroy(pml4);
    }
    if mapped {
        unmap_stack_pages(stack_top(slot), &frames, KERNEL_STACK_PAGES as usize);
    }
    // Take the fd table out and drop it with no scheduler borrow live: the
    // last reference to an open file flushes a writable FAT file (AHCI I/O)
    // and closing a pipe end wakes the other side (`wake_pipe` -> `sched()`).
    // Both are fine here (syscall or boot-stack teardown context with IF=0,
    // never an interrupt handler).
    let fds = core::mem::replace(&mut sched().slots[slot].fds, FdTable::new());
    drop(fds);
    if is_leader {
        let mut shm = core::mem::replace(
            &mut sched().slots[slot].shm,
            [0; crate::shm::MAX_SHM_HANDLES],
        );
        crate::shm::release_handles(&mut shm);
    } else {
        sched().slots[slot].shm = [0; crate::shm::MAX_SHM_HANDLES];
    }
    let p = &mut sched().slots[slot];
    p.state = State::Free;
    p.pml4 = 0;
    p.kstack_mapped = false;
    p.frame_rsp = 0;
    p.pid = 0;
    p.tid = 0;
    p.leader_slot = NO_LEADER;
    p.fs_base = 0;
    p.comm = [0; COMM_MAX];
    p.ppid = 0;
    p.pgid = 0;
    p.sid = 0;
    p.ctty = Some(TtyKind::Console);
    p.wait_any = WaitAny::new();
    p.alarm_deadline = 0;
    p.poll_deadline = 0;
    p.poll_armed = false;
    p.stop_sig = 0;
    p.notified_stop = false;
    p.notified_cont = false;
    p.heap_base = 0;
    p.brk = 0;
    p.stack_low = 0;
    p.vmas.clear();
    p.cwd = Cwd::root();
    p.env = kcore::env::EnvTable::new();
    p.sig = SigState::new();
    p.exec_kill = false;
    p.group_exit = false;
    p.group_exit_code = 0;
    p.futex_armed = false;
    p.futex_key = 0;
    p.futex_deadline = 0;
    p.futex_result = 0;
}

/// Roll back a partially loaded batch (no slot ever ran).
fn destroy_all_slots() {
    for i in 0..MAX_PROCS {
        if sched().slots[i].state != State::Free {
            unsafe { destroy_slot(i) };
        }
    }
    sched().current = NO_CURRENT;
}

/// The executable being loaded: an open FAT file read through `read_at`
/// (nothing of it is held in the heap; each segment page is read straight into
/// its frame). The file is closed when this guard drops, on every path.
struct ElfFile {
    file: crate::vfs::VfsFile,
}

impl ElfFile {
    fn open(path: &str) -> Option<ElfFile> {
        let file = crate::vfs::open(path, crate::vfs::OpenMode::Read).ok()?;
        Some(ElfFile { file })
    }

    /// Read exactly `buf.len()` bytes at `off`.
    fn read(&mut self, off: u64, buf: &mut [u8]) -> bool {
        matches!(self.file.read_at(off, buf), Ok(n) if n == buf.len())
    }

    fn parse(&mut self) -> Result<Image, &'static str> {
        let len = self.file.size();
        kcore::elf::parse(len, &mut |off, buf| self.read(off, buf))
    }
}

impl Drop for ElfFile {
    fn drop(&mut self) {
        // A read-only open has nothing to commit; the result is irrelevant.
        let _ = self.file.close();
    }
}

/// Build the user address space (ELF segments, user stack, framebuffer).
/// Returns a `run:` error string instead of printing/panicking; the caller
/// always destroys the partially built space. A frame allocated here but not
/// yet linked into the tables is freed before returning an error. Segment
/// bytes are read from `file` one page at a time straight into the frames
/// (`elf::parse` already checked every file range against the file size).
unsafe fn build_user_as(
    pml4: u64,
    img: &Image,
    file: &mut ElfFile,
    fb_addr: u64,
    fb_size: u64,
) -> Result<(), &'static str> {
    // PT_LOAD segments: RX for code, RW|NX / R|NX for data, zero-filled tails.
    for seg in &img.segments {
        if (seg.file_offset & 0xfff) != (seg.vaddr & 0xfff) {
            return Err("segment file/vaddr page offset mismatch");
        }
        let flags = if seg.flags & 1 != 0 {
            PRESENT | USER // PF_X: executable, read-only
        } else if seg.flags & 2 != 0 {
            PRESENT | WRITABLE | USER | NX
        } else {
            PRESENT | USER | NX
        };
        let pages = seg.memsz.div_ceil(0x1000);
        for i in 0..pages {
            let Some(phys) = alloc_frame() else {
                return Err("out of frames");
            };
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = map_user(pml4, seg.vaddr + i * 0x1000, phys, flags) {
                free_frame(phys);
                return Err(e);
            }
        }
        let mut done = 0u64;
        while done < seg.filesz {
            let chunk = core::cmp::min(PAGE_SIZE, seg.filesz - done);
            let vpage = seg.vaddr + done;
            let Some(phys) = translate(pml4, vpage) else {
                return Err("internal error: unmapped segment page");
            };
            let dst = core::slice::from_raw_parts_mut(
                (PHYSMAP_BASE + (phys & !0xfff)) as *mut u8,
                chunk as usize,
            );
            if !file.read(seg.file_offset + done, dst) {
                return Err("image read failed");
            }
            done += chunk;
        }
    }

    // User stack (grows down from USER_STACK_TOP).
    for i in 0..USER_STACK_PAGES {
        let Some(phys) = alloc_frame() else {
            return Err("out of frames");
        };
        ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
        if let Err(e) = map_user(
            pml4,
            USER_STACK_TOP - (i + 1) * 0x1000,
            phys,
            PRESENT | WRITABLE | USER | NX,
        ) {
            free_frame(phys);
            return Err(e);
        }
    }

    // Framebuffer 1:1, cache-disabled, USER read/write, NX. The same leaf is
    // used by print! while user tables are active and by fbtest/compositors;
    // DEV_NOFREE keeps `destroy` from returning device memory to the allocator.
    if fb_addr != 0 && fb_size != 0 {
        let Some(fb_end) = fb_addr.checked_add(fb_size) else {
            return Err("framebuffer address overflow");
        };
        let mut page = fb_addr & !0x1f_ffff;
        while page < fb_end {
            map_user_2m(pml4, page, page, PRESENT | WRITABLE | USER | PCD | NX)?;
            page += 0x20_0000;
        }
    }
    Ok(())
}

extern "sysv64" {
    /// Save the shell context, switch to the first process's CR3/FS base and
    /// iretq into its synthetic/saved frame. Returns (via `finish_scheduler`)
    /// after the last process dies and cleanup has restored the shell context.
    fn scheduler_start(ucr3: u64, frame_rsp: u64, fs_base: u64);
}

/// Round-robin search for the next Runnable slot after `cur`.
fn pick_next(s: &Sched, cur: usize) -> Option<usize> {
    for step in 1..=MAX_PROCS {
        let i = (cur + step) % MAX_PROCS;
        if s.slots[i].state == State::Runnable {
            return Some(i);
        }
    }
    None
}

/// Make `next` the running slot of THIS CPU: publish it, point this CPU's
/// TSS.RSP0 at its kernel stack, switch CR3 and return the frame RSP the IDT
/// stub must resume from. Runs under the BKL on the old slot's kernel stack,
/// which stays mapped in the new address space through the shared PML4[511];
/// the stub releases the BKL only after it moved off that stack.
fn activate(next: usize) -> *mut InterruptFrame {
    let me = crate::percpu::this_index();
    let (pml4, frame_rsp, fs_base) = {
        let s = sched();
        save_outgoing_fs_base(s);
        s.current = next;
        s.slots[next].state = State::Running;
        s.slots[next].on_cpu = me as u8;
        crate::gdt::set_rsp0(stack_top(next));
        (
            s.slots[next].pml4,
            s.slots[next].frame_rsp,
            s.slots[next].fs_base,
        )
    };
    crate::percpu::cpu_at(me)
        .idle
        .store(false, Ordering::Relaxed);
    unsafe {
        write_fs_base(fs_base);
        asm!("mov cr3, {0}", in(reg) pml4, options(nostack));
    }
    frame_rsp as *mut InterruptFrame
}

/// Nothing to run on this CPU: switch to the kernel CR3 (so no dead
/// process's tables stay live here) and return this CPU's idle frame, on its
/// own idle stack. The caller is still on the old slot's kernel stack; the
/// stub's `rsp` switch moves off it before the BKL is released.
fn go_idle() -> *mut InterruptFrame {
    let cpu = crate::percpu::cpu();
    {
        let s = sched();
        save_outgoing_fs_base(s);
        s.current = IDLE_CURRENT;
    }
    cpu.idle.store(true, Ordering::Relaxed);
    unsafe {
        write_fs_base(0);
        asm!("mov cr3, {0}", in(reg) crate::percpu::kernel_cr3(), options(nostack));
    }
    cpu.idle_frame.load(Ordering::Relaxed) as *mut InterruptFrame
}

/// An interrupt in this CPU's idle context (ring 0, `current == IDLE`):
/// start a Runnable slot if there is one, else keep idling. A no-op for any
/// other ring-0 frame (the kernel shell, an AHCI wait).
fn idle_pick(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    let s = sched();
    if s.current != IDLE_CURRENT {
        return frame;
    }
    match pick_next(s, MAX_PROCS - 1) {
        Some(next) => activate(next),
        None => frame,
    }
}

/// Reschedule IPI / device IRQ hook: an idle CPU looks for work; a ring-3
/// frame resumes unchanged (the IPI's purpose was to enter the kernel so that
/// `deliver_signals` runs at the tail).
pub fn on_resched(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    if crate::idt::saved_cs(frame) & 3 == 3 {
        return frame;
    }
    idle_pick(frame)
}

/// Timer hook: user-mode round-robin. Called after the EOI, tick accounting
/// and `wake_sleepers` (boot CPU).
///
/// Only ring-3 frames are switched. A ring-0 frame may hold global locks
/// (heap/console, FAT cache/bounce, AHCI command state) or a per-slot
/// `&mut FdTable`/`Sched` borrow, so preempting it could deadlock or corrupt
/// state. Blocking is therefore never done mid-kernel: a syscall that cannot
/// complete returns `Flow::Block` and the switch happens at syscall exit
/// (`block_current`). A ring-0 tick in the CPU's idle context starts work.
/// Returns the frame unchanged for other ring-0 frames and when no other
/// Runnable slot exists, preserving the single-process behavior.
pub fn on_timer(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    if crate::idt::saved_cs(frame) & 3 != 3 {
        return idle_pick(frame);
    }
    let cur = sched().current;
    if cur >= MAX_PROCS {
        return frame;
    }
    switch_to_next(frame)
}

/// `SYS_YIELD` back end: the timer's round-robin choice applied to the
/// syscall frame. Runs with IF=0 at syscall exit with no ring-0 state live
/// (the same condition as `block_current`). With no other Runnable slot the
/// caller resumes at once.
pub fn yield_current(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    switch_to_next(frame)
}

/// Park the Running slot (as Runnable, resuming at `frame`) and activate the
/// next Runnable one; `frame` itself when nothing else can run.
fn switch_to_next(frame: *mut InterruptFrame) -> *mut InterruptFrame {
    let cur = sched().current;
    let next = {
        let s = sched();
        if s.slots[cur].state != State::Running {
            return frame;
        }
        let Some(next) = pick_next(s, cur) else {
            return frame;
        };
        s.slots[cur].frame_rsp = frame as u64;
        s.slots[cur].state = State::Runnable;
        s.slots[cur].on_cpu = NO_CPU;
        next
    };
    activate(next)
}

/// Exit status for a ring-3 fault on `vector`.
pub fn fault_status(vector: u32) -> u64 {
    FAULT_STATUS_BASE + vector as u64
}

/// Post signal `sig` to slot `i` (alive). Ignored dispositions drop it (blocked
/// or not). The bit is marked pending; SIGCONT and the stop signals cancel each
/// other in the pending set. Only field flips happen here, so this is safe from
/// IRQ context (no allocation, no locks):
/// - a Blocked slot wakes only for SIGKILL or a signal it does not block (a
///   blocked signal never disturbs a wait);
/// - a Stopped slot reacts only to SIGKILL (made Runnable; its next dispatch
///   terminates it through the normal `deliver_signals`/`terminate_current` on
///   its own stack, closing its fds AT EXIT, invariant 12) and SIGCONT (made
///   Runnable, stop reports cleared, parent owed a continuation). Every other
///   signal stays pending until SIGCONT;
/// - a Running slot on another CPU gets the reschedule kick.
///
/// SIGCHLD is posted to the parent on a stop (`stop_current`) and continuation.
/// Returns false for a slot that is not alive.
fn post_signal(s: &mut Sched, i: usize, sig: u64) -> bool {
    if !s.slots[i].state.is_alive() {
        return false;
    }
    let bit = 1u32 << sig;
    let mut continued = false;
    {
        let p = &mut s.slots[i];
        if p.sig.ignores(sig) {
            return true;
        }
        // A SIGCONT whose default action would "continue" has no effect on a
        // process that is not stopped (POSIX): drop it instead of marking it
        // pending, so it cannot wake a sleeper or disturb a blocked syscall.
        // `fg` sends SIGCONT to a running job's group; a caught SIGCONT is
        // delivered normally (it may interrupt a wait like any caught signal).
        if sig == SIGCONT && p.state != State::Stopped && p.sig.handler[SIGCONT as usize] == SIG_DFL
        {
            return true;
        }
        p.sig.pending |= bit;
        if sig == SIGCONT {
            p.sig.pending &= !STOP_SIGNALS;
        } else if STOP_SIGNALS & bit != 0 {
            p.sig.pending &= !(1u32 << SIGCONT);
        }
        match p.state {
            State::Stopped => {
                // POSIX/Linux: SIGKILL terminates a stopped process, but the
                // termination itself runs on the target's own count when it is
                // next dispatched; SIGCONT continues it. Everything else waits.
                if sig == SIGKILL || sig == SIGCONT {
                    p.state = State::Runnable;
                    p.stop_sig = 0;
                    p.notified_stop = false;
                    if sig == SIGCONT {
                        p.notified_cont = true;
                        continued = true;
                    }
                }
            }
            State::Blocked(_) => {
                if sig == SIGKILL || p.sig.blocked & bit == 0 {
                    p.state = State::Runnable;
                }
            }
            State::Running if p.on_cpu != NO_CPU => {
                let me = crate::percpu::this_index();
                if p.on_cpu as usize != me {
                    crate::percpu::cpu_at(p.on_cpu as usize)
                        .kick
                        .store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
    if continued {
        let ppid = s.slots[i].ppid;
        let cpid = s.slots[i].pid;
        wake_waiters_for_child(s, ppid, cpid);
        if ppid != 0 && s.slots.iter().any(|q| q.pid == ppid && q.state.is_alive()) {
            post_process_signal(s, ppid, SIGCHLD);
        }
        wake_any_child(s);
    }
    true
}

/// Wake every thread of parent process `ppid` blocked in `wait` for child
/// `child_pid` (`w == 0` = any child). Returns nothing; the restarted
/// `wait_child` decides whether the flags report the event.
fn wake_waiters_for_child(s: &mut Sched, ppid: u64, child_pid: u64) {
    if ppid == 0 {
        return;
    }
    for j in 0..MAX_PROCS {
        let p = &mut s.slots[j];
        if p.pid == ppid && p.state.is_alive() {
            if let State::Blocked(Wait::Child(w)) = p.state {
                if w == 0 || w == child_pid {
                    p.state = State::Runnable;
                }
            }
        }
    }
}

/// Post a process-directed signal to thread group `tgid`: choose one live
/// thread that does not block `sig` (preferring the leader) and post it
/// there; if every thread blocks it, post to the leader/first live thread so
/// it stays pending until unblocked. `SIGCONT` continues every stopped thread
/// of the process. Returns false when no thread is alive.
fn post_process_signal(s: &mut Sched, tgid: u64, sig: u64) -> bool {
    let bit = 1u32 << sig;
    let mut any = false;
    let mut leader = None;
    let mut target = None;
    for i in 0..MAX_PROCS {
        let p = &s.slots[i];
        if p.pid != tgid || !p.state.is_alive() {
            continue;
        }
        any = true;
        let is_leader = p.leader_slot as usize == i;
        if is_leader {
            leader = Some(i);
        }
        if !p.sig.ignores(sig) && p.sig.blocked & bit == 0 {
            if is_leader {
                target = Some(i);
                break;
            }
            if target.is_none() {
                target = Some(i);
            }
        }
    }
    if !any {
        return false;
    }
    if sig == SIGCONT {
        // Continue every stopped thread of the process; a caught SIGCONT is
        // also delivered to one target (default SIGCONT on running threads is
        // dropped). The continuation event is reported to the parent once.
        let mut stopped = [false; MAX_PROCS];
        let mut any_stopped = false;
        for i in 0..MAX_PROCS {
            let p = &s.slots[i];
            if p.pid == tgid && p.state.is_alive() && p.state == State::Stopped {
                stopped[i] = true;
                any_stopped = true;
            }
        }
        let mut reported = false;
        for i in 0..MAX_PROCS {
            if stopped[i] {
                post_signal(s, i, SIGCONT);
                if reported {
                    s.slots[i].notified_cont = false;
                }
                reported = true;
            }
        }
        if !any_stopped {
            if let Some(t) = target.or(leader) {
                if s.slots[t].sig.handler[SIGCONT as usize] != SIG_DFL {
                    post_signal(s, t, SIGCONT);
                }
            }
        }
        return true;
    }
    let t = target.or(leader).or_else(|| {
        (0..MAX_PROCS).find(|&i| s.slots[i].pid == tgid && s.slots[i].state.is_alive())
    });
    match t {
        Some(i) => post_signal(s, i, sig),
        None => false,
    }
}

/// A `write` to a pipe with no reader: post `SIGPIPE` to the calling process.
/// Called from syscall context with no scheduler borrow live; the syscall
/// still returns -1, and the tail `deliver_signals` runs the disposition
/// (default terminates 141, a handler runs, ignored/blocked leaves -1).
pub fn post_sigpipe() {
    let s = sched();
    let cur = s.current;
    if cur < MAX_PROCS && s.slots[cur].state.is_alive() {
        post_signal(s, cur, SIGPIPE);
    }
}

/// `SYS_ALARM`: arm the caller's alarm for `seconds` (0 cancels; clamped to
/// `u32::MAX` so `seconds * HZ` cannot overflow) and return the previous
/// alarm's remaining seconds rounded up (0 when none).
pub fn alarm(seconds: u64) -> u64 {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return 0;
    }
    let now = crate::timer::ticks();
    let p = &mut s.slots[cur];
    let prev = p.alarm_deadline;
    let remaining = if prev > now {
        (prev - now).div_ceil(crate::timer::HZ)
    } else {
        0
    };
    if seconds == 0 {
        p.alarm_deadline = 0;
    } else {
        let secs = seconds.min(u32::MAX as u64);
        p.alarm_deadline = now.saturating_add(secs.saturating_mul(crate::timer::HZ));
    }
    sync_group_fields(s, cur);
    remaining
}

fn clear_poll(p: &mut Process) {
    p.poll_armed = false;
    p.poll_deadline = 0;
}

/// Outcome of `SYS_POLL`'s core.
pub enum PollResult {
    /// `n` descriptors have a nonzero `revents`.
    Ready(usize),
    /// No descriptor is ready and the timeout (0 or expired) passed.
    Timeout,
    /// Block as `Wait::Poll` with the deadline stored in the slot.
    Block,
    /// Bad timeout value.
    Error,
}

/// `SYS_POLL` core: fill `revents` for every entry, returning at once when
/// anything is ready/expired or arming `Wait::Poll`. Readiness is computed
/// without consuming data and without allocation; the stored deadline makes
/// a syscall restart after a signal/wake keep the original timeout.
pub fn poll(fds: &mut [PollFd], timeout_ms: u64) -> PollResult {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return PollResult::Error;
    }
    let timeout = timeout_ms as i64;
    if timeout < -1 {
        clear_poll(&mut s.slots[cur]);
        return PollResult::Error;
    }
    let fg = s.tty.fg_pgrp();
    let allowed = {
        let p = &s.slots[cur];
        fg != 0 && p.pgid == fg
    };
    let mut count = 0usize;
    for f in fds.iter_mut() {
        f.revents = 0;
        if f.fd < 0 {
            continue;
        }
        let fd = f.fd as u64;
        let rev = {
            let p = &s.slots[cur];
            match p.fds.peek(fd) {
                Some(file) => file.poll_revents(f.events, &s.tty, allowed),
                None => common::POLLNVAL,
            }
        };
        f.revents = rev;
        if rev != 0 {
            count += 1;
        }
    }
    if count > 0 {
        clear_poll(&mut s.slots[cur]);
        return PollResult::Ready(count);
    }
    let now = crate::timer::ticks();
    let p = &mut s.slots[cur];
    if timeout == 0 {
        clear_poll(p);
        return PollResult::Timeout;
    }
    let deadline = if p.poll_armed {
        p.poll_deadline
    } else if timeout == -1 {
        0
    } else {
        let ticks = (timeout as u64)
            .saturating_mul(crate::timer::HZ)
            .div_ceil(1000);
        now.saturating_add(ticks)
    };
    if timeout != -1 && deadline != 0 && now >= deadline {
        clear_poll(p);
        return PollResult::Timeout;
    }
    p.poll_deadline = deadline;
    p.poll_armed = true;
    PollResult::Block
}

/// Cancel any armed poll state of the calling process (syscall argument
/// validation failure, exec).
pub fn poll_abort() {
    let s = sched();
    let cur = s.current;
    if cur < MAX_PROCS {
        clear_poll(&mut s.slots[cur]);
    }
}

/// Does process group `pgid` have a member that can still join it? A live
/// member or a Zombie counts: a shell adds a pipeline's later stages after the
/// first stage may already have exited (its unreaped Zombie keeps the group
/// joinable until the shell reaps it after the whole line).
fn pgrp_exists(s: &Sched, pgid: u64) -> bool {
    pgid != 0
        && s.slots
            .iter()
            .any(|p| p.pgid == pgid && (p.state.is_alive() || p.state == State::Zombie))
}

/// Does group `pgid` still have someone who can run or be stopped? Dead,
/// reaped and Zombie slots do not count: the console tty must not be handed to
/// a group with nobody left to read it (a Zombie cannot be continued).
fn pgrp_has_alive(s: &Sched, pgid: u64) -> bool {
    pgid != 0 && s.slots.iter().any(|p| p.pgid == pgid && p.state.is_alive())
}

/// Foreground process group of a tty (0 = none).
pub fn tty_getpgrp_for(kind: TtyKind) -> u64 {
    match kind {
        TtyKind::Console => sched().tty.fg_pgrp(),
        TtyKind::Pty(idx) => crate::pty::fg_pgrp(idx),
    }
}

/// Make `pgid` the foreground group of `kind`'s tty and wake its input waiters
/// (the input may already be queued, A5). `job_control` enables Ctrl-Z; the
/// kernel shell's `run` batch passes false. 0 clears the group (end of a
/// batch). False for an unknown non-zero group.
pub fn tty_setpgrp_for(kind: TtyKind, pgid: u64, job_control: bool) -> bool {
    let s = sched();
    if pgid != 0 && !pgrp_has_alive(s, pgid) {
        return false;
    }
    match kind {
        TtyKind::Console => s.tty.set_foreground(pgid, job_control),
        TtyKind::Pty(idx) => crate::pty::set_foreground(idx, pgid, job_control),
    }
    wake_stdin_group(s, kind, pgid);
    true
}

/// Wake the readers of `pgid` (0 = none) on `kind`'s tty: console
/// `Wait::Stdin`/`Wait::TtyTimeout` or pty `Wait::PtySlaveRead`/
/// `Wait::PtySlaveTimeout`. Shared by every keyboard/serial IRQ (`wake_stdin`)
/// and `tty_setpgrp`/`SPAWN_FG` (A5). A timed reader re-checks its stored
/// deadline after the wake, so an early wake only re-blocks.
fn wake_stdin_group(s: &mut Sched, kind: TtyKind, pgid: u64) {
    if !s.batch_active || pgid == 0 {
        return;
    }
    for p in s.slots.iter_mut() {
        if p.pgid != pgid {
            continue;
        }
        let wake = match kind {
            TtyKind::Console => matches!(
                p.state,
                State::Blocked(Wait::Stdin | Wait::TtyTimeout { .. } | Wait::Poll)
            ),
            TtyKind::Pty(_) => matches!(
                p.state,
                State::Blocked(Wait::PtySlaveRead | Wait::PtySlaveTimeout { .. } | Wait::Poll)
            ),
        };
        if wake {
            p.state = State::Runnable;
        }
    }
}

/// Post `sig` once to every process (thread group) with a live member in
/// process group `pgid`.
fn post_group(s: &mut Sched, pgid: u64, sig: u64) {
    let mut seen = [0u64; MAX_PROCS];
    let mut n = 0usize;
    for i in 0..MAX_PROCS {
        if s.slots[i].pgid != pgid || !s.slots[i].state.is_alive() {
            continue;
        }
        let tgid = s.slots[i].pid;
        if seen[..n].contains(&tgid) {
            continue;
        }
        seen[n] = tgid;
        n += 1;
        post_process_signal(s, tgid, sig);
    }
}

/// Outcome of the fd foreground check (`SYS_READ`).
pub enum StdinGate {
    /// The caller is in the tty's foreground group: read normally.
    Allow,
    /// SIGTTIN was posted to the caller's group: rewind `rip` and re-execute
    /// the syscall (A2); a stop happens at the exit tail, a handler runs then.
    Restart,
    /// No foreground group, or SIGTTIN is blocked/ignored: -1 (POSIX EIO).
    Deny,
}

/// May the caller read `kind`'s tty? A background reader gets SIGTTIN posted
/// to its whole group (Linux semantics; the default action stops it and the
/// read restarts after `fg`/SIGCONT, so `cat` sees no error).
pub fn stdin_gate_for(kind: TtyKind) -> StdinGate {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return StdinGate::Deny;
    }
    let fg = tty_fg(s, kind);
    if fg == 0 {
        // A pty with no foreground group yet (before `tcsetpgrp`) is readable;
        // the console keeps its boot-session behavior (no group = deny).
        return if matches!(kind, TtyKind::Pty(_)) {
            StdinGate::Allow
        } else {
            StdinGate::Deny
        };
    }
    let pgid = s.slots[cur].pgid;
    if pgid == fg {
        return StdinGate::Allow;
    }
    let bit = 1u32 << SIGTTIN;
    if s.slots[cur].sig.blocked & bit != 0 || s.slots[cur].sig.ignores(SIGTTIN) {
        return StdinGate::Deny;
    }
    post_group(s, pgid, SIGTTIN);
    StdinGate::Restart
}

/// POSIX `tcsetpgrp`/`SPAWN_FG` permission for `kind`'s tty: may the caller
/// change its foreground group? False means SIGTTOU was posted to the
/// caller's group and the syscall must restart (unless SIGTTOU is
/// blocked/ignored, in which case it proceeds). The caller in the current
/// foreground group, no foreground group, or a foreground group with no alive
/// member always proceed. A shell that is not the foreground group (it is
/// waiting for a stopped job) still takes the terminal back because it ignores
/// SIGTTOU, as real shells do.
pub fn tty_access_allowed_for(kind: TtyKind) -> bool {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return false;
    }
    let fg = tty_fg(s, kind);
    let my = s.slots[cur].pgid;
    if fg == 0 || my == fg {
        return true;
    }
    if !s.slots.iter().any(|p| p.state.is_alive() && p.pgid == fg) {
        return true; // stale/dead foreground group: do not trap the caller
    }
    let bit = 1u32 << SIGTTOU;
    if s.slots[cur].sig.blocked & bit != 0 || s.slots[cur].sig.ignores(SIGTTOU) {
        return true;
    }
    post_group(s, my, SIGTTOU);
    false
}

/// Post `sig` once per process (thread group) in process group `pgid` whose
/// shared disposition does not ignore it; true when at least one process was
/// signalled (the ctrl-key claim test).
fn post_group_claimed(s: &mut Sched, pgid: u64, sig: u64) -> bool {
    let mut tgs = [0u64; MAX_PROCS];
    let mut n = 0usize;
    for i in 0..MAX_PROCS {
        if s.slots[i].state.is_alive() && s.slots[i].pgid == pgid {
            let tgid = s.slots[i].pid;
            if !tgs[..n].contains(&tgid) {
                tgs[n] = tgid;
                n += 1;
            }
        }
    }
    if n == 0 {
        return false;
    }
    let mut any = false;
    for t in &tgs[..n] {
        let ignores = s
            .slots
            .iter()
            .find(|p| p.pid == *t && p.state.is_alive())
            .map(|p| p.sig.ignores(sig))
            .unwrap_or(true);
        if !ignores {
            any = true;
        }
    }
    if !any {
        return false;
    }
    for t in &tgs[..n] {
        post_process_signal(s, *t, sig);
    }
    true
}

/// Ctrl-C/Ctrl-Z from the keyboard or serial line: post to every alive process
/// in the console foreground group and flush the pending input (POSIX: the
/// line is discarded). Returns false when the key is not claimed: no batch, no
/// foreground group, Ctrl-Z without job control, no alive member, or every
/// member ignores the signal (the `etx` caller then queues 0x03 for Ctrl-C).
fn ctrl_key(sig: u64, job_control: bool) -> bool {
    let s = sched();
    if !s.batch_active || s.tty.fg_pgrp() == 0 {
        return false;
    }
    if job_control && !s.tty.job_control() {
        return false;
    }
    let fg = s.tty.fg_pgrp();
    if !post_group_claimed(s, fg, sig) {
        return false;
    }
    // A claimed Ctrl-C/Ctrl-Z discards the line in the kernel editor too, not
    // only the bytes still queued in the ring. A partial line must not leak
    // into a handler or the process that reads next.
    s.tty.clear_editor();
    s.tty.clear_raw_deadline();
    crate::keyboard::flush();
    true
}

/// Ctrl-C/Ctrl-Z on a pty slave input stream: post `sig` to every alive
/// process in the pty foreground group `fg`. Called by the pty write/read
/// paths, which read `fg`/`job_control` from the pty tty first (so this helper
/// touches only `Sched`). Returns false when the key is not claimed (no
/// batch, no foreground group, job control disabled for Ctrl-Z, no alive
/// member, or every member ignores the signal).
pub fn pty_ctrl_key(fg: u64, job_control: bool, sig: u64, require_job: bool) -> bool {
    let s = sched();
    if !s.batch_active || fg == 0 {
        return false;
    }
    if require_job && !job_control {
        return false;
    }
    post_group_claimed(s, fg, sig)
}

/// Ctrl-C: SIGINT to the console foreground group; false means the keyboard
/// should queue ETX (the shells turn it into `^C` and a fresh prompt).
pub fn on_ctrl_c() -> bool {
    ctrl_key(SIGINT, false)
}

/// Ctrl-Z: SIGTSTP to the console foreground group; false drops the key (no
/// byte fallback). Ignored for a kernel `run` batch (no job control).
pub fn on_ctrl_z() -> bool {
    ctrl_key(SIGTSTP, true)
}

/// `SYS_KILL`: post `sig` to `pid`, or to the whole process group `-pid`
/// (negative, two's complement). Signal 0 is the POSIX existence probe: it
/// posts nothing and reports whether the pid (or any group member) is alive
/// (not Zombie/Dead/Free). False for pid 0, an unsupported signal, an unknown
/// pid/group, or a process that already exited. There is no permission model:
/// any process may signal any live pid or group (a single-user hobby OS;
/// `kill.elf` must reach the shell's background jobs).
pub fn kill_pid(pid: u64, sig: u64) -> bool {
    if pid == 0 || (sig != 0 && !sig_valid(sig)) {
        return false;
    }
    let s = sched();
    let signed = pid as i64;
    if signed < 0 {
        let pgid = signed.wrapping_neg() as u64;
        if pgid == 0 || !s.slots.iter().any(|p| p.pgid == pgid && p.state.is_alive()) {
            return false;
        }
        if sig != 0 {
            post_group(s, pgid, sig);
        }
        return true;
    }
    if !s.slots.iter().any(|p| p.pid == pid && p.state.is_alive()) {
        return false;
    }
    if sig == 0 {
        return true;
    }
    post_process_signal(s, pid, sig)
}

/// `SYS_SETPGID`: move `pid` (0 = caller) into group `pgid` (0 = `pid`). The
/// target must be the caller or its child, alive (no Zombie/Dead), not a
/// session leader, and in the CALLER's session; a group other than the
/// target's own pid must already exist (a Zombie member counts). A child
/// that called `setsid` therefore cannot be moved back.
pub fn setpgid(pid: u64, pgid: u64) -> bool {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return false;
    }
    let me = s.slots[cur].pid;
    let target = if pid == 0 {
        cur
    } else {
        match s
            .slots
            .iter()
            .position(|p| p.pid == pid && p.state.is_alive())
        {
            Some(i) => i,
            None => return false,
        }
    };
    let target_pid = s.slots[target].pid;
    if target_pid != me && s.slots[target].ppid != me {
        return false;
    }
    let target_sid = s.slots[target].sid;
    // POSIX EPERM: a session leader cannot leave its group, and a process in
    // another session (e.g. a child that called setsid) cannot be moved.
    if target_sid == target_pid || target_sid != s.slots[cur].sid {
        return false;
    }
    let newg = if pgid == 0 { target_pid } else { pgid };
    if newg != target_pid && !pgrp_exists(s, newg) {
        return false;
    }
    for q in s.slots.iter_mut() {
        if q.pid == target_pid && (q.state.is_alive() || q.state == State::LeaderExited) {
            q.pgid = newg;
        }
    }
    true
}

/// `SYS_GETPGID`: the group of `pid` (0 = caller), live or Zombie; `None` for
/// an unknown/free pid.
pub fn getpgid(pid: u64) -> Option<u64> {
    let s = sched();
    let i = if pid == 0 {
        s.current
    } else {
        s.slots
            .iter()
            .position(|p| p.pid == pid && (p.state.is_alive() || p.state == State::Zombie))?
    };
    if i >= MAX_PROCS {
        return None;
    }
    Some(s.slots[i].pgid)
}

/// `SYS_SETSID`: start a new session. Fails when the caller is already a
/// process-group leader (`pgid == pid`), exactly the POSIX condition: a
/// leader cannot leave the group it names. On success `sid` and `pgid` become
/// the caller's pid and the controlling terminal is dropped (`ctty = None`);
/// `/dev/tty` (console-only) is gated on `Some(Console)` and `TIOCSCTTY` can
/// attach a console or pty slave again. Returns true (the syscall layer
/// reports 0) or false (-1).
pub fn setsid() -> bool {
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return false;
    }
    let pid = s.slots[cur].pid;
    if s.slots[cur].pgid == pid {
        return false;
    }
    for q in s.slots.iter_mut() {
        if q.pid == pid && (q.state.is_alive() || q.state == State::LeaderExited) {
            q.sid = pid;
            q.pgid = pid;
            q.ctty = None;
        }
    }
    true
}

/// `SYS_GETSID`: the session id of `pid` (0 = the caller), live or Zombie;
/// `None` for an unknown/free pid. A boot-session process reports 0.
pub fn getsid(pid: u64) -> Option<u64> {
    let s = sched();
    let i = if pid == 0 {
        s.current
    } else {
        s.slots
            .iter()
            .position(|p| p.pid == pid && (p.state.is_alive() || p.state == State::Zombie))?
    };
    if i >= MAX_PROCS {
        return None;
    }
    Some(s.slots[i].sid)
}

/// `SYS_SIGACTION`: set the caller's disposition of `sig`. False (nothing
/// changed) for SIGKILL, an unsupported signal, or a handler/restorer that is
/// not a user address (`>= USER_TOP`; a real handler also needs a restorer
/// other than 0/1). Changing a disposition to "ignore" drops a pending
/// instance of that signal.
pub fn sigaction(sig: u64, handler: u64, restorer: u64) -> bool {
    if !sig_valid(sig) || sig == SIGKILL || sig == SIGSTOP {
        return false;
    }
    if handler > SIG_IGN && (handler >= USER_TOP || restorer <= SIG_IGN || restorer >= USER_TOP) {
        return false;
    }
    let s = sched();
    let cur = s.current;
    {
        let st = &mut s.slots[cur].sig;
        st.handler[sig as usize] = handler;
        st.restorer[sig as usize] = if handler > SIG_IGN { restorer } else { 0 };
        if st.ignores(sig) {
            st.pending &= !(1u32 << sig);
        }
    }
    // Dispositions are process-wide (shared by every thread); each thread
    // keeps its own pending/blocked mask.
    sync_group_fields(s, cur);
    true
}

/// `SYS_SIGPROCMASK`: apply `how` (`SIG_BLOCK`/`SIG_UNBLOCK`/`SIG_SETMASK`) to
/// the caller's blocked mask with the by-value `set` (bit n = signal n).
/// Returns the PREVIOUS mask. `None`, with nothing changed, for an unknown
/// `how` or a bit naming no supported signal (strict: a typo must not be
/// silently ignored); a SIGKILL bit is dropped instead (POSIX: it can never be
/// blocked). Unblocking a pending signal delivers it at this syscall's exit
/// tail (`deliver_signals`), before user code resumes.
pub fn sigprocmask(how: u64, set: u64) -> Option<u32> {
    let st = &mut pcb().sig;
    let prev = st.blocked;
    // SIGKILL is dropped by `kcore::sig::apply`; SIGSTOP is the kernel's
    // second unblockable signal.
    st.blocked = kcore::sig::apply(how, prev, set, SIG_MASK)? & !UNBLOCKABLE;
    Some(prev)
}

/// Bytes below the user `rsp` that are left alone when a handler frame is
/// built (the SysV red zone).
const RED_ZONE: u64 = 128;

/// Map the stack pages a signal frame at `[a, a + len)` touches that are not
/// present yet, but only inside the stack growth window (below `stack_low`,
/// down to `USER_STACK_FLOOR`): same allocation as the demand fault
/// (`try_demand_page`: zeroed `PRESENT|WRITABLE|USER|NX` frame, no heap, no
/// lock), done explicitly because kernel copies never fault (invariant 1).
/// Any other missing page is left alone, so the following `copy_to_user`
/// fails.
unsafe fn ensure_stack_pages(a: u64, len: u64) -> Result<(), &'static str> {
    let p = pcb();
    let cr3 = current_cr3();
    let mut page = (a + len - 1) & !0xfff;
    let lo = a & !0xfff;
    loop {
        if translate_user(cr3, page, false).is_none()
            && (USER_STACK_FLOOR..USER_STACK_TOP).contains(&page)
        {
            let phys = alloc_frame().ok_or("out of frames for a signal frame page")?;
            ((PHYSMAP_BASE + phys) as *mut u8).write_bytes(0, PAGE_SIZE as usize);
            if let Err(e) = map_user(p.pml4, page, phys, PRESENT | WRITABLE | USER | NX) {
                free_frame(phys);
                return Err(e);
            }
            if page < p.stack_low {
                p.stack_low = page;
            }
            asm!("invlpg [{0}]", in(reg) page, options(nostack, preserves_flags));
        }
        if page == lo {
            return Ok(());
        }
        page -= 0x1000;
    }
}

/// Run `sig`'s user handler on the interrupted context in `frame` (the ring-3
/// resume frame of the current slot): write a `SigFrame` (return address =
/// the registered restorer, the saved registers and iretq fields, the signal
/// and the previously blocked set) 128 bytes below the user `rsp`, with its
/// `ret` slot at 8 mod 16, then point the frame at the handler (`rdi` =
/// signo, `rsi = rdx = 0`, RFLAGS 0x202 so DF is clear) and add `sig` to the
/// blocked set until `sigreturn` restores `old_mask`. The copy is
/// `copy_to_user`: write-validated, breaking copy-on-write. Nothing is
/// changed when it fails.
unsafe fn setup_handler(frame: *mut InterruptFrame, sig: u64) -> Result<(), &'static str> {
    let (handler, restorer, old_blocked) = {
        let st = &pcb().sig;
        (
            st.handler[sig as usize],
            st.restorer[sig as usize],
            st.blocked,
        )
    };
    let f = &mut *frame;
    // `rsp` is a user register: never do arithmetic on it unless it is a user
    // address with room for the red zone, the frame and the alignment below
    // it (safety must not depend on what happens to be mapped near
    // `USER_TOP`). Anything else ends the process with 139.
    if f.rsp >= USER_TOP || f.rsp < RED_ZONE + SIGFRAME_SIZE as u64 + 16 {
        return Err("signal: bad user stack pointer");
    }
    let top = f.rsp.checked_sub(RED_ZONE).ok_or("signal: no stack")?;
    let low = top
        .checked_sub(SIGFRAME_SIZE as u64)
        .ok_or("signal: no stack")?;
    let a = (low & !0xf).checked_sub(8).ok_or("signal: no stack")?;
    ensure_stack_pages(a, SIGFRAME_SIZE as u64)?;
    let sf = SigFrame {
        ret: restorer,
        regs: core::ptr::read(&f.regs as *const CpuRegs as *const [u64; 15]),
        rip: f.rip,
        cs: f.cs,
        rflags: f.rflags,
        rsp: f.rsp,
        ss: f.ss,
        signo: sig,
        old_mask: old_blocked as u64,
        reserved: 0,
    };
    let bytes = core::slice::from_raw_parts(&sf as *const SigFrame as *const u8, SIGFRAME_SIZE);
    copy_to_user(a, bytes)?;
    f.rip = handler;
    f.rsp = a;
    f.rflags = 0x202;
    f.regs.rdi = sig;
    f.regs.rsi = 0;
    f.regs.rdx = 0;
    pcb().sig.blocked |= 1u32 << sig;
    Ok(())
}

/// RFLAGS bits a restored context may carry: CF PF AF ZF SF DF OF and AC
/// (ring 3 can set all of them itself with `popfq`; AC only matters to
/// supervisor accesses under SMAP and the IDT stub clears it on every kernel
/// entry). IF is forced on, bit 1 is the reserved always-1 bit; TF, NT, RF,
/// VM, IOPL, VIF/VIP and ID are always cleared. Dropping TF and RF is
/// deliberate: there is no debugger support, so a single-step trap flag is
/// never carried across a signal.
const SIGRET_RFLAGS_KEEP: u64 =
    (1 << 0) | (1 << 2) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 10) | (1 << 11) | (1 << 18);

/// `SYS_SIGRETURN`: restore the context a `SigFrame` describes. The body
/// (everything after the popped return address) is read at the user `rsp`
/// with `copy_from_user`, so a stack pointer that is unmapped, a kernel
/// address or not readable just makes this return false. A body is accepted
/// only with user CS/SS selectors exactly (`USER_CODE_SEL|3`,
/// `USER_DATA_SEL|3`), `rip` and `rsp` below `USER_TOP` and a supported signal
/// number; RFLAGS is masked (`SIGRET_RFLAGS_KEEP`, IF forced). Then `frame`
/// (the syscall frame, so every register including `rax` is replaced) gets
/// the saved context and the blocked set becomes `old_mask` (masked to
/// supported signals, SIGKILL/SIGSTOP removed): a forged `old_mask` is only
/// a `sigprocmask`, which is harmless. False = the frame was refused and
/// NOTHING changed: the caller kills the process with `SIGFRAME_STATUS`.
/// Pure field and copy work on the kernel stack, same context as any syscall.
pub fn sigreturn(frame: *mut InterruptFrame) -> bool {
    const WORDS: usize = SIGFRAME_SIZE / 8 - 1; // everything after `ret`
    let mut raw = [0u8; WORDS * 8];
    let rsp = unsafe { (*frame).rsp };
    if copy_from_user(&mut raw, rsp).is_err() {
        return false;
    }
    let mut w = [0u64; WORDS];
    for (i, c) in raw.as_chunks::<8>().0.iter().enumerate() {
        let mut b = [0u8; 8];
        b.copy_from_slice(c);
        w[i] = u64::from_le_bytes(b);
    }
    // Indices into the body: 15 registers, then rip cs rflags rsp ss signo
    // old_mask reserved (see `common::SigFrame`).
    let (rip, cs, rflags, user_rsp, ss, signo, old_mask) =
        (w[15], w[16], w[17], w[18], w[19], w[20], w[21]);
    if cs != USER_CODE_SEL as u64 | 3
        || ss != USER_DATA_SEL as u64 | 3
        || rip >= USER_TOP
        || user_rsp >= USER_TOP
        || !sig_valid(signo)
    {
        return false;
    }
    unsafe {
        let f = &mut *frame;
        core::ptr::copy_nonoverlapping(
            w.as_ptr() as *const u8,
            &mut f.regs as *mut CpuRegs as *mut u8,
            15 * 8,
        );
        f.error = 0;
        f.rip = rip;
        f.cs = cs;
        f.rflags = (rflags & SIGRET_RFLAGS_KEEP) | 0x202;
        f.rsp = user_rsp;
        f.ss = ss;
    }
    pcb().sig.blocked = (old_mask as u32) & SIG_MASK & !UNBLOCKABLE;
    true
}

/// The single delivery point for signals, called at the very end of
/// `handle_interrupt` with the frame the stub is about to resume. If that
/// frame belongs to the Running slot and is a ring-3 frame, act on its
/// pending signals: SIGKILL first (never blocked), then the lowest
/// deliverable one (`pending & !blocked`; `blocked` is the user-controlled
/// mask, extended while a handler runs). Ignored (the disposition changed
/// after posting): dropped. Default action: stop for SIGSTOP/SIGTSTP/SIGTTIN/
/// SIGTTOU (`stop_current`), continue-otherwise-discard for SIGCONT,
/// terminate with `128 + signo` otherwise (SIGCHLD defaults to ignore).
/// Handler: `setup_handler` and resume in the
/// handler (one handler per return to ring 3; further signals wait for the
/// `sigreturn`); if its frame cannot be written the process is terminated
/// with `SIGFRAME_STATUS`. Loops, since the slot we switch to after a
/// termination may have signals pending too. Returns the frame to resume.
///
/// Why this is safe for every way a slot is about to resume (IRQ1/IRQ0
/// landing in the target, a syscall exit including `kill(self)`, a woken
/// Blocked target after `block_current`/`schedule`):
/// - Ring 3 only. A ring-0 frame (an IRQ nested on the idle loop in
///   `schedule`) is never touched: the kernel holds locks/borrows there. A
///   slot is posted while it is outside ring 0 (IF=0 for the whole syscall,
///   so IRQ1 cannot post to a process mid-syscall), and a Blocked slot with a
///   deliverable signal is made Runnable, so it always reaches a ring-3
///   resume.
/// - No kernel lock or borrow is live: every hook above has returned, so this
///   is the same context as the `Flow::Exit` path (IF=0, end of the handler),
///   which `terminate_current` already relies on.
/// - Building a handler frame only needs lock-free, heap-free operations:
///   `ensure_stack_pages` uses `alloc_frame`/`map_user` (the demand-fault
///   path), `copy_to_user` is `translate_user` + physmap copies (it may
///   `cow_break`, also lock-free), and the `SigFrame` is a kernel-stack
///   local. The target's CR3 is already active when this runs (`activate`
///   loaded it; the previous slot's kernel stack stays visible through the
///   shared PML4[511]), so `current_cr3` names the right address space. The
///   only state touched is the target's own `InterruptFrame` (on its own
///   kernel stack) and its `SigState`.
/// - Terminating is as safe as before: `activate` may already have loaded the
///   target's CR3 while we still run on the *previous* slot's kernel stack
///   (PML4[511] makes both stacks visible under either CR3); terminating only
///   flips states, the target's frame is never popped and nothing is freed.
///   Freeing happens only in `wait_child`/`reap_dead` (a Running process's
///   syscall, impossible before the stub switches rsp off the previous stack)
///   and `cleanup_all_dead` (on the boot stack). The dead target's CR3 is not
///   active once `terminate_current` returns (`schedule` -> `activate`
///   switched to the next slot, or `finish_scheduler` moved to the kernel
///   CR3), satisfying `destroy`'s "own PML4 not active" requirement for
///   whoever reaps it later.
pub fn deliver_signals(mut frame: *mut InterruptFrame) -> *mut InterruptFrame {
    loop {
        let s = sched();
        let cur = s.current;
        if cur >= MAX_PROCS
            || s.slots[cur].state != State::Running
            || crate::idt::saved_cs(frame) & 3 != 3
        {
            return frame;
        }
        let leader = s.slots[cur].leader_slot as usize;
        if leader < MAX_PROCS && s.slots[leader].group_exit {
            let code = s.slots[leader].group_exit_code;
            frame = terminate_current(code);
            continue;
        }
        if s.slots[cur].exec_kill {
            frame = terminate_current(FAULT_STATUS_BASE + SIGKILL);
            continue;
        }
        let pending = s.slots[cur].sig.pending;
        let blocked = s.slots[cur].sig.blocked;
        if pending & (1u32 << SIGKILL) != 0 {
            begin_group_exit(s, cur, FAULT_STATUS_BASE + SIGKILL);
            frame = terminate_current(FAULT_STATUS_BASE + SIGKILL);
            continue;
        }
        let ready = pending & !blocked;
        if ready == 0 {
            return frame;
        }
        let sig = ready.trailing_zeros() as u64;
        s.slots[cur].sig.pending &= !(1u32 << sig);
        let ignores = s.slots[cur].sig.ignores(sig);
        let handler = s.slots[cur].sig.handler[sig as usize];
        if ignores {
            continue;
        }
        if handler == SIG_DFL && STOP_SIGNALS & (1u32 << sig) != 0 {
            frame = stop_current(frame, sig);
            continue;
        }
        if handler == SIG_DFL && sig == SIGCONT {
            continue;
        }
        if handler == SIG_DFL {
            // A default-terminating signal kills the whole process (all its
            // threads), matching POSIX; single-thread behavior is unchanged.
            begin_group_exit(s, cur, FAULT_STATUS_BASE + sig);
            frame = terminate_current(FAULT_STATUS_BASE + sig);
            continue;
        }
        match unsafe { setup_handler(frame, sig) } {
            Ok(()) => return frame,
            Err(_) => {
                let s = sched();
                begin_group_exit(s, cur, SIGFRAME_STATUS);
                frame = terminate_current(SIGFRAME_STATUS);
                continue;
            }
        }
    }
}

/// Record `code` as the current thread's exit status, then switch to the next
/// Runnable slot, or return to the shell when none is left.
///
/// Threads of one process share `pid`; a non-last thread (`SYS_EXIT`, an
/// `exec_kill`, or a fatal signal whose group-exit was already recorded)
/// leaves the process running: the leader slot becomes `LeaderExited` (it
/// keeps the shared process state) and other threads become `Dead` for
/// `reap_dead`. When the last live thread exits the process ends: the leader
/// slot becomes `Zombie` (live parent) or `Dead`, its exit code is the
/// `exit_group`/fatal code when set and otherwise this thread's code, and the
/// parent's `wait` is woken. The process-wide shm handles are released once,
/// at last-thread exit; this thread's FdTable handle is dropped at every
/// thread exit (the shared core closes only when the last handle goes).
pub fn terminate_current(code: u64) -> *mut InterruptFrame {
    let cur = sched().current;
    assert!(
        cur < MAX_PROCS,
        "process: terminate without a current process"
    );
    // A dying timed raw reader must not leave a past deadline for the next
    // reader.
    sched().tty.clear_raw_deadline();
    // No scheduler borrow may be live across the drop (`wake_pipe` calls
    // `sched()`). Dropping the last thread's FdTable handle closes the shared
    // core and flushes/closes its OpenFiles here, at exit (invariant 12).
    let fds = core::mem::replace(&mut sched().slots[cur].fds, FdTable::new());
    drop(fds);
    // Exit codes are 62-bit: the top two bits encode `wait` stop/continue
    // events and must never be confused with a real exit, whatever value a
    // program passes to SYS_EXIT.
    let code = code & !(STOP_TAG | CONT_TAG);
    let (leader, pid, ppid, other_alive, group_exit, group_code) = {
        let s = sched();
        let p = &s.slots[cur];
        let leader = p.leader_slot as usize;
        let pid = p.pid;
        let ppid = p.ppid;
        let other_alive = s
            .slots
            .iter()
            .enumerate()
            .any(|(j, q)| j != cur && q.pid == pid && q.state.is_alive());
        let (ge, gc) = if leader < MAX_PROCS {
            (s.slots[leader].group_exit, s.slots[leader].group_exit_code)
        } else {
            (false, 0)
        };
        (leader, pid, ppid, other_alive, ge, gc)
    };
    if other_alive {
        let s = sched();
        if leader == cur {
            s.slots[cur].state = State::LeaderExited;
        } else {
            s.slots[cur].state = State::Dead;
        }
        s.slots[cur].on_cpu = NO_CPU;
        // A sibling waiting in exec restarts as soon as it is the last thread.
        for j in 0..MAX_PROCS {
            if j != cur
                && s.slots[j].pid == pid
                && matches!(s.slots[j].state, State::Blocked(Wait::Exec))
            {
                s.slots[j].state = State::Runnable;
            }
        }
        return schedule(cur);
    }
    // Last live thread: the process ends. Release the process-wide shm
    // handles once (the leader slot holds the replicated handle array) and
    // clear the alarm.
    let final_code = kcore::thread::process_exit_code(group_exit, group_code, code);
    {
        let s = sched();
        if leader < MAX_PROCS {
            let mut shm =
                core::mem::replace(&mut s.slots[leader].shm, [0; crate::shm::MAX_SHM_HANDLES]);
            crate::shm::release_handles(&mut shm);
        }
        for q in s.slots.iter_mut() {
            if q.pid == pid {
                q.shm = [0; crate::shm::MAX_SHM_HANDLES];
                q.alarm_deadline = 0;
            }
        }
    }
    {
        let s = sched();
        // A3: a stopped child must not outlive its parent (no SIGHUP/SIGCONT
        // here). Collected before the ppid links are cut.
        let mut stopped_child = [false; MAX_PROCS];
        for (i, q) in s.slots.iter().enumerate() {
            if i != cur && q.pid != 0 && q.ppid == pid && q.state == State::Stopped {
                stopped_child[i] = true;
            }
        }
        for q in s.slots.iter_mut() {
            if q.pid != 0 && q.ppid == pid {
                q.ppid = 0;
                if q.state == State::Zombie {
                    q.state = State::Dead;
                }
            }
        }
        let parent_alive = ppid != 0 && s.slots.iter().any(|q| q.pid == ppid && q.state.is_alive());
        if let Some(k) = s.batch_pid.iter().position(|&b| b == pid && b != 0) {
            s.batch_code[k] = final_code;
        }
        if leader < MAX_PROCS {
            s.slots[leader].exit_code = final_code;
            s.slots[leader].on_cpu = NO_CPU;
            if leader != cur {
                s.slots[leader].state = if parent_alive {
                    State::Zombie
                } else {
                    State::Dead
                };
            }
        }
        if leader == cur {
            s.slots[cur].exit_code = final_code;
            s.slots[cur].state = if parent_alive {
                State::Zombie
            } else {
                State::Dead
            };
        } else {
            s.slots[cur].state = State::Dead;
        }
        s.slots[cur].on_cpu = NO_CPU;
        if parent_alive {
            wake_waiters_for_child(s, ppid, pid);
            // SIGCHLD (default: ignored); a handler wakes a parent that is
            // blocked elsewhere too (its wait restarts afterwards).
            post_process_signal(s, ppid, SIGCHLD);
        }
        // A session leader that controlled the console hangs up its
        // foreground group once the process no longer counts as alive.
        let sid = s.slots[cur].sid;
        let ctty = s.slots[cur].ctty;
        if sid == pid {
            if let Some(kind) = ctty {
                let fg = tty_fg(s, kind);
                post_group(s, fg, SIG_HUP);
                let owner = match kind {
                    TtyKind::Console => s.tty.owner_sid(),
                    TtyKind::Pty(idx) => crate::pty::owner_sid(idx),
                };
                if owner == sid {
                    match kind {
                        TtyKind::Console => s.tty.set_owner_sid(0),
                        TtyKind::Pty(idx) => crate::pty::set_owner_sid(idx, 0),
                    }
                }
            }
        }
        // A3: process groups left orphaned (no member has a live parent outside
        // the group) with a stopped member are killed member by member; the
        // SIGKILL only flips state, each member terminates itself at its next
        // dispatch (fds close at exit, invariant 12). Divergence from POSIX,
        // which would SIGHUP + SIGCONT them: there is no SIGHUP here.
        let mut kill = stopped_child;
        let mut groups = [0u64; MAX_PROCS];
        let mut ngroups = 0usize;
        for q in s.slots.iter() {
            if q.state == State::Stopped && !groups[..ngroups].contains(&q.pgid) {
                groups[ngroups] = q.pgid;
                ngroups += 1;
            }
        }
        for g in &groups[..ngroups] {
            let group = *g;
            let has_outside_parent = s.slots.iter().any(|q| {
                q.pgid == group
                    && q.state.is_alive()
                    && q.ppid != 0
                    && s.slots
                        .iter()
                        .any(|r| r.pid == q.ppid && r.state.is_alive() && r.pgid != group)
            });
            if !has_outside_parent {
                for i in 0..MAX_PROCS {
                    if s.slots[i].pgid == group && s.slots[i].state.is_alive() {
                        kill[i] = true;
                    }
                }
            }
        }
        for i in 0..MAX_PROCS {
            if kill[i] {
                post_signal(s, i, SIGKILL);
            }
        }
    }
    wake_any_child(sched());
    schedule(cur)
}

/// Stop the Running slot on `sig` at the signal safe point (`deliver_signals`,
/// end of `handle_interrupt`): save the ring-3 resume frame, flip to
/// `State::Stopped`, wake a parent blocked in `wait` (a `WUNTRACED` scan
/// reports the stop; without the flag it blocks again) and schedule the next
/// slot. SIGCHLD is also posted (its default action is ignored, so the direct
/// wake is what makes `wait` observe the event). Same conditions as
/// `terminate_current` (invariant 10): the slot is Running, the frame is the
/// ring-3 resume frame, and this runs with no kernel borrow or lock live. A
/// later SIGCONT makes it Runnable with this exact frame, so a restarted
/// syscall re-executes in ring 3. `pick_next` never selects a Stopped slot,
/// and the slot has no CPU (`on_cpu = NO_CPU`).
pub fn stop_current(frame: *mut InterruptFrame, sig: u64) -> *mut InterruptFrame {
    let cur = sched().current;
    assert!(cur < MAX_PROCS, "process: stop without a current process");
    assert!(
        crate::idt::saved_cs(frame) & 3 == 3,
        "process: stop outside ring 3"
    );
    let (ppid, cpid, parent_alive) = {
        let s = sched();
        {
            let p = &mut s.slots[cur];
            assert!(p.state == State::Running, "process: stop while not running");
            p.frame_rsp = frame as u64;
            p.state = State::Stopped;
            p.stop_sig = sig;
            p.notified_stop = false;
            p.notified_cont = false;
            p.on_cpu = NO_CPU;
        }
        let ppid = s.slots[cur].ppid;
        let cpid = s.slots[cur].pid;
        let parent_alive = ppid != 0 && s.slots.iter().any(|q| q.pid == ppid && q.state.is_alive());
        (ppid, cpid, parent_alive)
    };
    if parent_alive {
        let s = sched();
        wake_waiters_for_child(s, ppid, cpid);
        post_process_signal(s, ppid, SIGCHLD);
    }
    wake_any_child(sched());
    schedule(cur)
}

/// Outcome of `wait_child`.
pub enum WaitResult {
    /// A child was reaped; its pid (the syscall result).
    Reaped(u64),
    /// A stop/continue event was reported (the child is still alive); its pid.
    Reported(u64),
    /// Matching children exist but none has exited: block as `Wait::Child`
    /// (the syscall layer rewinds `rip` so `wait` is re-executed on wakeup).
    Block(u64),
    /// `WNOHANG`: matching children exist but none has exited (result 0).
    NoneYet,
    /// No matching child, the status pointer is invalid, or unknown flags
    /// (nothing reaped or reported).
    Error,
}

/// `SYS_WAIT` back end: reap a Zombie child of the calling process (`want`
/// = its pid, or 0 for any child), writing its exit status to `status_ptr`
/// unless that is 0.
///
/// The reap frees the child's user AS, kernel stack and fds *here*, on the
/// parent's kernel stack with the parent's CR3 active (`destroy` requires
/// only that the child's PML4 is not the active one). The child's kernel
/// stack is provably unused:
/// 1. A slot becomes Zombie only in `terminate_current`, which then calls
///    `schedule(child)`. That either `activate`s another slot (the stub
///    switches rsp to its frame and the child's stack is never touched
///    again; a Zombie is never Runnable, so `pick_next` never resumes its
///    saved frame) or sends its CPU to the idle frame (`go_idle`, the CPU's
///    own idle stack).
/// 2. We are executing the *parent's* syscall, i.e. the parent is Running and
///    holds the BKL. The child's CPU released the BKL only after the stub
///    switched `rsp` off the child's stack, and no CPU ever idles on a
///    process kernel stack (invariants 18 and 19), so nothing runs on it.
/// 3. The child's PTEs are cleared with `invlpg` (`unmap_stack_pages`),
///    because the old stack was last touched after the CR3 switch in
///    `activate` and may sit in the TLB under the parent's CR3.
pub fn wait_child(want: u64, status_ptr: u64, flags: u64) -> WaitResult {
    if flags & !(WNOHANG | WUNTRACED | WCONTINUED) != 0 {
        return WaitResult::Error;
    }
    reap_dead();
    let me = pcb().pid;
    let mut zombie = None;
    let mut stopped = None;
    let mut continued = None;
    let mut alive_child = false;
    for (i, q) in sched().slots.iter().enumerate() {
        if q.pid == 0 || q.ppid != me || (want != 0 && q.pid != want) {
            continue;
        }
        match q.state {
            State::Zombie => {
                zombie.get_or_insert(i);
            }
            State::Stopped => {
                alive_child = true;
                if flags & WUNTRACED != 0 && !q.notified_stop {
                    stopped.get_or_insert(i);
                }
            }
            st if st.is_live() => alive_child = true,
            _ => {}
        }
        if flags & WCONTINUED != 0 && q.notified_cont {
            continued.get_or_insert(i);
        }
    }
    if let Some(i) = zombie {
        let (cpid, code) = (sched().slots[i].pid, sched().slots[i].exit_code);
        // Write the status first: a bad pointer fails the call and leaves
        // the zombie in place.
        if status_ptr != 0 && copy_to_user(status_ptr, &code.to_le_bytes()).is_err() {
            return WaitResult::Error;
        }
        unsafe { destroy_slot(i) };
        return WaitResult::Reaped(cpid);
    }
    if let Some(i) = stopped {
        let (cpid, sig) = (sched().slots[i].pid, sched().slots[i].stop_sig);
        let code = STOP_TAG | sig;
        // Report once: a failed copy must not consume the event.
        sched().slots[i].notified_stop = true;
        if status_ptr != 0 && copy_to_user(status_ptr, &code.to_le_bytes()).is_err() {
            sched().slots[i].notified_stop = false;
            return WaitResult::Error;
        }
        return WaitResult::Reported(cpid);
    }
    if let Some(i) = continued {
        let cpid = sched().slots[i].pid;
        sched().slots[i].notified_cont = false;
        if status_ptr != 0 && copy_to_user(status_ptr, &CONT_TAG.to_le_bytes()).is_err() {
            sched().slots[i].notified_cont = true;
            return WaitResult::Error;
        }
        return WaitResult::Reported(cpid);
    }
    if alive_child {
        if flags & WNOHANG != 0 {
            WaitResult::NoneYet
        } else {
            WaitResult::Block(want)
        }
    } else {
        WaitResult::Error
    }
}

/// Is `pid` a child of `ppid` that is live or an unreaped Zombie?
fn child_valid(s: &Sched, ppid: u64, pid: u64) -> bool {
    pid != 0
        && s.slots.iter().any(|q| {
            q.pid == pid && q.ppid == ppid && (q.state.is_alive() || q.state == State::Zombie)
        })
}

/// Does `ppid` have a Zombie child matching `want` (0 = any)?
fn child_zombie_exists(s: &Sched, ppid: u64, want: u64) -> bool {
    s.slots.iter().any(|q| {
        q.state == State::Zombie && q.ppid == ppid && q.pid != 0 && (want == 0 || q.pid == want)
    })
}

fn clear_wait_any(p: &mut Process) {
    p.wait_any.armed = false;
    p.wait_any.count = 0;
}

/// Lowest-index ready entry for the caller `cur` (entries already validated).
fn ready_index(s: &Sched, cur: usize, entries: &[WaitSpec]) -> Option<u64> {
    let p = &s.slots[cur];
    let me = p.pid;
    for (i, e) in entries.iter().enumerate() {
        let ready = match e.kind {
            WAIT_ANY_CHILD => child_zombie_exists(s, me, e.id),
            WAIT_ANY_PIPE => p
                .fds
                .peek(e.id)
                .and_then(|f| f.pipe_read_info())
                .map(|(_, r)| r)
                .unwrap_or(false),
            WAIT_ANY_SOCKET => p
                .fds
                .peek(e.id)
                .and_then(|f| f.socket_ready())
                .unwrap_or(false),
            WAIT_ANY_INPUT => crate::input::ready(),
            _ => false,
        };
        if ready {
            return Some(i as u64);
        }
    }
    None
}

/// `SYS_WAIT_ANY`: validate the entries, report the lowest ready index, or
/// arm the block state. Deadline state survives a syscall restart (the
/// `wait_any` fields stay armed while the process is Runnable again), so a
/// signal or spurious wake cannot extend the original timeout.
pub fn wait_any(entries: &[WaitSpec], timeout_ms: u64) -> WaitAnyResult {
    if entries.is_empty() || entries.len() > MAX_WAIT_ANY {
        return WaitAnyResult::Error;
    }
    let s = sched();
    let cur = s.current;
    if cur >= MAX_PROCS {
        return WaitAnyResult::Error;
    }
    let me = s.slots[cur].pid;
    for e in entries {
        let ok = match e.kind {
            WAIT_ANY_CHILD => e.id == 0 || child_valid(s, me, e.id),
            WAIT_ANY_PIPE => s.slots[cur]
                .fds
                .peek(e.id)
                .and_then(|f| f.pipe_read_info())
                .is_some(),
            WAIT_ANY_SOCKET => s.slots[cur]
                .fds
                .peek(e.id)
                .and_then(|f| f.socket_ready())
                .is_some(),
            WAIT_ANY_INPUT => e.id == 0,
            _ => false,
        };
        if !ok {
            clear_wait_any(&mut s.slots[cur]);
            return WaitAnyResult::Error;
        }
    }
    let stored = s.slots[cur].wait_any;
    let now = crate::timer::ticks();
    if let Some(idx) = ready_index(s, cur, entries) {
        clear_wait_any(&mut s.slots[cur]);
        return WaitAnyResult::Ready(idx);
    }
    if timeout_ms == 0 {
        clear_wait_any(&mut s.slots[cur]);
        return WaitAnyResult::Timeout;
    }
    let deadline = if stored.armed {
        stored.deadline
    } else if timeout_ms == u64::MAX {
        0
    } else {
        let ticks = timeout_ms.saturating_mul(crate::timer::HZ).div_ceil(1000);
        now.saturating_add(ticks)
    };
    if deadline != 0 && now >= deadline {
        clear_wait_any(&mut s.slots[cur]);
        return WaitAnyResult::Timeout;
    }
    let p = &mut s.slots[cur];
    p.wait_any.entries[..entries.len()].copy_from_slice(entries);
    p.wait_any.count = entries.len() as u8;
    p.wait_any.deadline = deadline;
    p.wait_any.armed = true;
    WaitAnyResult::Block
}

/// Does `p`'s armed `wait_any` watch an entry of `kind`?
fn wait_any_has_kind(p: &Process, kind: u64) -> bool {
    let n = (p.wait_any.count as usize).min(MAX_WAIT_ANY);
    p.wait_any.entries[..n].iter().any(|e| e.kind == kind)
}

/// A child exited, stopped or continued: wake every slot blocked in
/// `wait_any` with a CHILD entry so it re-checks readiness. Runs under the
/// BKL from syscall/IRQ-tail context; it only flips `State`.
fn wake_any_child(s: &mut Sched) {
    for i in 0..MAX_PROCS {
        let wake = {
            let p = &s.slots[i];
            matches!(p.state, State::Blocked(Wait::Any)) && wait_any_has_kind(p, WAIT_ANY_CHILD)
        };
        if wake {
            s.slots[i].state = State::Runnable;
        }
    }
}

/// Free every `Dead` slot except the running one: orphans that exited, and
/// Zombies whose parent exited. Called from the syscall context of a Running
/// process (`load`, i.e. `spawn`, and `wait_child`) so a long-lived process
/// never runs out of slots. A no-op in shell context (`current ==
/// NO_CURRENT`: no scheduler is running, so no slot is Dead).
///
/// Same argument as the Zombie reap in `wait_child`:
/// 1. A slot becomes Dead only in `terminate_current` (or when its parent
///    exits), and `terminate_current` then calls `schedule(dead)`, which
///    either `activate`s another slot (the Dead slot's saved frame is never
///    resumed: only Runnable slots are picked) or sends its CPU to the idle
///    frame (`go_idle`, the CPU's own idle stack).
/// 2. We are executing the *caller's* syscall, so the caller is Running and
///    holds the BKL, which the dead slot's CPU released only after the stub
///    switched `rsp` off that stack (invariants 18 and 19).
///    The current slot is skipped: it is Running, never Dead.
/// 3. The reap runs on the caller's own kernel stack and CR3; the Dead
///    slot's PML4 is not the active one, and `unmap_stack_pages` issues
///    `invlpg` for its kernel-stack PTEs because that stack was last used
///    after a CR3 switch and may be cached in the TLB.
fn reap_dead() {
    let cur = sched().current;
    if cur >= MAX_PROCS {
        return;
    }
    for i in 0..MAX_PROCS {
        if i != cur && sched().slots[i].state == State::Dead {
            unsafe { destroy_slot(i) };
        }
    }
}

/// Block the current slot on `wait` and switch away. `frame` (the syscall
/// stub's saved frame on this slot's kernel stack) becomes the slot's resume
/// point, so whatever the caller left in `rax`/`rip` is what runs on wakeup.
/// Runs with IF=0 at syscall exit, so no ring-0 state is live in the slot.
/// Mirrors the selection part of `deliver_signals`: a signal is deliverable
/// when it is pending and not in the blocked mask (`pending & !blocked`; a
/// stop signal counts, so `deliver_signals` stops it at the tail).
/// Ignored signals never become pending (`post_signal` drops them; changing a
/// disposition to ignore drops a pending instance). This helper must NOT act
/// on the signal: delivery stays at the single tail safe point.
fn has_deliverable(s: &Sched, i: usize) -> bool {
    let st = &s.slots[i].sig;
    st.pending & !st.blocked & SIG_MASK != 0
}

pub fn block_current(frame: *mut InterruptFrame, wait: Wait) -> *mut InterruptFrame {
    let cur = sched().current;
    assert!(cur < MAX_PROCS, "process: block without a current process");
    // A signal posted while this process was Runnable/Running (e.g. SIGKILL
    // right after `spawn`) must not be slept through: the killt/sleep race
    // left the child in `sleep` and the killer in `wait` with every CPU idle.
    // Do not block when a signal is deliverable: keep the slot Running and
    // return its syscall frame unchanged. The tail `deliver_signals` then runs
    // the handler/default action exactly once (single delivery point).
    if has_deliverable(sched(), cur) {
        return frame;
    }
    {
        let p = &mut sched().slots[cur];
        p.frame_rsp = frame as u64;
        p.state = State::Blocked(wait);
    }
    schedule(cur)
}

/// Pick the next slot to run after `cur` stopped running (it is Blocked,
/// Zombie or Dead; the round-robin scan also reconsiders `cur` itself once
/// woken).
///
/// With nothing Runnable this CPU goes idle (`go_idle`): its own idle frame
/// on its own idle stack with the kernel CR3, so it never idles on the stack
/// of a Zombie/Dead slot another CPU may reap, and no dead process's tables
/// stay loaded here. When no slot is live at all the batch is over: the boot
/// CPU unwinds to the shell right here (`finish_scheduler`, as with one CPU);
/// any other CPU only records `batch_done` and goes idle, and `bkl_release`
/// sends the boot CPU the reschedule IPI that makes it finish.
fn schedule(cur: usize) -> *mut InterruptFrame {
    if let Some(next) = pick_next(sched(), cur) {
        return activate(next);
    }
    let s = sched();
    // No Runnable slot. If anything is still Stopped, its SIGCONT would have
    // to come from a live process (the keyboard cannot send SIGCONT); with no
    // live slot at all nobody can ever continue it, so the batch would idle
    // forever. SIGKILL every Stopped slot: A1 makes each Runnable and it
    // terminates itself on its own stack (status 137). A stopped slot whose
    // parent is alive never reaches this branch: that parent is Runnable or
    // Blocked, so `any(is_live)` is true. Documented divergence: no SIGHUP.
    let mut stopped = false;
    for p in s.slots.iter() {
        if p.state == State::Stopped {
            stopped = true;
        }
    }
    if stopped && !s.slots.iter().any(|p| p.state.is_live()) {
        let mut any = false;
        for i in 0..MAX_PROCS {
            if s.slots[i].state == State::Stopped {
                any |= post_signal(s, i, SIGKILL);
            }
        }
        if any {
            if let Some(next) = pick_next(sched(), cur) {
                return activate(next);
            }
        }
    }
    if !s.slots.iter().any(|p| p.state.is_alive()) {
        s.batch_done = true;
        if crate::percpu::is_bsp() {
            finish_scheduler();
        }
    }
    go_idle()
}

/// IRQ1/IRQ4 hook: new input may complete a blocked `read(0)`; wake only the
/// stdin waiters of the console foreground group (a background reader never
/// steals input, and only members of that group can be blocked in `Stdin`
/// because `stdin_gate` sends everyone else to SIGTTIN/-1).
pub fn wake_stdin() {
    let s = sched();
    if !s.batch_active {
        return; // no scheduler running: nothing can be Blocked
    }
    let pgid = s.tty.fg_pgrp();
    wake_stdin_group(s, TtyKind::Console, pgid);
}

/// A pipe end changed state: make every process blocked on pipe `id` that can
/// now proceed Runnable (`writers` = wake blocked writers, after a drain or
/// when the last reader closed; otherwise blocked readers, after a write or
/// when the last writer closed). They re-check and re-block if needed. Called
/// from syscall/teardown context only (never an interrupt handler) with no
/// `Sched` borrow live; it only flips `State`.
pub fn wake_pipe(id: u64, writers: bool) {
    let s = sched();
    if !s.batch_active {
        return; // no scheduler running: nothing can be Blocked
    }
    let target = if writers {
        Wait::PipeWrite(id)
    } else {
        Wait::PipeRead(id)
    };
    for i in 0..MAX_PROCS {
        let wake = {
            let p = &s.slots[i];
            p.state == State::Blocked(target)
                || p.state == State::Blocked(Wait::Poll)
                || (matches!(p.state, State::Blocked(Wait::Any))
                    && wait_any_has_kind(p, WAIT_ANY_PIPE))
        };
        if wake {
            s.slots[i].state = State::Runnable;
        }
    }
}

/// An input event was queued: make every blocked `SYS_INPUT` caller Runnable.
/// Called from IRQ1/IRQ12 with the BKL held; it only flips `State`.
pub fn wake_input() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for i in 0..MAX_PROCS {
        let wake = {
            let p = &s.slots[i];
            p.state == State::Blocked(Wait::Input)
                || p.state == State::Blocked(Wait::Poll)
                || (matches!(p.state, State::Blocked(Wait::Any))
                    && wait_any_has_kind(p, WAIT_ANY_INPUT))
        };
        if wake {
            s.slots[i].state = State::Runnable;
        }
    }
}

/// A datagram was queued on socket `sock`: make its blocked receivers
/// Runnable (they re-check). Called by the network stack under the BKL from
/// syscall or tick context; it only flips `State`.
pub fn wake_udp(sock: usize) {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for i in 0..MAX_PROCS {
        let wake = {
            let p = &s.slots[i];
            p.state == State::Blocked(Wait::Udp(sock as u64))
                || p.state == State::Blocked(Wait::Poll)
                || (matches!(p.state, State::Blocked(Wait::Any))
                    && wait_any_has_kind(p, WAIT_ANY_SOCKET))
        };
        if wake {
            s.slots[i].state = State::Runnable;
        }
    }
}

/// An ICMP echo reply matched a pending ping slot: wake blocked ping waiters
/// so they re-check their slot and deadlines. Called under the BKL from the
/// network receive path; it only flips `State`.
pub fn wake_ping() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for p in s.slots.iter_mut() {
        if matches!(p.state, State::Blocked(Wait::Ping { .. })) {
            p.state = State::Runnable;
        }
    }
}

/// TCP state changed (handshake, data, FIN, RST, accept queue or freed
/// space): wake every TCP-blocked slot and every `wait_any` watching a
/// socket. Called under the BKL from syscall, close/drop and net-tick context;
/// it only flips `State`.
pub fn wake_tcp() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for i in 0..MAX_PROCS {
        let wake = {
            let p = &s.slots[i];
            matches!(
                p.state,
                State::Blocked(
                    Wait::TcpConnect(_)
                        | Wait::TcpAccept(_)
                        | Wait::TcpRead(_)
                        | Wait::TcpWrite(_)
                        | Wait::Poll
                )
            ) || (matches!(p.state, State::Blocked(Wait::Any))
                && wait_any_has_kind(p, WAIT_ANY_SOCKET))
        };
        if wake {
            s.slots[i].state = State::Runnable;
        }
    }
}

/// An empty pty master output ring gained bytes (or the slave closed): wake
/// blocked master readers. Called from pty syscall/teardown paths under the
/// BKL; state flips only.
pub fn wake_pty_master_read() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for p in s.slots.iter_mut() {
        if matches!(p.state, State::Blocked(Wait::PtyMasterRead | Wait::Poll)) {
            p.state = State::Runnable;
        }
    }
}

/// Space appeared in the pty slave input ring (or the slave closed): wake
/// blocked master writers.
pub fn wake_pty_master_write() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for p in s.slots.iter_mut() {
        if matches!(p.state, State::Blocked(Wait::PtyMasterWrite | Wait::Poll)) {
            p.state = State::Runnable;
        }
    }
}

/// Input arrived on the pty slave (or the master closed): wake blocked slave
/// readers, including timed raw reads so they re-check.
pub fn wake_pty_slave_read() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for p in s.slots.iter_mut() {
        if matches!(
            p.state,
            State::Blocked(Wait::PtySlaveRead | Wait::PtySlaveTimeout { .. } | Wait::Poll)
        ) {
            p.state = State::Runnable;
        }
    }
}

/// Space appeared in the pty output ring (or the master closed): wake
/// blocked slave writers.
pub fn wake_pty_slave_write() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    for p in s.slots.iter_mut() {
        if matches!(p.state, State::Blocked(Wait::PtySlaveWrite | Wait::Poll)) {
            p.state = State::Runnable;
        }
    }
}

/// Timer hook of the boot CPU (after the tick is counted): wake sleepers and
/// timed raw tty reads whose deadline has passed. Runs on every boot-CPU
/// tick, idle or not.
pub fn wake_sleepers() {
    let s = sched();
    if !s.batch_active {
        return;
    }
    let now = crate::timer::ticks();
    for p in s.slots.iter_mut() {
        match p.state {
            State::Blocked(
                Wait::Sleep { until_tick }
                | Wait::TtyTimeout { until_tick }
                | Wait::PtySlaveTimeout { until_tick }
                | Wait::Ping { until_tick },
            ) if until_tick <= now => {
                p.state = State::Runnable;
            }
            State::Blocked(Wait::Any) if p.wait_any.deadline != 0 && p.wait_any.deadline <= now => {
                p.state = State::Runnable;
            }
            State::Blocked(Wait::Poll)
                if p.poll_armed && p.poll_deadline != 0 && p.poll_deadline <= now =>
            {
                p.state = State::Runnable;
            }
            State::Blocked(Wait::Futex)
                if p.futex_armed && p.futex_deadline != 0 && p.futex_deadline <= now =>
            {
                p.futex_result = 2;
                p.state = State::Runnable;
            }
            _ => {}
        }
    }
    // Alarm timers: process-wide (replicated deadline). Fire once, clearing
    // every thread's copy before posting so a restart/race cannot deliver
    // SIGALRM twice. Triggering before the next tick is impossible because
    // this runs on every boot-CPU tick under BKL.
    for i in 0..MAX_PROCS {
        let due = {
            let p = &s.slots[i];
            p.alarm_deadline != 0 && p.alarm_deadline <= now
        };
        if due {
            let pid = s.slots[i].pid;
            for q in s.slots.iter_mut() {
                if q.pid == pid {
                    q.alarm_deadline = 0;
                }
            }
            post_process_signal(s, pid, SIGALRM);
        }
    }
}

/// Ring-3 fault: log it, then terminate the slot. Returns the next slot's
/// frame RSP, or unwinds to the shell through `finish_scheduler`.
pub fn kill_current(frame: *const InterruptFrame, vector: u32) -> *mut InterruptFrame {
    crate::exceptions::log_fault(frame, vector, "process: fault");
    terminate_fault(fault_status(vector))
}

/// Fatal ring-3 fault: a fault kills the whole process (all its threads), so
/// mark group exit with `code` and terminate the faulting thread. The caller
/// has already logged the fault (`kill_current` or the page-fault path).
pub fn terminate_fault(code: u64) -> *mut InterruptFrame {
    let s = sched();
    let cur = s.current;
    if cur < MAX_PROCS {
        begin_group_exit(s, cur, code);
    }
    terminate_current(code)
}

/// No Runnable slot remains: restore the shell's boot-stack rsp and kernel
/// CR3, free every dead slot on the boot stack, enable interrupts and ret
/// back into `process::run`.
///
/// Ordering: CR3 is switched first (the current kernel stack is visible from
/// both CR3s); the rsp switch follows immediately, so no Rust call runs on a
/// stack that cleanup is about to free. `cleanup_all_dead` runs with IF=0 and
/// only deallocates; kernel DS/ES/FS/GS are restored (the scheduler entered
/// user mode with selector 0x23) and then `sti` restores the shell's
/// expectation.
pub fn finish_scheduler() -> ! {
    let cpu = crate::percpu::cpu();
    cpu.idle.store(false, Ordering::Relaxed);
    cpu.current.store(NO_CURRENT, Ordering::Relaxed);
    let cr3 = unsafe { (&raw const SHELL_CR3).read() };
    let rsp = unsafe { (&raw const SHELL_RSP).read() };
    unsafe {
        write_fs_base(0);
        asm!("mov cr3, {0}", in(reg) cr3, options(nostack));
        asm!(
            "mov rsp, {rsp}",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            // rsp is ≡ 8 (mod 16) after the pops; realign for the call.
            "sub rsp, 8",
            "call {cleanup}",
            "add rsp, 8",
            "mov ax, 0x10", // kernel data selector; shell must not run on 0x23
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            "sti",
            "ret",
            rsp = in(reg) rsp,
            cleanup = sym cleanup_all_dead,
            options(noreturn)
        );
    }
}

/// Free every slot left behind by the finished batch: Dead slots and any
/// Zombie nobody reaped. Runs on the boot stack with the kernel CR3 active and
/// IF=0, after every slot's stack was abandoned.
unsafe extern "sysv64" fn cleanup_all_dead() {
    for i in 0..MAX_PROCS {
        if sched().slots[i].state != State::Free {
            destroy_slot(i);
        }
    }
    sched().current = NO_CURRENT;
    sched().tty.reset();
    sched().batch_active = false;
    sched().batch_done = false;
    BATCH_DONE.store(false, Ordering::Relaxed);
    ANY_RUNNABLE.store(false, Ordering::Relaxed);
}

core::arch::global_asm!(
    //
    // Save the shell's callee-saved registers and boot-stack rsp, remember
    // the kernel CR3, then enter the first process through its synthetic
    // user frame. finish_scheduler restores exactly this context, so the
    // caller's Rust ABI expectations hold when `run` resumes.
    "scheduler_start:",
    "    push rbx",
    "    push rbp",
    "    push r12",
    "    push r13",
    "    push r14",
    "    push r15",
    "    lea rcx, [rip+{shell_rsp}]",
    "    mov [rcx], rsp",
    "    mov rax, cr3",
    "    lea rcx, [rip+{shell_cr3}]",
    "    mov [rcx], rax",
    "    mov ax, 0x23", // user data selector | RPL 3
    "    mov ds, ax",
    "    mov es, ax",
    "    mov fs, ax",
    "    mov gs, ax",
    // Load the first thread's IA32_FS_BASE (rdx) after the selector loads:
    // in 64-bit mode the TLS base lives in the MSR, not the descriptor.
    "    mov ecx, 0xc0000100",
    "    mov rax, rdx",
    "    shr rdx, 32",
    "    wrmsr",
    "    mov cr3, rdi",
    "    mov rsp, rsi",
    // The boot CPU becomes an ordinary worker: give the BKL up now that the
    // first process's frame is the stack (rbx was saved above; the frame
    // pops that follow overwrite it).
    "    mov rbx, rsp",
    "    and rsp, -16",
    "    call {bkl_release}",
    "    mov rsp, rbx",
    "    pop r15",
    "    pop r14",
    "    pop r13",
    "    pop r12",
    "    pop r11",
    "    pop r10",
    "    pop r9",
    "    pop r8",
    "    pop rbp",
    "    pop rdi",
    "    pop rsi",
    "    pop rdx",
    "    pop rcx",
    "    pop rbx",
    "    pop rax",
    "    add rsp, 8", // synthetic error code
    "    iretq",
    shell_rsp = sym SHELL_RSP,
    shell_cr3 = sym SHELL_CR3,
    bkl_release = sym bkl_release,
);
