//! Kernel random bytes for `SYS_GETRANDOM`.
//!
//! CPUID-checked RDRAND/RDSEED is used when the CPU advertises it. If neither
//! is available (or a bounded retry fails), a small ChaCha20 DRBG seeded from
//! timer ticks, the TSC and the caller's pid supplies the bytes. All state is
//! one static value touched under the BKL in syscall context: no heap, no
//! locks and no panics.

use core::arch::asm;
use core::arch::x86_64::{__cpuid, __cpuid_count};

struct State {
    seeded: bool,
    key: [u8; 32],
    nonce: [u8; 12],
    counter: u32,
    buf: [u8; 64],
    pos: usize,
}

static mut RNG: State = State {
    seeded: false,
    key: [0; 32],
    nonce: [0; 12],
    counter: 0,
    buf: [0; 64],
    pos: 64,
};

#[allow(clippy::deref_addrof)] // static-mut accessor uses &raw, never a plain reference
fn state() -> &'static mut State {
    // SAFETY: every caller runs under the BKL in syscall context.
    unsafe { &mut *(&raw mut RNG) }
}

#[inline]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] ^= s[a];
    s[d] = s[d].rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] ^= s[c];
    s[b] = s[b].rotate_left(7);
}

/// One ChaCha20 block (RFC 8439 state layout; 20 rounds).
fn block(key: &[u8; 32], counter: u32, nonce: &[u8; 12], out: &mut [u8; 64]) {
    let mut st = [0u32; 16];
    st[0] = 0x6170_7865;
    st[1] = 0x3320_646e;
    st[2] = 0x7962_2d32;
    st[3] = 0x6b20_6574;
    for i in 0..8 {
        st[4 + i] =
            u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    st[12] = counter;
    for i in 0..3 {
        st[13 + i] = u32::from_le_bytes([
            nonce[i * 4],
            nonce[i * 4 + 1],
            nonce[i * 4 + 2],
            nonce[i * 4 + 3],
        ]);
    }
    let mut w = st;
    for _ in 0..10 {
        quarter_round(&mut w, 0, 4, 8, 12);
        quarter_round(&mut w, 1, 5, 9, 13);
        quarter_round(&mut w, 2, 6, 10, 14);
        quarter_round(&mut w, 3, 7, 11, 15);
        quarter_round(&mut w, 0, 5, 10, 15);
        quarter_round(&mut w, 1, 6, 11, 12);
        quarter_round(&mut w, 2, 7, 8, 13);
        quarter_round(&mut w, 3, 4, 9, 14);
    }
    for i in 0..16 {
        let v = w[i].wrapping_add(st[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
}

fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDTSC is available on every x86_64 CPU.
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

fn splitmix64(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn seed(st: &mut State) {
    let ticks = crate::timer::ticks();
    let tsc = rdtsc();
    let pid = crate::process::try_current_pid().unwrap_or(0);
    let mut x = 0x243f_6a88_85a3_08d3u64
        ^ ticks.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ tsc.rotate_left(17)
        ^ pid.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    for i in 0..4 {
        let v = splitmix64(&mut x).to_le_bytes();
        st.key[i * 8..i * 8 + 8].copy_from_slice(&v);
    }
    for i in 0..3 {
        let v = splitmix64(&mut x).to_le_bytes();
        st.nonce[i * 4..i * 4 + 4].copy_from_slice(&v[..4]);
    }
    st.counter = 0;
    st.pos = 64;
    st.seeded = true;
}

fn drbg_fill(st: &mut State, out: &mut [u8]) {
    if !st.seeded {
        seed(st);
    }
    let mut off = 0usize;
    while off < out.len() {
        if st.pos >= 64 {
            block(&st.key, st.counter, &st.nonce, &mut st.buf);
            st.counter = st.counter.wrapping_add(1);
            st.pos = 0;
        }
        let take = (out.len() - off).min(64 - st.pos);
        out[off..off + take].copy_from_slice(&st.buf[st.pos..st.pos + take]);
        st.pos += take;
        off += take;
    }
}

fn hw_features() -> (bool, bool) {
    let max_leaf = __cpuid(0).eax;
    let has_rdrand = max_leaf >= 1 && (__cpuid(1).ecx & (1 << 30) != 0);
    let has_rdseed = max_leaf >= 7 && (__cpuid_count(7, 0).ebx & (1 << 18) != 0);
    (has_rdrand, has_rdseed)
}

fn hw_word(has_rdrand: bool, has_rdseed: bool) -> Option<u64> {
    let mut tries = 0u32;
    while tries < 16 && has_rdseed {
        let mut v: u64 = 0;
        let mut ok: u64;
        // SAFETY: RDSEED is only executed after CPUID.7.0:EBX[18] was set.
        unsafe {
            asm!(
                "rdseed {v}",
                "sbb {o}, {o}",
                v = out(reg) v,
                o = out(reg) ok,
                options(nomem, nostack)
            );
        }
        if ok != 0 {
            return Some(v);
        }
        tries += 1;
    }
    tries = 0;
    while tries < 16 && has_rdrand {
        let mut v: u64 = 0;
        let mut ok: u64;
        // SAFETY: RDRAND is only executed after CPUID.1:ECX[30] was set.
        unsafe {
            asm!(
                "rdrand {v}",
                "sbb {o}, {o}",
                v = out(reg) v,
                o = out(reg) ok,
                options(nomem, nostack)
            );
        }
        if ok != 0 {
            return Some(v);
        }
        tries += 1;
    }
    None
}

/// Fill `out` with random bytes. Runs under the BKL in syscall context.
pub fn fill(out: &mut [u8]) {
    if out.is_empty() {
        return;
    }
    let (has_rdrand, has_rdseed) = hw_features();
    let mut done = 0usize;
    if has_rdrand || has_rdseed {
        while done < out.len() {
            let Some(v) = hw_word(has_rdrand, has_rdseed) else {
                break;
            };
            let bytes = v.to_le_bytes();
            let take = (out.len() - done).min(8);
            out[done..done + take].copy_from_slice(&bytes[..take]);
            done += take;
        }
    }
    if done < out.len() {
        drbg_fill(state(), &mut out[done..]);
    }
}
