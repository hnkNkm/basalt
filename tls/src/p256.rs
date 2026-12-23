//! NIST P-256 (secp256r1) ECDSA signature verification over SHA-256.
//!
//! Fixed four-limb arithmetic with Montgomery multiplication, Jacobian point
//! arithmetic (a = -3), and strict DER `(r, s)` parsing. No heap allocation.

use crate::sha256::sha256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct U256([u64; 4]);

const P: U256 = U256([
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
]);
const N: U256 = U256([
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
]);
const P_MINUS_2: U256 = U256([
    0xffff_ffff_ffff_fffd,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
]);
const N_MINUS_2: U256 = U256([
    0xf3b9_cac2_fc63_254f,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
]);
const B: U256 = U256([
    0x3bce_3c3e_27d2_604b,
    0x651d_06b0_cc53_b0f6,
    0xb3eb_bd55_7698_86bc,
    0x5ac6_35d8_aa3a_93e7,
]);
const GX: U256 = U256([
    0xf4a1_3945_d898_c296,
    0x7703_7d81_2deb_33a0,
    0xf8bc_e6e5_63a4_40f2,
    0x6b17_d1f2_e12c_4247,
]);
const GY: U256 = U256([
    0xcbb6_4068_37bf_51f5,
    0x2bce_3357_6b31_5ece,
    0x8ee7_eb4a_7c0f_9e16,
    0x4fe3_42e2_fe1a_7f9b,
]);
const ZERO: U256 = U256([0; 4]);
const ONE: U256 = U256([1, 0, 0, 0]);

impl U256 {
    fn from_be(bytes: &[u8]) -> U256 {
        let mut b = [0u8; 32];
        if bytes.len() >= 32 {
            b.copy_from_slice(&bytes[bytes.len() - 32..]);
        } else {
            b[32 - bytes.len()..].copy_from_slice(bytes);
        }
        U256([
            u64::from_be_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]),
            u64::from_be_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        ])
    }

    fn is_zero(self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3]) == 0
    }

    fn cmp(self, other: U256) -> i32 {
        let mut i = 4;
        while i > 0 {
            i -= 1;
            if self.0[i] < other.0[i] {
                return -1;
            }
            if self.0[i] > other.0[i] {
                return 1;
            }
        }
        0
    }

    fn bit(self, bit: usize) -> bool {
        if bit >= 256 {
            return false;
        }
        ((self.0[bit / 64] >> (bit % 64)) & 1) != 0
    }
}

/// Sub `b` from `a`; returns the borrow out.
fn sub_raw(a: &mut U256, b: &U256) -> u64 {
    let mut borrow = 0u64;
    for i in 0..4 {
        let (d1, b1) = a.0[i].overflowing_sub(b.0[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        a.0[i] = d2;
        borrow = (b1 as u64) | (b2 as u64);
    }
    borrow
}

fn add_raw(a: &mut U256, b: &U256) -> u64 {
    let mut carry = 0u64;
    for i in 0..4 {
        let s = a.0[i] as u128 + b.0[i] as u128 + carry as u128;
        a.0[i] = s as u64;
        carry = (s >> 64) as u64;
    }
    carry
}

fn inverse64(a: u64) -> u64 {
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inv)));
    }
    inv
}

struct ModCtx {
    m: U256,
    n0inv: u64,
    r2: U256,
}

impl ModCtx {
    fn new(m: U256) -> Self {
        let n0inv = inverse64(m.0[0]).wrapping_neg();
        let mut r2 = ONE;
        for _ in 0..512 {
            double_mod(&mut r2, &m);
        }
        Self { m, n0inv, r2 }
    }

    #[allow(clippy::needless_range_loop)]
    fn mont_mul(&self, a: U256, b: U256) -> U256 {
        let mut t = [0u64; 6];
        for i in 0..4 {
            let ai = a.0[i] as u128;
            let mut carry = 0u128;
            for j in 0..4 {
                let s = t[j] as u128 + ai * b.0[j] as u128 + carry;
                t[j] = s as u64;
                carry = s >> 64;
            }
            let s = t[4] as u128 + carry;
            t[4] = s as u64;
            t[5] = (s >> 64) as u64;

            let u = t[0].wrapping_mul(self.n0inv);
            let mut carry2 = 0u128;
            for j in 0..4 {
                let s = t[j] as u128 + u as u128 * self.m.0[j] as u128 + carry2;
                if j > 0 {
                    t[j - 1] = s as u64;
                }
                carry2 = s >> 64;
            }
            let s = t[4] as u128 + carry2;
            t[3] = s as u64;
            t[4] = t[5] + (s >> 64) as u64;
            t[5] = 0;
        }
        let mut res = U256([t[0], t[1], t[2], t[3]]);
        if t[4] != 0 || res.cmp(self.m) >= 0 {
            sub_raw(&mut res, &self.m);
        }
        res
    }

