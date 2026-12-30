//! Thread / clone / futex / TLS check (P15). Numbered checks:
//!
//!  1. single-threaded `fork` still works before any thread exists
//!  2. `clone` returns a tid, the new thread runs `entry(arg)` and sees the
//!     same process id (`getpid`), writes shared memory visible to the main
//!     thread, and a futex WAIT/WAKE joins them
//!  3. futex mismatch (-1), timeout (-2), bad pointer (-1) and wake with no
//!     waiter (0)
//!  4. a delayed futex wake blocks and wakes the waiter (returns 0)
//!  5. the fd table is shared: a thread closing a pipe write end makes the
//!     main thread's write fail and its read return EOF
//!  6. TLS: each thread's FS base is separate, survives context switches and
//!     concurrent execution on other CPUs (asm `fs:` reads/writes)
//!  7. signal dispositions are process-wide, the blocked mask and pending
//!     set are per-thread; a process-directed signal is delivered to an
//!     unblocked thread (the main thread) and never queued to the blocked
//!     sibling
//!  8. `fork` returns -1 while another thread is alive
//!  9. 16 slots: 1 main + 15 threads fill the table; the 16th clone fails;
//!     after the threads exit a new clone succeeds (Dead slots reaped)
//! 10. threads run on multiple CPUs when SMP is available (SMP mask)
//! 11. `exec` from a multithreaded process terminates the sibling threads and
//!     replaces the image (leader exec)
//! 12. `exec` from a non-leader thread also terminates the other threads and
//!     replaces the image
//! 13. `exit_group` terminates every thread (a blocked main thread included)
//!     with the requested process status
//! 14. `wait` is process-level: when the leader exits via `exit` before a
//!     sibling, the process stays unreaped until the last thread exits and
//!     reports that last thread's exit status
//!
//! 15. futex keys are physical addresses: two processes mapping the same shm
//!     frame at different virtual addresses wake each other
//!
//! Helper modes: `execed`, `execmode`, `exec_nonleader`, `exitgroup`,
//! `orphan_thread`, `futex_shm`.
//! Prints `threadt: ok`, or `threadt: FAIL <n>` (exit 1).

#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::{c_char, CStr};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use ulib::{
    arg, clone, close, cpu_count, exec, exit, exit_group, fork, futex_wait, futex_wake, getcpu,
    getpid, kill, mmap, munmap, pipe, puts, read, shm_close, shm_map, shm_open, sig_bit, sigaction,
    sigaction_raw, sigprocmask, sleep_ms, spawn, uptime_ms, wait, write, Line, FUTEX_TIMEOUT,
    PROT_READ, PROT_WRITE, SHM_CREATE, SIGUSR1, SIG_BLOCK, SIG_DFL, SIG_UNBLOCK,
};

const RW: u64 = PROT_READ | PROT_WRITE;
const PAGE: u64 = 4096;
const STACK_SIZE: u64 = 16 * 1024;
const MAX_STACKS: usize = 40;

static RESULT: AtomicU64 = AtomicU64::new(0);
static THREAD_PID: AtomicU64 = AtomicU64::new(0);
static THREAD_FAIL: AtomicU64 = AtomicU64::new(0);

static FUTEX_BASIC: AtomicU32 = AtomicU32::new(0);
static FUTEX_DELAY: AtomicU32 = AtomicU32::new(0);
static FUTEX_FD: AtomicU32 = AtomicU32::new(0);
static FUTEX_TLS: AtomicU32 = AtomicU32::new(0);
static FUTEX_SIG_RELEASE: AtomicU32 = AtomicU32::new(0);
static FUTEX_SIG_DONE: AtomicU32 = AtomicU32::new(0);
static FUTEX_FORK: AtomicU32 = AtomicU32::new(0);
static FUTEX_SMP: AtomicU32 = AtomicU32::new(0);

static TLS_READY: AtomicU32 = AtomicU32::new(0);
static TLS_SEEN0: AtomicU64 = AtomicU64::new(0);
static TLS_SEEN1: AtomicU64 = AtomicU64::new(0);
static TLS_FAIL: AtomicU64 = AtomicU64::new(0);

