//! NIST P-384 (secp384r1) ECDSA signature verification over SHA-384.
//!
//! Fixed six-limb arithmetic with Montgomery multiplication, Jacobian point
//! arithmetic (a = -3), and strict DER `(r, s)` parsing. No heap allocation.

use crate::sha512::sha384;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct U384([u64; 6]);

const P: U384 = U384([
    0x0000_0000_ffff_ffff,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);
const N: U384 = U384([
    0xecec_196a_ccc5_2973,
    0x581a_0db2_48b0_a77a,
    0xc763_4d81_f437_2ddf,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);
const P_MINUS_2: U384 = U384([
    0x0000_0000_ffff_fffd,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_fffe,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);
const N_MINUS_2: U384 = U384([
    0xecec_196a_ccc5_2971,
    0x581a_0db2_48b0_a77a,
    0xc763_4d81_f437_2ddf,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);
const B: U384 = U384([
    0x2a85_c8ed_d3ec_2aef,
    0xc656_398d_8a2e_d19d,
    0x0314_088f_5013_875a,
    0x181d_9c6e_fe81_4112,
    0x988e_056b_e3f8_2d19,
    0xb331_2fa7_e23e_e7e4,
]);
const GX: U384 = U384([
    0x3a54_5e38_7276_0ab7,
    0x5502_f25d_bf55_296c,
    0x59f7_41e0_8254_2a38,
    0x6e1d_3b62_8ba7_9b98,
    0x8eb1_c71e_f320_ad74,
    0xaa87_ca22_be8b_0537,
]);
const GY: U384 = U384([
    0x7a43_1d7c_90ea_0e5f,
    0x0a60_b1ce_1d7e_819d,
    0xe9da_3113_b5f0_b8c0,
    0xf8f4_1dbd_289a_147c,
    0x5d9e_98bf_9292_dc29,
    0x3617_de4a_9626_2c6f,
]);
const ZERO: U384 = U384([0; 6]);
const ONE: U384 = U384([1, 0, 0, 0, 0, 0]);

impl U384 {
    fn from_be(bytes: &[u8]) -> U384 {
        let mut b = [0u8; 48];
        if bytes.len() >= 48 {
            b.copy_from_slice(&bytes[bytes.len() - 48..]);
        } else {
            b[48 - bytes.len()..].copy_from_slice(bytes);
        }
        U384([
            u64::from_be_bytes([b[40], b[41], b[42], b[43], b[44], b[45], b[46], b[47]]),
            u64::from_be_bytes([b[32], b[33], b[34], b[35], b[36], b[37], b[38], b[39]]),
            u64::from_be_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]),
            u64::from_be_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        ])
    }

    fn is_zero(self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3] | self.0[4] | self.0[5]) == 0
    }

    fn cmp(self, other: U384) -> i32 {
        let mut i = 6;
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
        if bit >= 384 {
            return false;
        }
        ((self.0[bit / 64] >> (bit % 64)) & 1) != 0
    }
}

fn sub_raw(a: &mut U384, b: &U384) -> u64 {
    let mut borrow = 0u64;
    let mut i = 0usize;
    while i < 6 {
        let (d1, b1) = a.0[i].overflowing_sub(b.0[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        a.0[i] = d2;
        borrow = (b1 as u64) | (b2 as u64);
        i += 1;
    }
    borrow
}

fn add_raw(a: &mut U384, b: &U384) -> u64 {
    let mut carry = 0u64;
    let mut i = 0usize;
    while i < 6 {
        let s = a.0[i] as u128 + b.0[i] as u128 + carry as u128;
        a.0[i] = s as u64;
        carry = (s >> 64) as u64;
        i += 1;
    }
    carry
}

fn inverse64(a: u64) -> u64 {
    let mut inv = 1u64;
    let mut i = 0;
    while i < 6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(inv)));
        i += 1;
    }
    inv
}

struct ModCtx {
    m: U384,
    n0inv: u64,
    r2: U384,
}

impl ModCtx {
    fn new(m: U384) -> Self {
        let n0inv = inverse64(m.0[0]).wrapping_neg();
        let mut r2 = ONE;
        for _ in 0..768 {
            double_mod(&mut r2, &m);
        }
        Self { m, n0inv, r2 }
    }

