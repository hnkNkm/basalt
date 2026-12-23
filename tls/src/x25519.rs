//! X25519 (RFC 7748) using 5 x 51-bit field limbs.
//!
//! No heap allocation and no secret-dependent branches in the ladder.

use crate::ct_is_zero;

const MASK51: u64 = (1u64 << 51) - 1;

#[derive(Clone, Copy)]
struct Fe([u64; 5]);

fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn from_bytes(b: &[u8; 32]) -> Fe {
        let h0 = le64(b, 0) & MASK51;
        let h1 = (le64(b, 6) >> 3) & MASK51;
        let h2 = (le64(b, 12) >> 6) & MASK51;
        let h3 = (le64(b, 19) >> 1) & MASK51;
        let h4 = (le64(b, 24) >> 12) & MASK51;
        Fe([h0, h1, h2, h3, h4])
    }

    /// Canonical little-endian 32-byte encoding.
    fn to_bytes(self) -> [u8; 32] {
        let h = self.carry();
        let mut h0 = h.0[0];
        let mut h1 = h.0[1];
        let mut h2 = h.0[2];
        let mut h3 = h.0[3];
        let mut h4 = h.0[4];

        let mut q = (h0 + 19) >> 51;
        q = (h1 + q) >> 51;
        q = (h2 + q) >> 51;
        q = (h3 + q) >> 51;
        q = (h4 + q) >> 51;
        h0 += 19 * q;

        let c = h0 >> 51;
        h0 &= MASK51;
        h1 += c;
        let c = h1 >> 51;
        h1 &= MASK51;
        h2 += c;
        let c = h2 >> 51;
        h2 &= MASK51;
        h3 += c;
        let c = h3 >> 51;
        h3 &= MASK51;
        h4 += c;
        // A carry out of h4 means h >= p; dropping it subtracts 2^255.
        h4 &= MASK51;

        let q0 = h0 | (h1 << 51);
        let q1 = (h1 >> 13) | (h2 << 38);
        let q2 = (h2 >> 26) | (h3 << 25);
        let q3 = (h3 >> 39) | (h4 << 12);
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&q0.to_le_bytes());
        out[8..16].copy_from_slice(&q1.to_le_bytes());
        out[16..24].copy_from_slice(&q2.to_le_bytes());
        out[24..32].copy_from_slice(&q3.to_le_bytes());
        out
    }

    fn carry(self) -> Fe {
        let mut h = self.0;
        for _ in 0..2 {
            let c = h[0] >> 51;
            h[0] &= MASK51;
            h[1] += c;
            let c = h[1] >> 51;
            h[1] &= MASK51;
            h[2] += c;
            let c = h[2] >> 51;
            h[2] &= MASK51;
            h[3] += c;
            let c = h[3] >> 51;
            h[3] &= MASK51;
            h[4] += c;
            let c = h[4] >> 51;
            h[4] &= MASK51;
            h[0] += 19 * c;
        }
        Fe(h)
    }

    fn add(self, other: Fe) -> Fe {
        Fe([
            self.0[0] + other.0[0],
            self.0[1] + other.0[1],
            self.0[2] + other.0[2],
            self.0[3] + other.0[3],
            self.0[4] + other.0[4],
        ])
        .carry()
    }

    fn sub(self, other: Fe) -> Fe {
        // Add 2*p before subtracting to keep every limb non-negative.
        let p0 = 2 * ((1u64 << 51) - 19);
        let pn = 2 * ((1u64 << 51) - 1);
        Fe([
            self.0[0] + p0 - other.0[0],
            self.0[1] + pn - other.0[1],
            self.0[2] + pn - other.0[2],
            self.0[3] + pn - other.0[3],
            self.0[4] + pn - other.0[4],
        ])
        .carry()
    }

    fn mul(self, other: Fe) -> Fe {
        let a = self.0;
        let b = other.0;
        let b1_19 = b[1] * 19;
        let b2_19 = b[2] * 19;
        let b3_19 = b[3] * 19;
        let b4_19 = b[4] * 19;

        let mut c0 = a[0] as u128 * b[0] as u128
            + a[1] as u128 * b4_19 as u128
            + a[2] as u128 * b3_19 as u128
            + a[3] as u128 * b2_19 as u128
            + a[4] as u128 * b1_19 as u128;
        let mut c1 = a[0] as u128 * b[1] as u128
            + a[1] as u128 * b[0] as u128
            + a[2] as u128 * b4_19 as u128
            + a[3] as u128 * b3_19 as u128
            + a[4] as u128 * b2_19 as u128;
        let mut c2 = a[0] as u128 * b[2] as u128
            + a[1] as u128 * b[1] as u128
            + a[2] as u128 * b[0] as u128
            + a[3] as u128 * b4_19 as u128
            + a[4] as u128 * b3_19 as u128;
        let mut c3 = a[0] as u128 * b[3] as u128
            + a[1] as u128 * b[2] as u128
            + a[2] as u128 * b[1] as u128
            + a[3] as u128 * b[0] as u128
            + a[4] as u128 * b4_19 as u128;
        let mut c4 = a[0] as u128 * b[4] as u128
            + a[1] as u128 * b[3] as u128
            + a[2] as u128 * b[2] as u128
            + a[3] as u128 * b[1] as u128
            + a[4] as u128 * b[0] as u128;

        let mut carry = c0 >> 51;
        c1 += carry;
        let mut r0 = (c0 & MASK51 as u128) as u64;
        carry = c1 >> 51;
        c2 += carry;
        let mut r1 = (c1 & MASK51 as u128) as u64;
        carry = c2 >> 51;
        c3 += carry;
        let mut r2 = (c2 & MASK51 as u128) as u64;
        carry = c3 >> 51;
        c4 += carry;
        let mut r3 = (c3 & MASK51 as u128) as u64;
        carry = c4 >> 51;
        c4 &= MASK51 as u128;
        let mut r4 = c4 as u64;
        let mut c0_small = r0 + 19 * carry as u64;
        let c = c0_small >> 51;
        c0_small &= MASK51;
        r0 = c0_small;
        r1 += c;
        // One final propagation.
        let c = r1 >> 51;
        r1 &= MASK51;
        r2 += c;
        let c = r2 >> 51;
        r2 &= MASK51;
        r3 += c;
        let c = r3 >> 51;
        r3 &= MASK51;
        r4 += c;
        let c = r4 >> 51;
        r4 &= MASK51;
        r0 += 19 * c;
        let c = r0 >> 51;
        r0 &= MASK51;
        r1 += c;
        let _ = &mut c0;
        Fe([r0, r1, r2, r3, r4])
    }

    fn sq(self) -> Fe {
        self.mul(self)
    }

    fn mul_small(self, k: u64) -> Fe {
        self.mul(Fe([k, 0, 0, 0, 0]))
    }

    fn invert(self) -> Fe {
        // p - 2 = 2^255 - 21: every bit of 0..=254 is 1 except bits 2 and 4.
        let mut result = Fe::ONE;
        for bit in (0..255).rev() {
            result = result.sq();
            if bit != 2 && bit != 4 {
                result = result.mul(self);
            }
        }
        result
    }
}