static SIG_COUNT: AtomicU64 = AtomicU64::new(0);
static SIG_T_BLOCKED: AtomicU32 = AtomicU32::new(0);
static SIG_T_MASK_OLD: AtomicU64 = AtomicU64::new(u64::MAX);
static SIG_T_UNBLOCK_OLD: AtomicU64 = AtomicU64::new(u64::MAX);

static SMP_MASK0: AtomicU64 = AtomicU64::new(0);
static SMP_MASK1: AtomicU64 = AtomicU64::new(0);
static SMP_DONE: AtomicU64 = AtomicU64::new(0);

fn fail(n: u64) -> ! {
    Line::new().str("threadt: FAIL ").num(n).str("\n").flush();
    exit(1)
}

fn check(cond: bool, n: u64) {
    if !cond {
        fail(n);
    }
}

fn tcheck(cond: bool, n: u64) {
    if !cond && THREAD_FAIL.load(Ordering::SeqCst) == 0 {
        THREAD_FAIL.store(n, Ordering::SeqCst);
    }
}

fn word_addr(a: &AtomicU32) -> u64 {
    a as *const AtomicU32 as u64
}

/// Wait for a join word: 0 on wake or when the word is already nonzero,
/// otherwise the negative syscall result.
fn join_word(a: &AtomicU32, timeout_ms: u64) -> i64 {
    let r = futex_wait(word_addr(a), 0, timeout_ms);
    if r == 0 || (r == -1 && a.load(Ordering::SeqCst) != 0) {
        0
    } else {
        r
    }
}

fn wait_u32(a: &AtomicU32, want: u32, timeout_ms: u64) -> bool {
    let end = uptime_ms() + timeout_ms;
    loop {
        if a.load(Ordering::SeqCst) == want {
            return true;
        }
        if uptime_ms() >= end {
            return false;
        }
        sleep_ms(2);
    }
}

fn stack_top(base: u64, idx: usize) -> u64 {
    base + (idx as u64 + 1) * STACK_SIZE
}

fn entry_addr(entry: extern "C" fn(u64) -> !) -> u64 {
    entry as *const () as u64
}

unsafe fn rd32(p: u64) -> u32 {
    core::ptr::read_volatile(p as *const u32)
}

unsafe fn wr32(p: u64, v: u32) {
    core::ptr::write_volatile(p as *mut u32, v);
}

fn clone_or_fail(
    stacks: u64,
    idx: usize,
    entry: extern "C" fn(u64) -> !,
    arg: u64,
    code: u64,
) -> u64 {
    let tid = clone(entry_addr(entry), arg, stack_top(stacks, idx));
    check(tid > 0, code);
    tid as u64
}

unsafe fn tls_read(off: u64) -> u64 {
    let v: u64;
    asm!(
        "mov {0}, qword ptr fs:[{1}]",
        out(reg) v,
        in(reg) off,
        options(nostack, preserves_flags)
    );
    v
}

unsafe fn tls_write(off: u64, v: u64) {
    asm!(
        "mov qword ptr fs:[{0}], {1}",
        in(reg) off,
        in(reg) v,
        options(nostack, preserves_flags)
    );
}

extern "C" fn thread_basic(arg: u64) -> ! {
    RESULT.store(arg, Ordering::SeqCst);
    THREAD_PID.store(getpid() as u64, Ordering::SeqCst);
    FUTEX_BASIC.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_BASIC), 1);
    exit(0)
}

extern "C" fn thread_delayed_wake(arg: u64) -> ! {
    sleep_ms(100);
    RESULT.store(arg, Ordering::SeqCst);
    FUTEX_DELAY.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_DELAY), 1);
    exit(0)
}

extern "C" fn thread_close_fd(arg: u64) -> ! {
    if close(arg) != 0 {
        tcheck(false, 50);
    }
    FUTEX_FD.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_FD), 1);
    exit(0)
}