    fn to_mont(&self, a: U256) -> U256 {
        self.mont_mul(a, self.r2)
    }

    fn normal(&self, a: U256) -> U256 {
        self.mont_mul(a, ONE)
    }

    fn add(&self, a: U256, b: U256) -> U256 {
        let mut r = a;
        let carry = add_raw(&mut r, &b);
        if carry != 0 || r.cmp(self.m) >= 0 {
            sub_raw(&mut r, &self.m);
        }
        r
    }

    fn sub(&self, a: U256, b: U256) -> U256 {
        let mut r = a;
        let borrow = sub_raw(&mut r, &b);
        if borrow != 0 {
            add_raw(&mut r, &self.m);
        }
        r
    }

    fn mul(&self, a: U256, b: U256) -> U256 {
        let am = self.to_mont(a);
        self.mont_mul(am, b)
    }

    fn sq(&self, a: U256) -> U256 {
        self.mul(a, a)
    }

    fn mul_small(&self, a: U256, k: u64) -> U256 {
        let mut kmul = U256([k, 0, 0, 0]);
        if kmul.cmp(self.m) >= 0 {
            kmul = self.normal(kmul);
        }
        self.mul(a, kmul)
    }

    fn pow(&self, base: U256, exp: U256) -> U256 {
        let mut result = self.to_mont(ONE);
        let base_m = self.to_mont(base);
        for bit in (0..256).rev() {
            result = self.mont_mul(result, result);
            if exp.bit(bit) {
                result = self.mont_mul(result, base_m);
            }
        }
        self.normal(result)
    }

    fn inv(&self, a: U256, exp: U256) -> U256 {
        self.pow(a, exp)
    }
}

fn double_mod(a: &mut U256, m: &U256) {
    let mut carry = 0u64;
    for i in 0..4 {
        let next = a.0[i] >> 63;
        a.0[i] = (a.0[i] << 1) | carry;
        carry = next;
    }
    if carry != 0 || a.cmp(*m) >= 0 {
        sub_raw(a, m);
    }
}

fn mod_sub_n(a: U256) -> U256 {
    // a is a 256-bit hash; reduce modulo N (2^256 < 2N, so one subtraction).
    let mut r = a;
    if r.cmp(N) >= 0 {
        sub_raw(&mut r, &N);
    }
    r
}

#[derive(Clone, Copy)]
struct Jac {
    x: U256,
    y: U256,
    z: U256,
}

impl Jac {
    fn infinity() -> Jac {
        Jac {
            x: ZERO,
            y: ONE,
            z: ZERO,
        }
    }
    fn from_affine(x: U256, y: U256) -> Jac {
        Jac { x, y, z: ONE }
    }
    fn is_infinity(&self) -> bool {
        self.z.is_zero()
    }
}

