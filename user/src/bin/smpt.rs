//! SMP check. The parent spawns 4 busy children (`smpt.elf child`); each spins
//! calling `getcpu` and ORs `1 << cpu` into a mask until it has seen two
//! different CPUs or 3 s of uptime passed, then exits with the mask as its
//! status. The parent ORs the masks (and its own CPU), prints
//! `smp: cpus seen <popcount> of <online>` and `smp: ok` when the popcount is
//! at least `min(2, online)` (so a one-CPU system passes with 1), else
//! `smp: FAIL <n>`.

#![no_std]
#![no_main]

use core::ffi::c_char;
use ulib::{arg, cpu_count, exit, getcpu, spawn, uptime_ms, wait, Line};

const CHILDREN: usize = 4;
const DEADLINE_MS: u64 = 3000;

fn fail(n: u64) -> ! {
    Line::new().str("smp: FAIL ").num(n).str("\n").flush();
    exit(1)
}

#[allow(clippy::not_unsafe_ptr_arg_deref)] // kernel entry ABI; argv is validated there
#[unsafe(no_mangle)]
pub extern "C" fn _start(argc: usize, argv: *const *const c_char) -> ! {
    if argc >= 2 && unsafe { arg(argv, 1) }.to_bytes() == b"child" {
        let end = uptime_ms() + DEADLINE_MS;
        let mut mask = 0u64;
        while mask.count_ones() < 2 && uptime_ms() < end {
            mask |= 1 << (getcpu() & 63);
        }
        exit(mask);
    }

    let mut pids = [0i64; CHILDREN];
    for p in pids.iter_mut() {
        *p = spawn(c"/smpt.elf", &[c"smpt.elf", c"child"]);
        if *p <= 0 {
            fail(1);
        }
    }
    let mut mask = 1u64 << (getcpu() & 63);
    for &p in pids.iter() {
        let mut st = 0u64;
        if wait(p as u64, Some(&mut st)) != p {
            fail(2);
        }
        mask |= st;
    }
    let online = cpu_count();
    let seen = mask.count_ones() as u64;
    Line::new()
        .str("smp: cpus seen ")
        .num(seen)
        .str(" of ")
        .num(online)
        .str("\n")
        .flush();
    if online == 0 || online == u64::MAX {
        fail(3);
    }
    if seen >= core::cmp::min(2, online) {
        Line::new().str("smp: ok\n").flush();
        exit(0)
    }
    fail(4)
}