extern "C" fn thread_tls(arg: u64) -> ! {
    if ulib::set_tls(arg) != 0 {
        TLS_FAIL.store(10, Ordering::SeqCst);
        FUTEX_TLS.store(1, Ordering::SeqCst);
        let _ = futex_wake(word_addr(&FUTEX_TLS), 1);
        exit(1);
    }
    unsafe {
        tls_write(0, 0x5555_AAAA_1234_5678);
        tls_write(8, 0xBBBB_CCCC_DDDD_EEEE);
    }
    TLS_SEEN0.store(unsafe { tls_read(0) }, Ordering::SeqCst);
    TLS_SEEN1.store(unsafe { tls_read(8) }, Ordering::SeqCst);
    TLS_READY.store(1, Ordering::SeqCst);
    let mut i = 0u64;
    while i < 300_000 {
        let a = unsafe { tls_read(0) };
        let b = unsafe { tls_read(8) };
        if a != 0x5555_AAAA_1234_5678 || b != 0xBBBB_CCCC_DDDD_EEEE {
            TLS_FAIL.store(11, Ordering::SeqCst);
            break;
        }
        i += 1;
    }
    FUTEX_TLS.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_TLS), 1);
    exit(0)
}

extern "C" fn on_usr1(_sig: u64) {
    SIG_COUNT.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn thread_sig(arg: u64) -> ! {
    let _ = arg;
    let bit = sig_bit(SIGUSR1);
    let prev = sigprocmask(SIG_BLOCK, bit);
    SIG_T_MASK_OLD.store(
        if prev < 0 { u64::MAX } else { prev as u64 },
        Ordering::SeqCst,
    );
    SIG_T_BLOCKED.store(1, Ordering::SeqCst);
    let _ = join_word(&FUTEX_SIG_RELEASE, 3000);
    let prev2 = sigprocmask(SIG_UNBLOCK, bit);
    SIG_T_UNBLOCK_OLD.store(
        if prev2 < 0 { u64::MAX } else { prev2 as u64 },
        Ordering::SeqCst,
    );
    FUTEX_SIG_DONE.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_SIG_DONE), 1);
    exit(0)
}

extern "C" fn thread_block_futex(_arg: u64) -> ! {
    let _ = join_word(&FUTEX_FORK, 5000);
    exit(0)
}

extern "C" fn thread_sleep_exit(arg: u64) -> ! {
    sleep_ms(arg);
    exit(0)
}

extern "C" fn thread_smp(arg: u64) -> ! {
    let end = uptime_ms() + 500;
    let mut mask = 0u64;
    while mask.count_ones() < 2 && uptime_ms() < end {
        mask |= 1 << (getcpu() & 63);
    }
    if arg == 0 {
        SMP_MASK0.store(mask, Ordering::SeqCst);
    } else {
        SMP_MASK1.store(mask, Ordering::SeqCst);
    }
    let d = SMP_DONE.fetch_add(1, Ordering::SeqCst) + 1;
    if d == 2 {
        FUTEX_SMP.store(1, Ordering::SeqCst);
        let _ = futex_wake(word_addr(&FUTEX_SMP), 1);
    }
    exit(0)
}

extern "C" fn thread_spin(_arg: u64) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn thread_exitgroup(_arg: u64) -> ! {
    exit_group(42)
}

extern "C" fn thread_sleep_exit9(_arg: u64) -> ! {
    sleep_ms(80);
    exit(9)
}

/// Child side of the cross-process futex test: map the parent's shm object
/// (different virtual address), publish `ready`, wait on word 0, then publish
/// `done` and exit 0.
fn futex_shm_child() -> ! {
    let id = shm_open(c"threadtfutex", 0, 0);
    if id < 0 {
        exit(1);
    }
    let addr = shm_map(id as u64, 0);
    if addr <= 0 {
        exit(1);
    }
    let base = addr as u64;
    unsafe { wr32(base + 4, 1) };
    let r = futex_wait(base, 0, 2000);
    let ok = r == 0 || (r == -1 && unsafe { rd32(base) } != 0);
    if !ok {
        exit(1);
    }
    unsafe {
        wr32(base + 8, 1);
        wr32(base + 12, 1);
    }
    exit(0)
}

extern "C" fn thread_exec_nonleader(_arg: u64) -> ! {
    let _ = exec(c"/threadt.elf", &[c"threadt.elf", c"execed"]);
    exit(93)
}

