//! Randomness for TLS: a ChaCha20 DRBG and a hardware-seeded `SystemRng`.
//!
//! `SystemRng` requires CPUID-advertised RDRAND (CPUID.1:ECX[30]) or RDSEED
//! (CPUID.7:EBX[18]) on x86_64 and fails explicitly if neither is present.
//! Callers pass extra environment entropy (for example `SYS_TIME`, uptime and
//! pid from `ulib`) to mix into the seed; no weak silent fallback exists.

use crate::chacha20::block;
use crate::sha256::{sha256, Sha256};

pub trait Rng {
    fn fill(&mut self, out: &mut [u8]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RngError {
    Unsupported,
    NoEntropy,
}

/// ChaCha20-based deterministic byte generator (DRBG).
pub struct Drbg {
    key: [u8; 32],
    nonce: [u8; 12],
    counter: u32,
    buf: [u8; 64],
    pos: usize,
}

impl Drbg {
    /// Seed from arbitrary bytes using SHA-256. Empty seeds are accepted for
    /// tests only.
    pub fn new(seed: &[u8]) -> Self {
        let digest = sha256(seed);
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&0x544c_5331u32.to_le_bytes()); // "TLS1"
        Self {
            key,
            nonce,
            counter: 0,
            buf: [0u8; 64],
            pos: 64,
        }
    }

    fn refill(&mut self) {
        block(&self.key, self.counter, &self.nonce, &mut self.buf);
        self.counter = self.counter.wrapping_add(1);
        self.pos = 0;
    }
}

impl Rng for Drbg {
    fn fill(&mut self, out: &mut [u8]) {
        let mut off = 0usize;
        while off < out.len() {
            if self.pos >= 64 {
                self.refill();
            }
            let take = (out.len() - off).min(64 - self.pos);
            out[off..off + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            off += take;
        }
    }
}

/// Production RNG: hardware entropy -> SHA-256 seed -> ChaCha20 DRBG.
pub struct SystemRng {
    drbg: Drbg,
}

impl SystemRng {
    /// Create a `SystemRng`. `extra` should contain environment entropy
    /// (`SYS_TIME`, uptime, pid) supplied by the caller.
    pub fn new(extra: &[u8]) -> Result<Self, RngError> {
        let hw = hardware_entropy()?;
        let mut h = Sha256::new();
        h.update(b"basalt-tls-system-rng-v1");
        h.update(&hw);
        h.update(&(extra.len() as u64).to_le_bytes());
        h.update(extra);
        let seed = h.finalize();
        Ok(Self {
            drbg: Drbg::new(&seed),
        })
    }
}

impl SystemRng {
    /// Convenience constructor mixing basalt's `SYS_TIME`, uptime and pid
    /// values with hardware entropy.
    pub fn new_with_env(time_unix: u64, uptime_ms: u64, pid: u64) -> Result<Self, RngError> {
        let mut extra = [0u8; 24];
        extra[0..8].copy_from_slice(&time_unix.to_le_bytes());
        extra[8..16].copy_from_slice(&uptime_ms.to_le_bytes());
        extra[16..24].copy_from_slice(&pid.to_le_bytes());
        Self::new(&extra)
    }
}

impl Rng for SystemRng {
    fn fill(&mut self, out: &mut [u8]) {
        self.drbg.fill(out);
    }
}

#[cfg(target_arch = "x86_64")]
fn hardware_entropy() -> Result<[u8; 64], RngError> {
    use core::arch::asm;
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    let max_leaf = __cpuid(0).eax;
    let has_rdrand = __cpuid(1).ecx & (1 << 30) != 0;
    let has_rdseed = max_leaf >= 7 && (__cpuid_count(7, 0).ebx & (1 << 18) != 0);
    if !has_rdrand && !has_rdseed {
        return Err(RngError::NoEntropy);
    }

    let mut out = [0u8; 64];
    let mut chunks = 0usize;
    while chunks < 8 {
        let mut val: u64 = 0;
        // RDRAND/RDSEED set CF=1 on success; `sbb r, r` yields -1 on CF=1
        // and 0 on CF=0, so a nonzero result means success.
        let mut ok: u64 = 0;
        let mut tries = 0u32;
        while ok == 0 && tries < 32 && has_rdseed {
            unsafe {
                asm!(
                    "rdseed {v}",
                    "sbb {o}, {o}",
                    v = out(reg) val,
                    o = out(reg) ok,
                    options(nomem, nostack)
                );
            }
            tries += 1;
        }
        // Fall back to RDRAND if RDSEED is absent or exhausted its retries.
        tries = 0;
        while ok == 0 && tries < 32 && has_rdrand {
            unsafe {
                asm!(
                    "rdrand {v}",
                    "sbb {o}, {o}",
                    v = out(reg) val,
                    o = out(reg) ok,
                    options(nomem, nostack)
                );
            }
            tries += 1;
        }
        if ok == 0 {
            return Err(RngError::NoEntropy);
        }
        out[chunks * 8..chunks * 8 + 8].copy_from_slice(&val.to_le_bytes());
        chunks += 1;
    }
    Ok(out)
}

#[cfg(not(target_arch = "x86_64"))]
fn hardware_entropy() -> Result<[u8; 64], RngError> {
    Err(RngError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drbg_is_deterministic_and_seed_dependent() {
        let mut a = Drbg::new(b"seed one");
        let mut b = Drbg::new(b"seed one");
        let mut c = Drbg::new(b"seed two");
        let mut x = [0u8; 100];
        let mut y = [0u8; 100];
        let mut z = [0u8; 100];
        a.fill(&mut x);
        b.fill(&mut y);
        c.fill(&mut z);
        assert_eq!(x, y);
        assert_ne!(x, z);
        assert_ne!(x, [0u8; 100]);
        // Partial fills preserve stream position.
        let mut full = Drbg::new(b"seed one");
        let mut s = [0u8; 100];
        full.fill(&mut s);
        let mut piecewise = Drbg::new(b"seed one");
        let mut t = [0u8; 100];
        piecewise.fill(&mut t[..7]);
        piecewise.fill(&mut t[7..64]);
        piecewise.fill(&mut t[64..]);
        assert_eq!(s, t);
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[test]
    fn system_rng_fails_explicitly_off_x86() {
        assert_eq!(SystemRng::new(&[]).err(), Some(RngError::Unsupported));
    }
}