fn cswap(swap: u64, a: &mut Fe, b: &mut Fe) {
    let mask = 0u64.wrapping_sub(swap);
    for i in 0..5 {
        let t = mask & (a.0[i] ^ b.0[i]);
        a.0[i] ^= t;
        b.0[i] ^= t;
    }
}

fn clamp(mut k: [u8; 32]) -> [u8; 32] {
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    k
}

/// Raw X25519 scalar multiplication. `u`'s top bit is ignored per RFC 7748.
pub fn x25519(scalar: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let k = clamp(*scalar);
    let x1 = Fe::from_bytes(u);
    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u64;
    for t in (0..255).rev() {
        let kt = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= kt;
        cswap(swap, &mut x2, &mut x3);
        cswap(swap, &mut z2, &mut z3);
        swap = kt;
        let a = x2.add(z2);
        let aa = a.sq();
        let b = x2.sub(z2);
        let bb = b.sq();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).sq();
        z3 = x1.mul(da.sub(cb).sq());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(e.mul_small(121665)));
    }
    cswap(swap, &mut x2, &mut x3);
    cswap(swap, &mut z2, &mut z3);
    x2.mul(z2.invert()).to_bytes()
}

/// X25519 with the standard base point u = 9.
pub fn x25519_base(scalar: &[u8; 32]) -> [u8; 32] {
    let mut base = [0u8; 32];
    base[0] = 9;
    x25519(scalar, &base)
}