fn spawn_self(mode: &CStr) -> i64 {
    spawn(c"/threadt.elf", &[c"threadt.elf", mode])
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc >= 2 {
        match unsafe { arg(argv, 1) }.to_bytes() {
            b"execed" => {
                puts("threadt: execed\n");
                exit(0);
            }
            b"execmode" => {
                let stacks = mmap(STACK_SIZE, RW);
                if stacks <= 0 {
                    exit(90);
                }
                if clone(entry_addr(thread_spin), 0, stacks as u64 + STACK_SIZE) <= 0 {
                    exit(90);
                }
                let _ = exec(c"/threadt.elf", &[c"threadt.elf", c"execed"]);
                puts("threadt: FAIL 900\n");
                exit(90);
            }
            b"exec_nonleader" => {
                let stacks = mmap(STACK_SIZE, RW);
                if stacks <= 0 {
                    exit(92);
                }
                if clone(
                    entry_addr(thread_exec_nonleader),
                    0,
                    stacks as u64 + STACK_SIZE,
                ) <= 0
                {
                    exit(92);
                }
                sleep_ms(3000);
                puts("threadt: FAIL 920\n");
                exit(92);
            }
            b"exitgroup" => {
                let stacks = mmap(STACK_SIZE, RW);
                if stacks <= 0 {
                    exit(91);
                }
                if clone(entry_addr(thread_exitgroup), 0, stacks as u64 + STACK_SIZE) <= 0 {
                    exit(91);
                }
                sleep_ms(3000);
                puts("threadt: FAIL 910\n");
                exit(91);
            }
            b"orphan_thread" => {
                let stacks = mmap(STACK_SIZE, RW);
                if stacks <= 0 {
                    exit(95);
                }
                if clone(
                    entry_addr(thread_sleep_exit9),
                    0,
                    stacks as u64 + STACK_SIZE,
                ) <= 0
                {
                    exit(95);
                }
                exit(5);
            }
            b"futex_shm" => futex_shm_child(),
            _ => {}
        }
    }

    let mypid = getpid() as u64;
    let stacks = mmap(MAX_STACKS as u64 * STACK_SIZE, RW);
    check(stacks > 0, 2);
    let stacks = stacks as u64;

    // 1: single-threaded fork still works before any thread exists.
    let pid = fork();
    check(pid >= 0, 1);
    if pid == 0 {
        exit(0);
    }
    let mut st = 0u64;
    check(wait(pid as u64, Some(&mut st)) == pid && st == 0, 1);

    // 2: clone + shared memory + futex join.
    FUTEX_BASIC.store(0, Ordering::SeqCst);
    RESULT.store(0, Ordering::SeqCst);
    THREAD_PID.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 0, thread_basic, 42, 2);
    check(join_word(&FUTEX_BASIC, 2000) == 0, 3);
    check(RESULT.load(Ordering::SeqCst) == 42, 4);
    check(THREAD_PID.load(Ordering::SeqCst) == mypid, 5);
    check(THREAD_FAIL.load(Ordering::SeqCst) == 0, 5);
    sleep_ms(20);

    // 3: futex mismatch, timeout, bad pointer, empty wake.
    FUTEX_BASIC.store(0, Ordering::SeqCst);
    check(
        futex_wait(word_addr(&FUTEX_BASIC), 0, 30) == FUTEX_TIMEOUT,
        6,
    );
    FUTEX_BASIC.store(7, Ordering::SeqCst);
    check(futex_wait(word_addr(&FUTEX_BASIC), 0, 0) == -1, 7);
    check(futex_wait(0, 0, 0) == -1, 8);
    check(futex_wake(0xdeadbeef, 1) == -1, 8);
    check(futex_wake(word_addr(&FUTEX_BASIC), 1) == 0, 9);

    // 4: a blocked futex WAIT is woken by a sibling.
    FUTEX_DELAY.store(0, Ordering::SeqCst);
    RESULT.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 1, thread_delayed_wake, 0x1234, 10);
    check(join_word(&FUTEX_DELAY, 5000) == 0, 11);
    check(RESULT.load(Ordering::SeqCst) == 0x1234, 12);
    check(THREAD_FAIL.load(Ordering::SeqCst) == 0, 12);
    sleep_ms(20);

    // 5: shared fd table (thread closes the pipe's write end).
    let Some((r, w)) = pipe() else { fail(13) };
    FUTEX_FD.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 2, thread_close_fd, w, 13);
    check(join_word(&FUTEX_FD, 2000) == 0, 14);
    check(THREAD_FAIL.load(Ordering::SeqCst) == 0, 14);
    check(write(w, b"x") == -1, 15);
    let mut b = [0u8; 1];
    check(read(r, &mut b) == 0, 16);
    check(close(r) == 0, 16);
    sleep_ms(20);

    // 6: TLS base separation and save/restore across context switches.
    let tls = mmap(2 * PAGE, RW);
    check(tls > 0, 17);
    let tls = tls as u64;
    check(ulib::set_tls(tls) == 0, 17);
    unsafe {
        tls_write(0, 0x1111_2222_3333_4444);
        tls_write(8, 0xAAAA_BBBB_CCCC_DDDD);
    }
    check(unsafe { tls_read(0) } == 0x1111_2222_3333_4444, 17);
    TLS_READY.store(0, Ordering::SeqCst);
    TLS_FAIL.store(0, Ordering::SeqCst);
    TLS_SEEN0.store(0, Ordering::SeqCst);
    TLS_SEEN1.store(0, Ordering::SeqCst);
    FUTEX_TLS.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 3, thread_tls, tls + PAGE, 18);
    check(wait_u32(&TLS_READY, 1, 2000), 18);
    check(unsafe { tls_read(0) } == 0x1111_2222_3333_4444, 19);
    check(unsafe { tls_read(8) } == 0xAAAA_BBBB_CCCC_DDDD, 19);
    sleep_ms(20);
    check(unsafe { tls_read(0) } == 0x1111_2222_3333_4444, 20);
    check(join_word(&FUTEX_TLS, 3000) == 0, 20);
    check(TLS_FAIL.load(Ordering::SeqCst) == 0, 21);
    check(
        TLS_SEEN0.load(Ordering::SeqCst) == 0x5555_AAAA_1234_5678,
        22,
    );
    check(
        TLS_SEEN1.load(Ordering::SeqCst) == 0xBBBB_CCCC_DDDD_EEEE,
        22,
    );
    check(unsafe { tls_read(0) } == 0x1111_2222_3333_4444, 23);
    check(ulib::set_tls(0) == 0, 23);
    sleep_ms(20);

    // 7: process-wide disposition + per-thread blocked mask/pending.
    check(sigaction(SIGUSR1, on_usr1) == 0, 24);
    check(sigprocmask(SIG_BLOCK, 0) == 0, 24);
    SIG_COUNT.store(0, Ordering::SeqCst);
    SIG_T_BLOCKED.store(0, Ordering::SeqCst);
    SIG_T_MASK_OLD.store(u64::MAX, Ordering::SeqCst);
    SIG_T_UNBLOCK_OLD.store(u64::MAX, Ordering::SeqCst);
    FUTEX_SIG_RELEASE.store(0, Ordering::SeqCst);
    FUTEX_SIG_DONE.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 4, thread_sig, 0, 24);
    check(wait_u32(&SIG_T_BLOCKED, 1, 2000), 25);
    check(kill(mypid, SIGUSR1) == 0, 25);
    check(SIG_COUNT.load(Ordering::SeqCst) == 1, 26);
    sleep_ms(20);
    check(SIG_COUNT.load(Ordering::SeqCst) == 1, 26);
    FUTEX_SIG_RELEASE.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_SIG_RELEASE), 1);
    check(join_word(&FUTEX_SIG_DONE, 2000) == 0, 27);
    check(THREAD_FAIL.load(Ordering::SeqCst) == 0, 27);
    check(SIG_T_MASK_OLD.load(Ordering::SeqCst) == 0, 28);
    check(
        SIG_T_UNBLOCK_OLD.load(Ordering::SeqCst) & sig_bit(SIGUSR1) != 0,
        28,
    );
    check(SIG_COUNT.load(Ordering::SeqCst) == 1, 29);
    check(sigaction_raw(SIGUSR1, SIG_DFL, 0) == 0, 29);
    sleep_ms(20);

    // 8: fork is rejected while a sibling thread is alive.
    FUTEX_FORK.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 5, thread_block_futex, 0, 30);
    check(fork() == -1, 30);
    FUTEX_FORK.store(1, Ordering::SeqCst);
    let _ = futex_wake(word_addr(&FUTEX_FORK), 1);
    sleep_ms(50);

    // 9: 16 slots: main + 15 threads; the 16th clone fails; after exit a new
    // clone succeeds (Dead slots are reaped).
    THREAD_FAIL.store(0, Ordering::SeqCst);
    let mut n = 0usize;
    while n < 15 {
        let tid = clone(entry_addr(thread_sleep_exit), 250, stack_top(stacks, 6 + n));
        check(tid > 0, 31);
        n += 1;
    }
    let extra = clone(entry_addr(thread_sleep_exit), 250, stack_top(stacks, 22));
    check(extra == -1, 32);
    sleep_ms(500);
    FUTEX_BASIC.store(0, Ordering::SeqCst);
    RESULT.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 23, thread_basic, 77, 33);
    check(join_word(&FUTEX_BASIC, 2000) == 0, 33);
    check(RESULT.load(Ordering::SeqCst) == 77, 33);
    sleep_ms(20);

    // 10: threads run on multiple CPUs when SMP is available.
    SMP_MASK0.store(0, Ordering::SeqCst);
    SMP_MASK1.store(0, Ordering::SeqCst);
    SMP_DONE.store(0, Ordering::SeqCst);
    FUTEX_SMP.store(0, Ordering::SeqCst);
    THREAD_FAIL.store(0, Ordering::SeqCst);
    clone_or_fail(stacks, 24, thread_smp, 0, 34);
    clone_or_fail(stacks, 25, thread_smp, 1, 34);
    check(join_word(&FUTEX_SMP, 3000) == 0, 35);
    sleep_ms(20);
    let mut smp = SMP_MASK0.load(Ordering::SeqCst) | SMP_MASK1.load(Ordering::SeqCst);
    smp |= 1 << (getcpu() & 63);
    let online = cpu_count();
    check(online > 0 && online != u64::MAX, 35);
    check(smp.count_ones() as u64 >= core::cmp::min(2, online), 36);

    // 11: exec from the leader terminates a sibling and replaces the image.
    let p = spawn_self(c"execmode");
    check(p > 0, 37);
    let mut st = 0u64;
    check(wait(p as u64, Some(&mut st)) == p && st == 0, 37);

    // 12: exec from a non-leader thread does the same.
    let p = spawn_self(c"exec_nonleader");
    check(p > 0, 38);
    let mut st = 0u64;
    check(wait(p as u64, Some(&mut st)) == p && st == 0, 38);

    // 13: exit_group terminates every thread with the requested status.
    let p = spawn_self(c"exitgroup");
    check(p > 0, 39);
    let mut st = 0u64;
    check(wait(p as u64, Some(&mut st)) == p && st == 42, 39);

    // 14: wait is process-level: the leader exits first, the last thread's
    // exit status is reported when the last thread finally exits.
    let p = spawn_self(c"orphan_thread");
    check(p > 0, 40);
    let mut st = 0u64;
    check(wait(p as u64, Some(&mut st)) == p && st == 9, 40);

    // 15: futex key is the physical address: a child process maps the same
    // shm object at a different VA and waits; the parent wakes it.
    let id = shm_open(c"threadtfutex", PAGE as usize, SHM_CREATE);
    check(id >= 0, 41);
    let addr = shm_map(id as u64, 0);
    check(addr > 0, 41);
    let base = addr as u64;
    unsafe {
        wr32(base, 0);
        wr32(base + 4, 0);
        wr32(base + 8, 0);
        wr32(base + 12, 0);
    }
    let p = spawn_self(c"futex_shm");
    check(p > 0, 42);
    let end = uptime_ms() + 2000;
    while unsafe { rd32(base + 4) } == 0 && uptime_ms() < end {
        sleep_ms(2);
    }
    check(unsafe { rd32(base + 4) } == 1, 42);
    sleep_ms(200);
    unsafe { wr32(base, 1) };
    check(futex_wake(base, 1) == 1, 43);
    let mut st = 0u64;
    check(wait(p as u64, Some(&mut st)) == p && st == 0, 43);
    check(unsafe { rd32(base + 12) } == 1, 44);
    check(munmap(base, PAGE) == 0, 44);
    check(shm_close(id as u64) == 0, 44);

    puts("threadt: ok\n");
    exit(0)
}