    #[allow(clippy::needless_range_loop)]
    fn mont_mul(&self, a: U384, b: U384) -> U384 {
        let mut t = [0u64; 8];
        for i in 0..6 {
            let ai = a.0[i] as u128;
            let mut carry = 0u128;
            for j in 0..6 {
                let s = t[j] as u128 + ai * b.0[j] as u128 + carry;
                t[j] = s as u64;
                carry = s >> 64;
            }
            let s = t[6] as u128 + carry;
            t[6] = s as u64;
            t[7] = (s >> 64) as u64;

            let u = t[0].wrapping_mul(self.n0inv);
            let mut carry2 = 0u128;
            for j in 0..6 {
                let s = t[j] as u128 + u as u128 * self.m.0[j] as u128 + carry2;
                if j > 0 {
                    t[j - 1] = s as u64;
                }
                carry2 = s >> 64;
            }
            let s = t[6] as u128 + carry2;
            t[5] = s as u64;
            t[6] = t[7] + (s >> 64) as u64;
            t[7] = 0;
        }
        let mut res = U384([t[0], t[1], t[2], t[3], t[4], t[5]]);
        if t[6] != 0 || res.cmp(self.m) >= 0 {
            sub_raw(&mut res, &self.m);
        }
        res
    }

    fn to_mont(&self, a: U384) -> U384 {
        self.mont_mul(a, self.r2)
    }

    fn normal(&self, a: U384) -> U384 {
        self.mont_mul(a, ONE)
    }

    fn add(&self, a: U384, b: U384) -> U384 {
        let mut r = a;
        let carry = add_raw(&mut r, &b);
        if carry != 0 || r.cmp(self.m) >= 0 {
            sub_raw(&mut r, &self.m);
        }
        r
    }

    fn sub(&self, a: U384, b: U384) -> U384 {
        let mut r = a;
        let borrow = sub_raw(&mut r, &b);
        if borrow != 0 {
            add_raw(&mut r, &self.m);
        }
        r
    }

    fn mul(&self, a: U384, b: U384) -> U384 {
        let am = self.to_mont(a);
        self.mont_mul(am, b)
    }

    fn sq(&self, a: U384) -> U384 {
        self.mul(a, a)
    }

    fn mul_small(&self, a: U384, k: u64) -> U384 {
        let mut kmul = U384([k, 0, 0, 0, 0, 0]);
        if kmul.cmp(self.m) >= 0 {
            kmul = self.normal(kmul);
        }
        self.mul(a, kmul)
    }

    fn pow(&self, base: U384, exp: U384) -> U384 {
        let mut result = self.to_mont(ONE);
        let base_m = self.to_mont(base);
        for bit in (0..384).rev() {
            result = self.mont_mul(result, result);
            if exp.bit(bit) {
                result = self.mont_mul(result, base_m);
            }
        }
        self.normal(result)
    }

    fn inv(&self, a: U384, exp: U384) -> U384 {
        self.pow(a, exp)
    }
}

fn double_mod(a: &mut U384, m: &U384) {
    let mut carry = 0u64;
    let mut i = 0usize;
    while i < 6 {
        let next = a.0[i] >> 63;
        a.0[i] = (a.0[i] << 1) | carry;
        carry = next;
        i += 1;
    }
    if carry != 0 || a.cmp(*m) >= 0 {
        sub_raw(a, m);
    }
}

fn mod_sub_n(a: U384) -> U384 {
    let mut r = a;
    if r.cmp(N) >= 0 {
        sub_raw(&mut r, &N);
    }
    r
}

#[derive(Clone, Copy)]
struct Jac {
    x: U384,
    y: U384,
    z: U384,
}