/// Error for a low-order peer public key producing the all-zero secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedSecretError;

/// X25519 shared secret; rejects an all-zero result.
pub fn x25519_shared(
    scalar: &[u8; 32],
    peer_public: &[u8; 32],
) -> Result<[u8; 32], SharedSecretError> {
    let shared = x25519(scalar, peer_public);
    if ct_is_zero(&shared) {
        Err(SharedSecretError)
    } else {
        Ok(shared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len() / 2);
        let mut i = 0;
        while i < b.len() {
            let hi = (b[i] as char).to_digit(16).unwrap() as u8;
            let lo = (b[i + 1] as char).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    fn arr<const N: usize>(v: &[u8]) -> [u8; N] {
        let mut a = [0u8; N];
        a.copy_from_slice(v);
        a
    }

    #[test]
    fn rfc7748_base_vectors() {
        let alice_priv = arr::<32>(&hex(
            "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
        ));
        let alice_pub = x25519_base(&alice_priv);
        assert_eq!(
            alice_pub.as_slice(),
            hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a").as_slice()
        );
        let bob_priv = arr::<32>(&hex(
            "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
        ));
        let bob_pub = x25519_base(&bob_priv);
        assert_eq!(
            bob_pub.as_slice(),
            hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f").as_slice()
        );
        let shared = x25519_shared(&alice_priv, &bob_pub).unwrap();
        assert_eq!(
            shared.as_slice(),
            hex("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742").as_slice()
        );
        assert_eq!(x25519_shared(&bob_priv, &alice_pub).unwrap(), shared);
    }

    #[test]
    fn rfc7748_iterated_and_zero_vectors() {
        // RFC 7748 section 5.2 iterated test: after 1 iteration.
        let mut k = hex("0900000000000000000000000000000000000000000000000000000000000000");
        let mut u = k.clone();
        let k_arr = arr::<32>(&k);
        let u_arr = arr::<32>(&u);
        let out = x25519(&k_arr, &u_arr);
        assert_eq!(
            out.as_slice(),
            hex("422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079").as_slice()
        );
        k[0] = 9;
        u[0] = 9;
        let _ = (k, u);
        // Low-order point / all-zero shared secret is rejected.
        let zero = [0u8; 32];
        assert!(x25519_shared(&[1u8; 32], &zero).is_err());
    }

    #[test]
    fn fixture_vectors() {
        let ap = include_bytes!("testdata/x25519_alice_priv.bin");
        let apub = include_bytes!("testdata/x25519_alice_pub.bin");
        let bp = include_bytes!("testdata/x25519_bob_priv.bin");
        let bpub = include_bytes!("testdata/x25519_bob_pub.bin");
        let shared = include_bytes!("testdata/x25519_shared.bin");
        let ap = arr::<32>(ap);
        let apub = arr::<32>(apub);
        let bp = arr::<32>(bp);
        let bpub = arr::<32>(bpub);
        assert_eq!(x25519_base(&ap), apub);
        assert_eq!(x25519(&ap, &bpub), arr::<32>(shared));
        assert_eq!(x25519_base(&bp), bpub);
    }
}