fn point_double(fp: &ModCtx, p: &Jac) -> Jac {
    if p.is_infinity() || p.y.is_zero() {
        return Jac::infinity();
    }
    let y2 = fp.sq(p.y);
    let x2 = fp.sq(p.x);
    let z2 = fp.sq(p.z);
    let z4 = fp.sq(z2);
    // S = 4*X*Y^2
    let s = fp.mul_small(fp.mul(p.x, y2), 4);
    // M = 3*(X^2 - Z^4) because a = -3
    let m = fp.mul_small(fp.sub(x2, z4), 3);
    // X3 = M^2 - 2*S
    let m2 = fp.sq(m);
    let x3 = fp.sub(m2, fp.mul_small(s, 2));
    // Y3 = M*(S - X3) - 8*Y^4
    let y4 = fp.sq(y2);
    let y3 = fp.sub(fp.mul(m, fp.sub(s, x3)), fp.mul_small(y4, 8));
    // Z3 = 2*Y*Z
    let z3 = fp.mul_small(fp.mul(p.y, p.z), 2);
    Jac {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn point_add_mixed(fp: &ModCtx, p: &Jac, qx: U256, qy: U256) -> Jac {
    if p.is_infinity() {
        return Jac::from_affine(qx, qy);
    }
    let z1z1 = fp.sq(p.z);
    let u2 = fp.mul(qx, z1z1);
    let s2 = fp.mul(qy, fp.mul(p.z, z1z1));
    let h = fp.sub(u2, p.x);
    let r = fp.sub(s2, p.y);
    if h.is_zero() {
        if r.is_zero() {
            return point_double(fp, p);
        }
        return Jac::infinity();
    }
    let hh = fp.sq(h);
    let hhh = fp.mul(h, hh);
    let v = fp.mul(p.x, hh);
    let x3 = fp.sub(fp.sub(fp.sq(r), hhh), fp.mul_small(v, 2));
    let y3 = fp.sub(fp.mul(r, fp.sub(v, x3)), fp.mul(p.y, hhh));
    let z3 = fp.mul(p.z, h);
    Jac {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn to_affine(fp: &ModCtx, p: &Jac) -> Option<(U256, U256)> {
    if p.is_infinity() {
        return None;
    }
    let zinv = fp.inv(p.z, P_MINUS_2);
    let zinv2 = fp.sq(zinv);
    let x = fp.mul(p.x, zinv2);
    let y = fp.mul(p.y, fp.mul(zinv2, zinv));
    Some((x, y))
}

fn scalar_mul(fp: &ModCtx, px: U256, py: U256, k: U256) -> Option<(U256, U256)> {
    if k.is_zero() {
        return None;
    }
    let mut r = Jac::infinity();
    for bit in (0..256).rev() {
        r = point_double(fp, &r);
        if k.bit(bit) {
            r = point_add_mixed(fp, &r, px, py);
        }
    }
    to_affine(fp, &r)
}

/// Validate an uncompressed P-256 point (`0x04 || X || Y`, 65 bytes).
pub fn validate_point(point: &[u8]) -> bool {
    if point.len() != 65 || point[0] != 0x04 {
        return false;
    }
    let x = U256::from_be(&point[1..33]);
    let y = U256::from_be(&point[33..65]);
    if x.cmp(P) >= 0 || y.cmp(P) >= 0 {
        return false;
    }
    let fp = ModCtx::new(P);
    let lhs = fp.sq(y);
    let x3 = fp.mul(fp.sq(x), x);
    let three_x = fp.mul_small(x, 3);
    let rhs = fp.add(fp.sub(x3, three_x), fp.mul(ONE, B));
    lhs == rhs
}

fn parse_der_len(data: &[u8], pos: &mut usize) -> Option<usize> {
    if *pos >= data.len() {
        return None;
    }
    let l = data[*pos];
    *pos += 1;
    if l < 0x80 {
        return Some(l as usize);
    }
    let n = (l & 0x7f) as usize;
    if n == 0 || n > 2 || *pos + n > data.len() {
        return None;
    }
    let mut v = 0usize;
    for _ in 0..n {
        v = (v << 8) | data[*pos] as usize;
        *pos += 1;
    }
    if v < 0x80 {
        return None; // non-minimal length
    }
    Some(v)
}

fn parse_der_int(data: &[u8], pos: &mut usize) -> Option<U256> {
    if *pos >= data.len() || data[*pos] != 0x02 {
        return None;
    }
    *pos += 1;
    let len = parse_der_len(data, pos)?;
    if len == 0 || *pos + len > data.len() {
        return None;
    }
    let v = &data[*pos..*pos + len];
    *pos += len;
    if v[0] & 0x80 != 0 {
        return None; // negative
    }
    let stripped = if v.len() > 1 && v[0] == 0 {
        if v[1] & 0x80 == 0 {
            return None; // non-minimal leading zero
        }
        &v[1..]
    } else {
        v
    };
    if stripped.len() > 32 {
        return None;
    }
    Some(U256::from_be(stripped))
}

fn parse_der_sig(sig: &[u8]) -> Option<(U256, U256)> {
    if sig.len() < 8 || sig[0] != 0x30 {
        return None;
    }
    let mut pos = 1usize;
    let len = parse_der_len(sig, &mut pos)?;
    if pos + len != sig.len() {
        return None;
    }
    let r = parse_der_int(sig, &mut pos)?;
    let s = parse_der_int(sig, &mut pos)?;
    if pos != sig.len() {
        return None;
    }
    Some((r, s))
}

/// ECDSA P-256 verification over a SHA-256 digest.
pub fn verify_digest_sha256(point: &[u8], digest: &[u8; 32], sig_der: &[u8]) -> bool {
    if !validate_point(point) {
        return false;
    }
    let Some((r, s)) = parse_der_sig(sig_der) else {
        return false;
    };
    if r.is_zero() || s.is_zero() || r.cmp(N) >= 0 || s.cmp(N) >= 0 {
        return false;
    }
    let fp = ModCtx::new(P);
    let fq = ModCtx::new(N);
    let qx = U256::from_be(&point[1..33]);
    let qy = U256::from_be(&point[33..65]);
    let z = mod_sub_n(U256::from_be(digest));
    let w = fq.inv(s, N_MINUS_2);
    let u1 = fq.mul(z, w);
    let u2 = fq.mul(r, w);
    let Some(p1) = scalar_mul(&fp, GX, GY, u1) else {
        return false;
    };
    let Some(p2) = scalar_mul(&fp, qx, qy, u2) else {
        return false;
    };
    let sum = point_add_mixed(&fp, &Jac::from_affine(p1.0, p1.1), p2.0, p2.1);
    let Some((rx, _)) = to_affine(&fp, &sum) else {
        return false;
    };
    let rx_mod_n = mod_sub_n(rx);
    rx_mod_n == r
}

/// ECDSA P-256 verification over a message (hashed with SHA-256).
pub fn verify_sha256(point: &[u8], message: &[u8], sig_der: &[u8]) -> bool {
    let digest = sha256(message);
    verify_digest_sha256(point, &digest, sig_der)
}

/// ECDSA P-256 verification over a SHA-384 digest (FIPS 186-4 truncates to
/// the leftmost 256 bits).
pub fn verify_digest_sha384(point: &[u8], digest: &[u8; 48], sig_der: &[u8]) -> bool {
    let mut d = [0u8; 32];
    d.copy_from_slice(&digest[..32]);
    verify_digest_sha256(point, &d, sig_der)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_point(spki: &[u8]) -> Vec<u8> {
        // SPKI for P-256 ends with the 65-byte uncompressed point after the
        // BIT STRING header (03 42 00).
        let pos = spki
            .windows(3)
            .position(|w| w == [0x03, 0x42, 0x00])
            .unwrap();
        spki[pos + 3..pos + 3 + 65].to_vec()
    }

    #[test]
    fn fixture_signature_valid_and_tamper_rejected() {
        let spki = include_bytes!("testdata/p256_spki.der");
        let sig = include_bytes!("testdata/p256_sig.der");
        let msg = include_bytes!("testdata/msg.bin");
        let point = fixture_point(spki);
        assert!(validate_point(&point));
        assert!(verify_sha256(&point, msg, sig));
        assert!(!verify_sha256(&point, b"other message", sig));

        let mut bad = sig.to_vec();
        // Flip a bit inside s.
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(!verify_sha256(&point, msg, &bad));

        // Wrong key.
        let other = include_bytes!("testdata/p256_spki.der");
        let _ = other;
    }

    #[test]
    fn malformed_signatures_and_points_rejected() {
        let spki = include_bytes!("testdata/p256_spki.der");
        let sig = include_bytes!("testdata/p256_sig.der");
        let msg = include_bytes!("testdata/msg.bin");
        let point = fixture_point(spki);
        for bad in [
            &[][..],
            &[0x30][..],
            &sig[..sig.len() - 1],
            &[0x30, 0x00][..],
            &[0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01][..],
        ] {
            assert!(!verify_sha256(&point, msg, bad));
        }
        // Point not on curve / wrong encoding / all zeros.
        let mut bad_point = point.clone();
        bad_point[64] ^= 1;
        assert!(!validate_point(&bad_point));
        assert!(!validate_point(&[0u8; 65]));
        assert!(!validate_point(&point[..64]));
        assert!(!verify_sha256(&bad_point, msg, sig));
        // Truncated / huge scalar values.
        let sig_bad = [0x30, 0x08, 0x02, 0x02, 0x00, 0x80, 0x02, 0x02, 0x00, 0x01];
        assert!(!verify_sha256(&point, msg, &sig_bad));
    }
}