impl Jac {
    fn infinity() -> Jac {
        Jac {
            x: ZERO,
            y: ONE,
            z: ZERO,
        }
    }
    fn from_affine(x: U384, y: U384) -> Jac {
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
    let s = fp.mul_small(fp.mul(p.x, y2), 4);
    let m = fp.mul_small(fp.sub(x2, z4), 3);
    let m2 = fp.sq(m);
    let x3 = fp.sub(m2, fp.mul_small(s, 2));
    let y4 = fp.sq(y2);
    let y3 = fp.sub(fp.mul(m, fp.sub(s, x3)), fp.mul_small(y4, 8));
    let z3 = fp.mul_small(fp.mul(p.y, p.z), 2);
    Jac {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn point_add_mixed(fp: &ModCtx, p: &Jac, qx: U384, qy: U384) -> Jac {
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

fn to_affine(fp: &ModCtx, p: &Jac) -> Option<(U384, U384)> {
    if p.is_infinity() {
        return None;
    }
    let zinv = fp.inv(p.z, P_MINUS_2);
    let zinv2 = fp.sq(zinv);
    let x = fp.mul(p.x, zinv2);
    let y = fp.mul(p.y, fp.mul(zinv2, zinv));
    Some((x, y))
}

fn scalar_mul(fp: &ModCtx, px: U384, py: U384, k: U384) -> Option<(U384, U384)> {
    if k.is_zero() {
        return None;
    }
    let mut r = Jac::infinity();
    for bit in (0..384).rev() {
        r = point_double(fp, &r);
        if k.bit(bit) {
            r = point_add_mixed(fp, &r, px, py);
        }
    }
    to_affine(fp, &r)
}

/// Validate an uncompressed P-384 point (`0x04 || X || Y`, 97 bytes).
pub fn validate_point(point: &[u8]) -> bool {
    if point.len() != 97 || point[0] != 0x04 {
        return false;
    }
    let x = U384::from_be(&point[1..49]);
    let y = U384::from_be(&point[49..97]);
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
        return None;
    }
    Some(v)
}

fn parse_der_int(data: &[u8], pos: &mut usize) -> Option<U384> {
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
        return None;
    }
    let stripped = if v.len() > 1 && v[0] == 0 {
        if v[1] & 0x80 == 0 {
            return None;
        }
        &v[1..]
    } else {
        v
    };
    if stripped.len() > 48 {
        return None;
    }
    Some(U384::from_be(stripped))
}

fn parse_der_sig(sig: &[u8]) -> Option<(U384, U384)> {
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

/// ECDSA P-384 verification over a SHA-384 digest.
pub fn verify_digest_sha384(point: &[u8], digest: &[u8; 48], sig_der: &[u8]) -> bool {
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
    let qx = U384::from_be(&point[1..49]);
    let qy = U384::from_be(&point[49..97]);
    let z = mod_sub_n(U384::from_be(digest));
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

/// ECDSA P-384 verification over a SHA-256 digest (left-padded to 384 bits).
pub fn verify_digest_sha256(point: &[u8], digest: &[u8; 32], sig_der: &[u8]) -> bool {
    verify_digest_raw(point, digest, sig_der)
}

fn verify_digest_raw(point: &[u8], digest_be: &[u8], sig_der: &[u8]) -> bool {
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
    let qx = U384::from_be(&point[1..49]);
    let qy = U384::from_be(&point[49..97]);
    let z = mod_sub_n(U384::from_be(digest_be));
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

/// ECDSA P-384 verification over a message (hashed with SHA-384).
pub fn verify_sha384(point: &[u8], message: &[u8], sig_der: &[u8]) -> bool {
    let digest = sha384(message);
    verify_digest_sha384(point, &digest, sig_der)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_signature_valid_and_tamper_rejected() {
        let point = include_bytes!("testdata/p384_point.bin");
        let spki = include_bytes!("testdata/p384_spki.der");
        let sig = include_bytes!("testdata/p384_sig.der");
        let msg = include_bytes!("testdata/msg.bin");
        assert_eq!(point.len(), 97);
        assert!(spki.windows(3).any(|w| w == [0x03, 0x62, 0x00]));
        assert!(validate_point(point));
        assert!(verify_sha384(point, msg, sig));
        assert!(!verify_sha384(point, b"other message", sig));
        let mut bad = sig.to_vec();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(!verify_sha384(point, msg, &bad));
        let mut bad_point = point.to_vec();
        bad_point[96] ^= 1;
        assert!(!validate_point(&bad_point));
        assert!(!validate_point(&[0u8; 97]));
        assert!(!validate_point(&point[..96]));
        assert!(!verify_sha384(&bad_point, msg, sig));
        for bad in [
            &[][..],
            &[0x30][..],
            &sig[..sig.len() - 1],
            &[0x30, 0x00][..],
            &[0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01][..],
        ] {
            assert!(!verify_sha384(point, msg, bad));
        }
    }
}
